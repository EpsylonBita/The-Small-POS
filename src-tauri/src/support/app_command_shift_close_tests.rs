use super::*;
use crate::unit_shift_readiness::{classify_readiness_response, UnitReadinessOutcome};

const SHIFT: &str = "shift-to-close";
const CASHIER: &str = "receiving-cashier";
const DRAWER: &str = "checkout-drawer";
const CHECK_IN: &str = "2026-12-05T08:00:00.000Z";
const PHONE: &str = "phone-shift";
const DRIVER: &str = "10000000-0000-4000-8000-000000000031";

type CloseProof = BusinessProof<ShiftClose>;

fn shift(f: &Fixture, id: &str, staff: &str, role: &str, opening: i64) {
    f.db.state
        .conn
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO staff_shifts(id,staff_id,staff_name,role_type,branch_id,terminal_id,
            check_in_time,report_date,period_start_at,currency,opening_cash_amount,
            opening_cash_amount_cents,created_at,updated_at)
         VALUES(?1,?2,?2,?3,?4,?5,?6,'2026-12-05',?6,'EUR',?7/100.0,?7,?6,?6)",
            params![id, staff, role, BRANCH, TERMINAL, CHECK_IN, opening],
        )
        .unwrap();
}

fn drawer(f: &Fixture, id: &str, owner: &str) {
    f.db.state
        .conn
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,terminal_id,
            currency,opening_amount,opening_amount_cents,opened_at,created_at,updated_at)
         SELECT ?1,id,staff_id,branch_id,terminal_id,currency,opening_cash_amount,
            opening_cash_amount_cents,check_in_time,check_in_time,check_in_time
         FROM staff_shifts WHERE id=?2",
            params![id, owner],
        )
        .unwrap();
}

fn setup(role: &str, opening: i64) -> Fixture {
    let f = Fixture::new();
    sql(&f, "DELETE FROM orders");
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
    shift(&f, SHIFT, DRIVER, role, opening);
    match role {
        "cashier" | "manager" => drawer(&f, DRAWER, SHIFT),
        "driver" => {
            shift(&f, CASHIER, "cashier-staff", "cashier", 10_000);
            drawer(&f, DRAWER, CASHIER);
        }
        _ => {}
    }
    f
}

fn receipt(
    f: &Fixture,
    shift: &str,
    order: &str,
    cash_minor: i64,
    card_minor: i64,
    tip_minor: i64,
) {
    let conn = f.db.state.conn.lock().unwrap();
    let delivery = shift != CASHIER;
    let order = if tip_minor > 0 {
        "10000000-0000-4000-8000-000000000032"
    } else {
        order
    };
    conn.execute(
        "INSERT INTO orders(id,organization_id,branch_id,terminal_id,order_number,status,
             order_type,payment_status,total_amount,total_amount_cents,currency,staff_shift_id,
             staff_id,driver_id,created_at,updated_at)
         SELECT ?1,?2,s.branch_id,s.terminal_id,?1,'completed',?3,'paid',?4/100.0,?4,'EUR',
             s.id,s.staff_id,CASE WHEN ?3='delivery' THEN s.staff_id END,?5,?5
         FROM staff_shifts s WHERE s.id=?6",
        params![
            order,
            ORG,
            if delivery { "delivery" } else { "takeaway" },
            cash_minor + card_minor,
            AT,
            shift
        ],
    )
    .unwrap();
    for (method, amount) in [("cash", cash_minor), ("card", card_minor)] {
        if amount == 0 {
            continue;
        }
        let tip = if card_minor > 0 && method == "cash" {
            0
        } else {
            tip_minor
        };
        let payment_id = if tip > 0 {
            "10000000-0000-4000-8000-000000000033".to_owned()
        } else {
            format!("{method}-{order}")
        };
        conn.execute(
            "INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,
                status,staff_id,staff_shift_id,payment_origin,sync_state,sync_status,
                tip_amount,tip_amount_cents,tip_recipient_staff_shift_id,created_at,updated_at)
             SELECT ?1,?2,?3,?4/100.0,?4,'EUR','completed',staff_id,id,
                 'manual','applied','synced',?5/100.0,?5,id,?6,?6
             FROM staff_shifts WHERE id=?7",
            params![payment_id, order, method, amount, tip, AT, shift],
        )
        .unwrap();
    }
    if delivery {
        // The tipped fixtures also exercise the owner's stale earning refresh.
        let (saved_cash, saved_card) = if tip_minor > 0 {
            (0, 0)
        } else {
            (cash_minor, card_minor)
        };
        conn.execute(
            "INSERT INTO driver_earnings(id,driver_id,order_id,branch_id,staff_shift_id,
               total_earning,payment_method,cash_collected,cash_collected_cents,
               card_amount,card_amount_cents,cash_to_return,cash_to_return_cents,
               currency,created_at,updated_at)
             SELECT ?1,staff_id,?2,branch_id,id,0,?3,?4/100.0,?4,?5/100.0,?5,
                 ?4/100.0,?4,'EUR',?6,?6 FROM staff_shifts WHERE id=?7",
            params![
                format!("earning-{order}"),
                order,
                if cash_minor == 0 { "card" } else { "cash" },
                saved_cash,
                saved_card,
                AT,
                shift
            ],
        )
        .unwrap();
    }
}

