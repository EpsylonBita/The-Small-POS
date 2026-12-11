use super::*;
use crate::{
    support::{
        contracts::Command, db::SupportDb, executor::Executor,
        tools::desktop_output_contract_tests::app_command_result,
    },
    tests::{fake_keyring, harness::TestDb},
};
use std::collections::BTreeSet;

const AT: &str = "2026-12-05T12:00:00.000Z";
const EXPIRES: &str = "2026-12-05T12:10:00.000Z";
const ORG: &str = "10000000-0000-4000-8000-000000000001";
const BRANCH: &str = "10000000-0000-4000-8000-000000000002";
// A real till's terminal id is never a UUID: `terminal-…` or `GEMX-…` (acceptance F2, 10/12/2026).
const TERMINAL: &str = "terminal-10000003";
const SESSION: &str = "10000000-0000-4000-8000-000000000004";
const TASK: &str = "10000000-0000-4000-8000-000000000005";
const OPERATOR: &str = "10000000-0000-4000-8000-000000000006";

fn command(operation: &str, mode: &str, args: Value, sequence: i64) -> Command {
    let id = uuid::Uuid::new_v4().to_string();
    let payload = json!({"mode":"founder_conversation","step":"action","idempotency_key":id,
        "explanation":"Close the proven held correction","reason":"The founder approved this held correction",
        "founder_confirmed":true,"rows_cap":50,"action":{"action_id":"app.command.v1","version":1,
        "inputs":{"task_id":TASK,"plan_revision":1,"step_index":0,"operation":operation,"mode":mode,"args":args}}});
    Command {
        command_id: id.clone(),
        session_id: SESSION.into(),
        sequence,
        kind: confirmed::KIND.into(),
        tier: 3,
        payload_sha256: confirmed_hash::hash(&payload),
        payload,
        idempotency_key: id.clone(),
        call_id: id,
        created_at: AT.into(),
        expires_at: EXPIRES.into(),
        server_time: AT.into(),
        approval: None,
    }
}

fn admission(advertised: bool) -> delivery::Admission {
    delivery::Admission {
        session_id: SESSION.into(),
        confirmed: true,
        app_commands: advertised,
        active: true,
        online: true,
        visible: true,
        tier_ceiling: 3,
        tiers_enabled: BTreeSet::from([3]),
        disabled_tools: BTreeSet::new(),
        max_expires_at: EXPIRES.into(),
    }
}

fn server_clock(offset: i64) -> clock::ServerClock {
    let mut clock = clock::ServerClock::default();
    clock
        .observe(
            SESSION,
            &clock::iso(clock::parse(AT).unwrap() + offset),
            Instant::now(),
        )
        .unwrap();
    clock
}

#[test]
fn admission_requires_the_advertised_session_capability() {
    let c = command("checkout.inspect", "run", json!({}), 1);
    let clock = server_clock(0);
    ADVERTISE.set(Some(false));
    let off = delivery::recheck(&c, &admission(advertised()), &clock, Instant::now());
    ADVERTISE.set(Some(true));
    let on = delivery::recheck(&c, &admission(advertised()), &clock, Instant::now());
    ADVERTISE.set(None);
    assert_eq!(off, Err("FEATURE_DISABLED"));
    assert_eq!(on, Ok(()));
    // A session that never advertised the capability stays refused.
    assert_eq!(
        delivery::recheck(&c, &admission(false), &clock, Instant::now()),
        Err("FEATURE_DISABLED")
    );
}

#[test]
fn the_shipped_till_names_app_commands_only_for_a_consent_1_2_session() {
    let _keys = fake_keyring::install_empty();
    let fixture = Fixture::new();
    let store = &fixture.executor.db.conn;
    // No override: this is the flag the release ships.
    assert!(advertised());
    let confirmed = vec![super::super::confirmed::CAPABILITY.to_string()];
    for (version, caps, named) in [
        ("1.1", confirmed.clone(), false),
        ("1.2", confirmed.clone(), true),
        ("1.2", Vec::new(), false),
    ] {
        store
            .execute("DELETE FROM support_confirmed_sessions", [])
            .unwrap();
        store
            .execute(
                "INSERT INTO support_confirmed_sessions VALUES(?1,?2,'founder_conversation')",
                params![SESSION, version],
            )
            .unwrap();
        assert_eq!(
            advertise_for_session(store, SESSION, &caps),
            Ok(named),
            "{version}"
        );
    }
    store
        .execute("DELETE FROM support_confirmed_sessions", [])
        .unwrap();
    assert_eq!(advertise_for_session(store, SESSION, &confirmed), Ok(false));
}

