use super::*;

const CASHIER: &str = "10000000-0000-4000-8000-000000000021";
const DRIVER_1: &str = "10000000-0000-4000-8000-000000000022";
const DRIVER_2: &str = "10000000-0000-4000-8000-000000000023";
const DESCRIPTION: &str = "  Milk and paper  ";

fn setup() -> Fixture {
    let f = fixture();
    let conn = f.db.state.conn.lock().unwrap();
    for (key, value) in [
        ("currency", "EUR"),
        ("store_currency_branch_id", BRANCH),
        ("store_currency_available", "true"),
        ("store_currency_source", "branch_country"),
    ] {
        crate::db::set_setting(&conn, "restaurant", key, value).unwrap();
    }
    for (shift, staff, role) in [
        ("cashier", CASHIER, "cashier"),
        ("old-driver", DRIVER_1, "driver"),
        ("new-driver", DRIVER_2, "driver"),
    ] {
        conn.execute(
            "INSERT INTO staff_shifts(id,staff_id,staff_name,role_type,branch_id,terminal_id,
               check_in_time,currency,created_at,updated_at)
             VALUES(?1,?2,?1,?3,?4,?5,'2026-12-05T08:00:00Z','EUR',?6,?6)",
            params![shift, staff, role, BRANCH, TERMINAL, AT],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,terminal_id,
            currency,opened_at,created_at,updated_at)
         VALUES('drawer','cashier',?1,?2,?3,'EUR','2026-12-05T08:00:00Z',?4,?4)",
        params![CASHIER, BRANCH, TERMINAL, AT],
    )
    .unwrap();
    conn.execute(
        "UPDATE orders SET staff_id=?1,staff_shift_id='cashier',total_amount_cents=1200
                  WHERE id=?2",
        params![CASHIER, LOCAL],
    )
    .unwrap();
    drop(conn);
    f
}

fn seed_payment(f: &Fixture) {
    sql(f,"UPDATE orders SET status='completed',payment_status='pending' WHERE id='support-order-local'");
}

fn seed_driver(f: &Fixture, source: Option<&str>, method: &str) {
    let conn = f.db.state.conn.lock().unwrap();
    let staff = if source == Some("old-driver") {
        DRIVER_1
    } else {
        CASHIER
    };
    conn.execute(
        "UPDATE orders SET order_type='delivery',status='delivered',
        staff_id=?1,staff_shift_id=?2,driver_id=?3 WHERE id=?4",
        params![
            staff,
            source.unwrap_or("cashier"),
            (staff == DRIVER_1).then_some(staff),
            LOCAL
        ],
    )
    .unwrap();
    if let Some(shift) = source {
        conn.execute(
            "INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,
            staff_id,staff_shift_id,payment_origin,sync_state,sync_status,created_at,updated_at)
            VALUES('business-payment',?1,?2,12,1200,'EUR',?3,?4,'manual','applied','synced',?5,?5)",
            params![LOCAL, method, staff, shift, AT],
        )
        .unwrap();
        conn.execute(
            "UPDATE orders SET payment_status='paid' WHERE id=?1",
            [LOCAL],
        )
        .unwrap();
        if staff == DRIVER_1 {
            conn.execute(
                "INSERT INTO driver_earnings(id,driver_id,order_id,branch_id,staff_shift_id,
                total_earning,payment_method,cash_collected,cash_collected_cents,cash_to_return,
                cash_to_return_cents,currency,created_at,updated_at)
                VALUES('old-earning',?1,?2,?3,?4,0,'cash',12,1200,12,1200,'EUR',?5,?5)",
                params![staff, LOCAL, BRANCH, shift, AT],
            )
            .unwrap();
        } else if method == "cash" {
            conn.execute(
                "UPDATE cash_drawer_sessions SET total_cash_sales=12,total_cash_sales_cents=1200
                          WHERE id='drawer'",
                [],
            )
            .unwrap();
        }
    }
}

fn args_for(op: &str) -> Value {
    match op {
        "payment.record" => json!({"order_id":REMOTE,"amount_minor":1200,"tender":"cash"}),
        "order.set_driver" => json!({"order_id":REMOTE,"driver_id":DRIVER_2}),
        "order.set_status" => json!({"order_id":REMOTE,"status":"ready"}),
        _ => json!({"amount_minor":1250,"kind":"supplies","description":DESCRIPTION}),
    }
}