fn close_command(id: &str, count: i64, mode: &str, sequence: i64) -> Command {
    command(
        "shift.close",
        mode,
        json!({"shift_id":id,"counted_minor":count}),
        sequence,
    )
}

fn ready(open: Vec<Value>, pending: Value) -> UnitReadinessOutcome {
    classify_readiness_response(Ok(json!({
        "success":true, "open_shifts":open, "closed_shifts":[], "pending_returns":pending,
    })))
}

fn clean() -> UnitReadinessOutcome {
    ready(vec![], json!([]))
}

fn rehearse(
    f: &Fixture,
    c: &Command,
    readiness: Option<&UnitReadinessOutcome>,
) -> Result<CloseProof, String> {
    let reader = critical_op::global().try_begin_support(false, None)?;
    owner::rehearse(
        &f.db.state.db_path,
        &reader,
        Instant::now() + Duration::from_secs(20),
        |scratch| {
            let conn = scratch.connection();
            let mut proof = CloseProof::read(conn, &f.scope, c)?;
            proof.set_unit_readiness(conn, &f.scope, c, readiness)?;
            let ((), writes) = owner::observe_writes_with_rules(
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
    )
}

fn bytes(f: &Fixture) -> (Vec<u8>, Option<Vec<u8>>) {
    let path = &f.db.state.db_path;
    let wal = path.with_file_name(format!(
        "{}-wal",
        path.file_name().unwrap().to_string_lossy(),
    ));
    (std::fs::read(path).unwrap(), std::fs::read(wal).ok())
}

fn record_preview(
    f: &mut Fixture,
    count: i64,
    answer: Option<&UnitReadinessOutcome>,
) -> CloseProof {
    let c = close_command(SHIFT, count, "preview", 1);
    assert_eq!(validate(&c, None), Ok(()));
    let before = bytes(f);
    let proof = rehearse(f, &c, answer).unwrap_or_else(|error| panic!("preview: {error}"));
    assert_eq!(bytes(f), before);
    finish_preview(f, &c, &proof, proof.effect());
    proof
}

fn prepare_run(
    f: &Fixture,
    preview: &CloseProof,
    count: i64,
    answer: Option<&UnitReadinessOutcome>,
) -> Result<(Command, CloseProof), String> {
    let mut c = close_command(SHIFT, count, "run", 2);
    let effect = preview.effect();
    c.payload["action"]["inputs"]["money_legs"] = effect["money_legs"].clone();
    c.payload["rows_cap"] = json!(expected_writes(&effect)?.1);
    c.payload_sha256 = confirmed_hash::hash(&c.payload);
    assert_eq!(validate(&c, None), Ok(()));
    let conn = f.db.state.conn.lock().unwrap();
    let mut run = CloseProof::read(&conn, &f.scope, &c)?;
    run.set_unit_readiness(&conn, &f.scope, &c, answer)?;
    run.adopt_owner_preview(&effect, &preview.verification(&f.scope, f.now))?;
    preview_matches(&f.executor.db.conn, &c, &run)?;
    Ok((c, run))
}

fn normalize(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            fields.remove("closed_by_support");
            for entry in fields.values_mut() {
                normalize(entry);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(normalize),
        Value::String(text)
            if chrono::DateTime::parse_from_rfc3339(text).is_ok()
                || chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").is_ok() =>
        {
            *text = "time".to_owned();
        }
        Value::String(text) if text.starts_with(['{', '[']) => {
            if let Ok(mut json) = serde_json::from_str(text) {
                normalize(&mut json);
                *value = json;
            }
        }
        _ => {}
    }
}

fn books(f: &Fixture) -> Value {
    let conn = f.db.state.conn.lock().unwrap();
    let mut books = json!({});
    for table in [
        "staff_shifts",
        "cash_drawer_sessions",
        "driver_earnings",
        "orders",
        "order_payments",
        "local_settings",
        "parity_sync_queue",
        "z_reports",
    ] {
        // The database fills these with random values of its own.
        let random = matches!(table, "parity_sync_queue" | "local_settings");
        let mut stmt = conn
            .prepare(
                "SELECT name FROM pragma_table_info(?1)
                WHERE (?2=0 OR name<>'id') AND name<>'idempotency_key' ORDER BY cid",
            )
            .unwrap();
        let fields: Vec<String> = stmt
            .query_map(params![table, random], |row| {
                let col: String = row.get(0)?;
                Ok(format!("'{col}',\"{col}\""))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let rows = business::evidence_rows(
            &conn,
            // SQLite limits the arguments of one call, and `orders` has more columns than fit.
            &format!(
                "SELECT json_array({}) FROM {table}",
                fields
                    .chunks(40)
                    .map(|part| format!("json_object({})", part.join(",")))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            [],
        )
        .unwrap();
        let mut rows = Value::Array(rows);
        normalize(&mut rows);
        rows.as_array_mut()
            .unwrap()
            .sort_by_cached_key(Value::to_string);
        books[table] = rows;
    }
    books
}

fn passed_staff(f: &Fixture, second_role: &str) {
    shift(f, "driver-1", "staff-1", "driver", 0);
    shift(f, "driver-2", "staff-2", second_role, 0);
    receipt(f, "driver-1", "first-driver-order", 500, 0, 0);
    if second_role == "driver" {
        receipt(f, "driver-2", "second-driver-order", 500, 0, 0);
    }
}

#[test]
fn supported_roles_leave_the_staff_books_and_report_the_count() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _binding = crate::repairs::isolate_lifecycle_for_test();
    let _clock = clock::freeze_deadline_clock();
    // Count, cash deliveries, card deliveries, kept tips, expected, payout.
    for (role, count, cash, card, tips, expected, payout) in [
        ("driver", 1000, 1000, 0, 0, 1000, 0),
        ("driver", 800, 1000, 0, 0, 1000, 0),
        ("driver", 1200, 1000, 0, 0, 1000, 0),
        ("driver", 0, 1000, 0, 0, 1000, 0),
        ("driver", 900, 1000, 0, 100, 900, 0),
        ("driver", 0, 0, 1000, 100, -100, 100),
        ("driver", 0, 0, 0, 0, 0, 0),
        ("cashier", 3000, 0, 0, 0, 3000, 0),
        ("manager", 2900, 0, 0, 0, 3000, 0),
        ("kitchen", 0, 0, 0, 0, 0, 0),
    ] {
        let cashier = matches!(role, "cashier" | "manager");
        let opening = if cashier { 3000 } else { 0 };
        let mut support = setup(role, opening);
        let staff = setup(role, opening);
        for f in [&support, &staff] {
            if cash + card > 0 {
                receipt(f, SHIFT, "first-delivery", cash, card, tips);
            }
            if cashier {
                passed_staff(
                    f,
                    if role == "manager" {
                        "server"
                    } else {
                        "driver"
                    },
                );
            }
        }
        let readiness = cashier.then(clean);
        let preview = record_preview(&mut support, count, readiness.as_ref());
        let verification = preview.verification(&support.scope, support.now);
        assert_eq!(verification["shift"]["role"], role);
        assert_eq!(verification["shift"]["expected_minor"], expected);
        assert_eq!(verification["shift"]["counted_minor"], count);
        assert_eq!(verification["shift"]["variance_minor"], count - expected);
        if role == "driver" {
            assert_eq!(verification["shift"]["kept_tips_minor"], tips);
        }
        if cashier {
            assert_eq!(verification["shift"]["passed_on"], 2);
        }
        if role == "driver" && tips > 0 {
            assert_eq!(expected_writes(&preview.effect()).unwrap().1, 9);
        }
        if role == "cashier" {
            assert_eq!(expected_writes(&preview.effect()).unwrap().1, 12);
        }
        let legs = preview.effect()["money_legs"].clone();
        let expected_legs = if payout > 0 {
            json!([{"leg_id":format!("payout:{SHIFT}"),"direction":"payout","amount_minor":payout,
                "currency":"EUR","tender_from":"cash"}])
        } else if role == "driver" && count > 0 {
            json!([{"leg_id":format!("move:{SHIFT}"),"direction":"move","amount_minor":count,
                "currency":"EUR","tender_from":"staff_cash","tender_to":"cash"}])
        } else {
            json!([])
        };
        assert_eq!(legs, expected_legs);
        assert_eq!(
            verification["cash_custody"],
            if legs == json!([]) {
                "unchanged"
            } else {
                "moved"
            }
        );
        let (c, proof) = prepare_run(&support, &preview, count, readiness.as_ref()).unwrap();
        let snap = run_intent(&mut support, &c, &proof);
        let result = run_apply(&support, &c, proof, &snap).unwrap();
        assert_eq!(result["status"], "done", "{result}");
        assert_eq!(result["verification"]["shift"], verification["shift"]);
        app_command_result(&result);
        assert_eq!(
            scalar::<i64>(
                &support,
                "SELECT json_extract(data,'$.closed_by_support')
                FROM parity_sync_queue WHERE json_extract(data,'$.checkOutTime') IS NOT NULL"
            ),
            1
        );
        let mut payload = json!({"shiftId":SHIFT,"closingCash":if payout > 0 {
            -(payout as f64)/100.0
        } else {
            count as f64/100.0
        }});
        if role == "driver" {
            payload["paymentAmount"] = json!(0);
            payload["expectedDriverKeptTips"] = json!(tips as f64 / 100.0);
            payload["expectedDriverPayout"] = json!(payout as f64 / 100.0);
        }
        let staff_result = crate::shifts::close_shift(&staff.db.state, &payload).unwrap();
        assert_eq!(staff_result["success"], true, "{staff_result}");
        assert_eq!(books(&support), books(&staff), "{role}: {count}/{expected}");
    }
}

fn assert_refusal(
    f: &Fixture,
    id: &str,
    count: i64,
    readiness: Option<&UnitReadinessOutcome>,
    expected: &str,
) {
    let before = bytes(f);
    let c = close_command(id, count, "preview", 1);
    let error = rehearse(f, &c, readiness)
        .err()
        .expect("close should refuse");
    assert_eq!(error, expected);
    app_command_result(&result_for_error(&c, &error, f.now).unwrap());
    assert_eq!(bytes(f), before);
}

#[test]
fn scoped_role_money_and_owner_refusals_leave_identical_sqlite_bytes() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    let f = setup("driver", 1000);
    assert_refusal(&f, "nonexistent-shift", 0, None, EFFECT);
    for (change, error) in [
        ("branch_id='different'", EFFECT),
        ("terminal_id='different'", EFFECT),
        ("status='abandoned'", EFFECT),
        ("role_type='server'", UNSUPPORTED),
    ] {
        let f = setup("driver", 1000);
        sql(
            &f,
            &format!("UPDATE staff_shifts SET {change} WHERE id='{SHIFT}'"),
        );
        assert_refusal(&f, SHIFT, 1000, None, error);
    }
    let f = setup("driver", 1000);
    sql(
        &f,
        "UPDATE cash_drawer_sessions SET closed_at='2026-12-05T12:00:00Z'",
    );
    assert_refusal(&f, SHIFT, 1000, None, NOT_PROVEN);
    let f = setup("driver", 1000);
    sql(
        &f,
        "DROP TRIGGER cash_drawer_sessions_currency_immutable;
        UPDATE cash_drawer_sessions SET currency='CHF'",
    );
    assert_refusal(&f, SHIFT, 1000, None, NOT_PROVEN);
    let f = setup("driver", 0);
    receipt(&f, SHIFT, "tip-on-card", 0, 1000, 100);
    assert_refusal(&f, SHIFT, 1, None, EFFECT);
    sql(
        &f,
        "CREATE TRIGGER fail_kept_tips BEFORE INSERT ON local_settings
        WHEN NEW.setting_category='shift_driver_kept_tips_wire' BEGIN
           SELECT RAISE(ROLLBACK,'kept tips write rolled back'); END",
    );
    assert_refusal(&f, SHIFT, 0, None, NOT_PROVEN);
    let f = setup("kitchen", 0);
    assert_refusal(&f, SHIFT, 1, None, EFFECT);
    drawer(&f, "unexpected-drawer", SHIFT);
    assert_refusal(&f, SHIFT, 0, None, EFFECT);
    let f = setup("driver", 0);
    crate::db::set_setting(
        &f.db.state.conn.lock().unwrap(),
        "terminal",
        "terminal_type",
        "mobile_waiter",
    )
    .unwrap();
    assert_refusal(&f, SHIFT, 0, None, UNSUPPORTED);
    let f = setup("driver", 0);
    sql(
        &f,
        &format!(
            "INSERT INTO z_reports(id,shift_id,branch_id,terminal_id,report_date,generated_at,
        created_at,updated_at)
        VALUES('submitted','{SHIFT}','{BRANCH}','{TERMINAL}','2026-12-05','{AT}','{AT}','{AT}')"
        ),
    );
    assert_refusal(&f, SHIFT, 0, None, "APP_COMMAND_DENIED: z");

    let f = setup("cashier", 0);
    sql(
        &f,
        &format!(
            "INSERT INTO gift_financial_openings(opening_key,organization_id,branch_id,
        terminal_id,staff_id,shift_id,drawer_id,opening_cents,currency,checked_in_at,business_date,
        period_start_at,is_day_start,calculation_version,queue_item_id,created_at,updated_at)
        VALUES('gift-opening','{ORG}','{BRANCH}','{TERMINAL}','{DRIVER}','{SHIFT}','{DRAWER}',0,
            'EUR','{CHECK_IN}','2026-12-05','{CHECK_IN}',1,2,'gift-queue','{AT}','{AT}')"
        ),
    );
    assert_refusal(&f, SHIFT, 0, Some(&clean()), UNSUPPORTED);

    let f = setup("cashier", 0);
    sql(
        &f,
        &format!(
            "INSERT INTO orders(id,organization_id,branch_id,terminal_id,order_number,
        status,order_type,payment_status,total_amount,currency,created_at,updated_at)
        VALUES('unsettled','{ORG}','{BRANCH}','{TERMINAL}','unsettled','completed','takeaway',
            'paid',12,'EUR','{AT}','{AT}')"
        ),
    );
    assert_refusal(&f, SHIFT, 0, Some(&clean()), NOT_PROVEN);
    sql(&f, "DELETE FROM orders");
    sql(
        &f,
        &format!(
            "INSERT INTO satellite_cash_handovers(id,satellite_shift_id,cashier_shift_id,
        drawer_id,branch_id,terminal_id,currency,opening_cents,counted_cents,state,created_at)
        VALUES('pending','{PHONE}','{SHIFT}','{DRAWER}','{BRANCH}','{TERMINAL}',
            'EUR',0,1000,'pending','{AT}')"
        ),
    );
    assert_refusal(&f, SHIFT, 0, Some(&clean()), NOT_PROVEN);

    let f = setup("driver", 0);
    sql(&f, "DROP INDEX idx_one_active_shift_per_staff");
    shift(&f, "earlier", DRIVER, "driver", 0);
    sql(
        &f,
        "UPDATE staff_shifts SET check_in_time='2026-12-05T07:00:00Z' WHERE id='earlier'",
    );
    assert_refusal(&f, SHIFT, 0, None, NOT_PROVEN);
}