#[test]
fn denies_inventory_entries_and_unclassified_native_operations() {
    for (name, code) in [
        ("address_search_local", "APP_COMMAND_DENIED"),
        ("unlisted_command", "APP_COMMAND_UNCLASSIFIED"),
        ("api_list_cached_paths", UNSUPPORTED),
    ] {
        let c = command(
            "desktop.invoke",
            "run",
            json!({"command":name,"payload":{}}),
            1,
        );
        assert_eq!(validate(&c, None), Err(code));
        app_command_result(&result_for_error(&c, code, 0).unwrap());
    }
    for (operation, args) in [
        ("ui.reload", json!({})),
        ("app.restart", json!({})),
        ("checkout.park", json!({"generation":10})),
        (
            "held_edit.close",
            json!({"order_id":"ORD-00008","decision":"discard"}),
        ),
    ] {
        assert_eq!(
            validate(&command(operation, "preview", args, 1), None),
            Err(UNSUPPORTED)
        );
    }
}

struct Fixture {
    db: TestDb,
    executor: Executor,
    scope: guards::Scope,
    now: i64,
}
impl Fixture {
    fn new() -> Self {
        let db = TestDb::open();
        let support = SupportDb::open(db.dir()).unwrap();
        let scope = {
            let conn = db.state.conn.lock().unwrap();
            for (key, value) in [
                ("organization_id", ORG),
                ("branch_id", BRANCH),
                ("terminal_id", TERMINAL),
            ] {
                crate::db::set_setting(&conn, "terminal", key, value).unwrap();
            }
            conn.execute(
                "INSERT INTO orders(id,organization_id,branch_id,terminal_id,order_number,
                    status,order_type,total_amount,currency,created_at,updated_at)
                 VALUES('local-order',?1,?2,?3,'ORD-00008','completed','takeaway',12,'EUR',?4,?4)",
                params![ORG, BRANCH, TERMINAL, AT],
            )
            .unwrap();
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS edit_settlement_attempts_v1 (
                  organization_id TEXT NOT NULL, branch_id TEXT NOT NULL, terminal_id TEXT NOT NULL,
                  client_event_id TEXT NOT NULL, order_id TEXT NOT NULL, request_json TEXT NOT NULL,
                  state TEXT NOT NULL, response_json TEXT, created_at TEXT NOT NULL,
                  PRIMARY KEY(organization_id,branch_id,terminal_id,client_event_id));",
            )
            .unwrap();
            identity::local(&conn).unwrap()
        };
        support.conn.execute("INSERT INTO support_session_state(session_id,status,tier_ceiling,max_expires_at,absolute_cap_at,updated_at)
            VALUES (?1,'active',3,?2,?2,?3)",params![SESSION,EXPIRES,AT]).unwrap();
        let fixture = Self {
            db,
            executor: Executor::new(support),
            scope,
            now: clock::parse(AT).unwrap(),
        };
        fixture.add("first-edit", TERMINAL);
        fixture
    }

    fn add(&self, event: &str, terminal: &str) {
        let request = json!({"customerName":"Private Customer","note":"Private note",
            "action":{"type":"refund","refunds":[{"amount":5.25,"refundMethod":"cash"}]}});
        let response =
            json!({"error":"EDIT_CANONICAL_SNAPSHOT_INVALID","details":"Private address"});
        self.db.state.conn.lock().unwrap().execute(
            "INSERT INTO edit_settlement_attempts_v1 VALUES(?1,?2,?3,?4,'local-order',?5,'refused',?6,?7)",
            params![ORG,BRANCH,terminal,event,request.to_string(),response.to_string(),AT],
        ).unwrap();
    }

    fn proof(&self, c: &Command) -> Proof {
        let conn = self.db.state.conn.lock().unwrap();
        Proof::read(&conn, &self.scope, &input(c)["args"], 50).unwrap()
    }

    fn start(&mut self, c: &Command, offset: i64) {
        let clock = server_clock(offset);
        assert_eq!(
            delivery::recheck(c, &admission(true), &clock, Instant::now()),
            Ok(())
        );
        assert!(self.executor.accept(c, &admission(true), &clock).unwrap());
        self.executor.start(c, &admission(true), &clock).unwrap();
    }

    fn prepare_run(&mut self) -> (Command, Proof) {
        let args = json!({"order_id":"ORD-00008","decision":"close_without_money"});
        let preview = command("held_edit.close", "preview", args.clone(), 1);
        let proof = self.proof(&preview);
        self.start(&preview, 0);
        let mut result = outcome(&preview, "previewed", proof.effect(), self.now);
        result["verification"] = json!({"application":"not_applied","audit_ref":proof.digest()});
        app_command_result(&result);
        self.executor.finish(&preview, result, self.now).unwrap();
        let run = command("held_edit.close", "run", args, 2);
        self.start(&run, 15_000);
        (run, proof)
    }

    /// Records a finished preview of `args` at `sequence` with the given proof.
    fn finish_preview(&mut self, args: &Value, sequence: i64, offset: i64, proof: &Proof) {
        let preview = command("held_edit.close", "preview", args.clone(), sequence);
        self.start(&preview, offset);
        let mut result = outcome(&preview, "previewed", proof.effect(), self.now);
        result["verification"] = json!({"application":"not_applied","audit_ref":proof.digest()});
        self.executor.finish(&preview, result, self.now).unwrap();
    }

    fn snapshot(&self, permit: &critical_op::SupportPermit) -> Result<snapshot::Snapshot, String> {
        snapshot::take(
            &self.executor.db.conn,
            &self.db.state.db_path,
            SESSION,
            None,
            "pre_command",
            permit,
        )
    }

    fn intent(&self, c: &Command, proof: &Proof, snap: &snapshot::Snapshot) {
        intent(
            &self.executor.db.conn,
            c,
            proof,
            snap,
            &self.scope,
            self.now,
        )
        .unwrap();
    }

    fn apply(
        &self,
        c: &Command,
        proof: Proof,
        snap: &snapshot::Snapshot,
        writer: &critical_op::SupportPermit,
    ) -> Result<Value, String> {
        apply(
            &self.executor.db.conn,
            &self.db.state.db_path,
            c,
            &self.scope,
            proof,
            writer,
            snap,
            &|| Ok(()),
        )
    }

    fn state(&self) -> String {
        self.db
            .state
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT state FROM edit_settlement_attempts_v1 WHERE client_event_id='first-edit'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }
}

