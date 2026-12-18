use super::*;
use crate::commands::menu::{apply_menu_availability, MenuAvailabilityTarget};

const ITEM: &str = "support-menu-item";
type MenuProof = BusinessProof<MenuAvailability>;

fn args(kind: &str, id: &str, available: bool) -> Value {
    json!({"target":kind,"target_id":id,"available":available})
}

fn request(mode: &str, args: Value, cap: u64) -> Command {
    let mut c = command(
        "menu.set_available",
        mode,
        args,
        if mode == "preview" { 1 } else { 2 },
    );
    c.payload["rows_cap"] = json!(cap);
    c.payload_sha256 = confirmed_hash::hash(&c.payload);
    c
}

fn setup(target: MenuAvailabilityTarget, available: bool) -> Fixture {
    let f = Fixture::new();
    let conn = f.db.state.conn.lock().unwrap();
    crate::db::set_setting(&conn, "terminal", "__ignore_keyring", "1").unwrap();
    let identity = json!({"scope":business::scope_value(&f.scope),
        "store_menu":{"branch_id":BRANCH,"mode":"store_owned","epoch":"epoch-1","revision":1}});
    let mut item = json!({"id":ITEM,"name":"Switch this row","price":7,"vat_class":"standard",
        "organization_id":ORG,"updated_at":AT});
    item[target.flag] = json!(available);
    let other = json!({"id":"other-row","updated_at":AT,"price":2});
    for (key, value) in [
        ("store_menu_identity", identity),
        (target.section, json!([item, other])),
    ] {
        conn.execute(
            "INSERT INTO menu_cache(id,cache_key,data,version,updated_at) VALUES(?1,?1,?2,'v1',?3)",
            params![key, value.to_string(), AT],
        )
        .unwrap();
    }
    drop(conn);
    f
}

fn db_bytes(f: &Fixture) -> (Vec<u8>, Option<Vec<u8>>) {
    let path = &f.db.state.db_path;
    let name = path.file_name().unwrap().to_string_lossy();
    (
        std::fs::read(path).unwrap(),
        std::fs::read(path.with_file_name(format!("{name}-wal"))).ok(),
    )
}

fn sql(f: &Fixture, statement: &str) {
    f.db.state
        .conn
        .lock()
        .unwrap()
        .execute_batch(statement)
        .unwrap();
}

fn preview(f: &Fixture, c: &Command) -> Result<MenuProof, String> {
    validate(c, None)?;
    let reader = critical_op::global().try_begin_support(false, None)?;
    let before = db_bytes(f);
    let result = owner::rehearse(
        &f.db.state.db_path,
        &reader,
        clock::monotonic_now() + Duration::from_secs(20),
        |scratch| {
            let conn = scratch.connection();
            let mut proof = MenuProof::read(conn, &f.scope, c)?;
            let (_, writes) = owner::observe_writes_with_rules(
                scratch.observer(),
                proof.owner_tables().unwrap(),
                proof.owner_write_rules(),
                || proof.rehearse(scratch, &f.scope, c),
            )?;
            proof.capture_owner_result(conn, c)?;
            proof.set_owner_writes(writes);
            if expected_writes(&proof.effect())?.1 > rows_cap(c) {
                return Err(EFFECT.into());
            }
            Ok(proof)
        },
    );
    assert!(db_bytes(f) == before, "preview changed live database bytes");
    result
}

fn intended_run(
    f: &mut Fixture,
    args: Value,
    cap: u64,
) -> (Command, MenuProof, snapshot::Snapshot) {
    let c = request("preview", args.clone(), cap);
    let proof = preview(f, &c).unwrap();
    let effect = proof.effect();
    let verification = proof.verification(&f.scope, f.now);
    assert_eq!(verification, json!({"audit_ref":proof.digest()}));
    f.start(&c, 0);
    let mut result = outcome(&c, "previewed", effect.clone(), f.now);
    result["verification"] = verification.clone();
    app_command_result(&result);
    f.executor.finish(&c, result, f.now).unwrap();

    let run = request("run", args, cap);
    assert_eq!(validate(&run, None), Ok(()));
    let mut proof = MenuProof::read(&f.db.state.conn.lock().unwrap(), &f.scope, &run).unwrap();
    proof.adopt_owner_preview(&effect, &verification).unwrap();
    preview_matches(&f.executor.db.conn, &run, &proof).unwrap();
    f.start(&run, 15_000);
    let reader = critical_op::global()
        .try_begin_support(false, None)
        .unwrap();
    let snap = f.snapshot(&reader).unwrap();
    intent(&f.executor.db.conn, &run, &proof, &snap, &f.scope, f.now).unwrap();
    (run, proof, snap)
}

