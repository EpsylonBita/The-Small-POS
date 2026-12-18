use super::*;

type CreateProof = BusinessProof<CreateOrder>;
const CASHIER: &str = "10000000-0000-4000-8000-000000000021";

fn cases() -> Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/support-pickup-cart.json"
    ))
    .unwrap()
}

fn setup(menu: &Value, country: &str, kitchen: bool) -> Fixture {
    let f = Fixture::new();
    crate::fiscal::active_cache::pin_fresh_for_test(BRANCH, Some((false, Duration::ZERO)));
    let conn = f.db.state.conn.lock().unwrap();
    let currency = if country == "CH" { "CHF" } else { "EUR" };
    for (key, value) in [
        ("currency", currency),
        ("store_currency_branch_id", BRANCH),
        ("store_currency_available", "true"),
        ("store_currency_source", "branch_country"),
    ] {
        crate::db::set_setting(&conn, "restaurant", key, value).unwrap();
    }
    crate::db::set_setting(&conn, "tax", "vat_country", country).unwrap();
    crate::db::set_setting(
        &conn,
        "receipt_actions",
        "kitchen_ticket",
        if kitchen { "true" } else { "false" },
    )
    .unwrap();
    conn.execute(
        "INSERT INTO staff_shifts(id,staff_id,staff_name,role_type,branch_id,terminal_id,
            check_in_time,currency,created_at,updated_at)
         VALUES('cashier-shift',?1,'Test Cashier','cashier',?2,?3,'2026-12-05T08:00:00Z',?4,?5,?5)",
        params![CASHIER, BRANCH, TERMINAL, currency, AT],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,terminal_id,
            currency,opened_at,created_at,updated_at)
         VALUES('drawer','cashier-shift',?1,?2,?3,?4,'2026-12-05T08:00:00Z',?5,?5)",
        params![CASHIER, BRANCH, TERMINAL, currency, AT],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO branch_ops_cache(branch_id,cache_key,scope_key,synced_at,payload_json)
         VALUES(?1,'catalog_offers','menu::active',?2,?3)",
        params![
            BRANCH,
            AT,
            json!({"branch_id":BRANCH,"offers":[]}).to_string()
        ],
    )
    .unwrap();
    let mut menu = menu.clone();
    menu["_store_menu_identity"] =
        json!({"scope":business::scope_value(&f.scope),"store_menu":null});
    crate::menu::apply_menu_payload(&conn, &menu, "pickup-test", Some(BRANCH)).unwrap();
    drop(conn);
    f
}

fn arguments(line: Value) -> Value {
    json!({"order_type":"pickup","lines":[line]})
}

fn live_bytes(f: &Fixture) -> (Vec<u8>, Option<Vec<u8>>) {
    let path = &f.db.state.db_path;
    let name = path.file_name().unwrap().to_string_lossy();
    (
        std::fs::read(path).unwrap(),
        std::fs::read(path.with_file_name(format!("{name}-wal"))).ok(),
    )
}

fn rehearse_owner<O: BusinessOwner>(f: &Fixture, c: &Command) -> Result<BusinessProof<O>, String> {
    validate(c, None)?;
    let before = live_bytes(f);
    let permit = critical_op::global().try_begin_support(false, None)?;
    let result = owner::rehearse(
        &f.db.state.db_path,
        &permit,
        clock::monotonic_now() + Duration::from_secs(20),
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
    );
    assert!(
        live_bytes(f) == before,
        "rehearsal changed live database bytes"
    );
    result
}

fn rehearse(f: &Fixture, c: &Command) -> Result<CreateProof, String> {
    rehearse_owner::<CreateOrder>(f, c)
}

fn prepare(f: &mut Fixture, args: &Value) -> (Command, CreateProof, snapshot::Snapshot) {
    let preview = command("order.create", "preview", args.clone(), 1);
    let trial = rehearse(f, &preview).unwrap();
    let (effect, verification) = (trial.effect(), trial.verification(&f.scope, f.now));
    finish_preview(f, &preview, &trial, effect.clone());
    let run = command("order.create", "run", args.clone(), 2);
    let mut proof = CreateProof::read(&f.db.state.conn.lock().unwrap(), &f.scope, &run).unwrap();
    proof.adopt_owner_preview(&effect, &verification).unwrap();
    preview_matches(&f.executor.db.conn, &run, &proof).unwrap();
    let snapshot = run_intent(f, &run, &proof);
    (run, proof, snapshot)
}