fn pos_files(f: &Fixture) -> (Vec<u8>, Option<Vec<u8>>) {
    let path = &f.db.state.db_path;
    let wal = path.with_file_name(format!(
        "{}-wal",
        path.file_name().unwrap().to_string_lossy()
    ));
    (std::fs::read(path).unwrap(), std::fs::read(wal).ok())
}

fn rehearse<O: BusinessOwner>(f: &Fixture, c: &Command) -> Result<BusinessProof<O>, String> {
    let reader = critical_op::global().try_begin_support(false, None)?;
    owner::rehearse(
        &f.db.state.db_path,
        &reader,
        Instant::now() + Duration::from_secs(20),
        |scratch| {
            let conn = scratch.connection();
            let mut p = BusinessProof::<O>::read(conn, &f.scope, c)?;
            let (_, writes) = owner::observe_writes_with_rules(
                scratch.observer(),
                p.owner_tables().unwrap(),
                p.owner_write_rules(),
                || p.rehearse(scratch, &f.scope, c),
            )?;
            p.capture_owner_result(conn, c)?;
            p.set_owner_writes(writes);
            Ok(p)
        },
    )
}

fn refusal<O: BusinessOwner>(f: &Fixture, args: Value, expected: &str) {
    let c = command(O::NAME, "preview", args, 1);
    let before = pos_files(f);
    let error = rehearse::<O>(f, &c).err().expect("owner refused");
    assert_eq!(error, expected);
    app_command_result(&result_for_error(&c, &error, f.now).unwrap());
    assert!(
        pos_files(f) == before,
        "owner changed the live database bytes"
    );
}

fn prepare_run<O: BusinessOwner>(
    f: &mut Fixture,
    between: impl FnOnce(&Fixture),
) -> (Command, BusinessProof<O>, snapshot::Snapshot, Value) {
    let preview = command(O::NAME, "preview", args_for(O::NAME), 1);
    assert_eq!(validate(&preview, None), Ok(()));
    let before = pos_files(f);
    let p = rehearse::<O>(f, &preview).unwrap();
    assert!(
        pos_files(f) == before,
        "owner changed the live database bytes"
    );
    let effect = p.effect();
    let verification = p.verification(&f.scope, f.now);
    finish_preview(f, &preview, &p, effect.clone());
    between(f);
    let mut run = command(O::NAME, "run", args_for(O::NAME), 2);
    if O::NAME != "order.set_status" {
        run.payload["action"]["inputs"]["money_legs"] = effect["money_legs"].clone();
    }
    let minimum = expected_writes(&effect).unwrap().1;
    run.payload["rows_cap"] = json!(minimum);
    run.payload_sha256 = confirmed_hash::hash(&run.payload);
    assert_eq!(validate(&run, None), Ok(()));
    let mut p = BusinessProof::<O>::read(&f.db.state.conn.lock().unwrap(), &f.scope, &run).unwrap();
    p.adopt_owner_preview(&effect, &verification).unwrap();
    preview_matches(&f.executor.db.conn, &run, &p).unwrap();
    let snap = run_intent(f, &run, &p);
    (run, p, snap, verification)
}

fn handled<O: BusinessOwner>(f: &mut Fixture, legs: Value) -> Value {
    let (run, p, snap, verification) = prepare_run::<O>(f, |_| {});
    let effect = p.effect();
    assert_eq!(effect["money_legs"], legs);
    let result = run_apply(f, &run, p, &snap).unwrap();
    assert_eq!(result["status"], "done");
    assert_eq!(result["effect"], effect);
    assert_eq!(
        result["verification"]["cash_custody"],
        verification["cash_custody"]
    );
    app_command_result(&result);
    // No result was written to the support store. Recover the committed owner rows.
    assert_eq!(
        recover(&f.executor.db.conn, &f.db.state.db_path, &run).unwrap(),
        result
    );
    let before = pos_files(f);
    let conn = f.db.state.conn.lock().unwrap();
    let replay = business::replay::<O>(&conn, &f.scope, &run, f.now)
        .unwrap()
        .unwrap();
    assert_eq!(replay["status"], "done");
    assert_eq!(replay["effect"]["writes"], json!([]));
    assert_eq!(replay["effect"]["money_legs"], legs);
    let audit: String = conn
        .query_row(
            "SELECT payload_json FROM recovery_action_log WHERE action_id=?1
         AND actor_staff_id IS NULL AND actor_staff_name IS NULL",
            [format!("support.{}", O::NAME)],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&audit).unwrap()["actor"],
        support_actor(&run)
    );
    drop(conn);
    assert!(
        pos_files(f) == before,
        "owner changed the live database bytes"
    );
    result
}