fn run(f: &Fixture, c: &Command, p: MenuProof, snap: &snapshot::Snapshot) -> Result<Value, String> {
    let writer = critical_op::global().try_begin_support(true, None)?;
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

fn recovered(f: &Fixture, c: &Command) -> Value {
    let result = recover(&f.executor.db.conn, &f.db.state.db_path, c).unwrap();
    app_command_result(&result);
    result
}

fn staff_switch(f: &Fixture, available: bool) -> String {
    apply_menu_availability(
        &f.db.state.conn.lock().unwrap(),
        &business::scope_value(&f.scope),
        MenuAvailabilityTarget::ITEM,
        ITEM,
        available,
        None,
    )
    .unwrap()
    .1
}

#[test]
fn switches_each_target_both_ways_with_exact_menu_queue_and_audit_rows() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    for (kind, target) in [
        ("category", MenuAvailabilityTarget::CATEGORY),
        ("item", MenuAvailabilityTarget::ITEM),
        ("ingredient", MenuAvailabilityTarget::INGREDIENT),
    ] {
        for available in [false, true] {
            let mut f = setup(target, !available);
            let before =
                crate::menu::read_cache_rows(&f.db.state.conn.lock().unwrap(), target.section);
            let (c, proof, snap) = intended_run(&mut f, args(kind, ITEM, available), 3);
            let expected_effect = json!({"money_legs":[],"writes":[
                {"table":"menu_cache","count":1},{"table":"parity_sync_queue","count":1},
                {"table":"recovery_action_log","count":1}
            ]});
            assert_eq!(proof.effect(), expected_effect);
            let digest = proof.digest();
            let done = run(&f, &c, proof, &snap).unwrap();
            assert_eq!(done["status"], "done");
            assert_eq!(done["effect"], expected_effect);
            assert_eq!(
                done["verification"],
                json!({"application":"applied","audit_ref":digest,"sync":"pending"})
            );
            app_command_result(&done);
            let conn = f.db.state.conn.lock().unwrap();
            let mut after = crate::menu::read_cache_rows(&conn, target.section);
            assert!(after[0]["updated_at"].as_str().is_some());
            assert_eq!(after[0]["updatedAt"], after[0]["updated_at"]);
            after[0].as_object_mut().unwrap().remove("updatedAt");
            after[0]["updated_at"] = json!(AT);
            let mut expected = before;
            expected[0][target.flag] = json!(available);
            assert_eq!(after, expected);
            let queue = business::evidence_rows(
                &conn,
                "SELECT json_array(id,table_name,record_id,operation,json(data),organization_id,
                            attempts,priority,module_type,conflict_strategy,version,status)
                 FROM parity_sync_queue",
                [],
            )
            .unwrap();
            let mut payload = json!({"id":ITEM,"branch_id":BRANCH,
                "_menu_scope":{"organization_id":ORG,"branch_id":BRANCH,"terminal_id":TERMINAL}});
            payload[target.flag] = json!(available);
            let queue_id = format!("support-menu:{}", business::step_key(&c));
            assert_eq!(
                queue,
                vec![json!([
                    queue_id,
                    target.queue_table,
                    ITEM,
                    "UPDATE",
                    payload,
                    ORG,
                    0,
                    0,
                    "catalog",
                    "manual",
                    1,
                    "pending"
                ])]
            );
            let audit = business::evidence_rows(
                &conn,
                "SELECT json_array(action_id,issue_code,entity_type,entity_id,actor_staff_id,
                            actor_staff_name,order_id,success,json_extract(payload_json,'$.actor'),
                            json_extract(payload_json,'$.digest'))
                 FROM recovery_action_log",
                [],
            )
            .unwrap();
            assert_eq!(
                audit,
                vec![json!([
                    "support.menu.set_available",
                    "SUPPORT_APP_COMMAND",
                    "menu",
                    ITEM,
                    null,
                    null,
                    null,
                    1,
                    support_actor(&c),
                    digest
                ])]
            );
            drop(conn);
            assert_eq!(recovered(&f, &c), done);
        }
    }
}

