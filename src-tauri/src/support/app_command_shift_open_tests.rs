use super::*;
use rusqlite::OptionalExtension;

const PERSON: &str = "10000000-0000-4000-8000-000000000071";
const NAME: &str = "Alex Dupont";
const CASHIER_SHIFT: &str = "cashier-shift";
const CASHIER_DRAWER: &str = "cashier-drawer";
const CHECK_IN: &str = "2026-12-05T08:00:00.000Z";
const ORIGIN: &str = "https://support-shift-open.invalid";

type OpenProof = BusinessProof<ShiftOpen>;

fn shift(f: &Fixture, id: &str, staff: &str, role: &str, active: bool, pending: bool) {
    let conn = f.db.state.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO staff_shifts(id,staff_id,staff_name,role_type,branch_id,terminal_id,
             check_in_time,check_out_time,status,report_date,period_start_at,currency,
             is_transfer_pending,created_at,updated_at)
         VALUES(?1,?2,?2,?3,?4,?5,?6,CASE WHEN ?7 THEN NULL ELSE ?8 END,
                CASE WHEN ?7 THEN 'active' ELSE 'closed' END,
                '2026-12-05',?6,'EUR',?9,?6,?6)",
        params![id, staff, role, BRANCH, TERMINAL, CHECK_IN, active, AT, pending],
    )
    .unwrap();
}

fn drawer(f: &Fixture, closed: Option<i64>) {
    let conn = f.db.state.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,terminal_id,
             currency,opening_amount,opening_amount_cents,opened_at,created_at,updated_at,
             closed_at,closing_amount,closing_amount_cents,reconciled)
         SELECT ?1,id,staff_id,branch_id,terminal_id,currency,100,10000,
             check_in_time,check_in_time,check_in_time,
             CASE WHEN ?2 IS NULL THEN NULL ELSE ?3 END,?2/100.0,?2,?2 IS NOT NULL
         FROM staff_shifts WHERE id=?4",
        params![CASHIER_DRAWER, closed, AT, CASHIER_SHIFT],
    )
    .unwrap();
}

fn store_currency_chf(f: &Fixture) {
    let conn = f.db.state.conn.lock().unwrap();
    crate::db::set_setting(&conn, "restaurant", "currency", "CHF").unwrap();
}

fn modules(f: &Fixture, module_list: Value) {
    modules_at(f, ORIGIN, module_list);
}

fn modules_at(f: &Fixture, origin: &str, module_list: Value) {
    // The staff module cache writer uses terminal credentials. Seed the
    // same v3 format directly so a keyring read in support fails the test.
    use sha2::{Digest, Sha256};
    let identity = json!([ORG, BRANCH, TERMINAL, origin]).to_string();
    let hash = crate::core_helpers::lower_hex(&Sha256::digest(identity.as_bytes()));
    std::fs::write(
        f.db.state
            .db_path
            .with_file_name(format!("store-v3-{hash}-module-cache.json")),
        json!({
            "storeScopeVersion":3, "organizationId":ORG, "branchId":BRANCH,
            "terminalId":TERMINAL, "adminDashboardUrl":origin, "apiModules":module_list,
        })
        .to_string(),
    )
    .unwrap();
}

fn directory(f: &Fixture, raw: &str) {
    let conn = f.db.state.conn.lock().unwrap();
    crate::db::set_setting(&conn, "staff_auth_cache", &format!("branch_{BRANCH}"), raw).unwrap();
}

fn set_person(f: &Fixture, active: bool, allowed: bool) {
    directory(
        f,
        &json!({"branch_id":BRANCH,"staff":[{
            "id":PERSON, "name":NAME, "isActive":active, "canLoginPos":allowed,
        }]})
        .to_string(),
    );
}

fn setup() -> Fixture {
    let f = Fixture::new();
    let conn = f.db.state.conn.lock().unwrap();
    for (key, value) in [
        ("currency", "EUR"),
        ("store_currency_branch_id", BRANCH),
        ("store_currency_available", "true"),
        ("store_currency_source", "branch_country"),
    ] {
        crate::db::set_setting(&conn, "restaurant", key, value).unwrap();
    }
    drop(conn);
    set_person(&f, true, true);
    modules(&f, json!([{"module_id":"orders"}]));
    f
}

