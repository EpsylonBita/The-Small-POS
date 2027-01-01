use super::*;
use crate::support::app_commands::tests::{command, Fixture, AT, BRANCH, ORG, TERMINAL};
use std::{cell::Cell, sync::Mutex};

const ORDER: &str = "local-order";
const REMOTE: &str = "10000000-0000-4000-8000-000000000030";
const LINE: &str = "10000000-0000-4000-8000-000000000031";
const EXTRA: &str = "10000000-0000-4000-8000-000000000032";
const FIRST: &str = "10000000-0000-4000-8000-000000000033";
const SECOND: &str = "10000000-0000-4000-8000-000000000034";
const SHIFT: &str = "10000000-0000-4000-8000-000000000035";
const CASHIER: &str = "10000000-0000-4000-8000-000000000036";

#[derive(Clone, Copy)]
enum Patch {
    Apply,
    LoseReply,
    NeverArrived,
    Refuse,
}

struct Server {
    snapshot: Value,
    next_total: i64,
    mode: Patch,
    older: bool,
    hide_answer: bool,
    applied: Option<String>,
    patches: Vec<Value>,
}

struct Fake(Mutex<Server>);

impl Transport for Fake {
    fn request(
        &self,
        path: &str,
        method: &str,
        body: Option<Value>,
    ) -> impl Future<Output = Result<Value, AdminFetchError>> + Send {
        std::future::ready(self.reply(path, method, body))
    }
}

impl Fake {
    fn reply(
        &self,
        path: &str,
        method: &str,
        body: Option<Value>,
    ) -> Result<Value, AdminFetchError> {
        let mut server = self.0.lock().unwrap();
        match (method, path) {
            ("GET", "/api/pos/payments/manual-admission") => {
                Ok(json!({"success":true,"admission_version":1,
                "organization_id":ORG,"branch_id":BRANCH,"terminal_id":TERMINAL,"provider_connected":false}))
            }
            ("POST", CAPABILITY) => {
                let total = Cents::new(server.next_total).to_f64_dp2();
                let mut answer = server.snapshot.clone();
                answer["quote_version"] = json!(1);
                answer["quote"] = json!({"total_amount":total,"subtotal":total,"tax_amount":0,
                    "discount_amount":0,"delivery_fee":0,"tip_amount":0});
                Ok(json!({"success":true,"data":answer}))
            }
            ("PATCH", "/api/pos/orders") => {
                let body = body.unwrap();
                server.patches.push(body.clone());
                match server.mode {
                    Patch::Refuse => return Err(AdminFetchError::with_status("refused", 409)),
                    Patch::NeverArrived => return Err(AdminFetchError::statusless("answer lost")),
                    Patch::Apply | Patch::LoseReply => {}
                }
                server.applied = body["client_event_id"].as_str().map(str::to_owned);
                let data = &mut server.snapshot;
                data["order"]["version"] = json!(2);
                data["order"]["items"] = body["items"].clone();
                data["order"]["total_amount"] = body["total_amount"].clone();
                data["order"]["subtotal"] = body["subtotal"].clone();
                if let Some(total) = body.pointer("/settlement_context/next_total_cents") {
                    data["retained_paid_cents"] = total.clone();
                }
                if let Some(payments) = body
                    .pointer("/settlement_context/payments")
                    .and_then(Value::as_array)
                {
                    for payment in payments {
                        data["payments"].as_array_mut().unwrap().push(json!({
                            "id":payment["payment_id"],"order_id":REMOTE,"organization_id":ORG,"branch_id":BRANCH,
                            "amount_cents":payment["amount_cents"],"currency":"EUR","status":"completed",
                            "payment_method":payment["payment_method"],"metadata":payment["metadata"],
                            "idempotency_key":payment["idempotency_key"],"created_at":AT}));
                    }
                }
                if let Some(refunds) = body
                    .pointer("/settlement_context/refunds")
                    .and_then(Value::as_array)
                {
                    for refund in refunds {
                        let mut receipt = refund.clone();
                        receipt["id"] = refund["adjustment_id"].clone();
                        receipt["order_id"] = json!(REMOTE);
                        receipt["organization_id"] = json!(ORG);
                        receipt["branch_id"] = json!(BRANCH);
                        receipt["adjustment_type"] = json!("refund");
                        receipt["created_at"] = json!(AT);
                        data["adjustments"].as_array_mut().unwrap().push(receipt);
                    }
                }
                if matches!(server.mode, Patch::LoseReply) {
                    Err(AdminFetchError::statusless("answer lost"))
                } else {
                    Ok(json!({"success":true}))
                }
            }
            ("GET", path) if path.starts_with(CAPABILITY) => {
                let mut answer = server.snapshot.clone();
                if path.contains("edit_event_id=") {
                    if server.hide_answer {
                        return Err(AdminFetchError::statusless("offline"));
                    }
                    if !server.older {
                        answer["edit_event"] = server
                            .applied
                            .as_ref()
                            .map(|id| json!({"client_event_id":id}))
                            .unwrap_or(Value::Null);
                    }
                }
                Ok(json!({"success":true,"data":answer}))
            }
            _ => panic!("unexpected fake request {method} {path}"),
        }
    }
}

