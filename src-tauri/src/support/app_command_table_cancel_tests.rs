use super::*;
use crate::support::app_commands::tests::{command, Fixture, AT, BRANCH, ORG, TERMINAL};

const ORDER: &str = "local-order";
const REMOTE: &str = "10000000-0000-4000-8000-000000000030";
const SESSION: &str = "10000000-0000-4000-8000-000000000031";
const TABLE_A: &str = "10000000-0000-4000-8000-000000000032";
const TABLE_B: &str = "10000000-0000-4000-8000-000000000033";
const OWNER: &str = "10000000-0000-4000-8000-000000000034";
const SHIFT: &str = "10000000-0000-4000-8000-000000000035";
const CASHIER: &str = "10000000-0000-4000-8000-000000000036";
const DRAWER: &str = "10000000-0000-4000-8000-000000000037";
const WAITER: &str = "10000000-0000-4000-8000-000000000038";
const WAITER_SHIFT: &str = "10000000-0000-4000-8000-000000000039";
const CLOSED_CHECK: &str = "10000000-0000-4000-8000-000000000042";
const CLOSED_TABLE: &str = "10000000-0000-4000-8000-000000000043";
const PAYMENT_A: &str = "10000000-0000-4000-8000-000000000040";
const PAYMENT_B: &str = "10000000-0000-4000-8000-000000000041";

#[derive(Clone, Copy)]
enum Behavior {
    Commit,
    LoseAnswer,
    NeverArrive,
    Refuse,
}

struct Server {
    snapshot: Value,
    behavior: Behavior,
    older: bool,
    hide_receipt: bool,
    command: String,
    approved_legs: Value,
    receipt: Option<Value>,
    patches: usize,
}

struct Fake(Mutex<Server>);
impl Transport for Fake {
    fn request(
        &self,
        path: &str,
        method: &'static str,
        body: Option<Value>,
    ) -> impl Future<Output = Result<Value, AdminFetchError>> + Send {
        std::future::ready(self.reply(path, method, body))
    }
}

fn session(order: &Value, check: &Value, status: &str) -> Value {
    let tables = if check["id"] == SESSION {
        json!([{"table_id":TABLE_A},{"table_id":TABLE_B}])
    } else {
        json!([{"table_id":check["primary_table_id"],"released_at":AT}])
    };
    json!({"id":check["id"],"organization_id":ORG,"branch_id":BRANCH,"active_order_id":REMOTE,
        "snapshot_revision":if status=="cancelled" {2} else {1},"status":status,
        "order":order,"items":[],"payments":[],"balance":{"order_total":12,"paid_total":0,
        "outstanding_balance":12,"tip_total":0},"tables":tables})
}