fn passed_staff(f: &Fixture, second_role: &str) {
    for (id, staff, role) in [
        ("passing-shift-1", "passing-staff-1", "driver"),
        ("passing-shift-2", "passing-staff-2", second_role),
    ] {
        shift(f, id, staff, role, true, true);
        if role != "driver" {
            continue;
        }
        let conn = f.db.state.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO orders(id,organization_id,branch_id,terminal_id,order_number,status,
                 order_type,payment_status,total_amount,total_amount_cents,currency,staff_shift_id,
                 staff_id,driver_id,created_at,updated_at)
             VALUES(?1,?2,?3,?4,?1,'completed','delivery','paid',5,500,'EUR',?5,?6,?6,?7,?7)",
            params![format!("order-{id}"), ORG, BRANCH, TERMINAL, id, staff, AT],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO driver_earnings(id,driver_id,order_id,branch_id,staff_shift_id,
                 total_earning,payment_method,cash_collected,cash_to_return,is_transferred,currency,
                 created_at,updated_at)
             VALUES(?1,?2,?3,?4,?5,0,'cash',5,5,1,'EUR',?6,?6)",
            params![
                format!("earning-{id}"),
                staff,
                format!("order-{id}"),
                BRANCH,
                id,
                AT
            ],
        )
        .unwrap();
    }
}

fn open_command(role: &str, minor: i64, mode: &str, sequence: i64) -> Command {
    let mut c = command(
        "shift.open",
        mode,
        json!({"staff_id":PERSON,"role":role,"opening_minor":minor}),
        sequence,
    );
    if mode == "run" {
        c.payload["action"]["inputs"]["money_legs"] = expected_legs(role, minor);
        c.payload_sha256 = confirmed_hash::hash(&c.payload);
    }
    c
}

fn expected_legs(role: &str, minor: i64) -> Value {
    if role == "driver" && minor > 0 {
        json!([{"leg_id":format!("move:{PERSON}"),"direction":"move","amount_minor":minor,
            "currency":"EUR","tender_from":"cash","tender_to":"staff_cash"}])
    } else {
        json!([])
    }
}

fn bytes(f: &Fixture) -> (Vec<u8>, Option<Vec<u8>>) {
    let path = &f.db.state.db_path;
    let wal = path.with_file_name(format!(
        "{}-wal",
        path.file_name().unwrap().to_string_lossy()
    ));
    (std::fs::read(path).unwrap(), std::fs::read(wal).ok())
}

fn rehearse(f: &Fixture, c: &Command) -> Result<OpenProof, String> {
    let reader = critical_op::global().try_begin_support(false, None)?;
    let live = &f.db.state.db_path;
    shift_open::check_modules(live, &f.scope, c, Some(ORIGIN))?;
    {
        let conn = f.db.state.conn.lock().unwrap();
        OpenProof::read(&conn, &f.scope, c)?;
    }
    owner::rehearse(
        live,
        &reader,
        Instant::now() + Duration::from_secs(20),
        |scratch| {
            let conn = scratch.connection();
            let mut proof = OpenProof::read(conn, &f.scope, c)?;
            let (_, writes) = owner::observe_writes_with_rules(
                scratch.observer(),
                proof.owner_tables().unwrap(),
                proof.owner_write_rules(),
                || proof.rehearse(scratch, &f.scope, c),
            )?;
            proof.capture_owner_result(conn, c)?;
            proof.set_owner_writes(writes);
            assert!(expected_writes(&proof.effect())?.1 <= rows_cap(c));
            Ok(proof)
        },
    )
}

fn record_preview(f: &mut Fixture, role: &str, minor: i64) -> OpenProof {
    let c = open_command(role, minor, "preview", 1);
    assert_eq!(validate(&c, None), Ok(()));
    let before = bytes(f);
    let proof = rehearse(f, &c).unwrap_or_else(|error| panic!("preview: {error}"));
    assert_eq!(bytes(f), before);
    finish_preview(f, &c, &proof, proof.effect());
    proof
}

fn prepare_run(f: &Fixture, preview: &OpenProof, role: &str, minor: i64) -> (Command, OpenProof) {
    let mut c = open_command(role, minor, "run", 2);
    let effect = preview.effect();
    c.payload["rows_cap"] = json!(expected_writes(&effect).unwrap().1);
    c.payload_sha256 = confirmed_hash::hash(&c.payload);
    assert_eq!(validate(&c, None), Ok(()));
    shift_open::check_modules(&f.db.state.db_path, &f.scope, &c, Some(ORIGIN)).unwrap();
    let conn = f.db.state.conn.lock().unwrap();
    let mut proof = OpenProof::read(&conn, &f.scope, &c).unwrap();
    proof
        .adopt_owner_preview(&effect, &preview.verification(&f.scope, f.now))
        .unwrap();
    preview_matches(&f.executor.db.conn, &c, &proof).unwrap();
    (c, proof)
}