fn fixture(paid: bool, split: bool, next_total: i64, mode: Patch) -> (Fixture, Fake) {
    let f = Fixture::new();
    crate::fiscal::active_cache::pin_fresh_for_test(BRANCH, Some((false, Duration::ZERO)));
    let status = if paid { "paid" } else { "pending" };
    let items = json!([{"id":LINE,"menu_item_id":null,"quantity":1,"unit_price":8,"total_price":8,
        "name":"Private line","notes":"Private note","vat_category_code":"A",
        "customizations":{"options":[{"id":"choice","price":0}]}},
        {"id":EXTRA,"menu_item_id":null,"quantity":1,"unit_price":4,"total_price":4}]);
    let mut payments = Vec::new();
    {
        let conn = f.db.state.conn.lock().unwrap();
        conn.execute("DELETE FROM edit_settlement_attempts_v1", [])
            .unwrap();
        conn.execute(
            "UPDATE orders SET supabase_id=?1,items=?2,sync_status='synced',remote_version=1,
            order_type='pickup',subtotal=12,payment_status=?3 WHERE id=?4",
            params![REMOTE, items.to_string(), status, ORDER],
        )
        .unwrap();
        if paid {
            for (key, value) in [
                ("currency", "EUR"),
                ("store_currency_branch_id", BRANCH),
                ("store_currency_available", "true"),
                ("store_currency_source", "branch_country"),
            ] {
                crate::db::set_setting(&conn, "restaurant", key, value).unwrap();
            }
            conn.execute("INSERT INTO staff_shifts(id,staff_id,branch_id,terminal_id,role_type,status,
                currency,check_in_time,created_at,updated_at) VALUES(?1,?2,?3,?4,'cashier','active','EUR',?5,?5,?5)",
                params![SHIFT,CASHIER,BRANCH,TERMINAL,AT]).unwrap();
            conn.execute("INSERT INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,terminal_id,
                opening_amount,currency,opened_at,created_at,updated_at) VALUES('drawer',?1,?2,?3,?4,100,'EUR',?5,?5,?5)",
                params![SHIFT,CASHIER,BRANCH,TERMINAL,AT]).unwrap();
            crate::device_admission::record_card_admission(
                &conn,
                &paid_cancel::opening_scope(&f.scope),
                manual_order_cancellation::ProviderAdmission::NotConnected,
            )
            .unwrap();
            for (local, id, amount) in if split {
                vec![("a", FIRST, 400), ("b", SECOND, 800)]
            } else {
                vec![("a", FIRST, 1200)]
            } {
                conn.execute("INSERT INTO order_payments(id,order_id,remote_payment_id,method,amount,amount_cents,
                    currency,status,payment_origin,sync_state,sync_status,created_at,updated_at)
                    VALUES(?1,?2,?3,'cash',?4,?5,'EUR','completed','manual','applied','synced',?6,?6)",
                    params![local,ORDER,id,Cents::new(amount).to_f64_dp2(),amount,AT]).unwrap();
                payments.push(json!({"id":id,"order_id":REMOTE,"organization_id":ORG,"branch_id":BRANCH,
                    "amount_cents":amount,"currency":"EUR","payment_method":"cash","status":"completed",
                    "metadata":{"payment_origin":"manual"}}));
            }
        }
    }
    let snapshot = json!({"settlement_version":1,"max_lines":50,"method_policy":{"cash":true,"card":true},
        "order":{"id":REMOTE,"organization_id":ORG,"branch_id":BRANCH,"status":"completed","order_type":"pickup",
            "payment_status":status,"version":1,"total_amount":12,"subtotal":12,"currency":"EUR","items":items},
        "payments":payments,"adjustments":[],"retained_paid_cents":if paid {1200} else {0}});
    (
        f,
        Fake(Mutex::new(Server {
            snapshot,
            next_total,
            mode,
            older: false,
            hide_answer: false,
            applied: None,
            patches: Vec::new(),
        })),
    )
}

