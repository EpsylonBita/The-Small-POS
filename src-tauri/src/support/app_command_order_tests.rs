use super::*;
use crate::print;

const LOCAL: &str = "support-order-local";
const REMOTE: &str = "support-order-server";
const PROFILE: &str = "support-receipt-printer";

fn fixture() -> Fixture {
    let fixture = Fixture::new();
    crate::fiscal::active_cache::pin_fresh_for_test(BRANCH, Some((false, Duration::ZERO)));
    fixture
        .db
        .state
        .conn
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO orders(id,supabase_id,organization_id,branch_id,terminal_id,order_number,
              status,order_type,payment_status,total_amount,currency,created_at,updated_at)
         VALUES(?1,?2,?3,?4,?5,'ORD-00009','pending','takeaway','unpaid',12,'EUR',?6,?6)",
            params![LOCAL, REMOTE, ORG, BRANCH, TERMINAL, AT],
        )
        .unwrap();
    fixture
}

fn cancel_command(mode: &str, sequence: i64) -> Command {
    let mut c = command("order.cancel", mode, json!({"order_id":REMOTE}), sequence);
    if mode == "run" {
        c.payload["action"]["inputs"]["money_legs"] = json!([]);
        c.payload_sha256 = confirmed_hash::hash(&c.payload);
    }
    c
}

fn reprint(mode: &str, sequence: i64) -> Command {
    command(
        "receipt.reprint",
        mode,
        json!({"order_id":REMOTE}),
        sequence,
    )
}

fn proof(f: &Fixture, c: &Command) -> Result<orders::OrderProof, String> {
    let conn = f.db.state.conn.lock().unwrap();
    orders::OrderProof::read(&conn, &f.scope, c)
}

fn finish_preview(f: &mut Fixture, c: &Command, p: &impl MutationProof, effect: Value) {
    f.start(c, (c.sequence - 1) * 15_000);
    let mut result = outcome(c, "previewed", effect, f.now);
    result["verification"] = p.verification(&f.scope, f.now);
    app_command_result(&result);
    f.executor.finish(c, result, f.now).unwrap();
}

fn run_intent(f: &mut Fixture, c: &Command, p: &impl MutationProof) -> snapshot::Snapshot {
    f.start(c, (c.sequence - 1) * 15_000);
    let gate = critical_op::global();
    let reader = gate.try_begin_support(false, None).unwrap();
    let snap = f.snapshot(&reader).unwrap();
    intent(&f.executor.db.conn, c, p, &snap, &f.scope, f.now).unwrap();
    snap
}

fn run_apply(
    f: &Fixture,
    c: &Command,
    p: impl MutationProof,
    snap: &snapshot::Snapshot,
) -> Result<Value, String> {
    let writer = critical_op::global().try_begin_support(true, None).unwrap();
    apply(
        &f.executor.db.conn,
        &f.db.state.db_path,
        c,
        &f.scope,
        p,
        &writer,
        snap,
        &|| Ok(()),
    )
}

fn recover_order(f: &Fixture, c: &Command) -> Value {
    let value = recover(&f.executor.db.conn, &f.db.state.db_path, c).unwrap();
    app_command_result(&value);
    value
}

fn sql(f: &Fixture, sql: &str) {
    f.db.state.conn.lock().unwrap().execute_batch(sql).unwrap();
}

fn scalar<T: rusqlite::types::FromSql>(f: &Fixture, sql: &str) -> T {
    f.db.state
        .conn
        .lock()
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

fn seed_printer(f: &Fixture) {
    f.db.state.conn.lock().unwrap().execute(
        "INSERT INTO printer_profiles(id,name,printer_name,printer_type,role,open_cash_drawer,
             drawer_mode,drawer_host,created_at,updated_at)
          VALUES(?1,'Receipt printer','receipt.local','network','receipt',1,'escpos_tcp','drawer.local',?2,?2)",
        params![PROFILE,AT],
    ).unwrap();
}

fn assert_refused(f: &Fixture, c: &Command, code: &str, denial: Option<&str>) {
    let refusal = proof(f, c).err().expect("the order is refused");
    let result = result_for_error(c, &refusal, f.now).unwrap();
    app_command_result(&result);
    assert_eq!(result["status"], "refused");
    assert_eq!(result["refusal_code"], code);
    assert_eq!(result["denied_reason"].as_str(), denial);
}