fn run_shift_open(
    f: &Fixture,
    c: &Command,
    proof: OpenProof,
    snap: &snapshot::Snapshot,
) -> Result<Value, String> {
    let writer = critical_op::global().try_begin_support(true, None).unwrap();
    apply_until(
        &f.executor.db.conn,
        &f.db.state.db_path,
        c,
        &f.scope,
        proof,
        &writer,
        snap,
        Instant::now() + Duration::from_secs(15),
        &|| Ok(()),
        Some(ORIGIN),
    )
}

fn normalize(value: &mut Value, shift_id: &str, drawer_id: Option<&str>) {
    match value {
        Value::Object(fields) => {
            for (key, entry) in fields {
                if matches!(
                    key.as_str(),
                    "created_at"
                        | "updated_at"
                        | "check_in_time"
                        | "opened_at"
                        | "checkInTime"
                        | "openedAt"
                ) && entry.is_string()
                {
                    *entry = json!("time");
                } else {
                    normalize(entry, shift_id, drawer_id);
                }
            }
        }
        Value::Array(items) => {
            for entry in items {
                normalize(entry, shift_id, drawer_id);
            }
        }
        Value::String(text) if text.as_str() == shift_id => *text = "new-shift".into(),
        Value::String(text) if drawer_id == Some(text.as_str()) => *text = "new-drawer".into(),
        Value::String(text) if text.starts_with(['{', '[']) => {
            if let Ok(mut object) = serde_json::from_str(text) {
                normalize(&mut object, shift_id, drawer_id);
                *value = object;
            }
        }
        _ => {}
    }
}