#[test]
fn named_payment_stores_the_original_money_and_checks_the_saved_tender() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let mut f = setup();
    seed_payment(&f);
    let legs = json!([{"leg_id":format!("collect:{REMOTE}"),"direction":"collect",
        "amount_minor":1200,"currency":"EUR","tender_to":"cash"}]);
    let done = handled::<RecordPayment>(&mut f, legs.clone());
    assert_eq!(
        expected_writes(&done["effect"]).unwrap().1,
        8,
        "{}",
        done["effect"]
    );
    assert_eq!(
        scalar::<String>(
            &f,
            "SELECT method || ':' || amount_cents || ':' || staff_shift_id FROM order_payments"
        ),
        "cash:1200:cashier"
    );
    assert_eq!(
        scalar::<i64>(
            &f,
            "SELECT total_cash_sales_cents FROM cash_drawer_sessions"
        ),
        1200
    );
    assert_eq!(
        scalar::<i64>(
            &f,
            "SELECT count(*) FROM recovery_action_log WHERE action_id='z_record_payment'
        AND actor_staff_id IS NULL AND json_extract(payload_json,'$.charged')=0"
        ),
        1
    );
    sql(&f, "UPDATE order_payments SET method='card'");
    let mut wrong = command(RecordPayment::NAME, "run", args_for(RecordPayment::NAME), 3);
    wrong.payload["action"]["inputs"]["money_legs"] = legs;
    let before = pos_files(&f);
    assert_eq!(
        business::replay::<RecordPayment>(
            &f.db.state.conn.lock().unwrap(),
            &f.scope,
            &wrong,
            f.now
        ),
        Err(EFFECT.into())
    );
    assert!(
        pos_files(&f) == before,
        "owner changed the live database bytes"
    );
}

#[test]
fn named_driver_moves_cash_from_either_owner_and_proves_no_cash_for_card_or_unpaid() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let mut counts = Vec::new();
    for (source, method, tender_from) in [
        (Some("old-driver"), "cash", Some("staff_cash")),
        (Some("cashier"), "cash", Some("cash")),
        (None, "cash", None),
        (Some("cashier"), "card", None),
    ] {
        let mut f = setup();
        seed_driver(&f, source, method);
        let legs = tender_from.map_or_else(|| json!([]), |from| json!([{"leg_id":"move:business-payment",
            "direction":"move","amount_minor":1200,"currency":"EUR","payment_ref":"business-payment",
            "tender_from":from,"tender_to":"staff_cash"}]));
        let result = handled::<SetDriver>(&mut f, legs);
        counts.push(expected_writes(&result["effect"]).unwrap().1);
        assert_eq!(
            result["verification"]["cash_custody"],
            if tender_from.is_some() {
                "moved"
            } else {
                "unchanged"
            }
        );
        assert_eq!(
            scalar::<String>(&f, "SELECT driver_id FROM driver_earnings"),
            DRIVER_2
        );
        if source.is_some() {
            assert_eq!(
                scalar::<String>(&f, "SELECT staff_shift_id FROM order_payments"),
                "new-driver"
            );
        }
    }
    // The minimum `rows_cap` of each case in the contract, in the order above.
    assert_eq!(counts, [8, 11, 9, 11]);
}

#[test]
fn named_payment_of_a_closed_shift_books_into_that_shift() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let mut f = setup();
    seed_payment(&f);
    sql(
        &f,
        "UPDATE staff_shifts SET status='closed',check_out_time='2026-12-05T20:00:00Z' WHERE id='cashier';
         UPDATE cash_drawer_sessions SET closed_at='2026-12-05T20:00:00Z' WHERE id='drawer'",
    );
    let done = handled::<RecordPayment>(
        &mut f,
        json!([{"leg_id":format!("collect:{REMOTE}"),"direction":"collect",
            "amount_minor":1200,"currency":"EUR","tender_to":"cash"}]),
    );
    assert_eq!(
        scalar::<String>(&f, "SELECT staff_shift_id FROM order_payments"),
        "cashier"
    );
    assert_eq!(
        expected_writes(&done["effect"]).unwrap().1,
        12,
        "{}",
        done["effect"]
    );
    assert_eq!(
        scalar::<i64>(
            &f,
            "SELECT json_extract(setting_value,'$.totalCents')
            FROM local_settings WHERE setting_category='shift_net_collections_v1'
            AND setting_key='cashier'"
        ),
        1200
    );
    // The closed drawer is recomputed, not added to: the money counts once.
    assert_eq!(
        scalar::<i64>(
            &f,
            "SELECT total_cash_sales_cents FROM cash_drawer_sessions"
        ),
        1200
    );
    assert_eq!(
        scalar::<i64>(
            &f,
            "SELECT total_cash_sales_cents FROM staff_shifts WHERE id='cashier'"
        ),
        1200
    );
}