#[test]
fn receipt_preview_run_and_replay_observe_only_the_owned_job() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    let mut f = fixture();
    seed_printer(&f);
    let preview = reprint("preview", 1);
    let p = proof(&f, &preview).unwrap();
    assert_eq!(
        p.effect(),
        json!({"money_legs":[],"writes":[{"table":"print_jobs","count":1}]})
    );
    finish_preview(&mut f, &preview, &p, p.effect());
    assert_eq!(scalar::<i64>(&f, "SELECT count(*) FROM print_jobs"), 0);
    let run = reprint("run", 2);
    let p = proof(&f, &run).unwrap();
    preview_matches(&f.executor.db.conn, &run, &p).unwrap();
    let snap = run_intent(&mut f, &run, &p);
    let pending = run_apply(&f, &run, p, &snap).unwrap();
    assert_eq!(pending["status"], "pending");
    app_command_result(&pending);

    let payload: String = scalar(&f, "SELECT entity_payload_json FROM print_jobs");
    let job: String = scalar(&f, "SELECT id FROM print_jobs");
    assert_eq!(job, run.command_id);
    assert_eq!(
        serde_json::from_str::<Value>(&payload).unwrap()["support_reprint_id"],
        job
    );
    assert!(!print::test_drawer_enabled_for_job(&job, Some(&payload)));
    assert!(print::test_drawer_enabled_for_job("staff-job", None));
    assert_eq!(
        scalar::<i64>(&f, "SELECT count(*) FROM ecr_transactions"),
        0
    );
    assert_eq!(
        scalar::<i64>(&f, "SELECT count(*) FROM parity_sync_queue"),
        0
    );
    assert_eq!(
        scalar::<i64>(&f, "SELECT count(*) FROM print_job_attempts"),
        0
    );
    assert_eq!(recover_order(&f, &run), pending);
    f.executor.finish(&run, pending, f.now).unwrap();
    let progress = f
        .executor
        .pending_results(f.now)
        .unwrap()
        .into_iter()
        .find(|value| value["command_id"] == run.command_id)
        .unwrap();
    assert_eq!(progress["status"], "pending");
    assert!(progress.get("data").is_none());
    f.executor
        .delivered(&run.command_id, progress["result_sha256"].as_str().unwrap())
        .unwrap();
    assert!(f
        .executor
        .pending_results(f.now)
        .unwrap()
        .iter()
        .any(|value| value["command_id"] == run.command_id));

    // A submitted Windows spool still needs completion evidence.
    sql(&f, "INSERT INTO print_job_attempts(id,print_job_id,attempt_number,transport,
              resolved_target,document_name,state,started_at)
            SELECT 'attempt-1', id,1,'windows','printer','receipt','windows_queued',created_at FROM print_jobs;
            UPDATE print_jobs SET status='dispatched'");
    assert_eq!(recover_order(&f, &run)["status"], "pending");
    sql(&f, "UPDATE print_job_attempts SET state='spool_completed'");
    assert_eq!(recover_order(&f, &run)["status"], "done");
    for _ in 0..2 {
        let replay_clock = server_clock(16_000);
        assert!(!f
            .executor
            .accept(&run, &admission(true), &replay_clock)
            .unwrap());
        let result = f
            .executor
            .pending_results(f.now)
            .unwrap()
            .into_iter()
            .find(|value| value["command_id"] == run.command_id)
            .unwrap();
        assert_eq!(result["data"]["status"], "done");
    }
    assert_eq!(scalar::<i64>(&f, "SELECT count(*) FROM print_jobs"), 1);
    assert_eq!(
        scalar::<i64>(&f, "SELECT count(*) FROM print_job_attempts"),
        1
    );
}