#[test]
fn cashier_readiness_holds_only_for_open_phones_and_claimable_returns() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    let f = setup("cashier", 3000);
    let c = close_command(SHIFT, 3000, "preview", 1);
    let waiting = json!([{"id":PHONE,"receivable":true}]);
    let open = json!({"id":PHONE,"terminal_id":"phone-till"});
    for answer in [
        ready(vec![open], json!([])),
        ready(vec![], waiting.clone()),
        classify_readiness_response(Ok(
            json!({"success":true,"open_shifts":[],"closed_shifts":[]}),
        )),
        ready(vec![], Value::Null),
        ready(vec![], json!([{"id":PHONE,"receivable":"true"}])),
        UnitReadinessOutcome::Unavailable("offline".into()),
    ] {
        assert_refusal(&f, SHIFT, 3000, Some(&answer), NOT_PROVEN);
    }
    for answer in [
        ready(vec![], json!([{"id":PHONE,"receivable":false}])),
        UnitReadinessOutcome::Skipped("not_main"),
        UnitReadinessOutcome::Skipped("not_found"),
    ] {
        assert!(rehearse(&f, &c, Some(&answer)).is_ok());
    }
    sql(
        &f,
        &format!(
            "INSERT INTO satellite_cash_handovers(id,satellite_shift_id,cashier_shift_id,drawer_id,
         branch_id,terminal_id,currency,opening_cents,counted_cents,state,created_at)
         VALUES('released','{PHONE}','{SHIFT}','{DRAWER}','{BRANCH}','{TERMINAL}',
             'EUR',0,0,'released','{AT}')"
        ),
    );
    assert!(rehearse(&f, &c, Some(&ready(vec![], waiting))).is_ok());

    let mut f = setup("manager", 3000);
    let preview = record_preview(&mut f, 3000, Some(&clean()));
    let before = bytes(&f);
    let newly_open = ready(
        vec![json!({"id":PHONE,"terminal_id":"phone-till"})],
        json!([]),
    );
    assert_eq!(
        prepare_run(&f, &preview, 3000, Some(&newly_open))
            .err()
            .unwrap(),
        NOT_PROVEN
    );
    assert_eq!(before, bytes(&f));
    for role in ["driver", "kitchen"] {
        let f = setup(role, 0);
        assert!(rehearse(&f, &close_command(SHIFT, 0, "preview", 1), None).is_ok());
    }
}