#[test]
fn w6_closed_payment_cannot_change_unrelated_settings() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let f = setup();
    seed_payment(&f);
    sql(&f, "UPDATE staff_shifts SET status='closed',check_out_time='2026-12-05T20:00:00Z' WHERE id='cashier';
         UPDATE cash_drawer_sessions SET closed_at='2026-12-05T20:00:00Z' WHERE id='drawer';
         CREATE TRIGGER unrelated_after_payment AFTER INSERT ON order_payments BEGIN
         UPDATE local_settings SET setting_value='CHF'
         WHERE setting_category='restaurant' AND setting_key='currency'; END");
    refusal::<RecordPayment>(&f, args_for(RecordPayment::NAME), business::NAMED_ONLY);
}

#[test]
fn named_status_and_expense_apply_only_their_owner_writes() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let mut f = setup();
    let status = handled::<SetStatus>(&mut f, json!([]));
    assert_eq!(expected_writes(&status["effect"]).unwrap().1, 4);
    assert_eq!(
        scalar::<String>(
            &f,
            "SELECT status FROM orders WHERE id='support-order-local'"
        ),
        "ready"
    );
    assert_eq!(scalar::<i64>(&f, "SELECT count(*) FROM order_payments"), 0);
    let mut f = setup();
    let expense = handled::<RecordExpense>(
        &mut f,
        json!([{"leg_id":"payout:drawer","direction":"payout",
        "amount_minor":1250,"currency":"EUR","tender_from":"cash"}]),
    );
    // The insert, its idempotency-key stamp, the drawer, the queue row and the audit.
    assert_eq!(expected_writes(&expense["effect"]).unwrap().1, 5);
    assert_eq!(
        scalar::<String>(&f, "SELECT description FROM shift_expenses"),
        DESCRIPTION
    );
    assert_eq!(
        scalar::<String>(
            &f,
            "SELECT staff_id FROM shift_expenses
        WHERE receipt_number IS NULL AND approved_by IS NULL AND staff_shift_id='cashier'"
        ),
        CASHIER
    );
    assert_eq!(
        scalar::<i64>(&f, "SELECT total_expenses_cents FROM cash_drawer_sessions"),
        1250
    );
}

#[test]
fn named_owners_refuse_drift_and_yield_to_staff_before_commit() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    fn check<O: BusinessOwner>(setup_owner: impl Fn(&Fixture), change: &str) {
        let mut f = setup();
        setup_owner(&f);
        let (run, p, snap, _) = prepare_run::<O>(&mut f, |f| sql(f, change));
        let before = pos_files(&f);
        assert_eq!(run_apply(&f, &run, p, &snap), Err(EFFECT.into()));
        assert!(
            pos_files(&f) == before,
            "owner changed the live database bytes"
        );

        let mut f = setup();
        setup_owner(&f);
        let (run, p, snap, _) = prepare_run::<O>(&mut f, |_| {});
        let before = pos_files(&f);
        let gate = critical_op::global();
        BEFORE_EFFECT.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                drop(gate.begin_critical(critical_op::CriticalKind::Checkout))
            }))
        });
        assert_eq!(run_apply(&f, &run, p, &snap), Err(BUSY.into()));
        assert!(
            pos_files(&f) == before,
            "owner changed the live database bytes"
        );
        assert_eq!(
            recover(&f.executor.db.conn, &f.db.state.db_path, &run).unwrap()["status"],
            "refused"
        );
    }
    let order_change =
        "UPDATE orders SET total_amount=13,total_amount_cents=1300 WHERE id='support-order-local'";
    check::<RecordPayment>(seed_payment, order_change);
    check::<SetDriver>(|f| seed_driver(f, Some("cashier"), "cash"), order_change);
    check::<SetStatus>(|_| {}, order_change);
    check::<RecordExpense>(
        |_| {},
        "UPDATE cash_drawer_sessions SET opened_at='2026-12-05T09:00:00Z'",
    );
}