impl Fake {
    fn reply(
        &self,
        path: &str,
        method: &str,
        body: Option<Value>,
    ) -> Result<Value, AdminFetchError> {
        let mut server = self.0.lock().unwrap();
        if method == "GET" && path == CASH_RETURNS {
            return Ok(json!({"success":true,"data":{"staff_cash_return_version":1,
                "table_manual_refund_version":1,"support_table_cancel_version":if server.older {0} else {1}}}));
        }
        if method == "GET" && path == format!("{CASH_RETURNS}?order_id={REMOTE}") {
            return Ok(json!({"success":true,"data":server.snapshot}));
        }
        if method == "GET" && path == "/api/pos/payments/manual-admission" {
            return Ok(
                json!({"success":true,"admission_version":1,"organization_id":ORG,
                "branch_id":BRANCH,"terminal_id":TERMINAL,"provider_connected":false}),
            );
        }
        let checks = server.snapshot["table_sessions"]
            .as_array()
            .unwrap()
            .clone();
        if let Some(check) = checks
            .iter()
            .find(|check| method == "GET" && path == session_path(check["id"].as_str().unwrap()))
        {
            return Ok(
                json!({"success":true,"session":session(&server.snapshot["order"],
                check,check["status"].as_str().unwrap())}),
            );
        }
        if method == "GET"
            && path
                == format!(
                    "{}/operations/{}?expected_action={ACTION}&support_command_id={}",
                    session_path(SESSION),
                    server.command,
                    server.command
                )
        {
            if server.hide_receipt {
                return Err(AdminFetchError::statusless("offline"));
            }
            return Ok(server
                .receipt
                .clone()
                .unwrap_or_else(|| json!({"success":true,"committed":false})));
        }
        assert_eq!((method, path), ("PATCH", session_path(SESSION).as_str()));
        server.patches += 1;
        assert_eq!(server.patches, 1);
        let body = body.unwrap();
        assert_eq!(body["client_event_id"], server.command);
        assert_eq!(body["support_command_id"], server.command);
        assert_eq!(body["action"], ACTION);
        assert_eq!(body["release_status"], "available");
        assert!(body.get("approved_staff_id").is_none());
        assert!(body.get("approval_token").is_none());
        let reason = &body["cancellation_reason"];
        assert!(reason.as_str().unwrap().starts_with("support:"));
        let refund = &body["manual_refund"];
        let mut adjustments = Vec::new();
        let mut returns = Vec::new();
        let mut legs = Vec::new();
        let mut payments = server.snapshot["payments"].as_array().unwrap().clone();
        for row in refund["refunds"].as_array().into_iter().flatten() {
            let payment = row["payment_id"].as_str().unwrap();
            let recorded = payments.iter_mut().find(|p| p["id"] == payment).unwrap();
            assert_eq!(recorded["amount_cents"], row["amount_cents"]);
            recorded["status"] = json!("refunded");
            legs.push(json!({"leg_id":format!("refund:{payment}"),"direction":"refund",
                "payment_ref":payment,"amount_minor":row["amount_cents"],"currency":refund["currency"],
                "tender_from":refund["refund_method"]}));
            adjustments.push(
                json!({"id":row["adjustment_id"],"payment_id":payment,"order_id":REMOTE,
                "organization_id":ORG,"branch_id":BRANCH,"adjustment_type":"refund",
                "refund_method":refund["refund_method"],"cash_handler":"cashier_drawer",
                "staff_shift_id":refund["cashier_shift_id"],"staff_id":null,"reason":reason,
                "amount_cents":row["amount_cents"],"idempotency_key":row["idempotency_key"]}),
            );
            if let Some(handback) = row.get("staff_cash_return") {
                let mut handback = handback.clone();
                handback["payment_id"] = json!(payment);
                returns.push(handback);
            }
        }
        returns.extend(
            body["staff_cash_returns"]
                .as_array()
                .into_iter()
                .flatten()
                .cloned(),
        );
        for handback in &mut returns {
            let payment = handback["payment_id"].as_str().unwrap();
            legs.push(
                json!({"leg_id":format!("move:{payment}"),"direction":"move",
                "payment_ref":payment,"amount_minor":handback["amount_cents"],
                "currency":handback["currency"],"tender_from":"staff_cash","tender_to":"cash"}),
            );
            handback["order_id"] = json!(REMOTE);
            handback["organization_id"] = json!(ORG);
            handback["branch_id"] = json!(BRANCH);
            handback["actor_staff_id"] = Value::Null;
            handback["reason"] = reason.clone();
        }
        assert_eq!(
            super::super::canonical_set(&json!(legs), "leg_id"),
            super::super::canonical_set(&server.approved_legs, "leg_id")
        );
        match server.behavior {
            Behavior::NeverArrive => return Err(AdminFetchError::statusless("offline")),
            Behavior::Refuse => {
                return Err(AdminFetchError::from_http_response_for_test(
                    403,
                    r#"{"success":false,"error":"Refused","code":"TABLE_CANCEL_APPROVAL_REQUIRED"}"#,
                ))
            }
            Behavior::Commit | Behavior::LoseAnswer => {}
        }
        let mut order = server.snapshot["order"].clone();
        order["status"] = json!("cancelled");
        order["version"] = json!(2);
        order["table_id"] = Value::Null;
        let tables = [TABLE_A, TABLE_B].map(|id| {
            json!({"id":id,"organization_id":ORG,"branch_id":BRANCH,
            "status":"available","updated_at":AT})
        });
        let affected = checks
            .iter()
            .map(|check| check["id"].clone())
            .collect::<Vec<_>>();
        let cancelled = checks
            .iter()
            .map(|check| session(&order, check, "cancelled"))
            .collect::<Vec<_>>();
        let mut workflow =
            json!({"affected_session_ids":affected,"affected_table_ids":[TABLE_A,TABLE_B]});
        if !adjustments.is_empty() || !returns.is_empty() {
            if matches!(server.behavior, Behavior::LoseAnswer) {
                server.snapshot["order"] = order.clone();
                server.snapshot["payments"] = json!(payments);
                server.snapshot["adjustments"] = json!(adjustments);
                server.snapshot["staff_cash_returns"] = json!(returns);
            } else {
                workflow["manual_cancellation"] = json!({"payments":payments,
                    "payment_adjustments":adjustments,"staff_cash_returns":returns});
            }
        }

        server.receipt = Some(json!({"success":true,"committed":true,
            "event":{"action":ACTION,"client_event_id":server.command,"support_command_id":server.command,
                "session_id":SESSION,"order_id":REMOTE},"workflow":workflow,
            "cafe_lan_snapshot":{"orders":[order],"sessions":cancelled,
                "tables":tables,"payments":payments}}));
        if matches!(server.behavior, Behavior::LoseAnswer) {
            Err(AdminFetchError::statusless("answer lost"))
        } else {
            Ok(json!({"success":true}))
        }
    }
}