fn books(f: &Fixture, shift_id: &str, expected_support_book: bool) -> Value {
    let conn = f.db.state.conn.lock().unwrap();
    let drawer: Option<String> = conn
        .query_row(
            "SELECT id FROM cash_drawer_sessions WHERE staff_shift_id=?1",
            [shift_id],
            |row| row.get(0),
        )
        .optional()
        .unwrap();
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
        let random_id = matches!(table, "parity_sync_queue" | "local_settings");
        let fields: Vec<String> = conn
            .prepare(
                "SELECT name FROM pragma_table_info(?1) WHERE (?2=0 OR name<>'id')
                 AND name<>'idempotency_key' ORDER BY cid",
            )
            .unwrap()
            .query_map(params![table, random_id], |row| {
                let col: String = row.get(0)?;
                Ok(format!("'{col}',\"{col}\""))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let rows = business::evidence_rows(
            &conn,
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
        if expected_support_book {
            for row in rows.as_array_mut().unwrap() {
                let parts = row.as_array_mut().unwrap();
                match table {
                    "staff_shifts" if parts.iter().any(|part| part["id"] == shift_id) => {
                        let notes = parts
                            .iter_mut()
                            .find(|part| part.get("notes").is_some())
                            .unwrap();
                        assert!(notes["notes"].is_null());
                        notes["notes"] = json!(crate::shifts::SUPPORT_OPENING_NOTE);
                    }
                    "parity_sync_queue"
                        if parts.iter().any(|part| {
                            part["record_id"] == shift_id && part["operation"] == "INSERT"
                        }) =>
                    {
                        let data = parts
                            .iter_mut()
                            .find(|part| part.get("data").is_some())
                            .unwrap();
                        let mut payload: Value =
                            serde_json::from_str(data["data"].as_str().unwrap()).unwrap();
                        assert!(payload.get("opened_by_support").is_none());
                        payload["opened_by_support"] = json!(true);
                        data["data"] = payload;
                    }
                    _ => {}
                }
            }
        }
        normalize(&mut rows, shift_id, drawer.as_deref());
        rows.as_array_mut()
            .unwrap()
            .sort_by_cached_key(Value::to_string);
        books[table] = rows;
    }
    books
}

fn assert_opening_provenance(f: &Fixture, shift_id: &str, support: bool, operation: &str) {
    let conn = f.db.state.conn.lock().unwrap();
    let notes: Option<String> = conn
        .query_row(
            "SELECT notes FROM staff_shifts WHERE id=?1",
            [shift_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        notes.as_deref(),
        support.then_some(crate::shifts::SUPPORT_OPENING_NOTE)
    );
    let raw: String = conn.query_row(
        "SELECT data FROM parity_sync_queue WHERE table_name='staff_shifts' AND record_id=?1 AND operation=?2",
        params![shift_id, operation],
        |row| row.get(0),
    ).unwrap();
    let payload: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        payload.get("opened_by_support"),
        support.then_some(&Value::Bool(true))
    );
}

#[test]
fn supported_roles_match_the_staff_books_and_open_and_close_keep_the_marker() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _binding = crate::repairs::isolate_lifecycle_for_test();
    let _clock = clock::freeze_deadline_clock();

    // Every case's measured rows, so one run shows all that differ. The new
    // shift row counts twice: the v49 trigger writes its idempotency key.
    let mut wrong_counts = Vec::new();
    for (role, count, prior, active, pass_role, write_count) in [
        ("cashier", 2500, None, false, None, 5),
        ("cashier", 2500, Some(2700), false, None, 5),
        ("cashier", 2500, Some(2500), false, Some("driver"), 11),
        ("manager", 0, Some(1500), true, Some("server"), 10),
        ("kitchen", 0, None, true, None, 4),
        ("driver", 1000, None, true, None, 5),
        ("driver", 0, None, true, None, 4),
    ] {
        let mut support = setup();
        let staff = setup();
        for f in [&support, &staff] {
            shift(
                f,
                CASHIER_SHIFT,
                "previous-person",
                "cashier",
                active,
                false,
            );
            if !active && prior.is_some() {
                drawer(f, prior);
            } else if active {
                drawer(f, None);
                if let Some(closing) = prior {
                    shift(
                        f,
                        "earlier-shift",
                        "earlier-person",
                        "cashier",
                        false,
                        false,
                    );
                    sql(
                        f,
                        &format!(
                        "INSERT INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,
                             terminal_id,currency,opened_at,created_at,updated_at,closed_at,
                             closing_amount,closing_amount_cents,reconciled)
                         SELECT 'earlier-drawer',id,staff_id,branch_id,terminal_id,currency,
                             check_in_time,check_in_time,check_in_time,check_out_time,
                             {closing}/100.0,{closing},1 FROM staff_shifts WHERE id='earlier-shift'"
                    ),
                    );
                }
            }
            if let Some(second_role) = pass_role {
                passed_staff(f, second_role);
            }
        }
        fake_keyring::before_each_read(|key| panic!("support touched the keyring: {key}"));
        let preview = record_preview(&mut support, role, count);
        let verification = preview.verification(&support.scope, support.now);
        let expected = prior.unwrap_or(count);
        let mut figures = json!({"role":role,"counted_minor":count,"expected_minor":expected,
            "variance_minor":count-expected});
        if matches!(role, "cashier" | "manager") {
            figures["passed_on"] = json!(if pass_role.is_some() { 2 } else { 0 });
        }
        assert_eq!(verification["shift"], figures);
        assert_eq!(preview.effect()["money_legs"], expected_legs(role, count));
        assert_eq!(
            verification["cash_custody"],
            if role == "driver" && count > 0 {
                "moved"
            } else {
                "unchanged"
            }
        );
        let (tables, total) = expected_writes(&preview.effect()).unwrap();
        if total != write_count {
            wrong_counts.push(format!(
                "{role}/{count}/{prior:?}/{pass_role:?}: {total} rows {tables:?}"
            ));
        }

        let (c, proof) = prepare_run(&support, &preview, role, count);
        let id = business::derived_id("shift.open", &support.scope, &c);
        let snap = run_intent(&mut support, &c, &proof);
        let result = run_shift_open(&support, &c, proof, &snap).unwrap();
        assert_eq!(result["status"], "done", "{result}");
        assert_eq!(result["verification"]["shift"], figures);
        assert_eq!(result["effect"]["money_legs"], expected_legs(role, count));
        app_command_result(&result);
        assert_eq!(
            scalar::<String>(
                &support,
                "SELECT json_extract(payload_json,'$.actor')
                FROM recovery_action_log WHERE action_id='support.shift.open'"
            ),
            support_actor(&c),
        );

        fake_keyring::before_each_read(|_| {});
        let staff_result = crate::shifts::open_shift(
            &staff.db.state,
            &json!({"staffId":PERSON,"staffName":NAME,"branchId":BRANCH,"terminalId":TERMINAL,
                "roleType":role,"openingCash":count as f64 / 100.0}),
        )
        .unwrap();
        assert_eq!(staff_result["isDayStart"], false);
        let staff_id = staff_result["shiftId"].as_str().unwrap();
        assert_opening_provenance(&support, &id, true, "INSERT");
        assert_opening_provenance(&staff, staff_id, false, "INSERT");
        assert_eq!(
            books(&support, &id, false),
            books(&staff, staff_id, true),
            "{role}/{count}"
        );

        if role == "driver" && count > 0 {
            let conn = support.db.state.conn.lock().unwrap();
            let item = crate::sync_queue::dequeue(&conn).unwrap().unwrap();
            let (endpoint, method, body) =
                crate::sync_queue::support_shift_test_request(&conn, &item);
            assert_eq!(endpoint, "/api/pos/shifts/sync");
            assert_eq!(method, "POST");
            let event = &body["events"][0];
            assert_eq!(event["event_type"], "shift_open");
            assert_eq!(event["shift_id"], id);
            assert_eq!(event["data"]["opened_by_support"], true);
            assert_eq!(event["data"]["efoodDayStartEligible"], false);
            assert_eq!(event["data"]["borrowed_starting_amount_cents"], count);
        }

        for (f, shift_id, marked) in [(&support, id.as_str(), true), (&staff, staff_id, false)] {
            // The fixture's sales have no payment rows, and a drawer close stops at
            // a sale without one: the shared unpaid sale goes, the drivers' sales get theirs.
            sql(
                f,
                "UPDATE orders SET status='cancelled' WHERE id='local-order';
                 INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,
                     status,staff_id,staff_shift_id,payment_origin,sync_state,sync_status,
                     created_at,updated_at)
                 SELECT 'payment-'||id,id,'cash',total_amount,total_amount_cents,currency,
                     'completed',staff_id,staff_shift_id,'manual','applied','synced',
                     created_at,created_at
                 FROM orders o WHERE payment_status='paid'
                   AND NOT EXISTS(SELECT 1 FROM order_payments p WHERE p.order_id=o.id)",
            );
            let result = crate::shifts::close_shift(
                &f.db.state,
                &json!({"shiftId":shift_id,"closingCash":count as f64 / 100.0}),
            )
            .unwrap();
            assert_ne!(result["success"], false, "{role}/{count}: {result}");
            assert_opening_provenance(f, shift_id, marked, "UPDATE");
        }
    }
    assert!(wrong_counts.is_empty(), "{wrong_counts:#?}");
}