/// The sync stamps its rows and the till keeps selling in the ten minutes a preview is valid.
#[test]
fn named_owners_run_after_the_sync_stamped_their_rows_and_the_till_kept_selling() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    fn check<O: BusinessOwner>(setup_owner: impl Fn(&Fixture)) {
        let mut f = setup();
        setup_owner(&f);
        let (run, p, snap, _) = prepare_run::<O>(&mut f, |f| {
            sql(
                f,
                "UPDATE orders SET updated_at='2026-12-05T12:01:00Z',last_synced_at='2026-12-05T12:01:00Z',
                   sync_status='synced';
                 UPDATE order_payments SET updated_at='2026-12-05T12:01:00Z',sync_retry_count=1;
                 UPDATE driver_earnings SET updated_at='2026-12-05T12:01:00Z';
                 UPDATE cash_drawer_sessions SET updated_at='2026-12-05T12:01:00Z',
                   total_cash_sales=COALESCE(total_cash_sales,0)+5,total_cash_sales_cents=COALESCE(total_cash_sales_cents,0)+500,
                   total_expenses=COALESCE(total_expenses,0)+1,total_expenses_cents=COALESCE(total_expenses_cents,0)+100",
            )
        });
        let done =
            run_apply(&f, &run, p, &snap).unwrap_or_else(|error| panic!("{}: {error}", O::NAME));
        assert_eq!(done["status"], "done");
    }
    check::<RecordPayment>(seed_payment);
    check::<SetDriver>(|f| seed_driver(f, Some("cashier"), "cash"));
    check::<SetDriver>(|f| seed_driver(f, Some("old-driver"), "cash"));
    check::<SetStatus>(|_| {});
    check::<RecordExpense>(|_| {});
}

#[test]
fn named_owner_refusals_keep_the_database_bytes() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let f = setup();
    seed_payment(&f);
    refusal::<RecordPayment>(
        &f,
        json!({"order_id":LOCAL,"tender":"cash","amount_minor":1199}),
        EFFECT,
    );
    refusal::<RecordPayment>(
        &f,
        json!({"order_id":LOCAL,"tender":"card","amount_minor":1200}),
        "APP_COMMAND_DENIED: payment_plugin",
    );
    refusal::<SetStatus>(
        &f,
        json!({"order_id":LOCAL,"status":"completed"}),
        NOT_PROVEN,
    );
    sql(
        &f,
        r#"UPDATE orders SET plugin='web',order_type='pickup',status='confirmed',
        ghost_metadata='{"kiosk":{"entryMode":"pickup","paymentMethod":"cash","payment_method":"cash"}}'
        WHERE id='support-order-local'"#,
    );
    refusal::<SetStatus>(
        &f,
        json!({"order_id":LOCAL,"status":"completed"}),
        business::NAMED_ONLY,
    );

    let f = setup();
    seed_driver(&f, None, "cash");
    sql(
        &f,
        "UPDATE staff_shifts SET status='closed' WHERE id='new-driver'",
    );
    refusal::<SetDriver>(&f, args_for(SetDriver::NAME), NOT_PROVEN);
    sql(
        &f,
        "UPDATE orders SET plugin='wolt' WHERE id='support-order-local'",
    );
    refusal::<SetDriver>(&f, args_for(SetDriver::NAME), orders::LIVE_PLUGIN);

    let f = setup();
    sql(&f, "DELETE FROM cash_drawer_sessions WHERE id='drawer'");
    refusal::<RecordExpense>(&f, args_for(RecordExpense::NAME), UNSUPPORTED);
    let f = setup();
    sql(
        &f,
        &format!(
            "UPDATE staff_shifts SET role_type='cashier' WHERE id='old-driver';
        INSERT INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,terminal_id,
        currency,opened_at,created_at,updated_at) VALUES('second','old-driver','{DRIVER_1}',
        '{BRANCH}','{TERMINAL}','EUR','{AT}','{AT}','{AT}')"
        ),
    );
    refusal::<RecordExpense>(&f, args_for(RecordExpense::NAME), UNSUPPORTED);

    let f = setup();
    seed_driver(&f, None, "cash");
    sql(
        &f,
        "CREATE TRIGGER extra_payment AFTER UPDATE OF driver_id ON orders BEGIN
            INSERT INTO order_payments(id,order_id,method,amount,created_at,updated_at)
            VALUES('extra',NEW.id,'cash',1,NEW.updated_at,NEW.updated_at); END",
    );
    refusal::<SetDriver>(&f, args_for(SetDriver::NAME), business::NAMED_ONLY);
}