#[test]
fn app_commands_have_their_own_limits_apart_from_other_confirmed_commands() {
    let _keys = fake_keyring::install_empty();
    let fixture = Fixture::new();
    let store = &fixture.executor.db.conn;
    let sequence = std::cell::Cell::new(0);
    let accept = |kind: &str, offset: i64| -> Result<(), &'static str> {
        sequence.set(sequence.get() + 1);
        let args = json!({"order_id":"ORD-00008","decision":"close_without_money"});
        let mut c = command("held_edit.close", kind, args, sequence.get());
        if kind == "plain" {
            c.payload["action"] = json!({"action_id":"queue.retry_row.v2","version":2,"inputs":{}});
        }
        let at = fixture.now + offset;
        confirmed::rate(store, &c, at)?;
        store
            .execute(
                "INSERT INTO support_accepted_commands(command_id,session_id,sequence,kind,
                    payload_sha256,idempotency_key,accepted_at,envelope_json)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    c.command_id,
                    c.session_id,
                    c.sequence,
                    c.kind,
                    c.payload_sha256,
                    c.idempotency_key,
                    clock::iso(at),
                    serde_json::to_string(&c).unwrap()
                ],
            )
            .unwrap();
        Ok(())
    };
    let limited = Err("RATE_LIMITED");
    // Neither kind waits for the other's pause.
    for kind in ["plain", "preview", "run", "preview"] {
        assert_eq!(accept(kind, 0), Ok(()), "{kind}");
    }
    assert_eq!(accept("run", 1_999), limited);
    for run in 1..40 {
        assert_eq!(accept("run", run * 2_000), Ok(()), "run {run}");
    }
    assert_eq!(accept("run", 200_000), limited);
    for preview in 2..120 {
        assert_eq!(accept("preview", 200_000), Ok(()), "preview {preview}");
    }
    assert_eq!(accept("preview", 200_000), limited);
    assert_eq!(accept("plain", 4_999), limited);
    for plain in 1..10 {
        assert_eq!(accept("plain", plain * 5_000), Ok(()), "plain {plain}");
    }
    assert_eq!(accept("plain", 300_000), limited);
}