fn fixture(tenders: &[&str], waiter: bool, behavior: Behavior) -> (Fixture, Fake) {
    let f = Fixture::new();
    crate::fiscal::active_cache::pin_fresh_for_test(BRANCH, Some((false, Duration::ZERO)));
    let label = if tenders.is_empty() {
        "pending"
    } else {
        "paid"
    };
    let mut payments = Vec::new();
    {
        let conn = f.db.state.conn.lock().unwrap();
        conn.execute("DELETE FROM edit_settlement_attempts_v1", [])
            .unwrap();
        for (key, value) in [
            ("owner_terminal_db_id", OWNER),
            ("owner_terminal_id", OWNER),
            ("source_terminal_db_id", OWNER),
            ("source_terminal_id", TERMINAL),
            ("pos_operating_mode", "main_isolated"),
            ("terminal_type", "main"),
        ] {
            crate::db::set_setting(&conn, "terminal", key, value).unwrap();
        }
        for (key, value) in [
            ("currency", "EUR"),
            ("store_currency_branch_id", BRANCH),
            ("store_currency_available", "true"),
            ("store_currency_source", "branch_country"),
        ] {
            crate::db::set_setting(&conn, "restaurant", key, value).unwrap();
        }
        conn.execute(
            "UPDATE orders SET supabase_id=?1,table_session_id=?2,table_id=?3,
            owner_terminal_id=?4,order_type='dine-in',sync_status='synced',
            remote_version=1,subtotal=12,payment_status=?5 WHERE id=?6",
            params![REMOTE, SESSION, TABLE_A, OWNER, label, ORDER],
        )
        .unwrap();
        if !tenders.is_empty() {
            conn.execute(
                "INSERT INTO staff_shifts(id,staff_id,branch_id,terminal_id,role_type,
                status,currency,check_in_time,created_at,updated_at)
                VALUES(?1,?2,?3,?4,'cashier','active','EUR',?5,?5,?5)",
                params![SHIFT, CASHIER, BRANCH, TERMINAL, AT],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cash_drawer_sessions(id,staff_shift_id,cashier_id,branch_id,
                terminal_id,opening_amount,currency,opened_at,created_at,updated_at)
                VALUES(?1,?2,?3,?4,?5,100,'EUR',?6,?6,?6)",
                params![DRAWER, SHIFT, CASHIER, BRANCH, TERMINAL, AT],
            )
            .unwrap();
            crate::device_admission::record_card_admission(
                &conn,
                &paid_cancel::opening_scope(&f.scope),
                ProviderAdmission::NotConnected,
            )
            .unwrap();
        }
        if waiter {
            conn.execute(
                "INSERT INTO staff_shifts(id,staff_id,branch_id,terminal_id,role_type,
                status,currency,check_in_time,created_at,updated_at)
                VALUES(?1,?2,?3,?4,'server','active','EUR',?5,?5,?5)",
                params![WAITER_SHIFT, WAITER, BRANCH, TERMINAL, AT],
            )
            .unwrap();
        }
        for (index, tender) in tenders.iter().enumerate() {
            let remote = [PAYMENT_A, PAYMENT_B][index];
            let amount = 1200 / tenders.len() as i64;
            let major = amount as f64 / 100.0;
            let staff = waiter.then_some(WAITER);
            let shift = waiter.then_some(WAITER_SHIFT);
            conn.execute("INSERT INTO order_payments(id,order_id,remote_payment_id,method,amount,
                amount_cents,currency,status,payment_origin,sync_state,sync_status,created_at,
                updated_at,staff_id,staff_shift_id,table_session_id)
                VALUES(?1,?2,?3,?4,?5,?6,'EUR','completed','manual','applied','synced',?7,?7,?8,?9,?10)",
                params![format!("receipt-{index}"),ORDER,remote,tender,major,amount,AT,staff,shift,SESSION]).unwrap();
            payments.push(json!({"id":remote,"order_id":REMOTE,"organization_id":ORG,"branch_id":BRANCH,
                "payment_method":tender,"amount":major,"amount_cents":amount,"currency":"EUR","status":"completed",
                "staff_id":staff,"staff_shift_id":shift,"table_session_id":SESSION,"metadata":{"payment_origin":"manual"},
                "created_at":AT,"updated_at":AT}));
        }
    }
    let order = json!({"id":REMOTE,"organization_id":ORG,"branch_id":BRANCH,"owner_terminal_id":OWNER,
        "source_terminal_id":OWNER,"terminal_id":OWNER,"version":1,"order_number":"ORD-00008",
        "status":"completed","order_type":"dine-in","payment_status":label,
        "total_amount":12,"subtotal":12,"tax_amount":0,"currency":"EUR","table_id":TABLE_A,
        "table_session_id":SESSION,"created_at":AT,"updated_at":AT,"order_items":[]});
    let snapshot = json!({"table_manual_refund_version":1,"order":order,"payments":payments,
        "adjustments":[],"staff_cash_returns":[],"table_sessions":[{"id":SESSION,"active_order_id":REMOTE,
            "status":"open","primary_table_id":TABLE_A,"snapshot_revision":1}]});
    (
        f,
        Fake(Mutex::new(Server {
            snapshot,
            behavior,
            older: false,
            hide_receipt: false,
            command: String::new(),
            approved_legs: Value::Null,
            receipt: None,
            patches: 0,
        })),
    )
}