#[test]
fn receipt_print_refuses_disabled_sandbox_unconfigured_and_platform_orders() {
    let _keys = fake_keyring::install_empty();
    let f = fixture();
    for mode in ["preview", "run"] {
        assert_refused(&f, &reprint(mode, 1), UNSUPPORTED, None);
    }
    seed_printer(&f);
    {
        let conn = f.db.state.conn.lock().unwrap();
        crate::db::set_setting(&conn, "receipt_actions", "payment_receipt", "false").unwrap();
    }
    for mode in ["preview", "run"] {
        assert_refused(&f, &reprint(mode, 1), UNSUPPORTED, None);
    }
    sql(
        &f,
        "DELETE FROM local_settings WHERE setting_category='receipt_actions';
             UPDATE orders SET integration_environment='sandbox' WHERE id='support-order-local'",
    );
    for mode in ["preview", "run"] {
        assert_refused(&f, &reprint(mode, 1), UNSUPPORTED, None);
    }
    sql(
        &f,
        "UPDATE orders SET integration_environment='production',
                  ghost_metadata='{\"food_delivery\":{\"platform\":\"BOX delivery\"}}'
             WHERE id='support-order-local'",
    );
    for mode in ["preview", "run"] {
        assert_refused(&f, &reprint(mode, 1), DENIED, Some("live_plugin"));
    }
    assert_eq!(scalar::<i64>(&f, "SELECT count(*) FROM print_jobs"), 0);
}

#[test]
fn receipt_copy_uses_the_order_builder_without_the_card_reference() {
    let _keys = fake_keyring::install_empty();
    let f = fixture();
    sql(
        &f,
        "UPDATE orders SET payment_status='paid',payment_transaction_id='******4321'
             WHERE id='support-order-local'",
    );
    let receipt = print::test_order_receipt_without_card_reference(&f.db.state, LOCAL).unwrap();
    assert!(receipt.masked_card.is_none());
    assert_eq!(receipt.order_id, LOCAL);
}

#[test]
fn cancellation_reports_unpaid_and_recovers_across_the_commit() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    let mut f = fixture();
    let preview = cancel_command("preview", 1);
    let p = proof(&f, &preview).unwrap();
    assert_eq!(p.verification(&f.scope, f.now)["payment_state"], "unpaid");
    assert_eq!(
        p.effect(),
        json!({"money_legs":[],"writes":[{"table":"orders","count":1},
        {"table":"parity_sync_queue","count":1},{"table":"recovery_action_log","count":1}]})
    );
    finish_preview(&mut f, &preview, &p, p.effect());

    let run = cancel_command("run", 2);
    let p = proof(&f, &run).unwrap();
    preview_matches(&f.executor.db.conn, &run, &p).unwrap();
    let snap = run_intent(&mut f, &run, &p);
    let before = recover_order(&f, &run);
    assert_eq!(before["status"], "refused");
    assert_eq!(before["refusal_code"], NOT_PROVEN);
    assert_eq!(before["effect"], empty_effect());
    assert_eq!(
        scalar::<i64>(&f, "SELECT count(*) FROM parity_sync_queue"),
        0
    );

    let done = run_apply(&f, &run, p, &snap).unwrap();
    assert_eq!(done["status"], "done");
    assert_eq!(done["verification"]["payment_state"], "unpaid");
    assert_eq!(recover_order(&f, &run), done);
    assert_eq!(
        scalar::<String>(
            &f,
            "SELECT status FROM orders WHERE id='support-order-local'"
        ),
        "cancelled"
    );
    assert_eq!(
        scalar::<String>(
            &f,
            "SELECT cancellation_reason FROM orders WHERE id='support-order-local'"
        ),
        run.payload["reason"].as_str().unwrap()
    );
    assert_eq!(
        scalar::<i64>(
            &f,
            "SELECT count(*) FROM parity_sync_queue
        WHERE table_name='orders' AND operation='UPDATE' AND record_id='support-order-local'"
        ),
        1
    );
    assert_eq!(
        scalar::<i64>(
            &f,
            "SELECT count(*) FROM recovery_action_log WHERE action_id='support.order.cancel'
        AND actor_staff_id IS NULL AND json_extract(payload_json,'$.actor')='support'"
        ),
        1
    );

    f.executor.recover(f.now).unwrap();
    let replay = f
        .executor
        .pending_results(f.now)
        .unwrap()
        .into_iter()
        .find(|row| row["command_id"] == run.command_id)
        .unwrap();
    assert_eq!(replay["data"], done);
    assert_eq!(
        scalar::<i64>(&f, "SELECT count(*) FROM parity_sync_queue"),
        1
    );
}