#[test]
fn named_operation_leg_contract_matches_the_shared_cases() {
    fn admitted(op: &str, args: Value, legs: Option<Value>) -> Result<(), &'static str> {
        let mut c = command(op, "run", args, 1);
        if let Some(legs) = legs {
            c.payload["action"]["inputs"]["money_legs"] = legs;
        }
        validate(&c, None)
    }

    let payment = args_for(RecordPayment::NAME);
    let collect = json!({"leg_id":format!("collect:{REMOTE}"),"direction":"collect",
        "amount_minor":1200,"currency":"EUR","tender_to":"cash"});
    assert_eq!(
        admitted(RecordPayment::NAME, payment.clone(), Some(json!([collect]))),
        Ok(())
    );
    for (field, bad) in [
        ("amount_minor", json!(1199)),
        ("tender_to", json!("card")),
        ("leg_id", json!("collect:another")),
        ("direction", json!("refund")),
        ("payment_ref", json!("some-payment")),
        ("tender_from", json!("cash")),
    ] {
        let mut leg = collect.clone();
        leg[field] = bad;
        assert!(
            admitted(RecordPayment::NAME, payment.clone(), Some(json!([leg]))).is_err(),
            "{field}"
        );
    }
    for legs in [None, Some(json!([])), Some(json!([collect, collect]))] {
        assert!(admitted(RecordPayment::NAME, payment.clone(), legs).is_err());
    }
    for (field, value) in [("amount_minor", json!(0)), ("tender", json!("twint"))] {
        let mut args = payment.clone();
        args[field] = value;
        assert_eq!(
            admitted(RecordPayment::NAME, args, Some(json!([collect]))),
            Err("INVALID_INPUT")
        );
    }

    let driver = args_for(SetDriver::NAME);
    let mut movement = json!({"leg_id":"move:some-payment","direction":"move","amount_minor":770,
        "currency":"EUR","payment_ref":"some-payment","tender_from":"staff_cash","tender_to":"staff_cash"});
    assert_eq!(
        admitted(SetDriver::NAME, driver.clone(), Some(json!([]))),
        Ok(())
    );
    for source in ["staff_cash", "cash"] {
        movement["tender_from"] = json!(source);
        assert_eq!(
            admitted(SetDriver::NAME, driver.clone(), Some(json!([movement]))),
            Ok(())
        );
    }
    for (field, bad) in [
        ("tender_to", json!("cash")),
        ("tender_from", json!("card")),
        ("payment_ref", Value::Null),
        ("amount_minor", json!(0)),
    ] {
        let mut leg = movement.clone();
        leg[field] = bad;
        assert!(
            admitted(SetDriver::NAME, driver.clone(), Some(json!([leg]))).is_err(),
            "{field}"
        );
    }
    assert_eq!(admitted(SetDriver::NAME, driver, None), Err(EFFECT));
    assert_eq!(
        admitted(SetDriver::NAME, json!({"order_id":LOCAL}), Some(json!([]))),
        Err("INVALID_INPUT")
    );

    assert_eq!(
        admitted(SetStatus::NAME, args_for(SetStatus::NAME), None),
        Ok(())
    );
    assert_eq!(
        admitted(SetStatus::NAME, args_for(SetStatus::NAME), Some(json!([]))),
        Err(EFFECT)
    );
    for status in ["cancelled", "refunded", ""] {
        assert_eq!(
            admitted(
                SetStatus::NAME,
                json!({"order_id":LOCAL,"status":status}),
                None
            ),
            Err("INVALID_INPUT")
        );
    }

    let expense = json!({"amount_minor":1250,"kind":"supplies","description":"Milk"});
    let payout = json!({"leg_id":"payout:drawer","direction":"payout","amount_minor":1250,
        "currency":"EUR","tender_from":"cash"});
    assert_eq!(
        admitted(RecordExpense::NAME, expense.clone(), Some(json!([payout]))),
        Ok(())
    );
    for legs in [None, Some(json!([]))] {
        assert_eq!(
            admitted(RecordExpense::NAME, expense.clone(), legs),
            Err(EFFECT)
        );
    }
    for (field, bad) in [
        ("amount_minor", json!(1251)),
        ("tender_from", json!("card")),
        ("tender_to", json!("cash")),
        ("payment_ref", json!("some-payment")),
        ("direction", json!("refund")),
        ("leg_id", json!("payout:other")),
    ] {
        let mut leg = payout.clone();
        leg[field] = bad;
        assert!(
            admitted(RecordExpense::NAME, expense.clone(), Some(json!([leg]))).is_err(),
            "{field}"
        );
    }
    assert_eq!(
        admitted(
            RecordExpense::NAME,
            json!({"amount_minor":1250,"kind":"refund","description":"Milk"}),
            Some(json!([payout]))
        ),
        Err("INVALID_INPUT")
    );
    assert!(admitted(
        "order.cancel",
        json!({"order_id":LOCAL,"tender":"cash"}),
        Some(json!([payout]))
    )
    .is_err());
}