fn preview(tender: Option<&str>) -> Command {
    let mut args = json!({"order_id":REMOTE});
    if let Some(tender) = tender {
        args["tender"] = json!(tender);
    }
    command("order.cancel", "preview", args, 1)
}

fn bytes(f: &Fixture) -> (Vec<u8>, Vec<u8>) {
    let path = &f.db.state.db_path;
    (
        std::fs::read(path).unwrap(),
        std::fs::read(format!("{}-wal", path.display())).unwrap_or_default(),
    )
}

async fn quote(f: &Fixture, c: &Command, server: &Fake) -> Result<(ServerEvidence, Proof), String> {
    let evidence = fetch(&f.db.state, &f.scope, c, server, &|| Ok(())).await?;
    let proof = prove(
        &read_connection(&f.db.state.db_path)?,
        &f.scope,
        c,
        &evidence,
    )?;
    Ok((evidence, proof))
}

fn approve(c: &Command, proof: &Proof, server: &Fake) -> (Command, Value) {
    let mut run = command("order.cancel", "run", input(c)["args"].clone(), 2);
    run.payload["action"]["inputs"]["money_legs"] = proof.effect["money_legs"].clone();
    run.payload_sha256 = confirmed_hash::hash(&run.payload);
    let mut fake = server.0.lock().unwrap();
    fake.command = run.command_id.clone();
    fake.approved_legs = proof.effect["money_legs"].clone();
    let intent = json!({"table_cancel":true,"scope":business::scope_value(&f_scope()),"order_id":proof.order,
        "proof_sha256":proof.digest,"payment_state":proof.state,"effect":proof.effect});
    (run, intent)
}

fn f_scope() -> guards::Scope {
    guards::Scope {
        organization_id: ORG.into(),
        branch_id: BRANCH.into(),
        terminal_id: TERMINAL.into(),
    }
}

async fn execute(
    f: &Fixture,
    c: &Command,
    server: &Fake,
    intent: &Value,
) -> Result<Resolution, String> {
    let evidence = fetch(&f.db.state, &f.scope, c, server, &|| Ok(())).await?;
    submit(
        &f.db.state,
        &f.scope,
        c,
        &evidence,
        intent,
        Instant::now() + Duration::from_secs(10),
        &|| Ok(()),
        server,
    )
    .await
}