#[test]
fn startup_uses_unpaid_proof_without_repeating_an_uncommitted_cancel() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let mut f = fixture();
    let preview = cancel_command("preview", 1);
    let p = proof(&f, &preview).unwrap();
    finish_preview(&mut f, &preview, &p, p.effect());
    let run = cancel_command("run", 2);
    let p = proof(&f, &run).unwrap();
    let _snap = run_intent(&mut f, &run, &p);
    f.executor.recover(f.now).unwrap();
    let result = f
        .executor
        .pending_results(f.now)
        .unwrap()
        .into_iter()
        .find(|row| row["command_id"] == run.command_id)
        .unwrap();
    assert_eq!(result["status"], "completed");
    assert_eq!(result["data"]["status"], "refused");
    assert_eq!(result["data"]["refusal_code"], NOT_PROVEN);
    assert_eq!(
        scalar::<i64>(&f, "SELECT count(*) FROM parity_sync_queue"),
        0
    );
    assert_eq!(
        scalar::<String>(
            &f,
            "SELECT status FROM orders WHERE id='support-order-local'"
        ),
        "pending"
    );
}

#[test]
fn latest_matching_preview_binds_effect_and_unpaid_evidence() {
    let _keys = fake_keyring::install_empty();
    let mut f = fixture();
    let first = cancel_command("preview", 1);
    let p = proof(&f, &first).unwrap();
    finish_preview(&mut f, &first, &p, p.effect());
    let second = cancel_command("preview", 2);
    sql(
        &f,
        "UPDATE orders SET updated_at='2026-12-05T12:00:10Z',sync_status='synced' WHERE id='support-order-local'",
    );
    // The till's own sync is not a change of the order the founder agreed to.
    assert_eq!(proof(&f, &second).unwrap().digest(), p.digest());
    sql(
        &f,
        "UPDATE orders SET total_amount=13 WHERE id='support-order-local'",
    );
    let new_proof = proof(&f, &second).unwrap();
    let mut changed_order = new_proof.effect();
    changed_order["writes"].as_array_mut().unwrap().reverse();
    finish_preview(&mut f, &second, &new_proof, changed_order);
    let unrelated = command("order.cancel", "preview", json!({"order_id":LOCAL}), 3);
    finish_preview(&mut f, &unrelated, &new_proof, empty_effect());
    let run = cancel_command("run", 4);
    assert_eq!(
        preview_matches(&f.executor.db.conn, &run, &new_proof),
        Ok(())
    );
    assert_eq!(
        preview_matches(&f.executor.db.conn, &run, &p),
        Err(EFFECT.into())
    );

    let store = &f.executor.db.conn;
    store.execute(
        "UPDATE support_accepted_commands SET result_json=json_set(result_json,'$.data.effect.writes[0].count',2)
         WHERE command_id=?1",
        [&second.command_id],
    ).unwrap();
    assert_eq!(preview_matches(store, &run, &new_proof), Err(EFFECT.into()));
}