fn assert_refusal(role: &str, minor: i64, expected: &str, change: impl FnOnce(&Fixture)) {
    assert_refusals(role, minor, expected, expected, change);
}

/// A preview reads the till afresh; a run first compares it with its preview.
fn assert_refusals(
    role: &str,
    minor: i64,
    in_preview: &str,
    in_run: &str,
    change: impl FnOnce(&Fixture),
) {
    let mut f = setup();
    let active = role == "driver";
    shift(&f, CASHIER_SHIFT, "prior-cashier", "cashier", active, false);
    if active {
        drawer(&f, None);
    }
    let preview = record_preview(&mut f, role, minor);
    let (run, proof) = prepare_run(&f, &preview, role, minor);
    let snap = run_intent(&mut f, &run, &proof);
    change(&f);
    let before = bytes(&f);
    let c = open_command(role, minor, "preview", 1);
    let error = rehearse(&f, &c)
        .err()
        .expect("opening should refuse in preview");
    assert_eq!(error, in_preview);
    app_command_result(&result_for_error(&c, &error, f.now).unwrap());
    assert_eq!(bytes(&f), before);

    let error = run_shift_open(&f, &run, proof, &snap).unwrap_err();
    assert_eq!(error, in_run);
    app_command_result(&result_for_error(&run, &error, f.now).unwrap());
    assert_eq!(bytes(&f), before);
}

#[test]
fn closing_notes_keep_the_support_marker() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _binding = crate::repairs::isolate_lifecycle_for_test();
    let _clock = clock::freeze_deadline_clock();
    let mut f = setup();
    shift(&f, CASHIER_SHIFT, "prior-cashier", "cashier", true, false);
    let preview = record_preview(&mut f, "kitchen", 0);
    let (command, proof) = prepare_run(&f, &preview, "kitchen", 0);
    let id = business::derived_id("shift.open", &f.scope, &command);
    let snap = run_intent(&mut f, &command, &proof);
    assert_eq!(
        run_shift_open(&f, &command, proof, &snap).unwrap()["status"],
        "done"
    );
    let result = crate::shifts::close_shift(
        &f.db.state,
        &json!({
            "shiftId": id, "closingCash": 0, "notes": "End of shift",
        }),
    )
    .unwrap();
    assert_ne!(result["success"], false, "{result}");
    let conn = f.db.state.conn.lock().unwrap();
    let notes: String = conn
        .query_row(
            "SELECT notes FROM staff_shifts WHERE id=?1 AND status='closed'",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        notes,
        format!("{} | End of shift", crate::shifts::SUPPORT_OPENING_NOTE)
    );
}