fn assert_released(f: &Fixture) {
    let conn = f.db.state.conn.lock().unwrap();
    assert!(owner::pending(&conn, BRANCH).unwrap().is_empty());
    assert!(owner::refused_only(&conn, BRANCH).unwrap().is_empty());
    assert!(owner::pending_plan(&conn, ORDER).unwrap().is_none());
    assert!(recovery::status(&conn).unwrap()["attempts"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(!conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM table_cancel_attempts_v1)",
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap());
}

#[tokio::test(flavor = "current_thread")]
async fn joined_tables_cash_card_and_waiter_cash_apply_and_keep_support_authorship() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    for (originals, tender, waiter, cap) in [
        (&[][..], None, false, 5),
        (&["cash"][..], Some("cash"), false, 9),
        (&["cash"][..], Some("card"), false, 8),
        (&["card"][..], Some("card"), false, 8),
        (&["cash", "card"][..], Some("cash"), false, 11),
        (&["cash", "card"][..], Some("card"), false, 10),
        (&["cash"][..], Some("cash"), true, 10),
    ] {
        let (f, server) = fixture(originals, waiter, Behavior::Commit);
        let preview = preview(tender);
        let before = bytes(&f);
        let (_, proof) = quote(&f, &preview, &server).await.unwrap();
        assert_eq!(bytes(&f), before);
        assert_eq!(super::super::expected_writes(&proof.effect).unwrap().1, cap);
        let (run, intent) = approve(&preview, &proof, &server);
        assert_eq!(
            execute(&f, &run, &server, &intent).await.unwrap(),
            Resolution::Applied
        );
        assert_eq!(
            recover(&f.db.state.db_path, &run, &intent, 0).unwrap()["status"],
            "done"
        );
        assert_released(&f);
        let conn = f.db.state.conn.lock().unwrap();
        let audit:String=conn.query_row("SELECT json_extract(payload_json,'$.approval_id')
            FROM recovery_action_log WHERE action_id='support.order.cancel' AND actor_staff_id IS NULL",
            [],|r| r.get(0)).unwrap();
        assert_eq!(audit, support_actor(&run));
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM payment_adjustments WHERE staff_id IS NULL",
                [],
                |r| r.get::<_, usize>(0)
            )
            .unwrap(),
            originals.len()
        );
        if waiter {
            assert_eq!(
                conn.query_row(
                    "SELECT actor_staff_id FROM staff_order_cash_returns",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
                support_actor(&run)
            );
        }
    }
}

// The server cancels every check of the order, but releases only tables that
// are still taken: a check that closed earlier already gave its table back.
#[tokio::test(flavor = "current_thread")]
async fn a_closed_sibling_check_is_cancelled_without_its_released_table() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let (f, server) = fixture(&[], false, Behavior::Commit);
    server.0.lock().unwrap().snapshot["table_sessions"]
        .as_array_mut()
        .unwrap()
        .push(
            json!({"id":CLOSED_CHECK,"active_order_id":REMOTE,"status":"closed",
            "primary_table_id":CLOSED_TABLE,"snapshot_revision":1}),
        );
    let preview = preview(None);
    let (evidence, proof) = quote(&f, &preview, &server).await.unwrap();
    assert_eq!(evidence.sessions.len(), 2);
    assert!(!evidence.tables.contains(CLOSED_TABLE));
    let (run, intent) = approve(&preview, &proof, &server);
    assert_eq!(
        execute(&f, &run, &server, &intent).await.unwrap(),
        Resolution::Applied
    );
    assert_released(&f);
}

#[tokio::test(flavor = "current_thread")]
async fn rejected_previews_and_changed_ledgers_do_not_touch_the_till() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let (f, server) = fixture(&["cash"], false, Behavior::Commit);
    let preview = preview(Some("cash"));
    let (_, proof) = quote(&f, &preview, &server).await.unwrap();
    let (run, intent) = approve(&preview, &proof, &server);
    server.0.lock().unwrap().older = true;
    let before = bytes(&f);
    assert_eq!(
        quote(&f, &preview, &server).await.err().as_deref(),
        Some(APPROVER)
    );
    server.0.lock().unwrap().older = false;
    let mut local = preview.clone();
    local.payload["action"]["inputs"]["args"]["order_id"] = json!(ORDER);
    assert_eq!(
        quote(&f, &local, &server).await.err().as_deref(),
        Some(NOT_PROVEN)
    );
    server.0.lock().unwrap().snapshot["order"]["version"] = json!(2);
    assert_eq!(
        execute(&f, &run, &server, &intent).await,
        Err(EFFECT.into())
    );
    assert_eq!(bytes(&f), before);
    assert_eq!(server.0.lock().unwrap().patches, 0);
}