#[test]
fn delivery_drift_refuses_but_cashier_sales_and_sync_stamps_leave_the_driver_approval_valid() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _binding = crate::repairs::isolate_lifecycle_for_test();
    let _clock = clock::freeze_deadline_clock();
    for change in ["delivery", "drawer", "cashier sale"] {
        let mut f = setup("driver", 0);
        receipt(&f, SHIFT, "first-delivery", 1000, 0, 0);
        let preview = record_preview(&mut f, 1000, None);
        if change == "delivery" {
            receipt(&f, SHIFT, "late-delivery", 100, 0, 0);
        } else if change == "drawer" {
            sql(
                &f,
                "UPDATE cash_drawer_sessions SET id='replacement-drawer'",
            );
        } else {
            receipt(&f, CASHIER, "another-cashier-sale", 500, 0, 0);
            sql(
                &f,
                "UPDATE cash_drawer_sessions SET total_cash_sales=5,total_cash_sales_cents=500;
                UPDATE staff_shifts SET updated_at='synced',sync_status='synced';
                UPDATE orders SET updated_at='synced',sync_status='synced';
                UPDATE order_payments SET updated_at='synced',sync_status='synced';
                UPDATE driver_earnings SET updated_at='synced';",
            );
        }
        let (c, proof) = prepare_run(&f, &preview, 1000, None).unwrap();
        let snap = run_intent(&mut f, &c, &proof);
        let before = bytes(&f);
        let result = run_apply(&f, &c, proof, &snap);
        if change != "cashier sale" {
            assert_eq!(result, Err(EFFECT.into()));
            assert_eq!(before, bytes(&f));
        } else {
            assert_eq!(result.unwrap()["status"], "done");
        }
    }
}