fn order_queue(conn: &Connection, order: &str) -> Value {
    let raw: String = conn.query_row(
        "SELECT data FROM parity_sync_queue WHERE record_id=?1 AND table_name='orders' AND operation='INSERT'",
        [order], |row| row.get(0),
    ).unwrap();
    serde_json::from_str(&raw).unwrap()
}

#[test]
fn staff_cart_fixture_matches_support_create_vat_sync_and_prints() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let _clock = clock::freeze_deadline_clock();
    let fixture = cases();
    for case in fixture["cases"].as_array().unwrap() {
        let mut f = setup(&fixture["menu"], case["country"].as_str().unwrap(), true);
        let args = arguments(case["request"].clone());
        let (run, proof, snapshot) = prepare(&mut f, &args);
        let total = case["total_minor"].as_i64().unwrap() as f64 / 100.0;
        let staff = crate::sync::create_order(
            &f.db.state,
            &json!({
                "items":[case["staff_line"]],"order_type":"pickup","payment_status":"pending",
                "subtotal":total,"total_amount":total,"terminal_id":TERMINAL,"branch_id":BRANCH,
                "organization_id":ORG, "skipAutoPrint":true,
            }),
            &crate::print::NoopPrintQueueInvalidator,
        )
        .unwrap();
        let staff_id = staff["orderId"].as_str().unwrap();
        let done = run_apply(&f, &run, proof, &snapshot).unwrap();
        app_command_result(&done);
        let order = &done["verification"]["order"];
        let id = order["order_id"].as_str().unwrap();
        assert_eq!(uuid::Uuid::parse_str(id).unwrap().get_version_num(), 5);
        assert_eq!(order["total_minor"], case["total_minor"]);
        assert_eq!(order["lines"][0]["unit_minor"], case["unit_minor"]);
        assert_eq!(order["kitchen_ticket"], true);
        assert_eq!(recover_order(&f, &run), done);

        let conn = f.db.state.conn.lock().unwrap();
        let queue = order_queue(&conn, id);
        let staff_queue = order_queue(&conn, staff_id);
        assert_eq!(queue["staff_id"], Value::Null);
        assert_eq!(queue["staff_shift_id"], Value::Null);
        assert_eq!(staff_queue["staff_id"], CASHIER);
        assert_eq!(staff_queue["staff_shift_id"], "cashier-shift");
        let body = crate::sync_queue::build_order_insert_body(&conn, id, &queue).unwrap();
        let staff_body =
            crate::sync_queue::build_order_insert_body(&conn, staff_id, &staff_queue).unwrap();
        assert_eq!(body["client_order_id"], id);
        assert!(body.get("payment_method").is_none());
        assert_eq!(body["payment_status"], "pending");
        for key in [
            "menu_item_id",
            "quantity",
            "name",
            "notes",
            "unit_price",
            "total_price",
            "vat_class",
            "vat_category_code",
            "price_includes_vat",
        ] {
            assert_eq!(
                body["items"][0][key], staff_body["items"][0][key],
                "{}: {key}",
                case["name"]
            );
        }
        let modifiers = body["items"][0]["customizations"].as_object().unwrap();
        let staff_modifiers = staff_body["items"][0]["customizations"]
            .as_object()
            .unwrap();
        assert_eq!(modifiers.len(), staff_modifiers.len());
        for (id, modifier) in modifiers {
            let staff_modifier = &staff_modifiers[id];
            for key in ["quantity", "isLittle", "isWithout"] {
                assert_eq!(modifier[key], staff_modifier[key]);
            }
            for key in ["id", "name"] {
                assert_eq!(
                    modifier["ingredient"][key],
                    staff_modifier["ingredient"][key]
                );
            }
            for key in ["price", "pickup_price", "delivery_price"] {
                assert_eq!(
                    modifier["ingredient"][key].as_f64(),
                    staff_modifier["ingredient"][key].as_f64()
                );
            }
        }
        assert_eq!(body["tax_amount_cents"], staff_body["tax_amount_cents"]);
        assert_eq!(body["tax_amount_cents"], order["vat_minor"]);
        let row: (Option<String>, Option<String>, String) = conn.query_row(
            "SELECT staff_id,staff_shift_id,updated_by FROM orders WHERE id=?1 AND client_request_id=?1",
            [id], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
        ).unwrap();
        assert_eq!(row, (None, None, support_actor(&run)));
        let audit: String = conn.query_row(
            "SELECT payload_json FROM recovery_action_log WHERE order_id=?1 AND actor_staff_id IS NULL AND actor_staff_name IS NULL",
            [id], |row| row.get(0),
        ).unwrap();
        assert!(!audit.contains(CASHIER));
        assert!(!audit.contains("Test Cashier"));
        let blockers = crate::payment_integrity::load_branch_window_payment_blockers(
            &conn,
            BRANCH,
            "2026-12-05T08:00:00Z",
            None,
            true,
        )
        .unwrap();
        assert!(blockers.iter().any(|row| row.order_id == id));
        assert!(!serde_json::to_string(&blockers)
            .unwrap()
            .contains("Test Cashier"));
        assert_eq!(expected_writes(&done["effect"]).unwrap().1, 11);
        drop(conn);

        for kind in ["order_receipt", "kitchen_ticket"] {
            let doc = |id: &str| {
                serde_json::to_value(
                    crate::print::build_document_for_job(&f.db.state, kind, id, None).unwrap(),
                )
                .unwrap()
            };
            let actual = doc(id);
            let reference = doc(staff_id);
            assert_eq!(
                actual["doc"]["items"][0]["customizations"],
                reference["doc"]["items"][0]["customizations"],
                "{}: {kind}",
                case["name"]
            );
        }
    }
}