fn correction(tender: Option<&str>, line: &str, quantity: i64) -> Command {
    let mut args = json!({"order_id":REMOTE,"lines":[{"line_ref":line,"quantity":quantity}]});
    if let Some(tender) = tender {
        args["tender"] = json!(tender);
    }
    command("order.correct", "preview", args, 1)
}
fn bytes(f: &Fixture) -> (Vec<u8>, Vec<u8>) {
    let path = &f.db.state.db_path;
    (
        std::fs::read(path).unwrap(),
        std::fs::read(format!("{}-wal", path.display())).unwrap_or_default(),
    )
}
fn write(f: &Fixture, sql: &str) {
    f.db.state.conn.lock().unwrap().execute_batch(sql).unwrap();
}
fn read_i64(f: &Fixture, sql: &str) -> i64 {
    f.db.state
        .conn
        .lock()
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}
async fn quote(f: &Fixture, c: &Command, transport: &Fake) -> Result<Proof, String> {
    prepare(&f.db.state, &f.scope, c, transport, || Ok(())).await
}
fn run(c: &Command, proof: &Proof, cap: u64) -> Command {
    let mut run = command("order.correct", "run", input(c)["args"].clone(), 2);
    run.payload["action"]["inputs"]["money_legs"] = proof.effect["money_legs"].clone();
    run.payload["rows_cap"] = json!(cap);
    run.payload_sha256 = confirmed_hash::hash(&run.payload);
    super::super::validate(&run, None).unwrap();
    run
}
async fn apply(f: &Fixture, c: &Command, proof: &Proof, transport: &Fake) -> Resolution {
    submit(
        &f.db.state,
        &f.scope,
        c,
        proof,
        Instant::now() + Duration::from_secs(10),
        || Ok(()),
        transport,
    )
    .await
    .unwrap()
}
fn assert_released(f: &Fixture) {
    let conn = f.db.state.conn.lock().unwrap();
    assert!(edits::pending_financial_edits(&conn, BRANCH)
        .unwrap()
        .is_empty());
    assert!(edits::pending_financial_events(&conn, ORDER)
        .unwrap()
        .is_empty());
    edits::require_original_financial_attempt(&conn, ORDER, None).unwrap();
}