#[test]
fn a_cashier_approval_binds_the_people_passed_on_even_when_the_count_is_the_same() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _binding = crate::repairs::isolate_lifecycle_for_test();
    let _clock = clock::freeze_deadline_clock();
    let mut f = setup("cashier", 3000);
    shift(&f, "first-driver", "first-staff", "driver", 0);
    let readiness = clean();
    let preview = record_preview(&mut f, 3000, Some(&readiness));
    sql(
        &f,
        "UPDATE staff_shifts SET status='closed' WHERE id='first-driver'",
    );
    shift(&f, "second-driver", "second-staff", "driver", 0);
    let (c, proof) = prepare_run(&f, &preview, 3000, Some(&readiness)).unwrap();
    let snap = run_intent(&mut f, &c, &proof);
    let before = bytes(&f);
    assert_eq!(run_apply(&f, &c, proof, &snap), Err(EFFECT.into()));
    assert_eq!(before, bytes(&f));
}

#[test]
fn support_shift_recovers_only_the_audited_commit_and_staff_preempts() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _binding = crate::repairs::isolate_lifecycle_for_test();
    let _clock = clock::freeze_deadline_clock();
    let mut f = setup("driver", 1000);
    let preview = record_preview(&mut f, 1000, None);
    let (c, proof) = prepare_run(&f, &preview, 1000, None).unwrap();
    let snap = run_intent(&mut f, &c, &proof);
    let before = bytes(&f);
    let interrupted = recover(&f.executor.db.conn, &f.db.state.db_path, &c).unwrap();
    assert_eq!(interrupted["status"], "refused");
    assert_eq!(interrupted["refusal_code"], NOT_PROVEN);
    assert_eq!(before, bytes(&f));
    BEFORE_EFFECT.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(|| {
            let _staff = critical_op::begin_critical(critical_op::CriticalKind::Checkout);
        }));
    });
    assert_eq!(run_apply(&f, &c, proof, &snap), Err(BUSY.into()));
    assert_eq!(before, bytes(&f));

    let (_, proof) = prepare_run(&f, &preview, 1000, None).unwrap();
    let done = run_apply(&f, &c, proof, &snap).unwrap();
    let recovered = recover(&f.executor.db.conn, &f.db.state.db_path, &c).unwrap();
    assert_eq!(done, recovered);
    let after = bytes(&f);
    let conn = f.db.state.conn.lock().unwrap();
    let replay = business::replay::<ShiftClose>(&conn, &f.scope, &c, f.now)
        .unwrap()
        .unwrap();
    assert_eq!(replay["status"], "done");
    assert_eq!(
        replay["verification"]["shift"],
        done["verification"]["shift"]
    );
    assert_eq!(replay["effect"]["writes"], json!([]));
    assert_eq!(after, bytes(&f));
    drop(conn);
    sql(&f, "DELETE FROM recovery_action_log");
    let unknown = recover(&f.executor.db.conn, &f.db.state.db_path, &c).unwrap();
    assert_eq!(unknown["status"], "unknown");
}