#[test]
fn create_commits_once_and_recovers_by_order_and_audit() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let _clock = clock::freeze_deadline_clock();
    let fixture = cases();
    let mut f = setup(&fixture["menu"], "GR", true);
    let args = arguments(fixture["cases"][0]["request"].clone());
    let (run, proof, snapshot) = prepare(&mut f, &args);
    assert_eq!(recover_order(&f, &run)["status"], "refused");
    let result = run_apply(&f, &run, proof, &snapshot).unwrap();
    let id = result["verification"]["order"]["order_id"]
        .as_str()
        .unwrap();
    let again = command("order.create", "run", args, 3);
    let conn = f.db.state.conn.lock().unwrap();
    for c in [&run, &again] {
        let replay = business::replay::<CreateOrder>(&conn, &f.scope, c, f.now)
            .unwrap()
            .unwrap();
        assert_eq!(replay["verification"], result["verification"]);
    }
    let counts: (i64, i64, i64) = conn
        .query_row(
            "SELECT (SELECT count(*) FROM orders WHERE id=?1),
                (SELECT count(*) FROM parity_sync_queue WHERE record_id=?1 AND table_name='orders'),
                (SELECT count(*) FROM print_jobs WHERE entity_id=?1 AND id=?2)",
            params![id, format!("support:{}:kitchen", run.command_id)],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(counts, (1, 1, 1));
    drop(conn);
    assert_eq!(recover_order(&f, &run), result);
    sql(
        &f,
        "DELETE FROM recovery_action_log WHERE action_id='support.order.create'",
    );
    assert_eq!(recover_order(&f, &run)["status"], "unknown");
}