#[test]
fn cancellation_refuses_closed_platform_table_fiscal_held_busy_and_paid_orders() {
    let _keys = fake_keyring::install_empty();
    let f = fixture();
    let c = cancel_command("preview", 1);
    for (set, clear, reason) in [
        ("plugin='unknown-platform'", "plugin=NULL", "live_plugin"),
        (
            "external_plugin_order_id='external1'",
            "external_plugin_order_id=NULL",
            "live_plugin",
        ),
        (
            "table_session_id='check-1'",
            "table_session_id=NULL",
            "approver_session",
        ),
        ("table_id='table-1'", "table_id=NULL", "approver_session"),
        (
            "receipt_number='mydata-receipt-1'",
            "receipt_number=NULL",
            "fiscal_document",
        ),
        (
            "total_amount=0,total_amount_cents=0",
            "total_amount=12,total_amount_cents=1200",
            "paid_order",
        ),
    ] {
        sql(&f, &format!("UPDATE orders SET {set} WHERE id='{LOCAL}'"));
        assert_refused(&f, &c, DENIED, Some(reason));
        sql(&f, &format!("UPDATE orders SET {clear} WHERE id='{LOCAL}'"));
    }
    sql(&f, "UPDATE orders SET payment_status='paid'");
    assert_refused(&f, &c, EFFECT, None);
    sql(&f, "UPDATE orders SET payment_status='unpaid'");
    {
        let conn = f.db.state.conn.lock().unwrap();
        crate::db::set_setting(&conn, "system", "last_z_report_timestamp", AT).unwrap();
    }
    assert_refused(&f, &c, DENIED, Some("z"));
    sql(
        &f,
        "DELETE FROM local_settings WHERE setting_key='last_z_report_timestamp'",
    );
    {
        let conn = f.db.state.conn.lock().unwrap();
        let frozen = json!({"branchId":BRANCH,"frozen":true,"cutoffAt":AT});
        crate::db::set_setting(
            &conn,
            "system",
            crate::business_day::PENDING_Z_REPORT_CONTEXT_KEY,
            &frozen.to_string(),
        )
        .unwrap();
    }
    assert_refused(&f, &c, DENIED, Some("z"));
    sql(
        &f,
        "DELETE FROM local_settings WHERE setting_key='pending_z_report_context'",
    );
    {
        let conn = f.db.state.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO edit_settlement_attempts_v1(organization_id,branch_id,terminal_id,client_event_id,
                order_id,request_json,state,created_at) VALUES(?1,?2,?3,'hold-order',?4,'{}','prepared',?5)",
            params![ORG,BRANCH,TERMINAL,LOCAL,AT],
        ).unwrap();
    }
    assert_refused(&f, &c, NOT_PROVEN, None);
    sql(
        &f,
        "DELETE FROM edit_settlement_attempts_v1 WHERE client_event_id='hold-order'",
    );
    {
        let conn = f.db.state.conn.lock().unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS checkout_drafts_v1 (organization_id TEXT,branch_id TEXT,
                terminal_id TEXT,generation INTEGER,draft_json TEXT,updated_at TEXT)",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO checkout_drafts_v1 VALUES(?1,?2,?3,1,?4,?5)",
            params![
                ORG,
                BRANCH,
                TERMINAL,
                json!({"phase":"editing","context":{"editOrderId":REMOTE}}).to_string(),
                AT
            ],
        )
        .unwrap();
    }
    assert_refused(&f, &c, BUSY, None);
    assert_eq!(
        scalar::<i64>(&f, "SELECT count(*) FROM parity_sync_queue"),
        0
    );
}

#[test]
fn cancellation_uses_the_reports_window_cutoff_even_with_no_anchor() {
    let _keys = fake_keyring::install_empty();
    let f = fixture();
    {
        // Opening a shift needs the store's operating currency.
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
        &json!({"staffId":"support-fixture-cashier","staffName":"Cashier","branchId":BRANCH,
            "terminalId":TERMINAL,"roleType":"cashier","openingCash":0.0}),
    )
    .unwrap();
    let shift_id = shift["shiftId"].as_str().unwrap();
    {
        let conn = f.db.state.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO z_reports(id,shift_id,branch_id,terminal_id,report_date,generated_at,
                created_at,updated_at,sync_state,close_state,window_cutoff)
             VALUES('support-fixture-report',?1,?2,?3,'2026-12-05',
                '2026-12-05T11:59:00Z',?4,?4,'applied','swept',?4)",
            params![shift_id, BRANCH, TERMINAL, AT],
        )
        .unwrap();
    }
    assert_refused(&f, &cancel_command("preview", 1), DENIED, Some("z"));
}

#[test]
fn the_row_cap_covers_the_cancel_audit_and_deferred_print_attempt() {
    let _keys = fake_keyring::install_empty();
    let f = fixture();
    seed_printer(&f);
    for mut c in [cancel_command("preview", 1), reprint("preview", 1)] {
        c.payload["rows_cap"] = json!(2);
        assert_refused(&f, &c, EFFECT, None);
        c.payload["rows_cap"] = json!(3);
        assert!(proof(&f, &c).is_ok());
    }
}