#[test]
fn directory_platform_and_owner_refusals_preserve_live_sqlite_bytes() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _binding = crate::repairs::isolate_lifecycle_for_test();
    let _clock = clock::freeze_deadline_clock();
    fake_keyring::before_each_read(|key| panic!("support touched the keyring: {key}"));

    assert_refusal("cashier", 1000, "APP_COMMAND_DENIED: live_plugin", |f| {
        sql(f, "DELETE FROM staff_shifts");
    });
    assert_refusal("driver", 1000, NOT_PROVEN, |f| {
        sql(
            f,
            "UPDATE staff_shifts SET status='closed',check_out_time=updated_at",
        );
    });
    assert_refusal("cashier", 1000, EFFECT, |f| {
        sql(
            f,
            "DELETE FROM local_settings WHERE setting_category='staff_auth_cache'",
        );
    });
    assert_refusal("cashier", 1000, EFFECT, |f| {
        directory(
            f,
            r#"{"staff":[{"id":"another-person","isActive":true,"canLoginPos":true}]}"#,
        );
    });
    assert_refusal("cashier", 1000, EFFECT, |f| directory(f, "{unreadable"));
    assert_refusal("cashier", 1000, EFFECT, |f| set_person(f, false, true));
    assert_refusal("cashier", 1000, EFFECT, |f| set_person(f, true, false));
    assert_refusal("cashier", 1000, EFFECT, |f| {
        shift(f, "already-working", PERSON, "kitchen", true, false);
    });
    assert_refusal("cashier", 1000, UNSUPPORTED, |f| {
        let conn = f.db.state.conn.lock().unwrap();
        crate::db::set_setting(&conn, "terminal", "terminal_type", "mobile_waiter").unwrap();
    });
    assert_refusal("cashier", 1000, UNSUPPORTED, |f| {
        // Gift-card refusal wins over a failed staff-directory read.
        directory(f, "{unreadable");
        modules(f, json!([{"module_id":"gift_cards"}]));
    });
    for module_list in [Value::Null, json!([])] {
        assert_refusal("cashier", 1000, UNSUPPORTED, |f| modules(f, module_list));
    }
    assert_refusal("cashier", 1000, UNSUPPORTED, |f| {
        let cache = std::fs::read_dir(f.db.state.db_path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .ends_with("-module-cache.json")
            })
            .unwrap();
        std::fs::write(cache.path(), "{unreadable").unwrap();
    });
    assert_refusal("cashier", 1000, NOT_PROVEN, |f| {
        sql(
            f,
            "UPDATE staff_shifts SET status='active',check_out_time=NULL",
        );
    });
    for minor in [0, 1000] {
        assert_refusal("driver", minor, NOT_PROVEN, |f| {
            sql(f, "DELETE FROM cash_drawer_sessions");
        });
        assert_refusal("driver", minor, NOT_PROVEN, |f| {
            sql(
                f,
                "UPDATE cash_drawer_sessions SET terminal_id='other-till'",
            );
        });
    }
    // A recorded currency never changes; the store's does, and the cashier's
    // drawer is then in another currency than the till works in. A run first
    // finds that the approved preview named the old currency.
    assert_refusals("driver", 1000, NOT_PROVEN, EFFECT, store_currency_chf);
}

#[test]
fn module_admission_reads_only_the_support_sessions_admin_origin() {
    let _keys = fake_keyring::install_empty();
    let f = Fixture::new();
    const OLD_ORIGIN: &str = "https://old-support-shift-open.invalid";
    let cashier = open_command("cashier", 1000, "preview", 1);
    modules_at(&f, OLD_ORIGIN, json!([{"module_id":"orders"}]));
    let read =
        |origin| shift_open::check_modules(&f.db.state.db_path, &f.scope, &cashier, Some(origin));
    assert_eq!(read(ORIGIN), Err(UNSUPPORTED.into()));

    modules(&f, json!([{"module_id":"orders"}]));
    modules_at(&f, OLD_ORIGIN, json!([{"module_id":"gift_cards"}]));
    assert_eq!(read(ORIGIN), Ok(()));
    assert_eq!(read(OLD_ORIGIN), Err(UNSUPPORTED.into()));
}