#[test]
fn settings_prices_and_staff_preempt_without_partial_create() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let _clock = clock::freeze_deadline_clock();
    let fixture = cases();
    for update in [
        "UPDATE local_settings SET setting_value='false' WHERE setting_category='receipt_actions' AND setting_key='kitchen_ticket'",
        "UPDATE menu_cache SET data=json_set(data,'$[0].pickup_price',6) WHERE cache_key='subcategories'",
        "UPDATE menu_cache SET data=json_set(data,'$[0].is_available',json('false')) WHERE cache_key='subcategories'",
        "",
    ] {
        let mut f = setup(&fixture["menu"], "GR", true);
        let (run, proof, snapshot) = prepare(&mut f, &arguments(fixture["cases"][0]["request"].clone()));
        if update.is_empty() {
            BEFORE_EFFECT.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(|| {
                    let _staff = critical_op::begin_critical(critical_op::CriticalKind::Checkout);
                }));
            });
        } else {
            sql(&f, update);
        }
        let before = live_bytes(&f);
        let refusal = if update.is_empty() { BUSY } else { EFFECT };
        assert_eq!(run_apply(&f, &run, proof, &snapshot).unwrap_err(), refusal);
        assert!(live_bytes(&f) == before);
        assert_eq!(recover_order(&f,&run)["status"],"refused");
    }

    let mut f = setup(&fixture["menu"], "GR", false);
    let (run, proof, snapshot) =
        prepare(&mut f, &arguments(fixture["cases"][0]["request"].clone()));
    let done = run_apply(&f, &run, proof, &snapshot).unwrap();
    assert_eq!(done["verification"]["order"]["kitchen_ticket"], false);
    assert_eq!(scalar::<i64>(&f, "SELECT count(*) FROM print_jobs"), 0);
    assert_eq!(expected_writes(&done["effect"]).unwrap().1, 10);
}

#[test]
fn invalid_catalogue_lines_and_terminal_refuse_with_no_writes() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let _clock = clock::freeze_deadline_clock();
    let fixture = cases();
    let f = setup(&fixture["menu"], "GR", true);
    let item = |alias: &str| {
        let items = fixture["menu"]["subcategories"].as_array().unwrap();
        items
            .iter()
            .find(|row| row["fixture_key"] == alias)
            .unwrap()["id"]
            .clone()
    };
    for (line, expected) in [
        (json!({"menu_item_id":"unknown","quantity":1}), EFFECT),
        (
            json!({"menu_item_id":item("ambiguous"),"quantity":1}),
            EFFECT,
        ),
        (
            json!({"menu_item_id":item("fraction"),"quantity":1}),
            EFFECT,
        ),
        (json!({"menu_item_id":item("hidden"),"quantity":1}), EFFECT),
        (
            json!({"menu_item_id":item("inactive"),"quantity":1}),
            EFFECT,
        ),
        (json!({"menu_item_id":item("custom"),"quantity":1}), EFFECT),
        (
            json!({"menu_item_id":item("custom"),"quantity":1,"ingredients":[{"ingredient_id":"unknown","quantity":1}]}),
            EFFECT,
        ),
        (
            json!({"menu_item_id":item("weighed"),"quantity":1}),
            UNSUPPORTED,
        ),
        (
            json!({"menu_item_id":item("manual"),"quantity":1}),
            UNSUPPORTED,
        ),
        (
            json!({"menu_item_id":item("retail"),"quantity":1}),
            UNSUPPORTED,
        ),
        (
            json!({"menu_item_id":item("service"),"quantity":1}),
            UNSUPPORTED,
        ),
        (
            json!({"menu_item_id":fixture["menu"]["combos"][0]["id"],"quantity":1}),
            UNSUPPORTED,
        ),
    ] {
        let c = command("order.create", "preview", arguments(line), 1);
        assert_eq!(rehearse(&f, &c).err().as_deref(), Some(expected));
    }
    let valid = command(
        "order.create",
        "preview",
        arguments(fixture["cases"][0]["request"].clone()),
        1,
    );
    for (update, expected) in [
        ("INSERT INTO local_settings(setting_category,setting_key,setting_value) VALUES('terminal','terminal_type','mobile_waiter') ON CONFLICT(setting_category,setting_key) DO UPDATE SET setting_value=excluded.setting_value",UNSUPPORTED),
        ("UPDATE local_settings SET setting_value='kiosk' WHERE setting_category='terminal' AND setting_key='terminal_type'",UNSUPPORTED),
        ("DELETE FROM local_settings WHERE setting_category='terminal' AND setting_key='terminal_type'; UPDATE local_settings SET setting_value='CHF' WHERE setting_category='restaurant' AND setting_key='currency'",NOT_PROVEN),
        ("UPDATE staff_shifts SET status='closed' WHERE id='cashier-shift'",NOT_PROVEN),
    ] {
        sql(&f,update);
        assert_eq!(rehearse(&f,&valid).err().as_deref(),Some(expected));
    }
}