#[test]
fn status_refuses_a_table_or_submitted_z_and_rechecks_the_write_allowlist_live() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let f = setup();
    sql(
        &f,
        "UPDATE orders SET table_number='42' WHERE id='support-order-local'",
    );
    refusal::<SetStatus>(
        &f,
        args_for(SetStatus::NAME),
        "APP_COMMAND_DENIED: approver_session",
    );

    let f = setup();
    sql(
        &f,
        &format!(
            "INSERT INTO z_reports(id,shift_id,branch_id,terminal_id,report_date,generated_at,
        sync_state,created_at,updated_at) VALUES('locked','cashier','{BRANCH}','{TERMINAL}',
        '9999-12-31','9999-12-31T00:00:00Z','applied','{AT}','{AT}')"
        ),
    );
    refusal::<SetStatus>(&f, args_for(SetStatus::NAME), "APP_COMMAND_DENIED: z");
    refusal::<RecordExpense>(&f, args_for(RecordExpense::NAME), "APP_COMMAND_DENIED: z");

    let mut f = setup();
    let (run, p, snap, _) = prepare_run::<SetStatus>(&mut f, |f| {
        sql(
            f,
            "CREATE TRIGGER extra_status_payment AFTER UPDATE OF status ON orders BEGIN
            INSERT INTO order_payments(id,order_id,method,amount,created_at,updated_at)
            VALUES('extra',NEW.id,'cash',1,NEW.updated_at,NEW.updated_at); END",
        );
    });
    let before = pos_files(&f);
    assert_eq!(
        run_apply(&f, &run, p, &snap),
        Err(business::NAMED_ONLY.into())
    );
    assert!(pos_files(&f) == before);
}

#[test]
fn payment_records_card_only_with_the_scoped_no_plugin_mark() {
    use crate::{
        device_admission, gift_financial_opening::OpeningScope,
        manual_order_cancellation::ProviderAdmission,
    };
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let f = setup();
    seed_payment(&f);
    let mut args = args_for(RecordPayment::NAME);
    args["tender"] = json!("card");
    let mark = |branch: &str, admission| {
        device_admission::record_card_admission(
            &f.db.state.conn.lock().unwrap(),
            &OpeningScope {
                organization_id: ORG.into(),
                branch_id: branch.into(),
                terminal_id: TERMINAL.into(),
            },
            admission,
        )
        .unwrap();
    };
    for (branch, admission) in [
        (BRANCH, ProviderAdmission::Connected),
        ("foreign-branch", ProviderAdmission::NotConnected),
    ] {
        mark(branch, admission);
        refusal::<RecordPayment>(&f, args.clone(), "APP_COMMAND_DENIED: payment_plugin");
    }
    mark(BRANCH, ProviderAdmission::NotConnected);
    let before = pos_files(&f);
    let c = command(RecordPayment::NAME, "preview", args, 1);
    let p = rehearse::<RecordPayment>(&f, &c).unwrap();
    assert_eq!(
        p.effect()["money_legs"],
        json!([{"leg_id":format!("collect:{REMOTE}"),"direction":"collect",
        "amount_minor":1200,"currency":"EUR","tender_to":"card"}])
    );
    assert!(pos_files(&f) == before);
}

#[test]
fn status_with_an_open_order_notice_cannot_leave_active_orders() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let f = setup();
    let conn = f.db.state.conn.lock().unwrap();
    let queued = crate::sync_queue::enqueue(
        &conn,
        &crate::sync_queue::EnqueueInput {
            table_name:"orders".into(), record_id:LOCAL.into(), operation:"UPDATE".into(),
            data:json!({"customer_name":"Corrected","client_event_id":"open-notice","expected_version":null,
                "base_before_create":true}).to_string(),
            organization_id:ORG.into(),priority:None,module_type:None,conflict_strategy:None,version:None,
        },
    ).unwrap();
    conn.execute("UPDATE parity_sync_queue SET status='failed',error_message='ORDER_EDIT_BASE_UNAVAILABLE' WHERE id=?1",
        [&queued]).unwrap();
    assert!(
        crate::order_notice_recovery::require_no_open_notice(&conn, LOCAL, "completed").is_err()
    );
    drop(conn);
    refusal::<SetStatus>(
        &f,
        json!({"order_id":LOCAL,"status":"completed"}),
        NOT_PROVEN,
    );
}