#[test]
fn real_terminal_ids_fit_the_app_command_scope() {
    // Acceptance F2, 10/12/2026: production terminal ids are `terminal-…` or `GEMX-…`;
    // the till refused every app command because it asked for a UUID.
    let scope = |org: &str, branch: &str, terminal: &str| guards::Scope {
        organization_id: org.into(),
        branch_id: branch.into(),
        terminal_id: terminal.into(),
    };
    for terminal in [TERMINAL, "terminal-ef288767", "GEMX-POS-01", "a"] {
        assert!(scope_fits(&scope(ORG, BRANCH, terminal)), "{terminal}");
    }
    for terminal in [
        "",
        "-terminal",
        "terminal 1",
        "terminal/1",
        "τερματικό",
        &"t".repeat(129),
    ] {
        assert!(!scope_fits(&scope(ORG, BRANCH, terminal)), "{terminal}");
    }
    assert!(!scope_fits(&scope("your-org", BRANCH, TERMINAL)));
    assert!(!scope_fits(&scope(ORG, "your-branch", TERMINAL)));
}

#[test]
fn every_app_command_refusal_reaches_the_server_as_a_completed_typed_result() {
    // Acceptance F3, 10/12/2026: a checkout or held-edit refusal went out as `failed`
    // with typed data. The server keeps typed data only on a completed envelope, so it
    // refused the result and the technician saw `pending` for good.
    let _keys = fake_keyring::install_empty();
    let mut fixture = Fixture::new();
    let stored = |f: &Fixture, c: &Command| -> Value {
        let encoded: String = f
            .executor
            .db
            .conn
            .query_row(
                "SELECT result_json FROM support_accepted_commands WHERE command_id=?1",
                [&c.command_id],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str(&encoded).unwrap()
    };
    let cases = [
        (
            "checkout.inspect",
            json!({}),
            "APP_COMMAND_STAFF_BUSY",
            "APP_COMMAND_STAFF_BUSY",
        ),
        (
            "checkout.inspect",
            json!({}),
            "PREEMPTED_BY_CRITICAL_OPERATION",
            "APP_COMMAND_STAFF_BUSY",
        ),
        (
            "held_edit.inspect",
            json!({"order_id":"ORD-00008"}),
            "APP_COMMAND_EFFECT_MISMATCH",
            "APP_COMMAND_EFFECT_MISMATCH",
        ),
    ];
    for (index, (operation, args, code, refusal)) in cases.into_iter().enumerate() {
        let c = command(operation, "preview", args, index as i64 + 1);
        // Each step arrives a second after the last, as from the server.
        fixture.start(&c, 1_000 * (index as i64 + 1));
        fixture.executor.fail(&c, code, fixture.now).unwrap();
        let result = stored(&fixture, &c);
        assert_eq!(result["status"], "completed", "{operation} {code}");
        assert_eq!(result["outcome"], "failed");
        assert_eq!(result["error_code"], code);
        assert_eq!(result["data"]["status"], "refused");
        assert_eq!(result["data"]["refusal_code"], refusal);
        app_command_result(&result["data"]);
    }
    // A support refusal that is not an app-command code still carries no data.
    let c = command("checkout.inspect", "preview", json!({}), 9);
    fixture.start(&c, 10_000);
    fixture
        .executor
        .fail(&c, "TIER_NOT_ALLOWED", fixture.now)
        .unwrap();
    let result = stored(&fixture, &c);
    assert_eq!(result["status"], "failed");
    assert!(result.get("data").is_none_or(Value::is_null));
}

#[test]
fn held_edit_inspect_exposes_proof_and_amount_without_personal_data() {
    let _keys = fake_keyring::install_empty();
    let fixture = Fixture::new();
    fixture.add("different-till", OPERATOR);
    let conn = fixture.db.state.conn.lock().unwrap();
    let held = attempts(&conn, &fixture.scope, Some("ORD-00008"), None, 10).unwrap();
    let mut result = outcome(
        &command(
            "held_edit.inspect",
            "run",
            json!({"order_id":"ORD-00008"}),
            1,
        ),
        "done",
        empty_effect(),
        fixture.now,
    );
    result["verification"] = json!({"held_edits":held.iter().map(|row| row.observation(&fixture.scope,fixture.now)).collect::<Vec<_>>()});
    app_command_result(&result);
    assert_eq!(held.len(), 1);
    assert_eq!(
        result["verification"]["held_edits"][0]["money"],
        json!({"amount_minor":525,"currency":"EUR"})
    );
    assert_eq!(
        result["verification"]["held_edits"][0]["application"],
        "not_applied"
    );
    assert!(!result.to_string().contains("Private"));
}

#[test]
fn preview_is_read_only_and_rejects_changed_proof_on_run() {
    let _keys = fake_keyring::install_empty();
    let mut fixture = Fixture::new();
    let (run, _) = fixture.prepare_run();
    assert_eq!(fixture.state(), "refused");
    let count: i64 = fixture
        .executor
        .db
        .conn
        .query_row("SELECT count(*) FROM support_snapshots", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 0);
    fixture.db.state.conn.lock().unwrap().execute(
        "UPDATE edit_settlement_attempts_v1 SET response_json=json_object('error','EDIT_LOCAL_OPERATION_FAILED')",[],
    ).unwrap();
    let current = fixture.proof(&run);
    assert_eq!(
        preview_matches(&fixture.executor.db.conn, &run, &current),
        Err(NOT_PROVEN.into())
    );
}

#[test]
fn a_run_refuses_any_approver_artifact_and_needs_a_matching_preview() {
    let _keys = fake_keyring::install_empty();
    let mut fixture = Fixture::new();
    let (mut run, proof) = fixture.prepare_run();
    assert_eq!(validate(&run, Some(fixture.now)), Ok(()));
    preview_matches(&fixture.executor.db.conn, &run, &proof).unwrap();
    // Founder-conversation commands carry no approver artifact.
    run.approval = Some(json!({"approval_id":TASK,"actor":"support"}));
    assert_eq!(validate(&run, Some(fixture.now)), Err("INVALID_INPUT"));
    run.approval = None;
    // A step this till never previewed is not approved.
    let unpreviewed = command(
        "held_edit.close",
        "run",
        json!({"event_id":"first-edit","decision":"close_without_money"}),
        3,
    );
    assert_eq!(
        preview_matches(&fixture.executor.db.conn, &unpreviewed, &proof),
        Err(NOT_APPROVED.into())
    );
}

#[test]
fn typed_actions_accept_consent_1_1_or_1_2_and_app_commands_need_1_2() {
    let _keys = fake_keyring::install_empty();
    let fixture = Fixture::new();
    let store = &fixture.executor.db.conn;
    let app = command("checkout.inspect", "run", json!({}), 1);
    let mut typed = command("checkout.inspect", "run", json!({}), 2);
    typed.payload["action"] = json!({"action_id":"queue.retry_row.v2","version":2,"inputs":{}});
    for (version, typed_ok, app_ok) in [
        ("1.1", true, false),
        ("1.2", true, true),
        ("1.0", false, false),
    ] {
        store
            .execute("DELETE FROM support_confirmed_sessions", [])
            .unwrap();
        store
            .execute(
                "INSERT INTO support_confirmed_sessions VALUES(?1,?2,'founder_conversation')",
                params![SESSION, version],
            )
            .unwrap();
        assert_eq!(
            confirmed::consent_pinned(store, &typed),
            Ok(typed_ok),
            "{version}"
        );
        assert_eq!(
            confirmed::consent_pinned(store, &app),
            Ok(app_ok),
            "{version}"
        );
    }
}

#[test]
fn a_run_uses_the_latest_matching_preview() {
    let _keys = fake_keyring::install_empty();
    let mut fixture = Fixture::new();
    let args = json!({"order_id":"ORD-00008","decision":"close_without_money"});
    let first = fixture.proof(&command("held_edit.close", "preview", args.clone(), 1));
    fixture.finish_preview(&args, 1, 0, &first);
    // The blocker set changes, and a second preview reports the new set. A minute apart, so
    // that a slow run stays clear of the 5 s limit between commands.
    fixture.add("second-edit", TERMINAL);
    let changed = fixture.proof(&command("held_edit.close", "preview", args.clone(), 2));
    assert!(changed != first);
    fixture.finish_preview(&args, 2, 60_000, &changed);
    let run = command("held_edit.close", "run", args, 3);
    fixture.start(&run, 120_000);
    preview_matches(&fixture.executor.db.conn, &run, &changed).unwrap();
    assert_eq!(
        preview_matches(&fixture.executor.db.conn, &run, &first),
        Err(NOT_PROVEN.into())
    );
}

#[test]
fn close_reconciles_atomically_with_support_actor_and_replays_durable_result() {
    let _keys = fake_keyring::install_empty();
    let _isolate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    let mut fixture = Fixture::new();
    let (run, proof) = fixture.prepare_run();
    preview_matches(&fixture.executor.db.conn, &run, &proof).unwrap();
    let gate = critical_op::global();
    let reader = gate.try_begin_support(false, None).unwrap();
    let snap = fixture.snapshot(&reader).unwrap();
    fixture.intent(&run, &proof, &snap);
    drop(reader);
    let writer = gate.try_begin_support(true, None).unwrap();
    let result = fixture.apply(&run, proof, &snap, &writer).unwrap();
    app_command_result(&result);
    drop(writer);
    assert_eq!(fixture.state(), "reconciled");
    let audit: String = fixture
        .db
        .state
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT audit_json FROM edit_settlement_reconciliations_v1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let audit: Value = serde_json::from_str(&audit).unwrap();
    assert_eq!(
        audit["approval"],
        json!({"approvedBy":format!("support:{SESSION}:{}",run.command_id),"via":"support_founder_confirmed"})
    );
    assert_eq!(audit["charged"], false);
    assert_eq!(
        recover(&fixture.executor.db.conn, &fixture.db.state.db_path, &run),
        Some(result.clone())
    );
    fixture.executor.finish(&run, result, fixture.now).unwrap();
    let previous = fixture
        .executor
        .pending_results(fixture.now)
        .unwrap()
        .into_iter()
        .find(|r| r["command_id"] == run.command_id)
        .unwrap();
    assert!(!fixture
        .executor
        .accept(&run, &admission(true), &server_clock(16_000))
        .unwrap());
    let replay = fixture
        .executor
        .pending_results(fixture.now)
        .unwrap()
        .into_iter()
        .find(|r| r["command_id"] == run.command_id)
        .unwrap();
    assert_eq!(replay, previous);
}

#[test]
fn a_second_attempt_under_the_writer_reservation_refuses_the_whole_close() {
    let _keys = fake_keyring::install_empty();
    let _isolate = critical_op::install_test_gate();
    let mut fixture = Fixture::new();
    let (run, proof) = fixture.prepare_run();
    let gate = critical_op::global();
    let reader = gate.try_begin_support(false, None).unwrap();
    let snap = fixture.snapshot(&reader).unwrap();
    fixture.intent(&run, &proof, &snap);
    drop(reader);
    let writer = gate.try_begin_support(true, None).unwrap();
    fixture.add("second-edit", TERMINAL);
    assert_eq!(
        fixture.apply(&run, proof, &snap, &writer),
        Err(NOT_PROVEN.into())
    );
    assert_eq!(fixture.state(), "refused");
}

#[test]
fn checkout_preempts_support_during_snapshot() {
    let _keys = fake_keyring::install_empty();
    let _isolate = critical_op::install_test_gate();
    let fixture = Fixture::new();
    let gate = critical_op::global();
    let reader = gate.try_begin_support(false, None).unwrap();
    snapshot::before_business_copy_for_test(move || {
        drop(gate.begin_critical(critical_op::CriticalKind::Checkout));
    });
    assert_eq!(
        fixture.snapshot(&reader).err().as_deref(),
        Some("PREEMPTED_BY_CRITICAL_OPERATION")
    );
    assert_eq!(fixture.state(), "refused");
}

#[test]
fn a_staff_checkout_preempts_close_immediately_before_the_effect() {
    let _keys = fake_keyring::install_empty();
    let _isolate = critical_op::install_test_gate();
    let _clock = clock::freeze_deadline_clock();
    let mut fixture = Fixture::new();
    let (run, proof) = fixture.prepare_run();
    let gate = critical_op::global();
    let reader = gate.try_begin_support(false, None).unwrap();
    let snap = fixture.snapshot(&reader).unwrap();
    fixture.intent(&run, &proof, &snap);
    drop(reader);
    let writer = gate.try_begin_support(true, None).unwrap();
    BEFORE_EFFECT.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            drop(gate.begin_critical(critical_op::CriticalKind::Checkout));
        }))
    });
    assert_eq!(fixture.apply(&run, proof, &snap, &writer), Err(BUSY.into()));
    assert_eq!(fixture.state(), "refused");
}