#[test]
fn a_run_rechecks_directory_platform_and_owner_admission_without_writes() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _binding = crate::repairs::isolate_lifecycle_for_test();
    let _clock = clock::freeze_deadline_clock();
    for (role, change, expected) in [
        ("cashier", "no directory", EFFECT),
        ("cashier", "unreadable directory", EFFECT),
        ("cashier", "person on shift", EFFECT),
        ("cashier", "phone", UNSUPPORTED),
        ("cashier", "gift cards", UNSUPPORTED),
        ("cashier", "unknown modules", UNSUPPORTED),
        ("cashier", "second cashier", NOT_PROVEN),
        ("driver", "no cashier", NOT_PROVEN),
        ("driver", "currency changed", EFFECT),
    ] {
        let mut f = setup();
        let active = role == "driver";
        shift(&f, CASHIER_SHIFT, "prior-cashier", "cashier", active, false);
        if active {
            drawer(&f, None);
        }
        let preview = record_preview(&mut f, role, 1000);
        let (c, proof) = prepare_run(&f, &preview, role, 1000);
        let snap = run_intent(&mut f, &c, &proof);
        match change {
            "no directory" => sql(
                &f,
                "DELETE FROM local_settings WHERE setting_category='staff_auth_cache'",
            ),
            "unreadable directory" => directory(&f, "{unreadable"),
            "person on shift" => shift(&f, "new-other-shift", PERSON, "kitchen", true, false),
            "phone" => {
                let conn = f.db.state.conn.lock().unwrap();
                crate::db::set_setting(&conn, "terminal", "terminal_type", "mobile_waiter")
                    .unwrap();
            }
            "gift cards" => modules(&f, json!([{"module_id":"gift_cards"}])),
            "unknown modules" => modules(&f, json!(null)),
            "second cashier" => sql(
                &f,
                "UPDATE staff_shifts SET status='active',check_out_time=NULL",
            ),
            "no cashier" => sql(
                &f,
                "UPDATE staff_shifts SET status='closed',check_out_time=updated_at",
            ),
            "currency changed" => store_currency_chf(&f),
            _ => unreachable!(),
        }
        let before = bytes(&f);
        assert_eq!(
            run_shift_open(&f, &c, proof, &snap),
            Err(expected.into()),
            "{change}"
        );
        assert_eq!(bytes(&f), before, "{change}");
    }
}

#[test]
fn driver_approval_binds_the_receiving_drawer_and_ignores_activity_and_sync_stamps() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _binding = crate::repairs::isolate_lifecycle_for_test();
    let _clock = clock::freeze_deadline_clock();

    for closes in [true, false] {
        let mut f = setup();
        shift(&f, CASHIER_SHIFT, "cashier-person", "cashier", true, false);
        drawer(&f, None);
        let preview = record_preview(&mut f, "driver", 1000);
        let (c, proof) = prepare_run(&f, &preview, "driver", 1000);
        let snap = run_intent(&mut f, &c, &proof);
        if closes {
            sql(
                &f,
                "UPDATE cash_drawer_sessions SET closed_at='2026-12-05T11:00:00Z'",
            );
        } else {
            sql(
                &f,
                "UPDATE orders SET staff_shift_id='cashier-shift',staff_id='cashier-person',
                     payment_status='paid',total_amount=5,total_amount_cents=500
                     WHERE id='local-order';
                 INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,
                     status,staff_id,staff_shift_id,payment_origin,sync_state,sync_status,created_at,updated_at)
                     VALUES('cash-sale','local-order','cash',5,500,'EUR','completed','cashier-person',
                            'cashier-shift','manual','applied','synced',
                            '2026-12-05T11:00:00Z','2026-12-05T11:00:00Z');
                 UPDATE cash_drawer_sessions SET total_cash_sales=5,total_cash_sales_cents=500,
                     updated_at='2026-12-05T11:00:00Z';
                 UPDATE staff_shifts SET sync_status='synced',updated_at='2026-12-05T11:00:00Z'",
            );
        }
        let before = bytes(&f);
        let outcome = run_shift_open(&f, &c, proof, &snap);
        if closes {
            assert_eq!(outcome, Err(NOT_PROVEN.into()));
            assert_eq!(bytes(&f), before);
        } else {
            assert_eq!(outcome.unwrap()["status"], "done");
        }
    }
}

#[test]
fn cashier_approval_binds_the_last_counted_close_and_each_claimed_shift() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _binding = crate::repairs::isolate_lifecycle_for_test();
    let _clock = clock::freeze_deadline_clock();

    for close_changes in [true, false] {
        let mut f = setup();
        shift(&f, CASHIER_SHIFT, "past-cashier", "cashier", false, false);
        drawer(&f, Some(1000));
        passed_staff(&f, "server");
        let preview = record_preview(&mut f, "cashier", 1000);
        let (c, proof) = prepare_run(&f, &preview, "cashier", 1000);
        let snap = run_intent(&mut f, &c, &proof);
        if close_changes {
            sql(
                &f,
                "UPDATE cash_drawer_sessions SET closing_amount=9,closing_amount_cents=900",
            );
        } else {
            sql(
                &f,
                "UPDATE staff_shifts SET is_transfer_pending=0 WHERE id='passing-shift-2'",
            );
            shift(
                &f,
                "replacement-shift",
                "replacement-person",
                "server",
                true,
                true,
            );
        }
        let before = bytes(&f);
        assert_eq!(run_shift_open(&f, &c, proof, &snap), Err(EFFECT.into()));
        assert_eq!(bytes(&f), before);
    }
}