#[tokio::test(flavor = "current_thread")]
async fn lost_reply_converges_from_the_receipt_and_never_resends() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let (f, server) = fixture(&["cash"], false, Behavior::LoseAnswer);
    let preview = preview(Some("cash"));
    let (_, proof) = quote(&f, &preview, &server).await.unwrap();
    let (run, intent) = approve(&preview, &proof, &server);
    server.0.lock().unwrap().hide_receipt = true;
    assert_eq!(
        execute(&f, &run, &server, &intent).await.unwrap(),
        Resolution::Unknown
    );
    assert_eq!(
        recover(&f.db.state.db_path, &run, &intent, 0).unwrap()["status"],
        "unknown"
    );
    server.0.lock().unwrap().hide_receipt = false;
    let entry = read_entry(&f.db.state, &f.scope, &run.command_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        settle(&f.db.state, &entry, &server, sent_time(&entry).unwrap())
            .await
            .unwrap(),
        Resolution::Applied
    );
    assert_eq!(
        recover(&f.db.state.db_path, &run, &intent, 0).unwrap()["status"],
        "done"
    );
    assert_eq!(server.0.lock().unwrap().patches, 1);
    assert_released(&f);
}

#[tokio::test(flavor = "current_thread")]
async fn uncommitted_receipt_only_releases_after_the_proof_margin() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let (f, server) = fixture(&[], false, Behavior::NeverArrive);
    let preview = preview(None);
    let (_, proof) = quote(&f, &preview, &server).await.unwrap();
    let (run, intent) = approve(&preview, &proof, &server);
    assert_eq!(
        execute(&f, &run, &server, &intent).await.unwrap(),
        Resolution::Unknown
    );
    let entry = read_entry(&f.db.state, &f.scope, &run.command_id)
        .unwrap()
        .unwrap();
    let sent = sent_time(&entry).unwrap();
    assert_eq!(
        settle(&f.db.state, &entry, &server, sent + LATE_MS - 1)
            .await
            .unwrap(),
        Resolution::Unknown
    );
    assert_eq!(
        settle(&f.db.state, &entry, &server, sent + LATE_MS)
            .await
            .unwrap(),
        Resolution::Refused
    );
    assert_eq!(server.0.lock().unwrap().patches, 1);
    assert_released(&f);
}

#[tokio::test(flavor = "current_thread")]
async fn staff_work_before_dispatch_preempts_and_a_server_refusal_releases_the_check() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let (f, server) = fixture(&[], false, Behavior::Refuse);
    let preview = preview(None);
    let (evidence, proof) = quote(&f, &preview, &server).await.unwrap();
    let (run, intent) = approve(&preview, &proof, &server);
    let before = bytes(&f);
    let checked = std::cell::Cell::new(0);
    let preempt = || {
        checked.set(checked.get() + 1);
        if checked.get() >= 2 {
            Err(BUSY.into())
        } else {
            Ok(())
        }
    };
    assert_eq!(
        submit(
            &f.db.state,
            &f.scope,
            &run,
            &evidence,
            &intent,
            Instant::now() + Duration::from_secs(10),
            &preempt,
            &server
        )
        .await,
        Err(BUSY.into())
    );
    assert_eq!(bytes(&f), before);
    assert_eq!(server.0.lock().unwrap().patches, 0);
    assert_eq!(
        execute(&f, &run, &server, &intent).await.unwrap(),
        Resolution::Refused
    );
    assert_released(&f);
    let conn = f.db.state.conn.lock().unwrap();
    let staff_event = uuid::Uuid::new_v4().to_string();
    assert_eq!(
        cache::cancellation_attempt(
            &conn,
            ORDER,
            SESSION,
            "Staff cancelled",
            CASHIER,
            Some(&staff_event)
        )
        .unwrap(),
        staff_event
    );
    assert_eq!(
        owner::original(&conn, &run.command_id).unwrap().unwrap()["support_command_id"],
        run.command_id
    );
}