#[test]
fn refuses_unknown_same_value_foreign_menu_combo_and_small_cap_without_writes() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    let f = setup(MenuAvailabilityTarget::ITEM, true);
    for (args, cap, code) in [
        (args("item", "missing", false), 3, EFFECT),
        (args("item", ITEM, true), 3, EFFECT),
        (args("combo", ITEM, false), 3, "INVALID_INPUT"),
        (args("item", ITEM, false), 2, EFFECT),
    ] {
        let c = request("preview", args, cap);
        let before = db_bytes(&f);
        assert_eq!(preview(&f, &c).err().as_deref(), Some(code));
        assert!(db_bytes(&f) == before);
    }
    sql(
        &f,
        "UPDATE menu_cache SET data=json_set(data,'$[0].organization_id','other-org')
         WHERE cache_key='subcategories'",
    );
    let c = request("preview", args("item", ITEM, false), 3);
    assert_eq!(preview(&f, &c).err().as_deref(), Some(EFFECT));
    sql(
        &f,
        "UPDATE menu_cache SET data=json_remove(data,'$[0].organization_id')
         WHERE cache_key='subcategories';
         UPDATE menu_cache SET data=json_set(data,'$.scope.branch_id','other-store')
         WHERE cache_key='store_menu_identity'",
    );
    assert_eq!(preview(&f, &c).err().as_deref(), Some(EFFECT));
    sql(
        &f,
        "DELETE FROM menu_cache WHERE cache_key='store_menu_identity'",
    );
    assert_eq!(preview(&f, &c).err().as_deref(), Some(EFFECT));
}

#[test]
fn rolls_back_on_queue_failure_and_refuses_menu_or_queue_drift() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    for change in ["appended", "payload", "epoch", "flag", "insert failure"] {
        let mut f = setup(MenuAvailabilityTarget::ITEM, true);
        staff_switch(&f, true);
        let (c, p, snap) = intended_run(&mut f, args("item", ITEM, false), 4);
        match change {
            "appended" => {
                staff_switch(&f, true);
            }
            "payload" => sql(
                &f,
                "UPDATE parity_sync_queue SET data=json_set(data,'$.is_available',json('false'))",
            ),
            "epoch" => sql(
                &f,
                "UPDATE menu_cache SET data=json_set(data,'$.store_menu.epoch','new-epoch')
                 WHERE cache_key='store_menu_identity'",
            ),
            "flag" => sql(
                &f,
                "UPDATE menu_cache SET data=json_set(data,'$[0].is_available',json('false'))
                 WHERE cache_key='subcategories'",
            ),
            _ => {
                sql(
                    &f,
                    "CREATE TRIGGER menu_test_queue_failure BEFORE INSERT ON parity_sync_queue
                  BEGIN SELECT RAISE(ABORT,'menu queue unavailable'); END",
                );
                assert_eq!(recovered(&f, &c)["status"], "refused");
            }
        }
        let before = db_bytes(&f);
        assert_eq!(run(&f, &c, p, &snap), Err(EFFECT.into()), "{change}");
        assert!(db_bytes(&f) == before);
    }
}