#[test]
fn event_matches_android_vector() {
    assert_eq!(
        event_id(&correction(None, LINE, 2)),
        "cd6807d1-5db7-8c1e-a066-6bb878af89f7"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn unpaid_and_paid_corrections_keep_exact_effect_and_custody_after_sync_stamps() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    for (tender, line, quantity, total, split, rows) in [
        (None, LINE, 2, 2000, false, 1),
        (None, EXTRA, 0, 800, false, 1),
        (Some("cash"), LINE, 2, 2000, false, 2),
        (Some("card"), LINE, 2, 2000, false, 2),
        (Some("cash"), EXTRA, 0, 800, false, 2),
        (Some("card"), LINE, 0, 400, true, 3),
    ] {
        let (f, server) = fixture(tender.is_some(), split, total, Patch::Apply);
        let preview = correction(tender, line, quantity);
        let before = bytes(&f);
        let first = quote(&f, &preview, &server).await.unwrap();
        assert_eq!(bytes(&f), before);
        assert_eq!(
            super::super::expected_writes(&first.effect).unwrap().1,
            rows
        );
        let c = run(&preview, &first, rows);
        write(&f,"UPDATE orders SET updated_at='stamp',last_synced_at='stamp';
            UPDATE order_payments SET updated_at='stamp',sync_status='synced';
            UPDATE staff_shifts SET total_cash_sales=40,updated_at='stamp';
            UPDATE cash_drawer_sessions SET total_cash_sales=40,total_cash_sales_cents=4000,updated_at='stamp';");
        if tender.is_some() {
            write(&f,&format!("INSERT INTO orders(id,organization_id,branch_id,terminal_id,status,order_type,
                payment_status,total_amount,currency,created_at,updated_at)
                VALUES('other-sale','{ORG}','{BRANCH}','{TERMINAL}','completed','pickup','paid',40,'EUR','{AT}','{AT}');
                INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,staff_shift_id,payment_origin,
                created_at,updated_at)
                VALUES('other-sale-money','other-sale','cash',40,4000,'EUR','completed','{SHIFT}','manual','{AT}','{AT}');"));
        }
        let current = quote(&f, &c, &server).await.unwrap();
        assert_eq!(current.digest, first.digest);
        assert_eq!(current.effect, first.effect);
        assert_eq!(apply(&f, &c, &current, &server).await, Resolution::Applied);
        assert_eq!(read_i64(&f,"SELECT CAST(ROUND(total_amount*100) AS INTEGER) FROM orders WHERE id='local-order'"),total);
        assert_eq!(read_i64(&f,"SELECT count(*) FROM recovery_action_log WHERE action_id='support.order.correct'
            AND actor_staff_id IS NULL AND json_extract(payload_json,'$.approval_id') LIKE 'support:%'"),1);
        assert_eq!(read_i64(&f,"SELECT COUNT(*) FROM parity_sync_queue WHERE table_name IN ('orders','payments','payment_adjustments')"),0);
        assert_released(&f);
        let server = server.0.lock().unwrap();
        assert_eq!(server.patches.len(), 1);
        let body = &server.patches[0];
        assert_eq!(
            body["items"].as_array().unwrap().len(),
            if quantity == 0 { 1 } else { 2 }
        );
        if let Some(line) = body["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["id"] == LINE)
        {
            assert_eq!(line["notes"], "Private note");
            assert_eq!(line["customizations"]["options"][0]["id"], "choice");
        }
        if tender.is_none() {
            assert!(body.get("settlement_context").is_none());
            assert!(first.effect["money_legs"].as_array().unwrap().is_empty());
        } else if total > 1200 {
            let payment = &body["settlement_context"]["payments"][0];
            assert_eq!(payment["metadata"]["staff_id"], CASHIER);
            assert_eq!(payment["metadata"]["staff_shift_id"], SHIFT);
            assert!(payment["metadata"]["actor_staff_id"].is_null());
            assert_eq!(first.effect["money_legs"][0]["amount_minor"], 800);
            assert_eq!(
                read_i64(
                    &f,
                    "SELECT COUNT(*) FROM order_payments WHERE order_id='local-order' AND staff_shift_id IS NOT NULL"
                ),
                1
            );
        } else {
            let refunds = body["settlement_context"]["refunds"].as_array().unwrap();
            assert_eq!(refunds.len(), if split { 2 } else { 1 });
            assert!(refunds.iter().all(|r| r["staff_id"].is_null()
                && r["actor_staff_id"].is_null()
                && r["staff_shift_id"] == SHIFT
                && r["reason"] == c.payload["reason"]));
            assert_eq!(first.effect["money_legs"][0]["payment_ref"], "a");
            assert_eq!(
                read_i64(
                    &f,
                    "SELECT COUNT(*) FROM payment_adjustments WHERE staff_id IS NULL
                AND staff_shift_id IS NOT NULL AND sync_state='applied'"
                ),
                if split { 2 } else { 1 }
            );
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn late_support_receipt_recounts_without_changing_the_count() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    for (total, line, quantity, expected) in [(2000, LINE, 2, 10800), (800, EXTRA, 0, 9600)] {
        let (f, server) = fixture(true, false, total, Patch::LoseReply);
        let preview = correction(Some("cash"), line, quantity);
        let plan = quote(&f, &preview, &server).await.unwrap();
        let command = run(&preview, &plan, 2);
        server.0.lock().unwrap().hide_answer = true;
        assert_eq!(
            apply(&f, &command, &plan, &server).await,
            Resolution::Unknown
        );
        write(&f,&format!("UPDATE staff_shifts SET status='closed', check_out_time='2026-12-05T13:00:00Z',
            opening_cash_amount=100, opening_cash_amount_cents=10000,
            closing_cash_amount=100, closing_cash_amount_cents=10000 WHERE id='{SHIFT}';
            UPDATE cash_drawer_sessions SET closed_at='2026-12-05T13:00:00Z', closing_amount=100,
            closing_amount_cents=10000, expected_amount_cents=10000, variance_amount_cents=0 WHERE id='drawer';"));
        server.0.lock().unwrap().hide_answer = false;
        let event = event_id(&command);
        let saved = observe(&f.db.state, &f.scope, ORDER, &event)
            .unwrap()
            .unwrap();
        let sent = saved.receipt["sent_at"].as_i64().unwrap();
        assert_eq!(
            settle(
                &f.db.state,
                &f.scope,
                ORDER,
                &event,
                &server,
                sent + LATE_MS
            )
            .await
            .unwrap(),
            Resolution::Applied
        );
        assert_eq!(
            read_i64(
                &f,
                "SELECT expected_amount_cents FROM cash_drawer_sessions WHERE id='drawer'"
            ),
            expected
        );
        assert_eq!(
            read_i64(
                &f,
                "SELECT variance_amount_cents FROM cash_drawer_sessions WHERE id='drawer'"
            ),
            10000 - expected
        );
        assert_eq!(
            read_i64(
                &f,
                "SELECT closing_amount_cents FROM cash_drawer_sessions WHERE id='drawer'"
            ),
            10000
        );
        // Only the extra collection is attributed to this cashier in the fixture.
        assert_eq!(
            read_i64(
                &f,
                "SELECT total_sales_amount_cents FROM staff_shifts WHERE role_type='cashier'"
            ),
            if total == 2000 { total } else { 0 }
        );
        assert_eq!(server.0.lock().unwrap().patches.len(), 1);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn unapplied_and_uncertain_edit_recovery_never_replays_the_patch() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    for (paid, mode, older, wanted) in [
        (false, Patch::LoseReply, false, Resolution::Applied),
        (true, Patch::LoseReply, false, Resolution::Applied),
        (true, Patch::Refuse, false, Resolution::Refused),
        (false, Patch::NeverArrived, false, Resolution::Refused),
        (false, Patch::NeverArrived, true, Resolution::Unknown),
    ] {
        let (f, server) = fixture(paid, false, 2000, mode);
        let preview = correction(paid.then_some("cash"), LINE, 2);
        let plan = quote(&f, &preview, &server).await.unwrap();
        let c = run(&preview, &plan, 2);
        {
            let mut state = server.0.lock().unwrap();
            state.older = older;
            state.hide_answer = !matches!(mode, Patch::Refuse);
        }
        let observed = apply(&f, &c, &plan, &server).await;
        let event = event_id(&c);
        if matches!(mode, Patch::Refuse) {
            assert_eq!(observed, Resolution::Refused);
        } else {
            assert_eq!(observed, Resolution::Unknown);
            let conn = f.db.state.conn.lock().unwrap();
            assert_eq!(
                edits::pending_financial_edits(&conn, BRANCH).unwrap(),
                vec![ORDER.to_owned()]
            );
            assert!(!edits::proven_not_applied(&conn, ORDER, &event).unwrap());
            drop(conn);
            server.0.lock().unwrap().hide_answer = false;
            let saved = observe(&f.db.state, &f.scope, ORDER, &event)
                .unwrap()
                .unwrap();
            let sent = saved.receipt["sent_at"].as_i64().unwrap();
            if matches!(mode, Patch::NeverArrived) {
                assert_eq!(
                    settle(
                        &f.db.state,
                        &f.scope,
                        ORDER,
                        &event,
                        &server,
                        sent + LATE_MS - 1
                    )
                    .await
                    .unwrap(),
                    Resolution::Unknown
                );
            }
            assert_eq!(
                settle(
                    &f.db.state,
                    &f.scope,
                    ORDER,
                    &event,
                    &server,
                    sent + LATE_MS
                )
                .await
                .unwrap(),
                wanted
            );
        }
        if wanted != Resolution::Unknown {
            assert_released(&f);
        }
        let intent = json!({"scope":scope_json(&f.scope),"event_id":event,"order_id":ORDER,
            "payment_state":plan.state,"proof_sha256":plan.digest,"effect":plan.effect,
            "snapshot_id":"10000000-0000-4000-8000-000000000037"});
        let recovered = recover(&f.db.state.db_path, &c, &intent, 0).unwrap();
        assert_eq!(
            recovered["status"],
            match wanted {
                Resolution::Applied => "done",
                Resolution::Refused => "refused",
                Resolution::Unknown => "unknown",
            }
        );
        crate::support::tools::desktop_output_contract_tests::app_command_result(&recovered);
        assert_eq!(server.0.lock().unwrap().patches.len(), 1);
        let entry = observe(&f.db.state, &f.scope, ORDER, &event)
            .unwrap()
            .unwrap();
        assert_eq!(
            entry.state,
            match wanted {
                Resolution::Applied => "applied",
                Resolution::Refused => "reconciled",
                Resolution::Unknown => "prepared",
            }
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn staff_preempts_after_preparation_and_the_never_sent_journal_is_closed() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let (f, server) = fixture(false, false, 2000, Patch::Apply);
    let preview = correction(None, LINE, 2);
    let plan = quote(&f, &preview, &server).await.unwrap();
    let c = run(&preview, &plan, 1);
    let checks = Cell::new(0);
    let check = || {
        let calls = checks.get() + 1;
        checks.set(calls);
        if calls >= 4 {
            Err(BUSY.into())
        } else {
            Ok(())
        }
    };
    assert_eq!(
        submit(
            &f.db.state,
            &f.scope,
            &c,
            &plan,
            Instant::now() + Duration::from_secs(10),
            check,
            &server
        )
        .await
        .unwrap_err(),
        BUSY
    );
    assert!(server.0.lock().unwrap().patches.is_empty());
    assert_released(&f);
    let saved = observe(&f.db.state, &f.scope, ORDER, &event_id(&c))
        .unwrap()
        .unwrap();
    assert_eq!(saved.receipt["resolution"], "support_not_applied");
    assert!(saved.receipt["sent_at"].is_null());
}

#[tokio::test(flavor = "current_thread")]
async fn refusals_and_a_changed_quote_have_no_business_writes_or_patch() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    for (mutation, expected) in [
        (
            "UPDATE orders SET remote_version=2 WHERE id='local-order'",
            NOT_PROVEN,
        ),
        (
            "UPDATE orders SET sync_status='pending' WHERE id='local-order'",
            NOT_PROVEN,
        ),
        (
            "UPDATE orders SET supabase_id=NULL WHERE id='local-order'",
            NOT_PROVEN,
        ),
        (
            "UPDATE orders SET table_id='table' WHERE id='local-order'",
            APPROVER,
        ),
        (
            "UPDATE orders SET payment_status='refunded' WHERE id='local-order'",
            orders::PAID,
        ),
        (
            "UPDATE orders SET ghost_source='customer-web' WHERE id='local-order'",
            orders::LIVE_PLUGIN,
        ),
    ] {
        let (f, server) = fixture(false, false, 2000, Patch::Apply);
        write(&f, mutation);
        let before = bytes(&f);
        let refusal = quote(&f, &correction(None, LINE, 2), &server)
            .await
            .err()
            .unwrap();
        assert_eq!(refusal, expected);
        assert_eq!(before, bytes(&f));
        assert!(server.0.lock().unwrap().patches.is_empty());
    }
    let (f, server) = fixture(false, false, 2000, Patch::Apply);
    for c in [
        correction(None, FIRST, 2),
        correction(None, LINE, 1),
        correction(Some("cash"), LINE, 2),
    ] {
        let before = bytes(&f);
        assert_eq!(quote(&f, &c, &server).await.err().unwrap(), EFFECT);
        assert_eq!(before, bytes(&f));
    }
    let c = correction(None, LINE, 2);
    let preview = quote(&f, &c, &server).await.unwrap();
    let c = run(&c, &preview, 1);
    let before = bytes(&f);
    server.0.lock().unwrap().next_total = 2100;
    let next = quote(&f, &c, &server).await.unwrap();
    let approved = json!({"order_id":ORDER,"proof_sha256":preview.digest,
        "payment_state":preview.state,"effect":preview.effect});
    assert_eq!(require_approved(&next, &approved).unwrap_err(), EFFECT);
    assert_eq!(before, bytes(&f));
    assert!(server.0.lock().unwrap().patches.is_empty());
}

async fn assert_preview_refused(f: &Fixture, server: &Fake, c: &Command, expected: &str) {
    let before = bytes(f);
    assert_eq!(
        quote(f, c, server).await.err().expect("preview refusal"),
        expected
    );
    assert_eq!(bytes(f), before);
    assert!(server.0.lock().unwrap().patches.is_empty());
}

#[cfg(test)]
#[tokio::test(flavor = "current_thread")]
async fn correction_guards_refuse_z_fiscal_queued_held_table_history_and_wrong_scope() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let c = correction(None, LINE, 2);
    for (sql,expected) in [
        ("UPDATE orders SET organization_id='other' WHERE id='local-order'".to_owned(),NOT_PROVEN),
        ("UPDATE orders SET plugin='wolt' WHERE id='local-order'".to_owned(),orders::LIVE_PLUGIN),
        ("UPDATE orders SET status='cancelled' WHERE id='local-order'".to_owned(),orders::PAID),
        ("UPDATE orders SET status='archived' WHERE id='local-order'".to_owned(),NOT_PROVEN),
        ("UPDATE orders SET receipt_number='fiscal-number' WHERE id='local-order'".to_owned(),orders::FISCAL),
        ("INSERT INTO sync_queue(entity_type,entity_id,operation,payload,idempotency_key) VALUES
            ('orders','local-order','UPDATE','{}','queue')".to_owned(),NOT_PROVEN),
        (format!("INSERT INTO edit_settlement_attempts_v1(
            organization_id,branch_id,terminal_id,order_id,client_event_id,request_json,state,created_at)
            VALUES('{ORG}','{BRANCH}','{TERMINAL}','local-order','held','{{}}','prepared','{AT}')"),NOT_PROVEN),
        (format!("CREATE TABLE IF NOT EXISTS table_order_history_v1(organization_id TEXT,
            branch_id TEXT,owner_terminal_id TEXT,order_id TEXT);
            INSERT INTO table_order_history_v1(organization_id,branch_id,owner_terminal_id,order_id)
            VALUES('{ORG}','{BRANCH}','{TERMINAL}','{REMOTE}')"),APPROVER),
    ] {
        let (f,server) = fixture(false,false,2000,Patch::Apply);
        write(&f,&sql);
        assert_preview_refused(&f,&server,&c,expected).await;
    }
    let (f, server) = fixture(false, false, 2000, Patch::Apply);
    crate::fiscal::active_cache::pin_fresh_for_test(BRANCH, Some((true, Duration::ZERO)));
    assert_preview_refused(&f, &server, &c, orders::FISCAL).await;
    crate::fiscal::active_cache::pin_fresh_for_test(BRANCH, Some((false, Duration::ZERO)));
    {
        let conn = f.db.state.conn.lock().unwrap();
        crate::db::set_setting(&conn, "system", "last_z_report_timestamp", AT).unwrap();
    }
    assert_preview_refused(&f, &server, &c, "APP_COMMAND_DENIED: z").await;
}

#[tokio::test(flavor = "current_thread")]
async fn correction_refuses_inexact_money_and_cash_without_the_cashier_drawer() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let (f, server) = fixture(true, false, 1200, Patch::Apply);
    assert_preview_refused(&f, &server, &correction(Some("cash"), LINE, 2), EFFECT).await;
    assert_preview_refused(&f, &server, &correction(None, LINE, 2), orders::PAID).await;
    server.0.lock().unwrap().next_total = 800;
    write(
        &f,
        &format!(
            "INSERT INTO staff_shifts(id,staff_id,branch_id,terminal_id,role_type,status,currency,check_in_time,created_at,updated_at)
        VALUES('driver-shift','driver','{BRANCH}','{TERMINAL}','driver','active','EUR','{AT}','{AT}','{AT}');
        INSERT INTO driver_earnings(id,driver_id,staff_shift_id,order_id,branch_id,payment_method,
        total_earning,settled,is_transferred,created_at,updated_at)
        VALUES('earning','driver','driver-shift','{ORDER}','{BRANCH}','cash',0,0,0,'{AT}','{AT}')"
        ),
    );
    assert_preview_refused(&f, &server, &correction(Some("cash"), EXTRA, 0), APPROVER).await;
    write(&f, "DELETE FROM driver_earnings");
    server.0.lock().unwrap().next_total = 2000;
    let mut low_cap = correction(Some("cash"), LINE, 2);
    low_cap.payload["rows_cap"] = json!(1);
    assert_preview_refused(&f, &server, &low_cap, EFFECT).await;
    {
        let conn = f.db.state.conn.lock().unwrap();
        crate::device_admission::record_card_admission(
            &conn,
            &paid_cancel::opening_scope(&f.scope),
            manual_order_cancellation::ProviderAdmission::Connected,
        )
        .unwrap();
    }
    assert_preview_refused(
        &f,
        &server,
        &correction(Some("card"), LINE, 2),
        PAYMENT_PLUGIN,
    )
    .await;
    write(&f, "UPDATE cash_drawer_sessions SET closed_at='now'");
    assert_preview_refused(&f, &server, &correction(Some("cash"), LINE, 2), APPROVER).await;
    write(&f,"UPDATE cash_drawer_sessions SET closed_at=NULL; UPDATE order_payments SET amount_cents=900,amount=9;");
    assert_preview_refused(&f, &server, &correction(Some("cash"), LINE, 2), NOT_PROVEN).await;
    {
        let mut server = server.0.lock().unwrap();
        server.snapshot["retained_paid_cents"] = json!(900);
        server.snapshot["payments"][0]["amount_cents"] = json!(900);
    }
    assert_preview_refused(
        &f,
        &server,
        &correction(Some("cash"), LINE, 2),
        orders::PAID,
    )
    .await;
    write(&f, "DELETE FROM order_payments");
    {
        let mut server = server.0.lock().unwrap();
        server.snapshot["retained_paid_cents"] = json!(0);
        server.snapshot["payments"] = json!([]);
    }
    assert_preview_refused(
        &f,
        &server,
        &correction(Some("cash"), LINE, 2),
        orders::PAID,
    )
    .await;
    let (f, server) = fixture(false, false, 0, Patch::Apply);
    let mut empty = correction(None, LINE, 0);
    empty.payload["action"]["inputs"]["args"]["lines"]
        .as_array_mut()
        .unwrap()
        .push(json!({"line_ref":EXTRA,"quantity":0}));
    assert_preview_refused(&f, &server, &empty, EFFECT).await;
}
