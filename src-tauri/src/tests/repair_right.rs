//! 08/12/2026: the right to work on repairs is asked for when it is used
//! (`crate::repair_right`), as on Android, and by nothing else.
use super::*;
use crate::repair_right::{
    age_last_ask_for_test, ensure, ensure_for_queue, forget_last_ask_for_test, renew, RepairRight,
};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

const OTHER_SESSION: &str = "88888888-8888-4888-8888-888888888888";
const BOOTSTRAP: &str = "POST /api/pos/repairs/offline-bootstrap";

/// Answers every request with the current reply and records what was asked.
struct Server {
    url: String,
    asked: Arc<Mutex<Vec<String>>>,
    reply: Arc<Mutex<(u16, String)>>,
    reached: mpsc::Receiver<()>,
    release: Arc<Mutex<Option<mpsc::Receiver<()>>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    fn start(status: u16, body: String) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let reply = Arc::new(Mutex::new((status, body)));
        let release = Arc::new(Mutex::new(None::<mpsc::Receiver<()>>));
        let stop = Arc::new(AtomicBool::new(false));
        let (reached_tx, reached) = mpsc::channel();
        let thread = {
            let (asked, reply, release, stop) =
                (asked.clone(), reply.clone(), release.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    };
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut request = Vec::new();
                    let mut chunk = [0u8; 4096];
                    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                        let read = stream.read(&mut chunk).unwrap_or(0);
                        if read == 0 {
                            break;
                        }
                        request.extend_from_slice(&chunk[..read]);
                    }
                    let line = String::from_utf8_lossy(&request);
                    asked
                        .lock()
                        .unwrap()
                        .push(line.split(" HTTP/").next().unwrap_or_default().to_string());
                    let _ = reached_tx.send(());
                    let gate = release.lock().unwrap().take();
                    if let Some(gate) = gate {
                        let _ = gate.recv_timeout(Duration::from_secs(5));
                    }
                    let (status, body) = reply.lock().unwrap().clone();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            })
        };
        Self {
            url,
            asked,
            reply,
            reached,
            release,
            stop,
            thread: Some(thread),
        }
    }

    fn giving(session: &str, minutes: i64) -> Self {
        Self::start(200, granted(session, minutes, retained()))
    }

    fn reply(&self, status: u16, body: String) {
        *self.reply.lock().unwrap() = (status, body);
    }

    /// Keeps the next answer until the returned sender is used.
    fn hold_next(&self) -> mpsc::Sender<()> {
        let (sender, receiver) = mpsc::channel();
        *self.release.lock().unwrap() = Some(receiver);
        sender
    }

    async fn wait_until_asked(&self) {
        while self.reached.try_recv().is_err() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// How many times the right was asked for. Nothing else is ever asked:
    /// above all not the module list.
    fn asks(&self) -> usize {
        let asked = self.asked.lock().unwrap();
        assert!(
            asked.iter().all(|request| request == BOOTSTRAP),
            "an ask for the repair right reads nothing else: {asked:?}"
        );
        asked.len()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn retained() -> serde_json::Value {
    serde_json::json!({ "kind": "retained" })
}

fn right(session: &str, minutes: i64) -> serde_json::Value {
    let now = chrono::Utc::now();
    let mut value: serde_json::Value = serde_json::from_str(&actor_attestation(true)).unwrap();
    let end = (now + chrono::Duration::minutes(minutes))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    value["staff_session_id"] = session.into();
    value["issued_at"] = now
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        .into();
    value["session_expires_at"] = end.clone().into();
    value["offline_expires_at"] = end.into();
    value
}

fn granted(session: &str, minutes: i64, numbering: serde_json::Value) -> String {
    serde_json::json!({
        "actor_attestation": right(session, minutes),
        "numbering_lease": numbering,
    })
    .to_string()
}

/// The server's refusal of the person who asked.
fn denied() -> String {
    serde_json::json!({ "code": "REPAIR_PERMISSION_DENIED" }).to_string()
}

/// Refused by something else on the way: not about the person.
fn blocked() -> String {
    serde_json::json!({ "error": "FORBIDDEN" }).to_string()
}

/// A saved right whose server word is fresh for `fresh` more minutes (or turned
/// old that long ago), of a session that ends in `session_ends` minutes.
fn save_right(session: &str, fresh: i64, session_ends: i64) {
    let now = chrono::Utc::now();
    let at = |minutes: i64| {
        (now + chrono::Duration::minutes(minutes))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    };
    let mut value = right(session, 0);
    value["issued_at"] = at(fresh - 120).into();
    value["offline_expires_at"] = at(fresh).into();
    value["session_expires_at"] = at(session_ends).into();
    fake_keyring::set(
        crate::storage::KEY_REPAIR_ACTOR_ATTESTATION_V1,
        &value.to_string(),
    );
}

fn saved_right() -> Option<String> {
    fake_keyring::get(crate::storage::KEY_REPAIR_ACTOR_ATTESTATION_V1)
}

/// The till of a store with Repairs, on this server, with nobody on shift.
fn store(server: &Server) -> Terminal {
    let terminal = till(Kind::WithRepairs);
    fake_keyring::set("admin_dashboard_url", &server.url);
    fake_keyring::delete(crate::storage::KEY_REPAIR_ACTOR_ATTESTATION_V1);
    let connection = terminal.database.state.conn.lock().unwrap();
    crate::db::set_setting(&connection, "terminal", "admin_dashboard_url", &server.url).unwrap();
    drop(connection);
    terminal
}

/// What publishing the person on shift does (#141). It asks nobody anything.
fn check_in(session: &str) {
    let person = serde_json::json!({
        "sessionId": session,
        "staffId": STAFF,
        "organizationId": ORG,
        "branchId": BRANCH,
        "terminalId": TERMINAL,
    });
    crate::storage::repair_shift_session_set(&person.to_string()).unwrap();
}

fn has_right(terminal: &Terminal) -> bool {
    let connection = terminal.database.state.conn.lock().unwrap();
    acquire_renderer_access(&connection).is_ok()
}

fn held(right: RepairRight) -> bool {
    matches!(right, RepairRight::Held { .. })
}

fn access() -> crate::commands::modules::AuthoritativeRepairAccess {
    crate::commands::modules::AuthoritativeRepairAccess::for_test(ORG, BRANCH, TERMINAL)
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn nothing_is_asked_for_until_somebody_works_on_repairs() {
    let _lifecycle = isolate_lifecycle_for_test();
    forget_last_ask_for_test().await;
    let server = Server::giving(SESSION, 120);
    let terminal = store(&server);
    let db = &terminal.database.state;

    // Started with nobody on shift: the module answer waits for a person.
    let pending = answer(db, true).unwrap();
    assert_eq!(
        crate::commands::modules::finalize_repair_access_if_signed_in(db, &access(), &pending)
            .await
            .unwrap(),
        "pending_staff_session"
    );
    assert_eq!(ensure(db, true).await, RepairRight::SignedOut);
    check_in(SESSION);
    ensure_for_queue(db).await;
    assert_eq!(server.asks(), 0, "a check-in alone asks nothing");
    assert!(!has_right(&terminal));

    assert!(held(ensure(db, true).await));
    assert!(has_right(&terminal));
    for opened in [true, false, true] {
        assert!(held(ensure(db, opened).await));
    }
    assert_eq!(server.asks(), 1, "one ask for the whole right");
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn a_right_that_ran_out_is_asked_for_again_on_use() {
    let _lifecycle = isolate_lifecycle_for_test();
    forget_last_ask_for_test().await;
    let server = Server::start(
        200,
        granted(
            SESSION,
            120,
            serde_json::json!({
                "kind": "sequence",
                "offline_terminal_token": "B2C3",
                "offline_sequence_lease_start": 201,
                "offline_sequence_lease_end": 300,
            }),
        ),
    );
    let terminal = store(&server);
    fake_keyring::set(
        crate::storage::KEY_REPAIR_ACTOR_ATTESTATION_V1,
        &actor_attestation(false),
    );
    check_in(SESSION);
    assert!(!has_right(&terminal));

    assert!(held(ensure(&terminal.database.state, false).await));
    assert!(has_right(&terminal));
    assert_eq!(server.asks(), 1);
    let scope = load_scope_raw().unwrap().unwrap();
    assert!(!scope.transition_pending);
    assert_eq!(
        complete_numbering_lease(&scope),
        Some(("B2C3".to_string(), 201, 300)),
        "new offline numbers are kept"
    );
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn an_ask_reopens_nothing_a_module_answer_closed() {
    let _lifecycle = isolate_lifecycle_for_test();
    forget_last_ask_for_test().await;
    let server = Server::giving(SESSION, 120);
    let terminal = store(&server);
    let db = &terminal.database.state;
    check_in(SESSION);

    // Verified and waiting for a person, then refused (401, 403, 404, 429, a
    // malformed answer).
    answer(db, true).unwrap();
    latch_authoritative_access_pending(start_authoritative_access_decision().unwrap()).unwrap();
    assert_eq!(ensure(db, true).await, RepairRight::Closed);
    assert_eq!(server.asks(), 0);
    assert_unverified_access_pending();

    // Refused while somebody's ask is on its way.
    answer(db, true).unwrap();
    let release = server.hold_next();
    let refusal = async {
        server.wait_until_asked().await;
        latch_authoritative_access_pending(start_authoritative_access_decision().unwrap()).unwrap();
        release.send(()).unwrap();
    };
    let (right, ()) = tokio::join!(ensure(db, true), refusal);
    assert_eq!(right, RepairRight::Closed);
    assert!(!has_right(&terminal));
    assert!(lifecycle_snapshot_for_test().access_blocked);
    assert_unverified_access_pending();
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn a_store_without_repairs_is_asked_about_nothing() {
    let _lifecycle = isolate_lifecycle_for_test();
    forget_last_ask_for_test().await;
    let server = Server::giving(SESSION, 120);
    let terminal = till(Kind::WithoutRepairs);
    fake_keyring::set("admin_dashboard_url", &server.url);
    check_in(SESSION);
    assert_eq!(
        ensure(&terminal.database.state, true).await,
        RepairRight::ModuleRequired
    );
    assert_eq!(server.asks(), 0);
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn repairs_removed_while_an_ask_is_on_its_way_stay_removed() {
    let _lifecycle = isolate_lifecycle_for_test();
    forget_last_ask_for_test().await;
    let server = Server::giving(SESSION, 120);
    let terminal = store(&server);
    let db = &terminal.database.state;
    check_in(SESSION);
    let release = server.hold_next();
    let removal = async {
        server.wait_until_asked().await;
        answer(db, false).unwrap();
        release.send(()).unwrap();
    };
    let (right, ()) = tokio::join!(ensure(db, true), removal);
    assert!(!held(right));
    assert!(!has_right(&terminal));
    assert_eq!(ensure(db, true).await, RepairRight::ModuleRequired);
    assert_eq!(server.asks(), 1);
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn a_person_without_the_permission_is_asked_about_once() {
    let _lifecycle = isolate_lifecycle_for_test();
    forget_last_ask_for_test().await;
    let server = Server::start(403, denied());
    let terminal = store(&server);
    let db = &terminal.database.state;
    queue_repair_row(&terminal);
    check_in(SESSION);

    for _ in 0..3 {
        assert_eq!(ensure(db, false).await, RepairRight::Denied);
        ensure_for_queue(db).await;
    }
    age_last_ask_for_test(Duration::from_secs(3 * 60 * 60)).await;
    assert_eq!(ensure(db, false).await, RepairRight::Denied);
    ensure_for_queue(db).await;
    assert_eq!(server.asks(), 1, "never on a timer, a setting or a sync");

    // The owner gives the permission and the person opens Repairs again.
    server.reply(200, granted(SESSION, 120, retained()));
    assert!(held(ensure(db, true).await));
    assert_eq!(server.asks(), 2);
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn a_refusal_is_one_persons_own() {
    let _lifecycle = isolate_lifecycle_for_test();
    forget_last_ask_for_test().await;
    let server = Server::start(403, denied());
    let terminal = store(&server);
    let db = &terminal.database.state;
    check_in(SESSION);
    assert_eq!(ensure(db, true).await, RepairRight::Denied);
    assert_eq!(
        ensure(db, true).await,
        RepairRight::Denied,
        "a screen that loads twice asks once"
    );
    assert_eq!(server.asks(), 1);

    check_in(OTHER_SESSION);
    server.reply(200, granted(OTHER_SESSION, 120, retained()));
    assert!(held(ensure(db, false).await));
    assert_eq!(server.asks(), 2);
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn a_server_that_does_not_answer_is_left_alone_for_a_minute() {
    let _lifecycle = isolate_lifecycle_for_test();
    forget_last_ask_for_test().await;
    let server = Server::start(503, "{}".to_string());
    let terminal = store(&server);
    let db = &terminal.database.state;
    check_in(SESSION);
    let before = fake_keyring::get(crate::storage::KEY_REPAIR_SCOPE_V1);

    for _ in 0..3 {
        assert_eq!(ensure(db, false).await, RepairRight::Unavailable);
    }
    assert_eq!(server.asks(), 1);
    assert_eq!(
        fake_keyring::get(crate::storage::KEY_REPAIR_SCOPE_V1),
        before,
        "a failed ask changes nothing on the till"
    );
    assert!(!lifecycle_snapshot_for_test().access_blocked);

    age_last_ask_for_test(Duration::from_secs(61)).await;
    server.reply(200, granted(SESSION, 120, retained()));
    assert!(held(ensure(db, false).await));
    assert_eq!(server.asks(), 2);
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn a_till_that_knows_it_is_offline_waits_for_nothing() {
    let _lifecycle = isolate_lifecycle_for_test();
    forget_last_ask_for_test().await;
    let server = Server::giving(SESSION, 120);
    let terminal = store(&server);
    let db = &terminal.database.state;
    check_in(SESSION);
    crate::order_notice_recovery::set_test_reachable(false);
    assert_eq!(ensure(db, true).await, RepairRight::Unavailable);
    assert_eq!(server.asks(), 0);

    crate::order_notice_recovery::set_test_reachable(true);
    assert!(held(ensure(db, true).await));
    crate::order_notice_recovery::set_test_reachable(false);
    assert!(held(ensure(db, true).await), "a saved right works offline");
    assert_eq!(server.asks(), 1);
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn calls_at_the_same_moment_share_one_ask() {
    let _lifecycle = isolate_lifecycle_for_test();
    forget_last_ask_for_test().await;
    let server = Server::giving(SESSION, 120);
    let terminal = store(&server);
    let db = &terminal.database.state;
    queue_repair_row(&terminal);
    check_in(SESSION);
    let release = server.hold_next();
    let answer = async {
        server.wait_until_asked().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        release.send(()).unwrap();
    };
    let (first, second, third, (), ()) = tokio::join!(
        ensure(db, true),
        ensure(db, false),
        ensure(db, false),
        ensure_for_queue(db),
        answer
    );
    assert!(held(first) && held(second) && held(third));
    assert_eq!(server.asks(), 1);
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn the_right_of_a_person_who_left_is_not_kept() {
    let _lifecycle = isolate_lifecycle_for_test();
    forget_last_ask_for_test().await;
    let server = Server::giving(SESSION, 120);
    let terminal = store(&server);
    let db = &terminal.database.state;
    check_in(SESSION);
    let release = server.hold_next();
    let handover = async {
        server.wait_until_asked().await;
        check_in(OTHER_SESSION);
        release.send(()).unwrap();
    };
    let (right, ()) = tokio::join!(ensure(db, true), handover);
    assert!(!held(right));
    assert!(!has_right(&terminal));
    assert!(fake_keyring::get(crate::storage::KEY_REPAIR_ACTOR_ATTESTATION_V1).is_none());

    server.reply(200, granted(OTHER_SESSION, 120, retained()));
    assert!(
        held(ensure(db, false).await),
        "the next person is asked for"
    );
    assert_eq!(server.asks(), 2);
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn a_module_read_does_not_undo_an_ask_it_waited_for() {
    let _lifecycle = isolate_lifecycle_for_test();
    forget_last_ask_for_test().await;
    let server = Server::giving(SESSION, 120);
    let terminal = store(&server);
    let db = &terminal.database.state;
    check_in(SESSION);
    let pending = answer(db, true).unwrap();
    assert!(held(ensure(db, true).await));
    assert_eq!(
        crate::commands::modules::finalize_repair_access_if_signed_in(db, &access(), &pending)
            .await
            .unwrap(),
        "enabled"
    );
    assert!(has_right(&terminal));
    assert_eq!(server.asks(), 1);
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn a_right_in_use_is_renewed_before_it_ends_and_never_lost_by_it() {
    let _lifecycle = isolate_lifecycle_for_test();
    forget_last_ask_for_test().await;
    let server = Server::giving(SESSION, 30);
    let terminal = store(&server);
    let db = &terminal.database.state;
    check_in(SESSION);
    assert!(held(ensure(db, true).await));
    assert_eq!(ensure(db, false).await, RepairRight::Held { renew: true });
    renew(db).await;
    assert_eq!(server.asks(), 1, "asked a moment ago");

    age_last_ask_for_test(Duration::from_secs(30 * 60)).await;
    server.reply(503, "{}".to_string());
    renew(db).await;
    assert_eq!(server.asks(), 2);
    assert!(has_right(&terminal), "a failed renewal keeps the right");
    server.reply(403, blocked());
    age_last_ask_for_test(Duration::from_secs(30 * 60)).await;
    renew(db).await;
    assert_eq!(server.asks(), 3);
    assert!(has_right(&terminal), "the person was not refused");

    forget_last_ask_for_test().await;
    server.reply(200, granted(SESSION, 120, retained()));
    renew(db).await;
    assert_eq!(ensure(db, false).await, RepairRight::Held { renew: false });
    forget_last_ask_for_test().await;
    renew(db).await;
    assert_eq!(server.asks(), 4, "nothing to renew for another hour");
}

/// Founder, 08/12/2026, «Ναι, να φύγει»: no end after two hours.
#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn without_the_internet_a_right_lasts_as_long_as_the_session() {
    let _lifecycle = isolate_lifecycle_for_test();
    forget_last_ask_for_test().await;
    let server = Server::giving(SESSION, 120);
    let terminal = store(&server);
    let db = &terminal.database.state;
    queue_repair_row(&terminal);
    check_in(SESSION);
    crate::order_notice_recovery::set_test_reachable(false);

    for minutes_old in [1, 60, 5 * 60] {
        save_right(SESSION, -minutes_old, 60);
        assert!(has_right(&terminal));
        for opened in [true, false] {
            assert_eq!(ensure(db, opened).await, RepairRight::Held { renew: true });
        }
        renew(db).await;
        ensure_for_queue(db).await;
        assert!(has_right(&terminal));
    }

    save_right(SESSION, -5 * 60, 0);
    assert!(!has_right(&terminal), "the session ended");
    assert_eq!(ensure(db, true).await, RepairRight::Unavailable);
    assert_eq!(server.asks(), 0);
}

/// The till's own sign-in: a PIN that names nobody, new at every sign-in.
fn sign_in() {
    let session = serde_json::json!({
        "sessionId": uuid::Uuid::new_v4().to_string(),
        "staffId": "admin-user",
        "staffName": "Administrator",
        "terminalId": TERMINAL,
    });
    crate::storage::session_set(&session.to_string()).unwrap();
}

/// A check-in the server accepted, `ago` minutes ago, with a session that ends
/// in `ends` minutes.
fn server_check_in(session: &str, ago: i64, ends: i64) {
    let now = chrono::Utc::now();
    crate::hosted_staff_sessions::record_check_in(
        &crate::hosted_staff_sessions::check_in_reply(
            STAFF,
            session,
            TERMINAL,
            "cashier",
            &[],
            now + chrono::Duration::minutes(ends),
        ),
        STAFF,
        now - chrono::Duration::minutes(ago),
    );
}

fn start_shift(terminal: &Terminal) {
    let connection = terminal.database.state.conn.lock().unwrap();
    connection
        .execute(
            "INSERT INTO staff_shifts (id, staff_id, staff_name, branch_id, terminal_id, role_type,
                 check_in_time, status, created_at, updated_at)
             VALUES ('shift', ?1, 'Maria', ?2, ?3, 'cashier', ?4, 'active', ?4, ?4)",
            params![STAFF, BRANCH, TERMINAL, chrono::Utc::now().to_rfc3339()],
        )
        .unwrap();
}

/// What the screen does once the till is signed in: publish who is on shift.
fn publish(terminal: &Terminal) {
    let prepared = {
        let connection = terminal.database.state.conn.lock().unwrap();
        crate::commands::repairs::prepare_repair_shift_actor_in(
            &connection,
            STAFF,
            chrono::Utc::now(),
        )
        .expect("on shift, with a check-in session")
    };
    crate::commands::repairs::publish_prepared_repair_shift_actor(prepared).unwrap();
}

/// The till closes and opens again: only its files and its keyring remain.
fn reopen(terminal: Terminal, lifecycle: &RepairLifecycleTestIsolation) -> Terminal {
    let Terminal { database, _keyring } = terminal;
    let database = Arc::try_unwrap(database).ok().expect("one till").restart();
    lifecycle.reset();
    crate::storage::reset_test_repair_session_eligibility();
    Terminal {
        database: Arc::new(database),
        _keyring,
    }
}

/// The module question of a till without the internet.
fn unanswered_module_question(db: &crate::db::DbState) {
    let decision = start_authoritative_access_decision().unwrap();
    let _ = retain_verified_access_after_network_failure(db, decision);
}

/// Founder, 08/12/2026, «Ναι, διόρθωσέ το»: a till that opened again without the
/// internet kept Repairs closed until the connection was back.
#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn a_till_that_opens_again_without_the_internet_keeps_the_right() {
    let lifecycle = isolate_lifecycle_for_test();
    for (question_before, question_after) in [(true, false), (false, true), (true, true)] {
        forget_last_ask_for_test().await;
        crate::order_notice_recovery::set_test_reachable(true);
        let server = Server::giving(SESSION, 120);
        let terminal = store(&server);
        server_check_in(SESSION, 1, 8 * 60);
        start_shift(&terminal);
        sign_in();
        publish(&terminal);
        assert!(held(ensure(&terminal.database.state, true).await));
        let right = saved_right();

        crate::order_notice_recovery::set_test_reachable(false);
        let terminal = reopen(terminal, &lifecycle);
        let db = &terminal.database.state;
        crate::reconcile_native_startup(db, || {})
            .await
            .expect("the binding is healthy")
            .expect("nothing to clean");
        // The stored sign-in is of the run that ended; the till shows the PIN.
        crate::commands::auth::expire_stored_sign_in(db).unwrap();
        assert!(crate::storage::session_get().is_none());
        if question_before {
            unanswered_module_question(db);
        }
        assert_eq!(ensure(db, true).await, RepairRight::SignedOut);

        sign_in();
        assert!(
            !held(ensure(db, true).await),
            "the till's own sign-in names nobody"
        );
        publish(&terminal);
        if question_after {
            unanswered_module_question(db);
        }
        assert!(held(ensure(db, true).await));
        assert!(has_right(&terminal));
        assert_eq!(saved_right(), right);
        assert_eq!(server.asks(), 1, "nothing was asked again");
    }
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn what_ends_a_right_ends_it_also_around_a_restart() {
    let lifecycle = isolate_lifecycle_for_test();
    for case in [
        "nothing",
        "somebody else checked out",
        "signed out, closed",
        "shift ended, closed",
        "check-in session over, closed",
        "keyring of check-ins unreadable",
        "signed out by the screen alone",
        "checked out at the PIN",
        "checked out before being published",
        "checked in again",
        "checked in again without a session",
        "somebody else published",
        "a person signed in to the till",
        "a sign-in nobody can read",
    ] {
        forget_last_ask_for_test().await;
        let server = Server::giving(SESSION, 120);
        let terminal = store(&server);
        server_check_in(SESSION, 1, 8 * 60);
        start_shift(&terminal);
        sign_in();
        publish(&terminal);
        save_right(SESSION, 60, 8 * 60);
        match case {
            "signed out, closed" => {
                crate::storage::session_clear().unwrap();
                let connection = terminal.database.state.conn.lock().unwrap();
                crate::hosted_staff_sessions::forget_on_shift(&connection);
            }
            "shift ended, closed" => {
                let connection = terminal.database.state.conn.lock().unwrap();
                connection
                    .execute("UPDATE staff_shifts SET status = 'closed'", [])
                    .unwrap();
            }
            "check-in session over, closed" => server_check_in(SESSION, 60, -1),
            "keyring of check-ins unreadable" => fake_keyring::fail_reads_for(
                &format!("{}{STAFF}", crate::hosted_staff_sessions::KEY_PREFIX),
                "test-read-failure",
            ),
            _ => {}
        }

        let terminal = reopen(terminal, &lifecycle);
        let db = &terminal.database.state;
        if case == "signed out by the screen alone" {
            crate::commands::auth::auth_secure_session_clear()
                .await
                .unwrap();
        } else {
            crate::commands::auth::expire_stored_sign_in(db).unwrap();
        }
        let somebody = serde_json::json!({
            "sessionId": OTHER_SESSION,
            "staffId": OTHER_SESSION,
            "organizationId": ORG,
            "branchId": BRANCH,
            "terminalId": TERMINAL,
        })
        .to_string();
        match case {
            "somebody else checked out" => {
                sign_in();
                crate::hosted_staff_sessions::forget(OTHER_SESSION);
                crate::storage::repair_shift_session_clear(Some(OTHER_SESSION)).unwrap();
            }
            "checked out at the PIN" => crate::hosted_staff_sessions::forget(STAFF),
            "checked out before being published" => {
                sign_in();
                crate::hosted_staff_sessions::forget(STAFF);
            }
            "checked in again" => server_check_in(OTHER_SESSION, 0, 8 * 60),
            "checked in again without a session" => {
                crate::hosted_staff_sessions::record_check_in(
                    &serde_json::json!({ "success": true, "staff_id": STAFF }),
                    STAFF,
                    chrono::Utc::now(),
                );
            }
            "somebody else published" => {
                sign_in();
                crate::storage::repair_shift_session_set(&somebody).unwrap();
            }
            "a person signed in to the till" => crate::storage::session_set(&somebody).unwrap(),
            "a sign-in nobody can read" => crate::storage::session_set("{").unwrap(),
            _ => sign_in(),
        }
        assert_eq!(
            saved_right().is_some(),
            matches!(case, "nothing" | "somebody else checked out"),
            "{case}"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn an_old_word_is_renewed_behind_the_person_and_survives_a_failure() {
    let _lifecycle = isolate_lifecycle_for_test();
    forget_last_ask_for_test().await;
    let server = Server::start(503, "{}".to_string());
    let terminal = store(&server);
    let db = &terminal.database.state;
    check_in(SESSION);
    save_right(SESSION, -30, 300);
    let old = saved_right();

    renew(db).await;
    renew(db).await;
    assert_eq!(server.asks(), 1, "left alone for a minute");
    let mut asks = 1;
    for (status, body, wait) in [
        (429, "{}".to_string(), 61),
        (500, "{}".to_string(), 61),
        (409, blocked(), 61),
        (403, blocked(), 30 * 60),
        (403, "<html>".to_string(), 30 * 60),
        // The right code with another status is not the server's refusal.
        (500, denied(), 30 * 60),
    ] {
        server.reply(status, body);
        age_last_ask_for_test(Duration::from_secs(wait)).await;
        renew(db).await;
        asks += 1;
        assert_eq!(server.asks(), asks, "{status}");
        assert_eq!(saved_right(), old, "{status} says nothing about the person");
        assert!(has_right(&terminal));
    }

    server.reply(200, granted(SESSION, 120, retained()));
    age_last_ask_for_test(Duration::from_secs(61)).await;
    renew(db).await;
    assert_eq!(ensure(db, false).await, RepairRight::Held { renew: false });
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn the_servers_refusal_of_a_person_ends_their_right() {
    let _lifecycle = isolate_lifecycle_for_test();
    let server = Server::start(403, denied());
    let terminal = store(&server);
    let db = &terminal.database.state;
    check_in(SESSION);
    let expired = serde_json::json!({ "code": "REPAIR_EXPIRED_SESSION" }).to_string();
    let mut asks = 0;
    for (status, body) in [(403, denied()), (409, expired)] {
        server.reply(status, body);
        for fresh in [-30, 30] {
            forget_last_ask_for_test().await;
            save_right(SESSION, fresh, 300);
            assert!(has_right(&terminal));
            renew(db).await;
            asks += 1;
            assert_eq!(server.asks(), asks);
            assert!(saved_right().is_none(), "{status}");
            assert!(!has_right(&terminal));
            assert_eq!(ensure(db, false).await, RepairRight::Denied);
        }
    }
    assert!(!lifecycle_snapshot_for_test().access_blocked);

    // The permission comes back and the person opens Repairs.
    age_last_ask_for_test(Duration::from_secs(11)).await;
    server.reply(200, granted(SESSION, 120, retained()));
    assert!(held(ensure(db, true).await));
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn a_refusal_does_not_touch_the_right_of_the_next_person() {
    let _lifecycle = isolate_lifecycle_for_test();
    forget_last_ask_for_test().await;
    let server = Server::start(403, denied());
    let terminal = store(&server);
    let db = &terminal.database.state;
    check_in(SESSION);
    save_right(SESSION, -30, 300);
    let release = server.hold_next();
    let handover = async {
        server.wait_until_asked().await;
        check_in(OTHER_SESSION);
        save_right(OTHER_SESSION, 120, 300);
        release.send(()).unwrap();
    };
    let ((), ()) = tokio::join!(renew(db), handover);
    assert_eq!(server.asks(), 1);
    assert!(has_right(&terminal));
    assert_eq!(ensure(db, true).await, RepairRight::Held { renew: false });
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn queued_repairs_ask_when_the_servers_word_is_old() {
    let _lifecycle = isolate_lifecycle_for_test();
    forget_last_ask_for_test().await;
    let server = Server::start(503, "{}".to_string());
    let terminal = store(&server);
    let db = &terminal.database.state;
    queue_repair_row(&terminal);
    check_in(SESSION);
    save_right(SESSION, 1, 300);
    ensure_for_queue(db).await;
    assert_eq!(server.asks(), 0, "a fresh word is enough to send");

    save_right(SESSION, -1, 300);
    for _ in 0..3 {
        ensure_for_queue(db).await;
    }
    assert_eq!(
        server.asks(),
        1,
        "a server that does not answer is left alone"
    );
    assert!(has_right(&terminal), "work goes on meanwhile");

    age_last_ask_for_test(Duration::from_secs(61)).await;
    server.reply(200, granted(SESSION, 120, retained()));
    ensure_for_queue(db).await;
    assert_eq!(server.asks(), 2);
    assert_eq!(ensure(db, false).await, RepairRight::Held { renew: false });

    // Refused: the row stays for somebody who has the right.
    forget_last_ask_for_test().await;
    save_right(SESSION, -1, 300);
    server.reply(403, denied());
    for _ in 0..3 {
        ensure_for_queue(db).await;
    }
    assert_eq!(server.asks(), 3);
    assert!(!has_right(&terminal));
    let status: String = db
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT status FROM parity_sync_queue WHERE id = ?1",
            [OPERATION],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "pending");
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn queued_repairs_that_waited_for_the_right_are_due_when_it_arrives() {
    let _lifecycle = isolate_lifecycle_for_test();
    forget_last_ask_for_test().await;
    let server = Server::giving(SESSION, 120);
    let terminal = store(&server);
    let db = &terminal.database.state;
    queue_repair_row(&terminal);
    let park = |code: &str| {
        let connection = db.conn.lock().unwrap();
        connection
            .execute(
                "UPDATE parity_sync_queue SET error_message = ?1, next_retry_at = ?2 WHERE id = ?3",
                rusqlite::params![code, "2099-01-01T00:00:00Z", OPERATION],
            )
            .unwrap();
    };
    let retry_at = || -> Option<String> {
        let connection = db.conn.lock().unwrap();
        connection
            .query_row(
                "SELECT next_retry_at FROM parity_sync_queue WHERE id = ?1",
                [OPERATION],
                |row| row.get(0),
            )
            .unwrap()
    };
    park("REPAIR_ACTOR_EXPIRED");
    ensure_for_queue(db).await;
    assert_eq!(server.asks(), 0, "nobody is on shift");
    assert!(retry_at().is_some());

    check_in(SESSION);
    ensure_for_queue(db).await;
    assert_eq!(server.asks(), 1);
    assert!(has_right(&terminal));
    assert_eq!(
        retry_at(),
        None,
        "sent at the next sync, not in half an hour"
    );

    // A row waiting for something else keeps its own time.
    check_in(OTHER_SESSION);
    park("REPAIR_API_ORIGIN_INVALID");
    server.reply(200, granted(OTHER_SESSION, 120, retained()));
    ensure_for_queue(db).await;
    assert_eq!(server.asks(), 2);
    assert!(retry_at().is_some());
}