#[test]
fn payment_and_fiscal_journals_refuse_cancellation_before_the_owner() {
    let _keys = fake_keyring::install_empty();
    let f = fixture();
    let c = cancel_command("preview", 1);
    sql(
        &f,
        "INSERT INTO order_payments(id,order_id,method,amount,created_at,updated_at)
             VALUES('paid-one','support-order-local','cash',12,datetime('now'),datetime('now'))",
    );
    assert_refused(&f, &c, EFFECT, None);
    sql(
        &f,
        "UPDATE order_payments SET status='voided' WHERE id='paid-one'",
    );
    assert!(proof(&f, &c).is_ok());
    sql(&f, "INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,reason,created_at,updated_at)
             VALUES('prior-void','paid-one','support-order-local','void',12,'Recorded already',datetime('now'),datetime('now'))");
    assert_refused(&f, &c, DENIED, Some("paid_order"));
    sql(&f, "DELETE FROM payment_adjustments WHERE id='prior-void'");
    {
        let conn = f.db.state.conn.lock().unwrap();
        crate::sync_queue::enqueue_payload_item(
            &conn,
            "fiscal_submission",
            LOCAL,
            "INSERT",
            &json!({"organization_id":ORG}),
            None,
            Some("fiscal"),
            None,
            None,
        )
        .unwrap();
    }
    assert_refused(&f, &c, DENIED, Some("fiscal_document"));
}

#[test]
fn table_history_and_unmirrored_money_are_refused() {
    let _keys = fake_keyring::install_empty();
    let f = fixture();
    let c = cancel_command("preview", 1);
    {
        let conn = f.db.state.conn.lock().unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS table_order_history_v1 (organization_id TEXT,
                branch_id TEXT,owner_terminal_id TEXT,order_id TEXT)",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO table_order_history_v1 (organization_id,branch_id,owner_terminal_id,order_id)
             VALUES(?1,?2,?3,?4)",
            params![ORG,BRANCH,TERMINAL,REMOTE],
        ).unwrap();
    }
    assert_refused(&f, &c, DENIED, Some("approver_session"));
    sql(
        &f,
        "DELETE FROM table_order_history_v1 WHERE order_id='support-order-server'",
    );
    {
        let conn = f.db.state.conn.lock().unwrap();
        crate::db::set_setting(
            &conn,
            crate::unsaved_payments::UNSAVED_CHARGED_PAYMENT_CATEGORY,
            "unsaved-fixture",
            &json!({"orderId":LOCAL,"method":"twint"}).to_string(),
        )
        .unwrap();
    }
    assert_refused(&f, &c, DENIED, Some("paid_order"));
    sql(
        &f,
        "DELETE FROM local_settings WHERE setting_key='unsaved-fixture'",
    );
    {
        let conn = f.db.state.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO driver_earnings(id,driver_id,order_id,branch_id,total_earning,
                payment_method,created_at,updated_at)
             VALUES('support-fixture-earning','fixture-driver',?1,?2,0,'cash',?3,?3)",
            params![LOCAL, BRANCH, AT],
        )
        .unwrap();
    }
    assert_refused(&f, &c, DENIED, Some("paid_order"));
}

#[test]
fn critical_activity_and_an_unexpected_indirect_write_prevent_cancellation() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    let mut f = fixture();
    let p = proof(&f, &cancel_command("preview", 1)).unwrap();
    finish_preview(&mut f, &cancel_command("preview", 1), &p, p.effect());
    let run = cancel_command("run", 2);
    let p = proof(&f, &run).unwrap();
    let snap = run_intent(&mut f, &run, &p);
    let gate = critical_op::global();
    BEFORE_EFFECT.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            drop(gate.begin_critical(critical_op::CriticalKind::Checkout));
        }))
    });
    assert_eq!(run_apply(&f, &run, p, &snap), Err(BUSY.into()));
    let rolled_back = result_for_error(&run, BUSY, f.now).unwrap();
    assert_eq!(rolled_back["status"], "refused");
    assert_eq!(rolled_back["refusal_code"], BUSY);
    assert_eq!(recover_order(&f, &run)["status"], "refused");

    sql(&f, "CREATE TABLE support_indirect_probe (x TEXT);
              CREATE TRIGGER support_indirect_insert AFTER UPDATE OF status ON orders
              WHEN NEW.id='support-order-local' BEGIN INSERT INTO support_indirect_probe VALUES(NEW.status); END;");
    let p = proof(&f, &run).unwrap();
    assert_eq!(run_apply(&f, &run, p, &snap), Err(EFFECT.into()));
    assert_eq!(
        scalar::<i64>(&f, "SELECT count(*) FROM support_indirect_probe"),
        0
    );
    assert_eq!(
        scalar::<i64>(&f, "SELECT count(*) FROM parity_sync_queue"),
        0
    );
}