#[test]
fn checkout_refresh_requires_acknowledgement_to_be_done() {
    let c = command("checkout.refresh", "run", json!({"generation":8}), 1);
    let slot = json!({"generation":8,"state":"empty"});
    let unknown = refresh_result(&c, &slot, None, 0);
    app_command_result(&unknown);
    assert_eq!(unknown["status"], "unknown");
    assert!(unknown.get("verification").is_none());
    let done = refresh_result(&c, &slot, Some(slot.clone()), 0);
    app_command_result(&done);
    assert_eq!(done["verification"]["checkout"], slot);
}

#[test]
fn checkout_inspection_reads_slot_ownership_without_cart_data() {
    let _keys = fake_keyring::install_empty();
    let fixture = Fixture::new();
    let conn = fixture.db.state.conn.lock().unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS checkout_drafts_v1 (
          organization_id TEXT NOT NULL, branch_id TEXT NOT NULL, terminal_id TEXT NOT NULL,
          generation INTEGER NOT NULL, draft_json TEXT, updated_at TEXT NOT NULL,
          PRIMARY KEY(organization_id,branch_id,terminal_id));",
    )
    .unwrap();
    let draft = json!({"phase":"checkout_pending","context":{"editOrderId":"local-order",
        "customerName":"Private Customer"},"submission":{"client_event_id":"first-edit"}});
    conn.execute(
        "INSERT INTO checkout_drafts_v1 VALUES(?1,?2,?3,8,?4,?5)",
        params![ORG, BRANCH, TERMINAL, draft.to_string(), AT],
    )
    .unwrap();
    let slot = crate::checkout_drafts::support_slot(&conn, &fixture.scope).unwrap();
    assert_eq!(
        slot,
        json!({"generation":8,"state":"active","checkout_pending":true,"held_edit":true})
    );
    assert!(!slot.to_string().contains("Private"));
    // The inspection reports the held edit and the sent payment to support.
    let c = command("checkout.inspect", "run", json!({}), 1);
    let mut data = outcome(&c, "done", empty_effect(), 0);
    data["verification"] = json!({"checkout":checkout_value(&slot)});
    app_command_result(&data);
    assert_eq!(data["verification"]["checkout"], slot);
}

#[test]
fn a_renderer_acknowledgement_reports_only_what_it_carries() {
    let ack = json!({"generation":8,"state":"empty","held_edit":null});
    assert_eq!(
        checkout_value(&ack),
        json!({"generation":8,"state":"empty"})
    );
}

#[path = "app_command_order_tests.rs"]
mod order_tests;