#[tokio::test(flavor = "current_thread")]
async fn sync_stamps_and_unrelated_sale_do_not_change_the_effect() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let (f, server) = fixture(&["cash"], false, Behavior::Commit);
    let preview = preview(Some("cash"));
    let (_, proof) = quote(&f, &preview, &server).await.unwrap();
    let (run, intent) = approve(&preview, &proof, &server);
    {
        let conn = f.db.state.conn.lock().unwrap();
        conn.execute_batch(
            "UPDATE orders SET updated_at='2026-12-06T00:00:00Z';
            UPDATE order_payments SET updated_at='2026-12-06T00:00:00Z';
            UPDATE cash_drawer_sessions SET updated_at='2026-12-06T00:00:00Z',total_cash_sales=25;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orders(id,organization_id,branch_id,terminal_id,order_number,
            status,order_type,total_amount,currency,created_at,updated_at)
            VALUES('unrelated',?1,?2,?3,'ORD-00009','completed','takeaway',25,'EUR',?4,?4)",
            params![ORG, BRANCH, TERMINAL, AT],
        )
        .unwrap();
    }
    assert_eq!(
        execute(&f, &run, &server, &intent).await.unwrap(),
        Resolution::Applied
    );
    assert_eq!(server.0.lock().unwrap().patches, 1);
}

#[tokio::test(flavor = "current_thread")]
async fn already_returned_has_no_legs_and_preserves_the_preexisting_adjustment() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let (f, server) = fixture(&["card"], false, Behavior::Commit);
    f.db.state
        .conn
        .lock()
        .unwrap()
        .execute_batch(
            "UPDATE order_payments SET status='refunded';
         INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,amount_cents,
           reason,refund_method,sync_state,created_at,updated_at)
         VALUES('prior-refund','receipt-0','local-order','refund',12,1200,'Already returned','card',
           'applied','2026-12-05T12:00:00.000Z','2026-12-05T12:00:00.000Z');",
        )
        .unwrap();
    {
        let mut fake = server.0.lock().unwrap();
        fake.snapshot["payments"][0]["status"] = json!("refunded");
        fake.snapshot["adjustments"] = json!([{"id":"prior-refund","payment_id":PAYMENT_A,
            "adjustment_type":"refund","amount_cents":1200}]);
    }
    let preview = preview(None);
    let (_, proof) = quote(&f, &preview, &server).await.unwrap();
    assert_eq!(proof.state, "returned");
    assert_eq!(proof.effect["money_legs"], json!([]));
    let (run, intent) = approve(&preview, &proof, &server);
    assert_eq!(
        execute(&f, &run, &server, &intent).await.unwrap(),
        Resolution::Applied
    );
    assert_released(&f);
}

#[tokio::test(flavor = "current_thread")]
async fn preemption_after_saving_the_attempt_files_never_sent_evidence() {
    let _keys = crate::tests::fake_keyring::install_empty();
    let _gate = critical_op::install_test_gate();
    let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
    let (f, server) = fixture(&[], false, Behavior::Commit);
    let preview = preview(None);
    let (evidence, proof) = quote(&f, &preview, &server).await.unwrap();
    let (run, intent) = approve(&preview, &proof, &server);
    let calls = std::cell::Cell::new(0);
    let preempt = || {
        calls.set(calls.get() + 1);
        if calls.get() == 3 {
            Err(BUSY.into())
        } else {
            Ok(())
        }
    };
    assert_eq!(
        submit(
            &f.db.state,
            &f.scope,
            &run,
            &evidence,
            &intent,
            Instant::now() + Duration::from_secs(10),
            &preempt,
            &server
        )
        .await,
        Err(BUSY.into())
    );
    assert_eq!(server.0.lock().unwrap().patches, 0);
    assert_eq!(
        recover(&f.db.state.db_path, &run, &intent, 0).unwrap()["status"],
        "refused"
    );
    let entry = read_entry(&f.db.state, &f.scope, &run.command_id)
        .unwrap()
        .unwrap();
    assert!(entry.closed);
    assert_released(&f);
}