#[test]
fn replaces_staff_appends_even_when_backed_off_and_ignores_sync_and_sale_changes() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    let mut f = setup(MenuAvailabilityTarget::ITEM, true);
    let old = staff_switch(&f, false);
    let newer = staff_switch(&f, true);
    assert_ne!(old, newer);
    let in_flight = request("preview", args("item", ITEM, false), 5);
    sql(&f, "UPDATE parity_sync_queue SET status='processing'");
    assert_eq!(preview(&f, &in_flight).err().as_deref(), Some(EFFECT));
    sql(&f, "UPDATE parity_sync_queue SET status='pending'");
    let conn = f.db.state.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO staff_shifts(id,staff_id,staff_name,role_type,branch_id,terminal_id,
            check_in_time,currency,created_at,updated_at)
         VALUES('cashier','cashier-id','Cashier','cashier',?1,?2,?3,'EUR',?3,?3)",
        params![BRANCH, TERMINAL, AT],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,terminal_id,
            currency,opened_at,created_at,updated_at)
         VALUES('drawer','cashier','cashier-id',?1,?2,'EUR',?3,?3,?3)",
        params![BRANCH, TERMINAL, AT],
    )
    .unwrap();
    drop(conn);
    let (c, p, snap) = intended_run(&mut f, args("item", ITEM, false), 5);
    let conn = f.db.state.conn.lock().unwrap();
    conn.execute(
        "UPDATE parity_sync_queue SET attempts=2,next_retry_at='2099-01-01T00:00:00Z',
            status='failed' WHERE id=?1",
        [&old],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO orders(id,organization_id,branch_id,terminal_id,order_number,status,order_type,
            payment_status,total_amount,currency,staff_id,staff_shift_id,created_at,updated_at)
         VALUES('unrelated-sale',?1,?2,?3,'ORD-00010','completed','takeaway','paid',
            12,'EUR','cashier-id','cashier',?4,?4)",
        params![ORG, BRANCH, TERMINAL, AT],
    ).unwrap();
    conn.execute(
        "INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,
            staff_id,staff_shift_id,payment_origin,sync_state,sync_status,created_at,updated_at)
         VALUES('unrelated-payment','unrelated-sale','cash',12,1200,'EUR','cashier-id','cashier',
            'manual','applied','synced',?1,?1)",
        [AT],
    )
    .unwrap();
    drop(conn);
    sql(
        &f,
        "UPDATE cash_drawer_sessions SET total_cash_sales=12,total_cash_sales_cents=1200,
                 updated_at='2099-01-01' WHERE id='drawer';
         UPDATE menu_cache SET data=json_set(data,'$[0].updated_at','2099-01-01'),
                 updated_at='2099-01-01' WHERE cache_key='subcategories';
         UPDATE menu_cache SET data=json_set(data,'$.store_menu.revision',2)
                 WHERE cache_key='store_menu_identity'",
    );
    let done = run(&f, &c, p, &snap).unwrap();
    assert_eq!(done["status"], "done");
    assert_eq!(done["effect"]["writes"][1]["count"], 3);
    let conn = f.db.state.conn.lock().unwrap();
    let rows = business::evidence_rows(
        &conn,
        "SELECT json_array(id,json_extract(data,'$.is_available')) FROM parity_sync_queue",
        [],
    )
    .unwrap();
    assert_eq!(
        rows,
        vec![json!([
            format!("support-menu:{}", business::step_key(&c)),
            0
        ])]
    );
}

#[test]
fn replay_and_recovery_check_the_live_flag_and_queue_payload() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    let mut f = setup(MenuAvailabilityTarget::ITEM, true);
    let (c, p, snap) = intended_run(&mut f, args("item", ITEM, false), 3);
    assert_eq!(recovered(&f, &c)["status"], "refused");
    let before = db_bytes(&f);
    assert_eq!(run(&f, &c, p, &snap).unwrap()["status"], "done");
    assert!(db_bytes(&f) != before);
    let before = db_bytes(&f);
    let conn = f.db.state.conn.lock().unwrap();
    let replay = business::replay::<MenuAvailability>(&conn, &f.scope, &c, f.now)
        .unwrap()
        .unwrap();
    assert_eq!(replay["effect"], empty_effect());
    assert_eq!(replay["status"], "done");
    drop(conn);
    assert!(db_bytes(&f) == before);
    sql(
        &f,
        "UPDATE parity_sync_queue SET data=json_set(data,'$.is_available',1)",
    );
    assert_eq!(recovered(&f, &c)["status"], "unknown");
    let queue_id = format!("support-menu:{}", business::step_key(&c));
    let conn = f.db.state.conn.lock().unwrap();
    crate::sync_queue::mark_success(&conn, &queue_id, 0).unwrap();
    drop(conn);
    let sent = recovered(&f, &c);
    assert_eq!(sent["status"], "done");
    assert_eq!(sent["verification"]["sync"], "acknowledged");
    sql(
        &f,
        "UPDATE menu_cache SET data=json_set(data,'$[0].is_available',json('true'))
         WHERE cache_key='subcategories'",
    );
    assert_eq!(recovered(&f, &c)["status"], "unknown");
}

#[test]
fn a_staff_checkout_preempts_menu_switch_before_any_write() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    let mut f = setup(MenuAvailabilityTarget::ITEM, true);
    let (c, p, snap) = intended_run(&mut f, args("item", ITEM, false), 3);
    let gate = critical_op::global();
    BEFORE_EFFECT.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            drop(gate.begin_critical(critical_op::CriticalKind::Checkout));
        }));
    });
    let before = db_bytes(&f);
    assert_eq!(run(&f, &c, p, &snap), Err(BUSY.into()));
    assert!(db_bytes(&f) == before);
    assert_eq!(recovered(&f, &c)["status"], "refused");
}