#[test]
fn legs_without_a_return_tender_and_unimplemented_operations_are_refused() {
    let mut c = cancel_command("run", 1);
    c.payload["action"]["inputs"]["money_legs"] = json!([{"leg_id":"refund:payment-1",
        "direction":"refund","amount_minor":1200,"currency":"EUR","tender_from":"cash","payment_ref":"payment-1"}]);
    assert_eq!(validate(&c, None), Err(EFFECT));
    app_command_result(&result_for_error(&c, EFFECT, 0).unwrap());
    c.payload["action"]["inputs"]["args"]["tender"] = json!("cash");
    assert_eq!(validate(&c, None), Ok(()));
    c.payload["action"]["inputs"]
        .as_object_mut()
        .unwrap()
        .remove("money_legs");
    assert_eq!(validate(&c, None), Err(EFFECT));
    assert_eq!(validate(&cancel_command("run", 1), None), Ok(()));
    let correction = command(
        "order.correct",
        "preview",
        json!({"order_id":LOCAL,"lines":[{"line_ref":"line-1","quantity":0}]}),
        1,
    );
    assert_eq!(validate(&correction, None), Ok(()));
}

#[test]
fn fully_returned_cancellation_reuses_the_staff_owner_without_a_tender() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    // Check the cancellation and replay proof independently of Windows scheduling delays.
    let _clock = clock::freeze_deadline_clock();
    let mut f = fixture();
    sql(&f,"UPDATE orders SET status='completed',payment_status='refunded' WHERE id='support-order-local';
        INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,payment_origin,created_at,updated_at)
        VALUES('returned-payment','support-order-local','cash',12,1200,'EUR','refunded','manual','now','now');
        INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,amount_cents,reason,created_at,updated_at)
        VALUES('refund','returned-payment','support-order-local','refund',11,1100,'Already returned','now','now');");
    let preview = cancel_command("preview", 1);
    assert!(proof(&f, &preview).is_err());
    sql(
        &f,
        "UPDATE payment_adjustments SET amount=12,amount_cents=1200 WHERE id='refund';",
    );
    let p = proof(&f, &preview).unwrap();
    let effect = p.effect();
    assert_eq!(effect["money_legs"], json!([]));
    assert_eq!(p.verification(&f.scope, f.now)["payment_state"], "returned");
    finish_preview(&mut f, &preview, &p, effect.clone());
    let run = cancel_command("run", 2);
    let current = proof(&f, &run).unwrap();
    preview_matches(&f.executor.db.conn, &run, &current).unwrap();
    let snap = run_intent(&mut f, &run, &current);
    let result = run_apply(&f, &run, current, &snap).unwrap();
    assert_eq!(result["status"], "done");
    assert_eq!(result["effect"], effect);
    assert_eq!(result["verification"]["payment_state"], "returned");
    assert_eq!(
        recover_order(&f, &run)["verification"]["payment_state"],
        "returned"
    );
    assert_eq!(
        scalar::<i64>(&f, "SELECT COUNT(*) FROM payment_adjustments"),
        1
    );
}

#[test]
fn receipt_and_cancel_refuse_scope_alias_ambiguity() {
    let _keys = fake_keyring::install_empty();
    let f = fixture();
    seed_printer(&f);
    sql(
        &f,
        "UPDATE orders SET organization_id='foreign' WHERE id='support-order-local'",
    );
    assert_refused(&f, &reprint("preview", 1), NOT_PROVEN, None);
    assert_refused(&f, &cancel_command("preview", 1), NOT_PROVEN, None);
    {
        let conn = f.db.state.conn.lock().unwrap();
        conn.execute(
            "UPDATE orders SET organization_id=?1,supabase_id=NULL WHERE id=?2",
            params![ORG, LOCAL],
        )
        .unwrap();
        conn.execute(
            "UPDATE orders SET supabase_id=?1 WHERE id='local-order'",
            [LOCAL],
        )
        .unwrap();
    }
    for operation in ["receipt.reprint", "order.cancel"] {
        assert_refused(
            &f,
            &command(operation, "preview", json!({"order_id":LOCAL}), 1),
            NOT_PROVEN,
            None,
        );
    }
}

#[path = "app_command_money_tests.rs"]
mod money_tests;

#[path = "app_command_business_tests.rs"]
mod business_tests;

#[path = "app_command_shift_close_tests.rs"]
mod shift_close_tests;
#[path = "app_command_shift_open_tests.rs"]
mod shift_open_tests;

#[path = "app_command_create_order_tests.rs"]
mod create_order_tests;