#[test]
fn named_order_and_expense_guards_refuse_held_edits_checkout_and_scope_drift() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let f = setup();
    seed_payment(&f);
    sql(
        &f,
        "UPDATE edit_settlement_attempts_v1 SET order_id='support-order-local'",
    );
    refusal::<RecordPayment>(&f, args_for(RecordPayment::NAME), NOT_PROVEN);
    refusal::<SetStatus>(&f, args_for(SetStatus::NAME), NOT_PROVEN);
    refusal::<SetDriver>(&f, args_for(SetDriver::NAME), NOT_PROVEN);
    sql(
        &f,
        "DELETE FROM edit_settlement_attempts_v1;
        UPDATE orders SET organization_id='foreign' WHERE id='support-order-local'",
    );
    refusal::<SetStatus>(&f, args_for(SetStatus::NAME), NOT_PROVEN);

    let f = setup();
    sql(
        &f,
        &format!(
            r#"CREATE TABLE IF NOT EXISTS checkout_drafts_v1(
        organization_id TEXT NOT NULL,branch_id TEXT NOT NULL,terminal_id TEXT NOT NULL,
        generation INTEGER NOT NULL,draft_json TEXT,updated_at TEXT NOT NULL,
        PRIMARY KEY(organization_id,branch_id,terminal_id));
        INSERT INTO checkout_drafts_v1 VALUES('{ORG}','{BRANCH}','{TERMINAL}',1,
            '{{"phase":"checkout_pending"}}','{AT}');"#
        ),
    );
    refusal::<RecordPayment>(&f, args_for(RecordPayment::NAME), BUSY);
    refusal::<SetDriver>(&f, args_for(SetDriver::NAME), BUSY);
    refusal::<SetStatus>(&f, args_for(SetStatus::NAME), BUSY);
    refusal::<RecordExpense>(&f, args_for(RecordExpense::NAME), BUSY);
}

#[test]
fn hidden_ledger_never_proves_no_payment() {
    let hidden = (Vec::<Value>::new(), true);
    assert_eq!(
        record_payment::require_empty_ledger(Ok(hidden)),
        Err(NOT_PROVEN.into())
    );
}

#[test]
fn payment_record_requires_an_empty_server_ledger() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let f = setup();
    seed_payment(&f);
    let remote = "10000000-0000-4000-8000-000000000042";
    let mut args = args_for(RecordPayment::NAME);
    args["order_id"] = json!(remote);
    let c = command(RecordPayment::NAME, "preview", args, 1);
    let conn = f.db.state.conn.lock().unwrap();
    conn.execute(
        "UPDATE orders SET supabase_id=?1 WHERE id=?2",
        [remote, LOCAL],
    )
    .unwrap();
    assert_eq!(
        record_payment::server_order(&conn, &f.scope, &c)
            .unwrap()
            .as_deref(),
        Some(remote)
    );
    let order = business::resolve_order(&conn, &f.scope, &c).unwrap();
    conn.execute_batch("INSERT INTO ecr_devices(id,name,device_type,brand,protocol,connection_type,connection_details)
        VALUES('reg','Register','cash_register','test','test','network','{}');").unwrap();
    crate::db::ecr_insert_transaction(&conn,&json!({"id":"print","orderId":LOCAL,"deviceId":"reg",
        "transactionType":"fiscal_receipt","status":"not_sent","amount":0,
        "receiptData":{"dispatchProof":"not_sent","notSentReason":"orderDashboard.registerCardAlreadyTaken"}})).unwrap();
    order.require_no_fiscal_evidence(&conn, &f.scope).unwrap();
    conn.execute_batch("UPDATE ecr_transactions SET status='timeout' WHERE id='print'")
        .unwrap();
    assert!(order.require_no_fiscal_evidence(&conn, &f.scope).is_err());
    assert!(record_payment::require_empty_ledger(Ok((vec![], false))).is_ok());
    assert_eq!(
        record_payment::require_empty_ledger(Ok((vec![json!({"id":"other"})], false))),
        Err(NOT_PROVEN.into())
    );
    assert!(record_payment::require_empty_ledger(Err("offline".into())).is_err());
}