#[test]
fn create_refuses_active_offers_closed_day_fiscal_and_existing_identity() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let _clock = clock::freeze_deadline_clock();
    let fixture = cases();
    let f = setup(&fixture["menu"], "GR", true);
    let line = &fixture["cases"][0]["request"];
    let c = command("order.create", "preview", arguments(line.clone()), 1);
    {
        let conn = f.db.state.conn.lock().unwrap();
        let offer = json!({"is_active":true,"has_time_restriction":true,
            "available_days":[0,1,2,3,4,5,6],
            "triggers":[{"trigger_type":"specific_item","item_id":line["menu_item_id"],"quantity":1}],
            "rewards":[{"reward_type":"percent_off","percent_off":10}]
        });
        conn.execute(
            "UPDATE branch_ops_cache SET payload_json=?1",
            [json!({"branch_id":BRANCH,"offers":[offer]}).to_string()],
        )
        .unwrap();
    }
    assert_eq!(rehearse(&f, &c).err().as_deref(), Some(UNSUPPORTED));
    sql(&f, "UPDATE branch_ops_cache SET payload_json=json_set(payload_json,'$.offers[0].available_days',json('[]'))");
    let preview = rehearse(&f, &c).unwrap();
    crate::fiscal::active_cache::pin_fresh_for_test(BRANCH, Some((true, Duration::ZERO)));
    assert_eq!(rehearse(&f, &c).err().as_deref(), Some(orders::FISCAL));
    crate::fiscal::active_cache::pin_fresh_for_test(BRANCH, Some((false, Duration::ZERO)));

    let verify = preview.verification(&f.scope, f.now);
    let id = verify["order"]["order_id"].as_str().unwrap();
    let conn = f.db.state.conn.lock().unwrap();
    crate::db::set_setting(&conn, "system", "last_z_report_timestamp", AT).unwrap();
    drop(conn);
    assert_eq!(
        rehearse(&f, &c).err().as_deref(),
        Some("APP_COMMAND_DENIED: z")
    );
    sql(&f,"DELETE FROM local_settings WHERE setting_category='system' AND setting_key='last_z_report_timestamp'");
    let conn = f.db.state.conn.lock().unwrap();
    conn.execute(
        "UPDATE orders SET client_request_id=?1 WHERE id='local-order'",
        [id],
    )
    .unwrap();
    drop(conn);
    assert_eq!(rehearse(&f, &c).err().as_deref(), Some(EFFECT));
}

#[test]
fn create_rolls_back_vat_fiscal_and_ticket_errors_and_counts_ten_lines() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let _clock = clock::freeze_deadline_clock();
    let fixture = cases();
    let line = &fixture["cases"][0]["request"];
    for trigger in [
        "CREATE TRIGGER probe_vat BEFORE UPDATE OF tax_amount ON orders BEGIN SELECT RAISE(ABORT,'injected VAT'); END",
        "CREATE TRIGGER probe_fiscal BEFORE INSERT ON fiscal_sequence_counters BEGIN SELECT RAISE(ABORT,'injected fiscal'); END",
        "CREATE TRIGGER probe_print BEFORE INSERT ON print_jobs BEGIN SELECT RAISE(ABORT,'injected print'); END",
    ] {
        let mut f = setup(&fixture["menu"], "GR", true);
        let (run, proof, snapshot) = prepare(&mut f,&arguments(line.clone()));
        sql(&f,trigger);
        let before = live_bytes(&f);
        assert_eq!(run_apply(&f,&run,proof,&snapshot).unwrap_err(),NOT_PROVEN);
        assert!(live_bytes(&f) == before);
        assert_eq!(recover_order(&f,&run)["status"],"refused");
    }
    let mut f = setup(&fixture["menu"], "GR", true);
    let (run, proof, snapshot) = prepare(
        &mut f,
        &json!({"order_type":"pickup","lines":vec![line.clone();10]}),
    );
    let done = run_apply(&f, &run, proof, &snapshot).unwrap();
    assert_eq!(expected_writes(&done["effect"]).unwrap().1, 11);
    assert_eq!(
        done["verification"]["order"]["lines"]
            .as_array()
            .unwrap()
            .len(),
        10
    );
}