#[test]
fn cashier_day_start_refusal_rolls_back_the_actual_run_owner() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _binding = crate::repairs::isolate_lifecycle_for_test();
    let _clock = clock::freeze_deadline_clock();
    let mut f = setup();
    shift(&f, CASHIER_SHIFT, "prior-cashier", "cashier", false, false);
    let preview = record_preview(&mut f, "cashier", 1200);
    let (c, proof) = prepare_run(&f, &preview, "cashier", 1200);
    let snap = run_intent(&mut f, &c, &proof);
    sql(&f, "DELETE FROM staff_shifts WHERE id='cashier-shift'");
    let before = bytes(&f);
    let error = run_shift_open(&f, &c, proof, &snap).unwrap_err();
    assert_eq!(error, "APP_COMMAND_DENIED: live_plugin");
    let result = result_for_error(&c, &error, f.now).unwrap();
    assert_eq!(result["denied_reason"], "live_plugin");
    assert_eq!(bytes(&f), before);
}

#[test]
fn intent_readback_recovers_audited_openings_and_staff_preempts() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _binding = crate::repairs::isolate_lifecycle_for_test();
    let _clock = clock::freeze_deadline_clock();
    let mut f = setup();
    shift(&f, CASHIER_SHIFT, "cashier-person", "cashier", true, false);
    drawer(&f, None);
    let preview = record_preview(&mut f, "driver", 1000);
    let (c, proof) = prepare_run(&f, &preview, "driver", 1000);
    let snap = run_intent(&mut f, &c, &proof);
    let before = bytes(&f);
    assert_eq!(recover_order(&f, &c)["refusal_code"], NOT_PROVEN);
    assert_eq!(bytes(&f), before);

    BEFORE_EFFECT.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(|| {
            let _staff = critical_op::begin_critical(critical_op::CriticalKind::Checkout);
        }));
    });
    assert_eq!(run_shift_open(&f, &c, proof, &snap), Err(BUSY.into()));
    assert_eq!(bytes(&f), before);

    let (_, proof) = prepare_run(&f, &preview, "driver", 1000);
    let done = run_shift_open(&f, &c, proof, &snap).unwrap();
    assert_eq!(done["status"], "done");
    assert_eq!(recover_order(&f, &c), done);

    // A finished step can be read even when its directory entry is gone
    // and the person is now active under the derived shift.
    sql(
        &f,
        "DELETE FROM local_settings WHERE setting_category='staff_auth_cache'",
    );
    let after = bytes(&f);
    let retry = open_command("driver", 1000, "run", 3);
    assert_ne!(retry.command_id, c.command_id);
    assert_eq!(
        business::derived_id("shift.open", &f.scope, &retry),
        business::derived_id("shift.open", &f.scope, &c),
    );
    let retry_run = || {
        let conn =
            crate::order_notice_recovery::observer_connection(&f.db.state.db_path, false).unwrap();
        let reader = critical_op::global()
            .try_begin_support(false, None)
            .unwrap();
        execute_business::<ShiftOpen>(
            &f.executor.db.conn,
            &retry,
            &f.scope,
            conn,
            reader,
            f.now,
            &|| Ok(()),
            |_, _| panic!("a committed opening must not run again"),
        )
    };
    let repeated = retry_run().unwrap();
    assert_eq!(repeated["status"], "done");
    assert_eq!(repeated["verification"], done["verification"]);
    assert_eq!(repeated["effect"]["writes"], json!([]));
    assert_eq!(bytes(&f), after);
    f.executor
        .db
        .conn
        .execute(
            "UPDATE support_accepted_commands
         SET result_json=json_set(result_json,'$.data.verification.audit_ref','different-preview')
         WHERE sequence=1",
            [],
        )
        .unwrap();
    assert_eq!(retry_run(), Err(EFFECT.into()));

    sql(
        &f,
        "DELETE FROM recovery_action_log WHERE action_id='support.shift.open'",
    );
    assert_eq!(recover_order(&f, &c)["status"], "unknown");
}