#[test]
fn new_pickup_stops_blocking_z_after_record_or_cancel() {
    let _keys = fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let _clock = clock::freeze_deadline_clock();
    let fixture = cases();
    for name in ["payment.record", "order.cancel"] {
        let mut f = setup(&fixture["menu"], "GR", false);
        let (create, proof, snapshot) =
            prepare(&mut f, &arguments(fixture["cases"][0]["request"].clone()));
        let done = run_apply(&f, &create, proof, &snapshot).unwrap();
        let id = done["verification"]["order"]["order_id"]
            .as_str()
            .unwrap()
            .to_owned();
        f.executor.finish(&create, done, f.now).unwrap();
        let blocked = |f: &Fixture| {
            let conn = f.db.state.conn.lock().unwrap();
            crate::payment_integrity::load_branch_window_payment_blockers(
                &conn,
                BRANCH,
                "2026-12-05T08:00:00Z",
                None,
                true,
            )
            .unwrap()
            .iter()
            .any(|row| row.order_id == id)
        };
        assert!(blocked(&f));

        let args = if name == "payment.record" {
            json!({"order_id":id,"tender":"cash","amount_minor":450})
        } else {
            json!({"order_id":id})
        };
        let followup = |mode, seq, legs: Option<Value>| {
            let mut c = command(name, mode, args.clone(), seq);
            c.payload["action"]["inputs"]["step_index"] = json!(1);
            if let Some(legs) = legs {
                c.payload["action"]["inputs"]["money_legs"] = legs;
            }
            c.payload_sha256 = confirmed_hash::hash(&c.payload);
            c
        };
        let preview = followup("preview", 3, None);

        // The existing fiscal guard holds both commands until the skipped
        // submission is drained. Model that local queue state without HTTP.
        let refusal = if name == "payment.record" {
            rehearse_owner::<RecordPayment>(&f, &preview).err()
        } else {
            orders::OrderProof::read(&f.db.state.conn.lock().unwrap(), &f.scope, &preview).err()
        };
        assert_eq!(refusal.as_deref(), Some(orders::FISCAL));
        sql(
            &f,
            "DELETE FROM parity_sync_queue WHERE table_name='fiscal_submission'",
        );
        if name == "payment.record" {
            let trial = rehearse_owner::<RecordPayment>(&f, &preview).unwrap();
            let (effect, verify) = (trial.effect(), trial.verification(&f.scope, f.now));
            finish_preview(&mut f, &preview, &trial, effect.clone());
            let run = followup("run", 4, Some(effect["money_legs"].clone()));
            let mut proof = BusinessProof::<RecordPayment>::read(
                &f.db.state.conn.lock().unwrap(),
                &f.scope,
                &run,
            )
            .unwrap();
            proof.adopt_owner_preview(&effect, &verify).unwrap();
            let snapshot = run_intent(&mut f, &run, &proof);
            assert_eq!(
                run_apply(&f, &run, proof, &snapshot).unwrap()["status"],
                "done"
            );
        } else {
            let proof =
                orders::OrderProof::read(&f.db.state.conn.lock().unwrap(), &f.scope, &preview)
                    .unwrap();
            finish_preview(&mut f, &preview, &proof, proof.effect());
            let run = followup("run", 4, Some(json!([])));
            let proof =
                orders::OrderProof::read(&f.db.state.conn.lock().unwrap(), &f.scope, &run).unwrap();
            let snapshot = run_intent(&mut f, &run, &proof);
            assert_eq!(
                run_apply(&f, &run, proof, &snapshot).unwrap()["status"],
                "done"
            );
        }
        assert!(!blocked(&f));
    }
}
