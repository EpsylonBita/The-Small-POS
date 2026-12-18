use super::*;
use rusqlite::params;
use serde_json::json;
use std::collections::HashMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

fn clear_terminal_identity() {
    // Tests must not mutate the shared OS keyring used by the live POS app.
}

const TEST_TERMINAL_ID: &str = "terminal-test";
const TEST_BRANCH_ID: &str = "11111111-1111-1111-1111-111111111111";
const TEST_MENU_ITEM_ID: &str = "22222222-2222-2222-2222-222222222222";

#[test]
fn store_menu_mutation_waits_for_its_original_store() {
    let conn = test_connection();
    for (key, value) in [
        ("organization_id", "org-1"),
        ("branch_id", "store-a"),
        ("terminal_id", "till"),
    ] {
        crate::db::set_setting(&conn, "terminal", key, value).unwrap();
    }
    let id = enqueue_payload_item(
        &conn,
        "menu_subcategories",
        "original-id",
        "UPDATE",
        &json!({"id":"original-id","is_available":false}),
        Some(0),
        Some("catalog"),
        Some("manual"),
        Some(1),
    )
    .unwrap();
    let raw: String = conn
        .query_row(
            "SELECT data FROM parity_sync_queue WHERE id=?1",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    let payload: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(payload["branch_id"], "store-a");
    let item = queue_item("menu_subcategories", "UPDATE", "original-id", payload);
    assert!(matches!(
        prepare_request(&conn, &item).unwrap(),
        RequestPreparation::Ready(_)
    ));
    crate::db::set_setting(&conn, "terminal", "branch_id", "store-b").unwrap();
    assert!(
        matches!(prepare_request(&conn, &item).unwrap(), RequestPreparation::Deferred { reason } if reason == "MENU_STORE_SCOPE_MISMATCH")
    );
    let kept: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE id=?1",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kept, 1);
}

fn review_batch(conn: &Connection, count: usize) -> (Vec<EnqueueInput>, Vec<String>) {
    seed_foreground_table_scope(conn);
    let source = "11111111-1111-4111-8111-111111111111";
    let inputs:Vec<_>=(0..count).map(|index|EnqueueInput{table_name:"restaurant_table_session_item_transfers".into(),record_id:source.into(),operation:"INSERT".into(),organization_id:"org-1".into(),module_type:Some("table_service".into()),priority:Some(index as i64),conflict_strategy:Some("server-wins".into()),version:Some(1),data:json!({"source_session_id":source,"target_table_id":"44444444-4444-4444-8444-444444444444","order_item_id":format!("line-{index}"),"quantity":1,"client_batch_id":"review-batch","client_batch_index":index,"client_event_id":format!("review-event-{index}")}).to_string()}).collect();
    let ids = enqueue_table_transfer_batch(conn, &inputs).unwrap();
    (inputs, ids)
}
fn review_snapshot(id: &str, table: &str, revision: i64) -> Value {
    json!({"id":id,"organization_id":"org-1","branch_id":TEST_BRANCH_ID,"active_order_id":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","status":"open","snapshot_revision":revision,"order":{"id":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","owner_terminal_id":"33333333-3333-4333-8333-333333333333","table_session_id":"11111111-1111-4111-8111-111111111111","order_items":[{"id":"line","quantity":1}]},"items":[{"table_session_id":id,"organization_id":"org-1","branch_id":TEST_BRANCH_ID,"quantity":1,"paid_quantity":0}],"payments":[],"balance":{"order_total":10,"paid_total":0,"tip_total":0,"outstanding_balance":10},"tables":[{"table_id":table,"released_at":null}]})
}
fn review_answer() -> Value {
    json!({"success":true,"source_session":review_snapshot("11111111-1111-4111-8111-111111111111","55555555-5555-4555-8555-555555555555",2),"target_session":review_snapshot("22222222-2222-4222-8222-222222222222","44444444-4444-4444-8444-444444444444",2)})
}
#[test]
fn replay_customer_alias_survives_bootstrap_without_a_phone_directory() {
    let conn = test_connection();
    for (key, value) in [
        ("group_organization_id", "org-1"),
        ("group_branch_id", "store"),
        ("group_terminal_id", "till"),
        ("group_id", "first"),
    ] {
        crate::db::set_setting(&conn, "terminal", key, value).unwrap();
    }
    crate::db::set_setting(
        &conn,
        "local",
        "customer_replay_aliases_v1",
        r#"[{"id":"canonical","local_customer_id":"cust-local"}]"#,
    )
    .unwrap();
    assert_eq!(
        synced_office_customer_id(&conn, "cust-local").as_deref(),
        Some("canonical")
    );
    crate::db::set_setting(&conn, "terminal", "group_id", "second").unwrap();
    assert!(synced_office_customer_id(&conn, "cust-local").is_none());
}

#[test]
fn table_mutation_review_batch_claims_head_then_waits_for_canonical_ack() {
    let conn = test_connection();
    let (inputs, ids) = review_batch(&conn, 3);
    let head = dequeue(&conn).unwrap().unwrap();
    assert_eq!(
        head.id, ids[0],
        "higher suffix priority cannot reorder a batch"
    );
    assert!(dequeue(&conn).unwrap().is_none());
    assert!(renderer_dequeue(&conn).unwrap().is_none());
    assert!(peek(&conn).unwrap().is_none());
    assert!(renderer_peek(&conn).unwrap().is_none());
    assert!(renderer_retry_and_dequeue_exact(&conn, &ids[2])
        .unwrap_err()
        .starts_with("TABLE_MUTATION_BLOCKED"));
    let body: Value = serde_json::from_str(&inputs[0].data).unwrap();
    assert!(retain_table_mutation(
        &conn,
        "POST",
        "/api/pos/table-sessions/11111111-1111-4111-8111-111111111111/items/transfer",
        Some(&body),
        "org-1",
        TEST_BRANCH_ID,
        "33333333-3333-4333-8333-333333333333"
    )
    .unwrap_err()
    .starts_with("TABLE_MUTATION_RETAINED"));
    fail_table_mutation(&conn, &head, "unknown timeout", false).unwrap();
    assert!(dequeue(&conn).unwrap().is_none());
    let replay = retain_table_mutation(
        &conn,
        "POST",
        "/api/pos/table-sessions/11111111-1111-4111-8111-111111111111/items/transfer",
        Some(&body),
        "org-1",
        TEST_BRANCH_ID,
        "33333333-3333-4333-8333-333333333333",
    )
    .unwrap()
    .unwrap();
    assert_eq!(replay.data, head.data);
    acknowledge_table_mutation(&conn, &replay, &review_answer()).unwrap();
    assert_eq!(dequeue(&conn).unwrap().unwrap().id, ids[1]);
}

#[test]
fn table_mutation_review_foreground_and_background_race_claim_only_head() {
    let (fixture, conn) = FileBackedTestDb::new("table-foreground-background-race");
    let (inputs, ids) = review_batch(&conn, 3);
    drop(conn);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    let path = fixture.path.clone();
    let start = barrier.clone();
    let body: Value = serde_json::from_str(&inputs[0].data).unwrap();
    let foreground = std::thread::spawn(move || {
        let conn = Connection::open(path).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        start.wait();
        retain_table_mutation(
            &conn,
            "POST",
            "/api/pos/table-sessions/11111111-1111-4111-8111-111111111111/items/transfer",
            Some(&body),
            "org-1",
            TEST_BRANCH_ID,
            "33333333-3333-4333-8333-333333333333",
        )
    });
    let path = fixture.path.clone();
    let start = barrier.clone();
    let background = std::thread::spawn(move || {
        let conn = Connection::open(path).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        start.wait();
        dequeue(&conn)
    });
    barrier.wait();
    let answers = [foreground.join().unwrap(), background.join().unwrap()];
    let claims: Vec<_> = answers
        .iter()
        .filter_map(|answer| answer.as_ref().ok().and_then(Option::as_ref))
        .collect();
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].id, ids[0]);
    for error in answers.iter().filter_map(|answer| answer.as_ref().err()) {
        assert!(error.starts_with("TABLE_MUTATION_RETAINED"));
    }
    let conn = Connection::open(&fixture.path).unwrap();
    assert!(dequeue(&conn).unwrap().is_none());
    assert!(renderer_dequeue(&conn).unwrap().is_none());
}

#[tokio::test]
#[serial_test::serial]
async fn table_mutation_review_background_409_cannot_retire_unknown_original_as_server_wins() {
    clear_terminal_identity();
    let conn = test_connection();
    let (_, ids) = review_batch(&conn, 2);
    crate::table_session_cache::save(
        &conn,
        &review_snapshot(
            "22222222-2222-4222-8222-222222222222",
            "44444444-4444-4444-8444-444444444444",
            1,
        ),
    )
    .unwrap();
    let head = dequeue(&conn).unwrap().unwrap();
    fail_table_mutation(&conn, &head, "unknown response", false).unwrap();
    conn.execute(
        "UPDATE parity_sync_queue SET next_retry_at=NULL WHERE id=?1",
        [&head.id],
    )
    .unwrap();
    let shared = std::sync::Arc::new(std::sync::Mutex::new(conn));
    let process_conn = shared.clone();
    let (url, observed, release, server) = spawn_blocked_first_response_server(MockResponse::json(
        409,
        r#"{"success":false,"error":"stale conflict","version":9}"#,
    ))
    .await;
    let process =
        tokio::spawn(async move { process_queue(&process_conn, &url, "test-api-key").await });
    tokio::time::timeout(Duration::from_secs(5), observed)
        .await
        .expect("table original must dispatch")
        .unwrap();
    release.send(()).unwrap();
    let result = process.await.unwrap().unwrap();
    assert_eq!(result.processed, 0);
    assert_eq!(result.failed, 1);
    let requests = server.await.unwrap();
    assert_eq!(
        requests.len(),
        1,
        "table replay cannot fetch/apply a generic server-wins record"
    );
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    let original: Value = serde_json::from_str(&head.data).unwrap();
    assert_eq!(body["client_event_id"], original["client_event_id"]);
    let conn = shared.lock().unwrap();
    assert!(table_mutation_is_unresolved(&conn, &head).unwrap());
    assert_eq!(get_length(&conn).unwrap(), ids.len() as i64);
    assert!(require_table_mutations_resolved(
        &conn,
        "org-1",
        "11111111-1111-4111-8111-111111111111"
    )
    .is_err());
    assert!(require_table_mutations_resolved(
        &conn,
        "org-1",
        "22222222-2222-4222-8222-222222222222"
    )
    .is_err());
}
#[test]
fn table_mutation_review_refusal_quarantines_suffix_across_restart_and_every_retry() {
    let (fixture, conn) = FileBackedTestDb::new("table-refused-suffix");
    let (_, ids) = review_batch(&conn, 3);
    let bodies: Vec<String> = ids
        .iter()
        .map(|id| {
            conn.query_row(
                "SELECT data FROM parity_sync_queue WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .unwrap()
        })
        .collect();
    let head = dequeue(&conn).unwrap().unwrap();
    assert_eq!(
        fail_table_mutation(
            &conn,
            &head,
            "HTTP 409: TABLE_MUTATION_FIRST_DISPATCH_REFUSED conflict",
            true
        )
        .unwrap(),
        2
    );
    assert_eq!(
        renderer_get_length(&conn).unwrap(),
        3,
        "Health still sees retained refusal/quarantine originals"
    );
    assert_eq!(renderer_items_by_id(&conn, &ids).unwrap().len(), 3);
    assert_eq!(
        renderer_list_conflict_audit_entries(&conn, 20)
            .unwrap()
            .len(),
        3
    );
    drop(conn);
    let conn = Connection::open(&fixture.path).unwrap();
    for id in &ids {
        assert!(retry_item(&conn, id)
            .unwrap_err()
            .starts_with("TABLE_MUTATION_BLOCKED"));
        assert!(renderer_retry_item(&conn, id)
            .unwrap_err()
            .starts_with("TABLE_MUTATION_BLOCKED"));
        assert!(renderer_retry_and_dequeue_exact(&conn, id)
            .unwrap_err()
            .starts_with("TABLE_MUTATION_BLOCKED"));
    }
    assert_eq!(
        retry_items_by_module(&conn, "table_service")
            .unwrap()
            .retried,
        0
    );
    assert_eq!(
        renderer_retry_items_by_module(&conn, "table_service")
            .unwrap()
            .retried,
        0
    );
    assert!(dequeue(&conn).unwrap().is_none());
    assert!(renderer_dequeue(&conn).unwrap().is_none());
    assert!(peek(&conn).unwrap().is_none());
    assert!(renderer_peek(&conn).unwrap().is_none());
    assert_eq!(conn.query_row("SELECT count(*) FROM conflict_audit_log WHERE resolution IN ('TABLE_MUTATION_FIRST_DISPATCH_REFUSED','TABLE_MUTATION_BATCH_SUFFIX_QUARANTINED')",[],|row|row.get::<_,i64>(0)).unwrap(),3);
    for (index, id) in ids.iter().enumerate() {
        let raw: String = conn
            .query_row(
                "SELECT data FROM parity_sync_queue WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(raw, bodies[index]);
    }
    assert!(require_table_mutations_resolved(
        &conn,
        "org-1",
        "11111111-1111-4111-8111-111111111111"
    )
    .is_ok());
}
#[test]
fn table_mutation_review_legacy_refusal_cannot_release_an_attempted_suffix_or_trust_5xx_text() {
    let conn = test_connection();
    let (_, ids) = review_batch(&conn, 3);
    let head = dequeue(&conn).unwrap().unwrap();
    // Simulate a pre-fix suffix race. Its attempted immutable original stays
    // ambiguous, while only the provably untouched final suffix is parked.
    conn.execute("UPDATE parity_sync_queue SET status='pending',claim_generation=1,last_attempt='2026-10-08T00:00:00Z',attempts=1 WHERE id=?1",[&ids[1]]).unwrap();
    assert_eq!(
        fail_table_mutation(
            &conn,
            &head,
            "HTTP 409: TABLE_MUTATION_FIRST_DISPATCH_REFUSED conflict",
            true
        )
        .unwrap(),
        1
    );
    assert!(table_mutation_is_unresolved(&conn,&conn.query_row("SELECT id,table_name,record_id,operation,data,organization_id,created_at,attempts,last_attempt,error_message,next_retry_at,retry_delay_ms,priority,module_type,conflict_strategy,version,claim_generation,status FROM parity_sync_queue WHERE id=?1",[&ids[1]],map_internal_queue_item).unwrap()).unwrap());
    let conn = test_connection();
    let (_, ids) = review_batch(&conn, 2);
    let head = dequeue(&conn).unwrap().unwrap();
    fail_table_mutation(
        &conn,
        &head,
        "HTTP 500: TABLE_MUTATION_FIRST_DISPATCH_REFUSED network failure",
        false,
    )
    .unwrap();
    conn.execute(
        "UPDATE parity_sync_queue SET status='failed' WHERE id=?1",
        [&head.id],
    )
    .unwrap();
    assert_eq!(
        retry_transaction(&conn, quarantine_existing_refused_table_batches).unwrap(),
        0
    );
    assert!(table_mutation_is_unresolved(&conn, &head).unwrap());
    assert!(!table_mutation_terminal(&conn, &ids[1]).unwrap());
}
#[test]
fn table_mutation_review_target_fence_survives_restart_until_both_checks_ack() {
    let (fixture, conn) = FileBackedTestDb::new("table-target-fence");
    seed_foreground_table_scope(&conn);
    let source = "11111111-1111-4111-8111-111111111111";
    let target = "22222222-2222-4222-8222-222222222222";
    let table = "44444444-4444-4444-8444-444444444444";
    crate::table_session_cache::save(&conn, &review_snapshot(target, table, 1)).unwrap();
    let body = json!({"quantity":1,"order_item_id":"line","target_table_id":table,"client_event_id":"target-original"});
    let path = format!("/api/pos/table-sessions/{source}/items/transfer");
    let original = retain_table_mutation(
        &conn,
        "POST",
        &path,
        Some(&body),
        "org-1",
        TEST_BRANCH_ID,
        "33333333-3333-4333-8333-333333333333",
    )
    .unwrap()
    .unwrap();
    fail_table_mutation(&conn, &original, "unknown timeout", false).unwrap();
    drop(conn);
    let conn = Connection::open(&fixture.path).unwrap();
    assert!(require_table_mutations_resolved(&conn, "org-1", target)
        .unwrap_err()
        .starts_with("TABLE_MUTATION_BLOCKED"));
    assert!(require_table_mutations_resolved(&conn, "different-org", target).is_ok());
    assert!(retain_table_mutation(
        &conn,
        "PATCH",
        &format!("/api/pos/table-sessions/{target}"),
        Some(&json!({"action":"close","client_event_id":"new-target-close"})),
        "org-1",
        TEST_BRANCH_ID,
        "33333333-3333-4333-8333-333333333333"
    )
    .unwrap_err()
    .starts_with("TABLE_MUTATION_BLOCKED"));
    assert!(retain_table_mutation(&conn,"POST","/api/pos/table-sessions/66666666-6666-4666-8666-666666666666/items/transfer",Some(&json!({"quantity":1,"order_item_id":"other","target_table_id":table,"client_event_id":"other-transfer"})),"org-1",TEST_BRANCH_ID,"33333333-3333-4333-8333-333333333333").unwrap_err().starts_with("TABLE_MUTATION_BLOCKED"));
    assert_eq!(get_length(&conn).unwrap(), 1);
    crate::db::set_setting(
        &conn,
        "terminal",
        "branch_id",
        "77777777-7777-4777-8777-777777777777",
    )
    .unwrap();
    assert!(require_table_mutations_resolved(&conn, "org-1", target).is_ok());
    crate::db::set_setting(&conn, "terminal", "branch_id", TEST_BRANCH_ID).unwrap();
    let replay = retain_table_mutation(
        &conn,
        "POST",
        &path,
        Some(&body),
        "org-1",
        TEST_BRANCH_ID,
        "33333333-3333-4333-8333-333333333333",
    )
    .unwrap()
    .unwrap();
    assert_eq!(replay.data, original.data);
    acknowledge_table_mutation(&conn, &replay, &review_answer()).unwrap();
    assert!(require_table_mutations_resolved(&conn, "org-1", target).is_ok());
}

#[test]
fn table_mutation_original_survives_restart_and_prevents_fresh_identity() {
    let (fixture, conn) = FileBackedTestDb::new("foreground-table-original");
    crate::db::set_setting(&conn, "terminal", "__ignore_keyring", "1").unwrap();
    seed_terminal_context(&conn);
    let path = "/api/pos/table-sessions/11111111-1111-4111-8111-111111111111/items/transfer";
    let body = json!({"order_item_id":"item-1","quantity":1,"target_table_id":"table-2","client_event_id":"original-transfer","expected_updated_at":"captured-revision"});
    let original = retain_table_mutation(
        &conn,
        "POST",
        path,
        Some(&body),
        "org-1",
        TEST_BRANCH_ID,
        TEST_TERMINAL_ID,
    )
    .unwrap()
    .unwrap();
    assert_eq!(original.status, "processing");
    assert!(require_table_mutations_resolved(
        &conn,
        "org-1",
        "11111111-1111-4111-8111-111111111111"
    )
    .is_err());
    assert!(require_table_mutations_resolved(
        &conn,
        "different-org",
        "11111111-1111-4111-8111-111111111111"
    )
    .is_ok());
    assert_eq!(get_length(&conn).unwrap(), 1);
    assert!(
        dequeue(&conn).unwrap().is_none(),
        "foreground claim fences background HTTP"
    );
    drop(conn); // Simulate killing the app while its HTTP answer is unknown.
    let reopened = Connection::open(&fixture.path).unwrap();
    reopened
        .execute(
            "UPDATE parity_sync_queue SET last_attempt='2000-01-01T00:00:00Z' WHERE id=?1",
            [&original.id],
        )
        .unwrap();
    recover_stale_processing_items(&reopened).unwrap();
    let replay = peek(&reopened).unwrap().unwrap();
    assert_eq!(replay.data, original.data);
    assert_eq!(
        serde_json::from_str::<Value>(&replay.data).unwrap()["client_event_id"],
        "original-transfer"
    );
    let mut fresh = body.clone();
    fresh["client_event_id"] = json!("new-transfer");
    assert!(retain_table_mutation(
        &reopened,
        "POST",
        path,
        Some(&fresh),
        "org-1",
        TEST_BRANCH_ID,
        TEST_TERMINAL_ID
    )
    .unwrap_err()
    .contains("still syncing"));
    assert_eq!(get_length(&reopened).unwrap(), 1);
    let mut changed = body.clone();
    changed["quantity"] = json!(2);
    assert_eq!(
        retain_table_mutation(
            &reopened,
            "POST",
            path,
            Some(&changed),
            "org-1",
            TEST_BRANCH_ID,
            TEST_TERMINAL_ID
        )
        .unwrap_err(),
        "TABLE_MUTATION_ORIGINAL_CONFLICT"
    );
    let retried = retain_table_mutation(
        &reopened,
        "POST",
        path,
        Some(&body),
        "org-1",
        TEST_BRANCH_ID,
        TEST_TERMINAL_ID,
    )
    .unwrap()
    .unwrap();
    assert_eq!(retried.id, original.id);
    assert_eq!(retried.data, original.data);
}

#[test]
fn table_mutation_original_refuses_dispatch_without_persistence_or_safe_context() {
    let conn = test_connection();
    let path = "/api/pos/table-sessions/11111111-1111-4111-8111-111111111111";
    let body = json!({"action":"move_table","target_table_id":"table-2","client_event_id":"original-move"});
    assert!(
        retain_table_mutation(&conn, "PATCH", path, Some(&body), "", "branch", "terminal").is_err()
    );
    assert!(retain_table_mutation(
        &conn,
        "PATCH",
        path,
        Some(&json!({"action":"close"})),
        "org",
        "branch",
        "terminal"
    )
    .is_err());
    assert!(retain_table_mutation(
        &conn,
        "PATCH",
        path,
        Some(&json!({"action":"close","client_event_id":"close","manager_pin":"1234"})),
        "org",
        "branch",
        "terminal"
    )
    .is_err());
    assert!(retain_table_mutation(
        &conn,
        "PATCH",
        path,
        Some(
            &json!({"action":"whole_order_cancel","client_event_id":"cancel","manager_pin":"1234"})
        ),
        "org",
        "branch",
        "terminal"
    )
    .unwrap()
    .is_none());
    assert_eq!(get_length(&conn).unwrap(), 0);
    conn.execute_batch("CREATE TRIGGER fail_table_original BEFORE INSERT ON parity_sync_queue BEGIN SELECT RAISE(ABORT, 'disk write failed'); END;").unwrap();
    assert!(retain_table_mutation(
        &conn,
        "PATCH",
        path,
        Some(&body),
        "org",
        "branch",
        "terminal"
    )
    .unwrap_err()
    .contains("disk write failed"));
    assert_eq!(get_length(&conn).unwrap(), 0);
}

fn seed_foreground_table_scope(conn: &Connection) {
    for (key, value) in [
        ("__ignore_keyring", "1"),
        ("organization_id", "org-1"),
        ("branch_id", TEST_BRANCH_ID),
        ("terminal_id", "33333333-3333-4333-8333-333333333333"),
    ] {
        crate::db::set_setting(conn, "terminal", key, value).unwrap();
    }
}

#[test]
fn table_mutation_original_auth_denial_after_unknown_still_blocks_new_money_and_identity() {
    let conn = test_connection();
    seed_foreground_table_scope(&conn);
    let path = "/api/pos/table-sessions/11111111-1111-4111-8111-111111111111/items/transfer";
    let body = json!({"order_item_id":"line","quantity":1,"client_event_id":"original"});
    let item = retain_table_mutation(
        &conn,
        "POST",
        path,
        Some(&body),
        "org-1",
        TEST_BRANCH_ID,
        "33333333-3333-4333-8333-333333333333",
    )
    .unwrap()
    .unwrap();
    mark_failure(
        &conn,
        &item.id,
        "Network response lost",
        item.claim_generation,
    )
    .unwrap();
    let replay = retain_table_mutation(
        &conn,
        "POST",
        path,
        Some(&body),
        "org-1",
        TEST_BRANCH_ID,
        "33333333-3333-4333-8333-333333333333",
    )
    .unwrap()
    .unwrap();
    mark_failure(
        &conn,
        &replay.id,
        "HTTP 403: authorization revoked",
        replay.claim_generation,
    )
    .unwrap();
    let mut fresh = body.clone();
    fresh["client_event_id"] = json!("fresh");
    assert!(retain_table_mutation(
        &conn,
        "POST",
        path,
        Some(&fresh),
        "org-1",
        TEST_BRANCH_ID,
        "33333333-3333-4333-8333-333333333333"
    )
    .is_err());
    assert!(require_table_mutations_resolved(
        &conn,
        "org-1",
        "11111111-1111-4111-8111-111111111111"
    )
    .is_err());
}

#[test]
fn table_mutation_original_batch_is_atomic_and_survives_restart_before_dispatch() {
    let (fixture, conn) = FileBackedTestDb::new("table-complete-batch");
    seed_foreground_table_scope(&conn);
    let source = "11111111-1111-4111-8111-111111111111";
    let inputs:Vec<_>=(0..2).map(|index|EnqueueInput {table_name:"restaurant_table_session_item_transfers".into(),
            record_id:source.into(),operation:"INSERT".into(),organization_id:"org-1".into(),module_type:Some("table_service".into()),
            priority:Some(0),conflict_strategy:Some("server-wins".into()),version:Some(1),data:json!({"source_session_id":source,
                "client_event_id":format!("batch-event-{index}"),"client_batch_id":"whole-batch","client_batch_index":index,
                "order_item_id":format!("line-{index}"),"quantity":1}).to_string()}).collect();
    conn.execute_batch("CREATE TRIGGER fail_second BEFORE INSERT ON parity_sync_queue WHEN json_extract(NEW.data,'$.client_batch_index')=1 BEGIN SELECT RAISE(ABORT,'second write failed'); END;").unwrap();
    assert!(enqueue_table_transfer_batch(&conn, &inputs).is_err());
    assert_eq!(get_length(&conn).unwrap(), 0);
    conn.execute_batch("DROP TRIGGER fail_second").unwrap();
    let ids = enqueue_table_transfer_batch(&conn, &inputs).unwrap();
    assert_eq!(ids.len(), 2);
    drop(conn);
    let reopened = Connection::open(&fixture.path).unwrap();
    assert_eq!(get_length(&reopened).unwrap(), 2);
    let body: Value = serde_json::from_str(&inputs[0].data).unwrap();
    let first = retain_table_mutation(
        &reopened,
        "POST",
        &format!("/api/pos/table-sessions/{source}/items/transfer"),
        Some(&body),
        "org-1",
        TEST_BRANCH_ID,
        "33333333-3333-4333-8333-333333333333",
    )
    .unwrap()
    .unwrap();
    assert_eq!(first.id, ids[0]);
    assert_eq!(get_length(&reopened).unwrap(), 2);
}

#[test]
fn table_mutation_original_ack_mirrors_both_checks_atomically_before_deleting_original() {
    let conn = test_connection();
    seed_foreground_table_scope(&conn);
    let source = "11111111-1111-4111-8111-111111111111";
    let target = "22222222-2222-4222-8222-222222222222";
    let body = json!({"client_event_id":"original","quantity":1,"order_item_id":"line"});
    let item = retain_table_mutation(
        &conn,
        "POST",
        &format!("/api/pos/table-sessions/{source}/items/transfer"),
        Some(&body),
        "org-1",
        TEST_BRANCH_ID,
        "33333333-3333-4333-8333-333333333333",
    )
    .unwrap()
    .unwrap();
    let snapshot = |id: &str, revision: i64| {
        json!({"id":id,"organization_id":"org-1","branch_id":TEST_BRANCH_ID,
            "active_order_id":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","status":"open","snapshot_revision":revision,
            "order":{"id":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","owner_terminal_id":"33333333-3333-4333-8333-333333333333", "table_session_id":source,"order_items":[{"id":"line","quantity":1}]},
            "items":[{"table_session_id":id,"organization_id":"org-1","branch_id":TEST_BRANCH_ID,"quantity":1,"paid_quantity":0}],
            "payments":[],"balance":{"order_total":10,"paid_total":0,"tip_total":0,"outstanding_balance":10},"tables":[]})
    };
    crate::table_session_cache::save(&conn, &snapshot(source, 1)).unwrap();
    let mut answer = json!({"success":true,"source_session":snapshot(source,2),"target_session":snapshot(target,2)});
    answer["target_session"]["order"]["owner_terminal_id"] = json!("wrong-owner");
    assert!(acknowledge_table_mutation(&conn, &item, &answer).is_err());
    assert_eq!(get_length(&conn).unwrap(), 1);
    assert_eq!(
        conn.query_row(
            "SELECT snapshot_revision FROM table_session_snapshots_v1 WHERE session_id=?1",
            [source],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    answer["target_session"] = snapshot(target, 2);
    acknowledge_table_mutation(&conn, &item, &answer).unwrap();
    assert_eq!(get_length(&conn).unwrap(), 0);
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM table_session_snapshots_v1",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        2
    );
    let receipt: String = conn
        .query_row(
            "SELECT original_json FROM table_mutation_receipts_v1 WHERE queue_id=?1",
            [&item.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(receipt, item.data);
}

#[test]
fn table_mutation_original_late_ack_does_not_regress_newer_order_identity() {
    let conn = test_connection();
    seed_foreground_table_scope(&conn);
    let source = "11111111-1111-4111-8111-111111111111";
    let order = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    conn.execute("INSERT INTO orders(id,items,total_amount,status,sync_status,table_session_id,table_id,guest_count,created_at,updated_at) VALUES (?1,'[]',10,'pending','synced',?2,'new-table',4,datetime('now'),datetime('now'))", params![order,source]).unwrap();
    let snapshot = |revision: i64, table: &str, guests: i64| {
        json!({
            "id":source,"organization_id":"org-1","branch_id":TEST_BRANCH_ID,
            "active_order_id":order,"status":"open","snapshot_revision":revision,
            "order":{"id":order,"owner_terminal_id":"33333333-3333-4333-8333-333333333333","table_session_id":source,"table_id":table,"guest_count":guests,"order_items":[]},
            "items":[],"payments":[],"balance":{"order_total":10,"paid_total":0,"tip_total":0,"outstanding_balance":10},"tables":[]
        })
    };
    crate::table_session_cache::save(&conn, &snapshot(2, "new-table", 4)).unwrap();
    let body = json!({"action":"move_table","client_event_id":"old-original","target_table_id":"old-table"});
    let item = retain_table_mutation(
        &conn,
        "PATCH",
        &format!("/api/pos/table-sessions/{source}"),
        Some(&body),
        "org-1",
        TEST_BRANCH_ID,
        "33333333-3333-4333-8333-333333333333",
    )
    .unwrap()
    .unwrap();
    acknowledge_table_mutation(
        &conn,
        &item,
        &json!({"success":true,"session":snapshot(1,"old-table",1)}),
    )
    .unwrap();
    let identity: (String, i64) = conn
        .query_row(
            "SELECT table_id,guest_count FROM orders WHERE id=?1",
            [order],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(identity, ("new-table".into(), 4));
    let revision: i64 = conn
        .query_row(
            "SELECT snapshot_revision FROM table_session_snapshots_v1 WHERE session_id=?1",
            [source],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(revision, 2);
    assert_eq!(get_length(&conn).unwrap(), 0);
}

#[test]
fn insert_normalizer_keeps_gift_card_tender() {
    // Module audit 2026-09-16: offline gift-card orders replayed as "other".
    assert_eq!(
        normalize_payment_method_for_insert(Some("gift_card")),
        "gift_card"
    );
    assert_eq!(
        normalize_payment_method_for_insert(Some(" Gift-Card ")),
        "gift_card"
    );
    assert_eq!(
        normalize_payment_method_for_insert(Some("voucher")),
        "other"
    );
    assert_eq!(
        normalize_payment_method_for_update(Some("gift_card")),
        Some("gift_card".to_string())
    );
}

#[test]
fn folio_currency_outbox_requires_original_and_never_uses_current_settings() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let payload = json!({"branch_id":"00000000-0000-0000-0000-000000000001", "items":[{"name":"Coffee","quantity":1,"unit_price":3}],"total_amount":3,"payment_method":"room_charge","room_id":"room-1","currency":"CHF","ghost_metadata":{"room_charge":{"currency":"CHF","room_id":"room-1"}}});
    let body = build_order_insert_body(&conn, "new-folio-order", &payload).unwrap();
    assert_eq!(body["currency"], "CHF");
    assert_eq!(body["room_id"], "room-1");
    let mut legacy = payload.clone();
    legacy.as_object_mut().unwrap().remove("currency");
    legacy.as_object_mut().unwrap().remove("ghost_metadata");
    assert!(build_order_insert_body(&conn, "legacy-order", &legacy)
        .unwrap()
        .get("currency")
        .is_none());
}

#[test]
fn room_charge_order_body_carries_the_chosen_folio() {
    // Hotel simulation #41: without folio_id the server's folio_charge_order refuses with
    // FOLIO_ID_REQUIRED and the room-service order stays unpaid.
    let conn = test_connection();
    seed_terminal_context(&conn);
    let folio = "35b1d6e2-b9ad-4574-8ca8-5804db322596";
    let from_metadata = json!({"branch_id":"00000000-0000-0000-0000-000000000001", "items":[{"name":"Coffee","quantity":1,"unit_price":3}],"total_amount":3,"payment_method":"room_charge","room_id":"e6e2d21e-8864-450b-899a-8b0fc19f93d5","currency":"EUR","ghost_metadata":{"room_charge":{"currency":"EUR","room_id":"e6e2d21e-8864-450b-899a-8b0fc19f93d5","folio_id":folio}}});
    let body = build_order_insert_body(&conn, "room-order", &from_metadata).unwrap();
    assert_eq!(body["payment_method"], "room_charge");
    assert_eq!(body["folio_id"], folio);
    let mut explicit = from_metadata.clone();
    explicit["folio_id"] = json!(folio);
    explicit["ghost_metadata"]["room_charge"]
        .as_object_mut()
        .unwrap()
        .remove("folio_id");
    assert_eq!(
        build_order_insert_body(&conn, "room-order-2", &explicit).unwrap()["folio_id"],
        folio
    );
    let plain = json!({"branch_id":"00000000-0000-0000-0000-000000000001", "items":[{"name":"Coffee","quantity":1,"unit_price":3}],"total_amount":3,"payment_method":"cash"});
    assert!(build_order_insert_body(&conn, "cash-order", &plain)
        .unwrap()
        .get("folio_id")
        .is_none());
    let mut not_a_uuid = from_metadata.clone();
    not_a_uuid["ghost_metadata"]["room_charge"]["folio_id"] = json!("folio-1");
    assert!(build_order_insert_body(&conn, "room-order-3", &not_a_uuid)
        .unwrap()
        .get("folio_id")
        .is_none());
}

pub(crate) fn seed_terminal_context(conn: &Connection) {
    crate::db::set_setting(conn, "terminal", "terminal_id", TEST_TERMINAL_ID)
        .expect("store terminal id");
    crate::db::set_setting(conn, "terminal", "branch_id", TEST_BRANCH_ID).expect("store branch id");
}

fn seed_customer_cache(conn: &Connection, customer_id: &str, address: Value) {
    crate::db::set_setting(
        conn,
        "local",
        "customer_cache_v1",
        &json!([
            {
                "id": customer_id,
                "name": "Test Customer",
                "addresses": [address]
            }
        ])
        .to_string(),
    )
    .expect("seed customer cache");
}

fn queue_item(table_name: &str, operation: &str, record_id: &str, data: Value) -> SyncQueueItem {
    SyncQueueItem {
        id: "queue-1".to_string(),
        table_name: table_name.to_string(),
        record_id: record_id.to_string(),
        operation: operation.to_string(),
        data: data.to_string(),
        organization_id: "org-1".to_string(),
        created_at: Utc::now().to_rfc3339(),
        attempts: 0,
        last_attempt: None,
        error_message: None,
        next_retry_at: None,
        retry_delay_ms: 1000,
        priority: 0,
        module_type: "customers".to_string(),
        conflict_strategy: "manual".to_string(),
        version: 1,
        claim_generation: 0,
        status: "pending".to_string(),
    }
}

mod precreate_order_regressions {
    use super::*;

    fn seed_order(conn: &Connection, remote: Option<&str>) {
        seed_terminal_context(conn);
        db::set_setting(conn, "terminal", "organization_id", "org-1").unwrap();
        conn.execute("INSERT INTO orders(id,supabase_id,organization_id,branch_id,terminal_id,items,total_amount,total_amount_cents,status,sync_status,created_at,updated_at)
                VALUES('incident-order',?1,'org-1',?2,?3,'[]',14.5,1450,'pending','pending',datetime('now'),datetime('now'))", params![remote,TEST_BRANCH_ID,TEST_TERMINAL_ID]).unwrap();
    }

    fn header() -> Value {
        json!({"orderId":"incident-order","client_event_id":"incident-event","expected_version":1,
                "status":"pending","customer_name":"Corrected","delivery_address":"Corrected street"})
    }

    fn queue_edit(conn: &Connection, payload: Value, status: &str, set_aside: bool) -> String {
        let id = enqueue_test_item(conn, "orders", "UPDATE", "incident-order", payload);
        conn.execute("UPDATE parity_sync_queue SET status=?1,error_message='HTTP_409_CLIENT_ERROR:ORDER_EDIT_CONFLICT' WHERE id=?2", params![status,id]).unwrap();
        if set_aside {
            conn.execute("INSERT INTO parity_sync_set_aside(queue_id,table_name,record_id,reason_code,set_aside_by_staff_id,set_aside_at,organization_id)
                    VALUES(?1,'orders','incident-order','manager_reviewed','manager',datetime('now'),'org-1')", [&id]).unwrap();
        }
        id
    }

    fn assert_payment(payload: Value, status: &str, set_aside: bool, ready: bool) {
        let conn = test_connection();
        seed_order(&conn, Some("server-order"));
        queue_edit(&conn, payload, status, set_aside);
        conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,sync_status,sync_state,sync_last_error,created_at,updated_at)
                VALUES('incident-payment','incident-order','cash',14.5,1450,'completed','pending','waiting_parent','Order update not yet synced',datetime('now'),datetime('now'))",[]).unwrap();
        let payload = json!({"orderId":"incident-order","amount":14.5,"method":"cash"});
        let item = queue_item("payments", "INSERT", "incident-payment", payload.clone());
        let result = prepare_payment_request(&conn, &item, &payload, TEST_TERMINAL_ID).unwrap();
        if ready {
            assert!(matches!(result, RequestPreparation::Ready(_)), "{result:?}");
            let state: (String,Option<String>) = conn.query_row("SELECT sync_state,sync_last_error FROM order_payments WHERE id='incident-payment'",[],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
            assert_eq!(state, ("syncing".into(), None));
            assert!(
                sync::has_outstanding_local_order_queue(&conn, "incident-order"),
                "snapshot protection still sees the retained correction"
            );
        } else {
            assert!(
                matches!(result, RequestPreparation::WaitingForParent { .. }),
                "{result:?}"
            );
        }
    }

    fn create_ack(conn: &Connection, answer: &Value) {
        let create = queue_item("orders", "INSERT", "incident-order", json!({}));
        retry_transaction(conn, |conn| apply_success(conn, &create, Some(answer))).unwrap();
    }

    fn assert_create_base(version: i64, marked: bool) {
        let conn = test_connection();
        seed_order(&conn, None);
        conn.execute("UPDATE orders SET version=9 WHERE id='incident-order'", [])
            .unwrap();
        let mut payload = header();
        if marked {
            payload["base_before_create"] = json!(true);
            payload["expected_version"] = Value::Null;
        }
        let id = queue_edit(&conn, payload, "pending", false);
        // Spaces, escaped content and UTF-8 must all survive the binding.
        let raw = if marked {
            "{ \"customer_name\":\"Κώστας \\\"expected_version\\\"\", \"orderId\":\"incident-order\", \"client_event_id\":\"incident-event\", \"status\":\"pending\", \"base_before_create\":true, \"expected_version\" : null }"
        } else {
            "{ \"customer_name\":\"Κώστας \\\"expected_version\\\"\", \"orderId\":\"incident-order\", \"client_event_id\":\"incident-event\", \"status\":\"pending\", \"expected_version\" : 1 }"
        };
        conn.execute(
            "UPDATE parity_sync_queue SET data=?1 WHERE id=?2",
            params![raw, id],
        )
        .unwrap();
        create_ack(
            &conn,
            &json!({"success":true,"data":{"id":"server-order","version":version},"create_event_version":99}),
        );
        let item = load_queue_row(&conn, &id).unwrap().unwrap();
        let expected = if marked {
            raw.replace(" : null", &format!(" : {version}"))
        } else {
            raw.replace(" : 1", &format!(" : {version}"))
        };
        assert_eq!(item.data, expected);
        let payload: Value = serde_json::from_str(&item.data).unwrap();
        let RequestPreparation::Ready(spec) =
            prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID).unwrap()
        else {
            panic!("bound edit must leave");
        };
        let wire: Value = serde_json::from_str(spec.body.as_deref().unwrap()).unwrap();
        assert_eq!(wire["expected_version"], version);
        assert_eq!(wire["client_event_id"], "incident-event");
        assert!(wire.get("base_before_create").is_none());
        assert_eq!(
            conn.query_row(
                "SELECT remote_version FROM orders WHERE id='incident-order'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            version
        );
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM recovery_action_log WHERE action_id='bind_order_create_base'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        // Even a replay returning a later canonical version cannot bind twice.
        create_ack(
            &conn,
            &json!({"success":true,"data":{"id":"server-order","version":version+5}}),
        );
        assert_eq!(load_queue_row(&conn, &id).unwrap().unwrap().data, expected);
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM recovery_action_log WHERE action_id='bind_order_create_base'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }

    #[test]
    fn create_version_two_binds_legacy_header_and_replay_does_not_bind_twice() {
        assert_create_base(2, false);
    }

    #[test]
    fn create_version_one_binds_marked_header_and_replay_does_not_bind_twice() {
        assert_create_base(1, true);
    }

    #[test]
    fn create_version_six_binds_marked_header_without_using_local_counter() {
        assert_create_base(6, true);
    }

    #[test]
    fn create_does_not_bind_proven_parked_set_aside_or_other_orders() {
        let conn = test_connection();
        seed_order(&conn, None);
        let mut originals = Vec::new();
        for status in ["pending", "processing", "conflict", "failed"] {
            let mut payload = header();
            if status == "pending" {
                payload["header_edit_original"] = json!({"canonicalVersion":1});
            }
            let id = queue_edit(&conn, payload, status, false);
            originals.push((
                id.clone(),
                load_queue_row(&conn, &id).unwrap().unwrap().data,
            ));
        }
        let id = queue_edit(&conn, header(), "pending", true);
        originals.push((
            id.clone(),
            load_queue_row(&conn, &id).unwrap().unwrap().data,
        ));
        let id = enqueue_test_item(&conn, "orders", "UPDATE", "other-order", header());
        originals.push((
            id.clone(),
            load_queue_row(&conn, &id).unwrap().unwrap().data,
        ));
        let mut items = header();
        items["items"] = json!([]);
        let id = queue_edit(&conn, items, "pending", false);
        originals.push((
            id.clone(),
            load_queue_row(&conn, &id).unwrap().unwrap().data,
        ));
        create_ack(&conn, &json!({"data":{"id":"server-order","version":2}}));
        for (id, data) in originals {
            assert_eq!(load_queue_row(&conn, &id).unwrap().unwrap().data, data);
        }
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM recovery_action_log WHERE action_id='bind_order_create_base'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    }

    #[test]
    fn create_without_usable_version_preserves_original_then_refuses_marked_or_sends_legacy() {
        for version in [Value::Null, json!(0), json!(-1), json!(2.5), json!("2")] {
            for marked in [true, false] {
                let conn = test_connection();
                seed_order(&conn, None);
                let mut payload = header();
                if marked {
                    payload["base_before_create"] = json!(true);
                    payload["expected_version"] = Value::Null;
                }
                let id = queue_edit(&conn, payload, "pending", false);
                let original = load_queue_row(&conn, &id).unwrap().unwrap();
                create_ack(
                    &conn,
                    &json!({"data":{"id":"server-order","version":version}}),
                );
                let item = load_queue_row(&conn, &id).unwrap().unwrap();
                assert_eq!(item.data, original.data);
                assert_eq!(item.status, "pending");
                let payload: Value = serde_json::from_str(&item.data).unwrap();
                let prepared =
                    prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID).unwrap();
                if marked {
                    assert!(
                        matches!(prepared, RequestPreparation::Failed { reason } if reason == ORDER_EDIT_BASE_UNAVAILABLE)
                    );
                } else {
                    let RequestPreparation::Ready(spec) = prepared else {
                        panic!("legacy edit keeps its frozen revision");
                    };
                    let wire: Value = serde_json::from_str(spec.body.as_deref().unwrap()).unwrap();
                    assert_eq!(wire["expected_version"], 1);
                }
                assert_eq!(
                    conn.query_row(
                        "SELECT remote_version FROM orders WHERE id='incident-order'",
                        [],
                        |r| r.get::<_, Option<i64>>(0)
                    )
                    .unwrap(),
                    None
                );
            }
        }
    }

    fn unbound_header() -> Value {
        let mut payload = header();
        payload["base_before_create"] = json!(true);
        payload["expected_version"] = Value::Null;
        payload
    }

    #[test]
    fn marked_unbound_header_without_server_id_still_waits_for_create() {
        let conn = test_connection();
        seed_order(&conn, None);
        enqueue_test_item(&conn, "orders", "INSERT", "incident-order", json!({}));
        let id = queue_edit(&conn, unbound_header(), "pending", false);
        let item = load_queue_row(&conn, &id).unwrap().unwrap();
        assert!(matches!(
            prepare_order_request(&conn, &item, &unbound_header(), TEST_TERMINAL_ID).unwrap(),
            RequestPreparation::WaitingForOrderCreate { .. }
        ));
        assert!(order_write_holds_payment(&conn, "incident-order").unwrap());
        assert!(order_status_waits_for_queued_edit(&conn, "incident-order").unwrap());
    }

    #[test]
    fn legacy_header_with_server_id_and_unknown_remote_version_sends_frozen_revision() {
        let conn = test_connection();
        seed_order(&conn, Some("server-order"));
        let mut payload = header();
        payload["expected_version"] = json!(4);
        let id = queue_edit(&conn, payload.clone(), "pending", false);
        let item = load_queue_row(&conn, &id).unwrap().unwrap();
        let RequestPreparation::Ready(spec) =
            prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID).unwrap()
        else {
            panic!("legacy edit must send");
        };
        let wire: Value = serde_json::from_str(spec.body.as_deref().unwrap()).unwrap();
        assert_eq!(wire["expected_version"], 4);
        assert_eq!(load_queue_row(&conn, &id).unwrap().unwrap().data, item.data);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn marked_unbound_header_parks_visibly_and_releases_payment_and_status() {
        let _keyring = crate::tests::fake_keyring::install_seeded([
            ("terminal_id", TEST_TERMINAL_ID),
            ("organization_id", "org-1"),
            ("branch_id", TEST_BRANCH_ID),
        ]);
        // Reconciliation can leave either no remote revision or a later
        // one. Neither is the create acknowledgement's captured base.
        for remote_version in [None, Some(7)] {
            let conn = test_connection();
            seed_order(&conn, Some("server-order"));
            conn.execute(
                "UPDATE orders SET remote_version=?1 WHERE id='incident-order'",
                [remote_version],
            )
            .unwrap();
            let id = queue_edit(&conn, unbound_header(), "pending", false);
            conn.execute(
                "UPDATE parity_sync_queue SET module_type='orders',error_message=NULL WHERE id=?1",
                [&id],
            )
            .unwrap();
            let original = load_queue_row(&conn, &id).unwrap().unwrap().data;
            conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,sync_status,sync_state,sync_last_error,created_at,updated_at)
                    VALUES('unbound-payment','incident-order','cash',14.5,1450,'completed','pending','waiting_parent','Order update not yet synced',datetime('now'),datetime('now'))",[]).unwrap();
            let payment = json!({"orderId":"incident-order","amount":14.5,"method":"cash"});
            let payment_item = queue_item("payments", "INSERT", "unbound-payment", payment.clone());
            assert!(matches!(
                prepare_payment_request(&conn, &payment_item, &payment, TEST_TERMINAL_ID).unwrap(),
                RequestPreparation::WaitingForParent { .. }
            ));
            let db = std::sync::Mutex::new(conn);
            let result = process_queue(&db, "http://127.0.0.1:9", "api-key")
                .await
                .unwrap();
            assert_eq!(result.failed, 1);
            let conn = db.into_inner().unwrap();
            let parked = load_queue_row(&conn, &id).unwrap().unwrap();
            assert_eq!(parked.status, "failed");
            assert_eq!(
                parked.error_message.as_deref(),
                Some(ORDER_EDIT_BASE_UNAVAILABLE)
            );
            assert_eq!(parked.data, original);
            assert!(is_refused_for_good(
                parked.error_message.as_deref().unwrap(),
                &parked.module_type
            ));
            let listed = renderer_list_actionable_items(
                &conn,
                &QueueListQuery {
                    limit: Some(200),
                    module_type: None,
                },
            )
            .unwrap();
            assert!(listed
                .iter()
                .any(|row| row.id == id && row.status == "failed"));
            assert!(matches!(
                prepare_payment_request(&conn, &payment_item, &payment, TEST_TERMINAL_ID).unwrap(),
                RequestPreparation::Ready(_)
            ));
            assert_eq!(conn.query_row("SELECT sync_state,sync_last_error FROM order_payments WHERE id='unbound-payment'",[],|r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?))).unwrap(),("syncing".into(),None));
            let status =
                json!({"orderId":"incident-order","organization_id":"org-1","status":"confirmed"});
            let status_id =
                enqueue_test_item(&conn, "orders", "UPDATE", "incident-order", status.clone());
            let status_item = load_queue_row(&conn, &status_id).unwrap().unwrap();
            assert!(matches!(
                prepare_order_request(&conn, &status_item, &status, TEST_TERMINAL_ID).unwrap(),
                RequestPreparation::Ready(_)
            ));
            assert!(!order_status_waits_for_queued_edit(&conn, "incident-order").unwrap());
            set_aside_queue_row(&conn, &id, "manager-1", "manager_reviewed").unwrap();
            assert!(queue_row_is_set_aside(&conn, &id).unwrap());
            assert_eq!(load_queue_row(&conn, &id).unwrap().unwrap().data, original);
        }
    }

    #[test]
    fn marked_unbound_header_barriers_follow_parked_state_and_strict_allowlist() {
        for (status, set_aside, ready) in [
            ("pending", false, false),
            ("processing", false, false),
            ("conflict", false, true),
            ("failed", false, true),
            ("pending", true, true),
        ] {
            assert_payment(unbound_header(), status, set_aside, ready);
            let conn = test_connection();
            seed_order(&conn, Some("server-order"));
            queue_edit(&conn, unbound_header(), status, set_aside);
            assert_eq!(
                order_status_waits_for_queued_edit(&conn, "incident-order").unwrap(),
                !ready
            );
        }
        let mut money = unbound_header();
        money["total_amount"] = json!(14.5);
        assert_payment(money, "failed", false, false);
    }

    #[test]
    fn create_binding_audit_failure_rolls_back_identity_and_payload() {
        let conn = test_connection();
        seed_order(&conn, None);
        let id = queue_edit(&conn, header(), "pending", false);
        let original = load_queue_row(&conn, &id).unwrap().unwrap().data;
        conn.execute_batch("CREATE TRIGGER reject_binding BEFORE INSERT ON recovery_action_log BEGIN SELECT RAISE(ABORT,'audit unavailable'); END").unwrap();
        let create = queue_item("orders", "INSERT", "incident-order", json!({}));
        assert!(retry_transaction(&conn, |conn| apply_success(
            conn,
            &create,
            Some(&json!({"data":{"id":"server-order","version":2}}))
        ))
        .is_err());
        assert_eq!(load_queue_row(&conn, &id).unwrap().unwrap().data, original);
        assert_eq!(
            conn.query_row(
                "SELECT supabase_id,remote_version FROM orders WHERE id='incident-order'",
                [],
                |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<i64>>(1)?))
            )
            .unwrap(),
            (None, None)
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn status_follows_edit_even_when_status_has_higher_priority() {
        let _keyring = crate::tests::fake_keyring::install_seeded([
            ("terminal_id", TEST_TERMINAL_ID),
            ("organization_id", "org-1"),
            ("branch_id", TEST_BRANCH_ID),
        ]);
        let conn = test_connection();
        seed_order(&conn, Some("server-order"));
        conn.execute(
            "UPDATE orders SET remote_version=1,status='ready' WHERE id='incident-order'",
            [],
        )
        .unwrap();
        let edit = queue_edit(&conn, header(), "pending", false);
        let status = enqueue_test_item(
            &conn,
            "orders",
            "UPDATE",
            "incident-order",
            json!({"orderId":"incident-order","organization_id":"org-1","status":"ready"}),
        );
        conn.execute(
            "UPDATE parity_sync_queue SET priority=10 WHERE id=?1",
            [&status],
        )
        .unwrap();
        let (url, mut requests, server) = spawn_mock_http_server(vec![
            MockResponse::json(
                200,
                json!({"success":true,"data":{"id":"server-order","version":2}}).to_string(),
            ),
            MockResponse::json(
                200,
                json!({"success":true,"data":{"id":"server-order","version":3}}).to_string(),
            ),
        ])
        .await;
        let db = std::sync::Mutex::new(conn);
        // A pass visits at most as many rows as the queue held when it
        // started (store switch release, 17/11/2026). The status row is
        // visited first and waits behind its edit, so it is sent on the
        // next pass. The order of the two requests is what must hold.
        let mut processed = 0;
        for _ in 0..2 {
            processed += process_queue(&db, &url, "api-key").await.unwrap().processed;
        }
        let first = tokio::time::timeout(Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
            .unwrap();
        let second = tokio::time::timeout(Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
            .unwrap();
        let first: Value = serde_json::from_str(&first.body).unwrap();
        let second: Value = serde_json::from_str(&second.body).unwrap();
        assert_eq!(first["client_event_id"], "incident-event");
        assert_eq!(first["expected_version"], 1);
        assert_eq!(second["status"], "ready");
        assert!(second.get("client_event_id").is_none());
        assert_eq!(processed, 2);
        let conn = db.into_inner().unwrap();
        assert!(load_queue_row(&conn, &edit).unwrap().is_none());
        assert!(load_queue_row(&conn, &status).unwrap().is_none());
        server.abort();
    }

    #[test]
    fn conflicted_header_releases_waiting_cash_payment() {
        assert_payment(header(), "conflict", false, true);
    }

    #[test]
    fn set_aside_refused_header_releases_waiting_cash_payment() {
        assert_payment(header(), "failed", true, true);
    }

    #[test]
    fn refused_failed_header_releases_waiting_cash_payment() {
        assert_payment(header(), "failed", false, true);
    }

    #[test]
    fn pending_header_still_holds_cash_payment() {
        assert_payment(header(), "pending", false, false);
    }

    #[test]
    fn processing_header_still_holds_cash_payment() {
        assert_payment(header(), "processing", false, false);
    }

    #[test]
    fn adjustment_behind_parked_header_proceeds_but_settlement_still_waits() {
        for money_edit in [false, true] {
            let conn = test_connection();
            seed_order(&conn, Some("server-order"));
            let mut parent = header();
            if money_edit {
                parent["settlement_context"] = json!({"kind":"pos_edit_settlement"});
            }
            queue_edit(&conn, parent, "conflict", false);
            conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,sync_status,sync_state,remote_payment_id,created_at,updated_at)
                    VALUES('original-payment','incident-order','cash',14.5,1450,'completed','synced','applied','remote-payment',datetime('now'),datetime('now'))",[]).unwrap();
            conn.execute("INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,amount_cents,reason,sync_state,sync_last_error,created_at,updated_at)
                    VALUES('incident-return','original-payment','incident-order','refund',1,100,'Recorded return','waiting_parent','Order update not yet synced',datetime('now'),datetime('now'))",[]).unwrap();
            let payload = json!({"paymentId":"original-payment","orderId":"incident-order","parentEditEventId":"settled-event",
                    "idempotency_key":"edit:settled-event:refund:0","adjustmentType":"refund","amount":1});
            let item = queue_item(
                "payment_adjustments",
                "INSERT",
                "incident-return",
                payload.clone(),
            );
            let result =
                prepare_adjustment_request(&conn, &item, &payload, TEST_TERMINAL_ID).unwrap();
            if money_edit {
                assert!(matches!(
                    result,
                    RequestPreparation::WaitingForParent { .. }
                ));
            } else {
                assert!(matches!(result, RequestPreparation::Ready(_)), "{result:?}");
                assert_eq!(conn.query_row("SELECT sync_state,sync_last_error FROM payment_adjustments WHERE id='incident-return'",[],|r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?))).unwrap(),("syncing".into(),None));
            }
        }
    }

    #[test]
    fn failed_transient_and_unidentified_headers_keep_payment_barrier() {
        let conn = test_connection();
        seed_order(&conn, Some("server-order"));
        let id = queue_edit(&conn, header(), "failed", false);
        conn.execute(
            "UPDATE parity_sync_queue SET error_message='HTTP_503_SERVER_ERROR' WHERE id=?1",
            [&id],
        )
        .unwrap();
        assert!(order_write_holds_payment(&conn, "incident-order").unwrap());
        let mut payload = header();
        payload.as_object_mut().unwrap().remove("client_event_id");
        conn.execute(
            "UPDATE parity_sync_queue SET status='conflict',data=?1 WHERE id=?2",
            params![payload.to_string(), id],
        )
        .unwrap();
        assert!(order_write_holds_payment(&conn, "incident-order").unwrap());
    }

    #[test]
    fn conflicted_items_still_hold_cash_payment() {
        let mut payload = header();
        payload["items"] = json!([]);
        assert_payment(payload, "conflict", false, false);
    }

    #[test]
    fn inline_and_periodic_payment_promotion_ignore_parked_header() {
        let conn = test_connection();
        seed_order(&conn, Some("server-order"));
        queue_edit(&conn, header(), "conflict", false);
        conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,sync_status,sync_state,sync_last_error,created_at,updated_at)
                VALUES('promotion-payment','incident-order','cash',14.5,1450,'completed','pending','waiting_parent','Order update not yet synced',datetime('now'),datetime('now'))",[]).unwrap();
        sync::promote_payments_for_order(&conn, "incident-order");
        let read = |conn: &Connection| {
            conn.query_row("SELECT sync_state,sync_last_error FROM order_payments WHERE id='promotion-payment'",[],|r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?))).unwrap()
        };
        assert_eq!(read(&conn), ("pending".into(), None));
        conn.execute("UPDATE order_payments SET sync_state='waiting_parent',sync_last_error='Order update not yet synced'",[]).unwrap();
        let db = crate::db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        };
        assert_eq!(sync::reconcile_deferred_payments(&db).unwrap(), 1);
        assert_eq!(read(&db.conn.lock().unwrap()), ("pending".into(), None));
    }

    #[test]
    fn conflicted_settlement_still_holds_cash_payment() {
        let mut payload = header();
        payload["settlement_context"] = json!({"kind":"pos_edit_settlement"});
        assert_payment(payload, "conflict", false, false);
    }

    #[test]
    fn header_with_a_money_key_still_holds_cash_payment() {
        for key in [
            "totalAmount",
            "delivery_fee",
            "tip_amount",
            "payment_status",
            "order_type",
            "table_id",
            "driver_id",
            "notes",
        ] {
            let mut payload = header();
            payload[key] = json!(0);
            assert_payment(payload, "conflict", false, false);
        }
    }
}

#[test]
fn salon_replay_keeps_identity_waits_and_remaps_followups() {
    let conn = test_connection();
    let local = "local-appointment-stable";
    let create = queue_item(
        "appointments",
        "INSERT",
        local,
        serde_json::json!({"start_time":"2026-10-21T10:00:00"}),
    );
    let RequestPreparation::Ready(first) = prepare_appointment_request(
        &conn,
        &create,
        &serde_json::from_str(&create.data).unwrap(),
        "terminal".into(),
    )
    .unwrap() else {
        panic!("create ready")
    };
    let body: Value = serde_json::from_str(first.body.as_ref().unwrap()).unwrap();
    assert_eq!(body["client_request_id"], local);
    let update = queue_item(
        "appointments",
        "UPDATE",
        local,
        serde_json::json!({"id":local,"status":"in_progress"}),
    );
    assert!(matches!(
        prepare_appointment_request(
            &conn,
            &update,
            &serde_json::from_str(&update.data).unwrap(),
            "terminal".into()
        )
        .unwrap(),
        RequestPreparation::WaitingForParent { .. }
    ));
    conn.execute("INSERT INTO parity_sync_queue (id,table_name,record_id,operation,data,organization_id,created_at,module_type,conflict_strategy,version,status) VALUES ('followup','appointments',?1,'UPDATE',?2,'org-1',datetime('now'),'salon','manual',1,'pending')",params![local,update.data]).unwrap();
    let cache_key = "admin_api_get::/api/pos/appointments";
    crate::db::set_setting(&conn,"local",cache_key,&serde_json::json!({"data":{"appointments":[{"id":local,"organization_id":"org-1","customer_id":"customer","status":"in_progress","appointment_services":[{"service_id":"haircut"}]}]}}).to_string()).unwrap();
    let remote = "10000000-0000-4000-8000-000000000001";
    let answer = serde_json::json!({"appointment":{"id":remote,"organization_id":"org-1"}});
    remap_synced_appointment(&conn, &create, Some(&answer)).unwrap();
    assert_eq!(
        resolve_appointment_id(&conn, "org-1", local).unwrap(),
        remote
    );
    let raw = crate::db::get_setting(&conn, "local", cache_key).unwrap();
    let cached: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(cached["data"]["appointments"][0]["id"], remote);
    assert_eq!(cached["data"]["appointments"][0]["status"], "in_progress");
    assert_eq!(cached["data"]["appointments"][0]["customer_id"], "customer");
    assert_eq!(
        cached["data"]["appointments"][0]["appointment_services"][0]["service_id"],
        "haircut"
    );

    assert_eq!(
        resolve_appointment_id(&conn, "other-org", local).unwrap(),
        local
    );
    let (id, raw): (String, String) = conn
        .query_row(
            "SELECT record_id,data FROM parity_sync_queue WHERE id='followup'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(id, remote);
    assert_eq!(serde_json::from_str::<Value>(&raw).unwrap()["id"], remote);
    let RequestPreparation::Ready(next) = prepare_appointment_request(
        &conn,
        &update,
        &serde_json::from_str(&update.data).unwrap(),
        "terminal".into(),
    )
    .unwrap() else {
        panic!("status ready")
    };
    assert!(next.endpoint.contains(remote));
    // Lost acknowledgement repeats use exactly the original client key.
    remap_synced_appointment(&conn, &create, Some(&answer)).unwrap();
}

#[test]
fn salon_order_replay_preserves_service_appointment_and_fiscal_fields() {
    let input = serde_json::json!([{"menu_item_id":null,"service_id":"10000000-0000-4000-8000-000000000001","appointment_id":"20000000-0000-4000-8000-000000000001","name":"Haircut","quantity":1,"unit_price":25,"vat_category_code":"gr_standard_24","price_includes_vat":false,"tax_exemption_reason":"reason","fiscal_document_profile":"retail_receipt","metadata":{"staff_id":"stylist"}}]);
    let output = normalize_order_insert_items(&input);
    for field in [
        "service_id",
        "appointment_id",
        "vat_category_code",
        "price_includes_vat",
        "tax_exemption_reason",
        "fiscal_document_profile",
        "metadata",
    ] {
        assert_eq!(output[0][field], input[0][field], "{field}");
    }
    assert!(output[0]["menu_item_id"].is_null());
}

#[derive(Debug, Clone)]
struct CapturedRequest {
    request_line: String,
    headers: HashMap<String, String>,
    body: String,
}

#[derive(Debug, Clone)]
struct MockResponse {
    status_code: u16,
    body: String,
    retry_after_secs: Option<u64>,
}

impl MockResponse {
    fn json(status_code: u16, body: impl Into<String>) -> Self {
        Self {
            status_code,
            body: body.into(),
            retry_after_secs: None,
        }
    }

    fn rate_limited(retry_after_secs: u64) -> Self {
        Self {
            status_code: 429,
            body: r#"{"success":false,"error":"Rate limit exceeded."}"#.to_string(),
            retry_after_secs: Some(retry_after_secs),
        }
    }
}

fn test_connection() -> Connection {
    let conn = Connection::open_in_memory().expect("open in-memory db");
    crate::db::run_migrations_for_test(&conn);
    create_tables(&conn).expect("create sync queue tables");
    crate::db::set_setting(&conn, "terminal", "__ignore_keyring", "1")
        .expect("disable keyring reads for sync_queue tests");
    seed_shared_scope(&conn);
    conn
}

/// Salon #95: the schedule code is kept only for appointments, so only they reach the confirmation.
#[test]
fn schedule_confirmation_refusal_is_named_for_appointments_only() {
    let body = r#"{"success":false,"code":"SCHEDULE_CONFIRMATION_REQUIRED","error":"Outside the staff schedule"}"#;
    assert!(is_schedule_confirmation_refusal(
        &queue_item("appointments", "INSERT", "a", json!({})),
        body
    ));
    assert!(!is_schedule_confirmation_refusal(
        &queue_item("orders", "INSERT", "a", json!({})),
        body
    ));
    assert!(!is_schedule_confirmation_refusal(
        &queue_item("appointments", "INSERT", "a", json!({})),
        r#"{"success":false,"code":"STAFF_UNAVAILABLE"}"#
    ));
    assert_eq!(
        server_conflict_reason(body, "appointments", "INSERT"),
        "SERVER_CONFLICT_SCHEDULE_CONFIRMATION_REQUIRED: Outside the staff schedule"
    );
}

/// Salon #95: the staff member on shift confirms; the same queued booking is due again with the confirmation,
/// and the audit keeps its original payload. Nothing else qualifies, and a second press changes nothing.
#[test]
fn a_confirmed_booking_is_due_again_with_the_confirmation_and_an_audit() {
    let conn = test_connection();
    let data = json!({"client_request_id":"local-95","staff_id":"stylist","start_time":"2026-12-01T13:00:00"}).to_string();
    let reason = "SERVER_CONFLICT_SCHEDULE_CONFIRMATION_REQUIRED: Outside the staff schedule";
    for (id, table, error) in [
        ("q-95", "appointments", reason),
        (
            "q-overlap",
            "appointments",
            "SERVER_CONFLICT_STAFF_UNAVAILABLE: taken",
        ),
        ("q-order", "orders", reason),
    ] {
        conn.execute(
                "INSERT INTO parity_sync_queue (id, table_name, record_id, operation, data, organization_id, attempts,
                    module_type, conflict_strategy, version, status, error_message)
                 VALUES (?1, ?2, 'local-95', 'INSERT', ?3, 'org-1', 1, 'appointments', 'server-wins', 1, 'conflict', ?4)",
                params![id, table, data, error],
            )
            .expect("seed a parked booking");
    }
    confirm_appointment_schedule(&conn, "q-95", "staff-on-shift").expect("confirm");
    let (status, error, attempts, body): (String, Option<String>, i64, String) = conn
        .query_row(
            "SELECT status, error_message, attempts, data FROM parity_sync_queue WHERE id = 'q-95'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("read the confirmed row");
    assert_eq!((status.as_str(), error, attempts), ("pending", None, 0));
    let body: Value = serde_json::from_str(&body).expect("payload json");
    assert_eq!(
        body["schedule_override"],
        json!({"confirmed": true, "confirmed_by_staff_id": "staff-on-shift"})
    );
    assert_eq!(body["client_request_id"], "local-95");
    let audit: (String, String) = conn
            .query_row(
                "SELECT discarded_payload, resolution FROM conflict_audit_log WHERE entity_type = 'appointments'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("one audit line");
    assert_eq!(
        audit,
        (
            data.clone(),
            "schedule-confirmed-by:staff-on-shift".to_string()
        )
    );
    assert_eq!(
        confirm_appointment_schedule(&conn, "q-95", "staff-on-shift").unwrap_err(),
        "SCHEDULE_CONFIRMATION_NOT_ELIGIBLE"
    );
    for id in ["q-overlap", "q-order"] {
        assert_eq!(
            confirm_appointment_schedule(&conn, id, "staff-on-shift").unwrap_err(),
            "SCHEDULE_CONFIRMATION_NOT_ELIGIBLE"
        );
    }
    assert_eq!(
        confirm_appointment_schedule(&conn, "q-missing", "s").unwrap_err(),
        "SCHEDULE_CONFIRMATION_ROW_MISSING"
    );
    assert_eq!(
        confirm_appointment_schedule(&conn, "q-95", "").unwrap_err(),
        "SCHEDULE_CONFIRMATION_INVALID"
    );
}

fn seed_shared_scope(conn: &Connection) {
    for (key, value) in [
        ("group_organization_id", "org-1"),
        ("group_terminal_id", TEST_TERMINAL_ID),
        ("group_branch_id", TEST_BRANCH_ID),
    ] {
        if crate::db::get_setting(conn, "terminal", key).is_none() {
            crate::db::set_setting(conn, "terminal", key, value).unwrap();
        }
    }
}

#[tokio::test]
async fn shared_scope_unknown_drain_finishes_and_preserves_original_retry_state() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let conn = test_connection();
    seed_terminal_context(&conn);
    let id = enqueue_test_item(
        &conn,
        "customers",
        "INSERT",
        "unscoped",
        json!({
            "organization_id": "org-1", "terminal_id": TEST_TERMINAL_ID,
            "group_id": "org-1", "name": "Original"
        }),
    );
    conn.execute("UPDATE parity_sync_queue SET attempts=3,claim_generation=7,next_retry_at='2000-01-01T00:00:00Z',retry_delay_ms=64000,error_message='original failure' WHERE id=?1", [&id]).unwrap();
    // Simulate a phase-2 original without the separate ownership record.
    conn.execute("DELETE FROM shared_queue_scope WHERE queue_id=?1", [&id])
        .unwrap();
    let before = full_queue_row_fingerprint(&conn, &id);
    let conn = std::sync::Mutex::new(conn);
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        process_queue(&conn, "http://127.0.0.1:9", "test-key"),
    )
    .await
    .expect("unclaimable work must not spin")
    .unwrap();
    assert_eq!(result.processed, 0);
    assert_eq!(result.telemetry.replay_attempts, 0);
    let conn = conn.lock().unwrap();
    assert_eq!(full_queue_row_fingerprint(&conn, &id), before);
    let listing = list_set_aside_entries(&conn).unwrap();
    assert_eq!(listing.len(), 1);
    assert_eq!(listing[0].reason_code, "SHARED_SCOPE_UNKNOWN");
    assert_eq!(listing[0].queue_id, id);
    assert!(!has_actionable_internal_work(&conn).unwrap());
    assert!(renderer_dequeue(&conn).unwrap().is_none());
    assert!(peek(&conn).unwrap().is_none());
    assert_eq!(crate::group_scope::set_aside_unclaimable(&conn).unwrap(), 0);
    // Matching organization/terminal/payload is not durable group history.
    assert!(!crate::group_scope::queue_item_allowed(&conn, &id).unwrap());
}

#[test]
fn shared_scope_changed_is_visible_and_never_automatically_revived() {
    let conn = test_connection();
    let id = enqueue_test_item(
        &conn,
        "suppliers",
        "UPDATE",
        "supplier",
        json!({"name":"kept"}),
    );
    let before = full_queue_row_fingerprint(&conn, &id);
    crate::db::set_setting(&conn, "terminal", "group_id", "other-group").unwrap();
    assert!(dequeue(&conn).unwrap().is_none());
    assert_eq!(full_queue_row_fingerprint(&conn, &id), before);
    assert_eq!(
        list_set_aside_entries(&conn).unwrap()[0].reason_code,
        "SHARED_SCOPE_CHANGED"
    );
    crate::db::set_setting(&conn, "terminal", "group_id", "org-1").unwrap();
    assert!(dequeue(&conn).unwrap().is_none());
    assert!(peek(&conn).unwrap().is_none());
    assert_eq!(full_queue_row_fingerprint(&conn, &id), before);
}

#[test]
fn shared_scope_enqueue_and_ownership_are_atomic() {
    let conn = test_connection();
    conn.execute_batch("CREATE TRIGGER refuse_shared_scope BEFORE INSERT ON shared_queue_scope BEGIN SELECT RAISE(ABORT,'scope disk failure'); END;").unwrap();
    let input = EnqueueInput {
        table_name: "customers".into(),
        ..capacity_enqueue_input("atomic-shared")
    };
    assert!(enqueue(&conn, &input)
        .unwrap_err()
        .contains("scope disk failure"));
    assert_eq!(get_length(&conn).unwrap(), 0);
    assert!(conn.is_autocommit());
}

static RENDERER_RACE_WAITING_ON_WRITE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn renderer_race_busy_handler(_attempt: i32) -> bool {
    RENDERER_RACE_WAITING_ON_WRITE.store(true, std::sync::atomic::Ordering::SeqCst);
    std::thread::sleep(std::time::Duration::from_millis(1));
    true
}

struct FileBackedTestDb {
    path: std::path::PathBuf,
}

#[derive(Clone, Default)]
struct CapturedLogWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

struct CapturedLogGuard(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLogGuard {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("lock captured log buffer")
            .extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'writer> tracing_subscriber::fmt::MakeWriter<'writer> for CapturedLogWriter {
    type Writer = CapturedLogGuard;

    fn make_writer(&'writer self) -> Self::Writer {
        CapturedLogGuard(self.0.clone())
    }
}

impl CapturedLogWriter {
    fn contents(&self) -> String {
        String::from_utf8(self.0.lock().expect("lock captured log contents").clone())
            .expect("captured logs are UTF-8")
    }
}

impl FileBackedTestDb {
    fn new(label: &str) -> (Self, Connection) {
        let path = std::env::temp_dir().join(format!(
            "the-small-sync-queue-{label}-{}.sqlite",
            Uuid::new_v4()
        ));
        let conn = Connection::open(&path).expect("open file-backed test db");
        crate::db::run_migrations_for_test(&conn);
        create_tables(&conn).expect("create sync queue tables");
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
            .expect("enable WAL for deterministic writer race");
        (Self { path }, conn)
    }

    fn open_race_connection(&self) -> Connection {
        let mut conn = Connection::open(&self.path).expect("open race connection");
        conn.busy_handler(Some(renderer_race_busy_handler))
            .expect("install race busy handler");
        conn
    }
}

impl Drop for FileBackedTestDb {
    fn drop(&mut self) {
        for path in [
            self.path.clone(),
            std::path::PathBuf::from(format!("{}-wal", self.path.display())),
            std::path::PathBuf::from(format!("{}-shm", self.path.display())),
        ] {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn wait_until_renderer_write_is_blocked() {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !RENDERER_RACE_WAITING_ON_WRITE.load(std::sync::atomic::Ordering::SeqCst) {
        assert!(
            std::time::Instant::now() < deadline,
            "renderer queue operation never reached its write boundary"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

fn full_queue_row_fingerprint(conn: &Connection, item_id: &str) -> Option<String> {
    conn.query_row(
        "SELECT json_object(
                 'id', id,
                 'table_name', table_name,
                 'record_id', record_id,
                 'operation', operation,
                 'data', data,
                 'organization_id', organization_id,
                 'created_at', created_at,
                 'attempts', attempts,
                 'last_attempt', last_attempt,
                 'error_message', error_message,
                 'next_retry_at', next_retry_at,
                 'retry_delay_ms', retry_delay_ms,
                 'priority', priority,
                 'module_type', module_type,
                 'conflict_strategy', conflict_strategy,
                 'version', version,
                 'repair_aggregate_id', repair_aggregate_id,
                 'claim_generation', claim_generation,
                 'status', status
             )
             FROM parity_sync_queue
             WHERE id = ?1",
        params![item_id],
        |row| row.get(0),
    )
    .optional()
    .expect("fingerprint queue row")
}

fn full_order_payment_row_fingerprint(conn: &Connection, payment_id: &str) -> Option<String> {
    let columns = {
        let mut stmt = conn
            .prepare("PRAGMA table_info(order_payments)")
            .expect("prepare order_payments columns");
        stmt.query_map([], |row| row.get::<_, String>(1))
            .expect("query order_payments columns")
            .map(|row| row.expect("read order_payments column"))
            .collect::<Vec<_>>()
    };
    let quoted_columns = columns
        .iter()
        .map(|column| format!("\"{}\"", column.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(", ");
    conn.query_row(
        &format!("SELECT {quoted_columns} FROM order_payments WHERE id = ?1"),
        params![payment_id],
        |row| {
            let mut fingerprint = Vec::with_capacity(columns.len());
            for (index, column) in columns.iter().enumerate() {
                let value = match row.get_ref(index)? {
                    rusqlite::types::ValueRef::Null => "null".to_string(),
                    rusqlite::types::ValueRef::Integer(value) => format!("i:{value}"),
                    rusqlite::types::ValueRef::Real(value) => {
                        format!("r:{:016x}", value.to_bits())
                    }
                    rusqlite::types::ValueRef::Text(value) => {
                        format!("t:{}", String::from_utf8_lossy(value))
                    }
                    rusqlite::types::ValueRef::Blob(value) => format!(
                        "b:{}",
                        value
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect::<String>()
                    ),
                };
                fingerprint.push(format!("{column}={value}"));
            }
            Ok(fingerprint.join("|"))
        },
    )
    .optional()
    .expect("fingerprint order payment row")
}

fn full_table_rows_fingerprint(
    conn: &Connection,
    table_name: &str,
    id_prefix: &str,
) -> Vec<String> {
    assert!(
        matches!(
            table_name,
            "orders" | "order_payments" | "payment_adjustments" | "conflict_audit_log"
        ),
        "test helper table must be allowlisted"
    );
    let columns = {
        let mut stmt = conn
            .prepare(&format!("PRAGMA table_info(\"{table_name}\")"))
            .expect("prepare table fingerprint columns");
        stmt.query_map([], |row| row.get::<_, String>(1))
            .expect("query table fingerprint columns")
            .map(|row| row.expect("read table fingerprint column"))
            .collect::<Vec<_>>()
    };
    let quoted_columns = columns
        .iter()
        .map(|column| format!("\"{}\"", column.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(", ");
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {quoted_columns} FROM \"{table_name}\"
                 WHERE id LIKE ?1 ORDER BY id"
        ))
        .expect("prepare full table fingerprint");
    stmt.query_map([format!("{id_prefix}%")], |row| {
        let mut fingerprint = Vec::with_capacity(columns.len());
        for (index, column) in columns.iter().enumerate() {
            let value = match row.get_ref(index)? {
                rusqlite::types::ValueRef::Null => "null".to_string(),
                rusqlite::types::ValueRef::Integer(value) => format!("i:{value}"),
                rusqlite::types::ValueRef::Real(value) => {
                    format!("r:{:016x}", value.to_bits())
                }
                rusqlite::types::ValueRef::Text(value) => {
                    format!("t:{}", String::from_utf8_lossy(value))
                }
                rusqlite::types::ValueRef::Blob(value) => format!(
                    "b:{}",
                    value
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>()
                ),
            };
            fingerprint.push(format!("{column}={value}"));
        }
        Ok(fingerprint.join("|"))
    })
    .expect("query full table fingerprint")
    .map(|row| row.expect("read full table fingerprint row"))
    .collect()
}

#[derive(Debug)]
struct SemanticMatrixGraph {
    order_remote_id: String,
    payment_id: String,
    adjustment_id: String,
}

fn seed_semantic_matrix_graph(
    conn: &Connection,
    prefix: &str,
    order_context: &str,
) -> SemanticMatrixGraph {
    let order_id = format!("{prefix}-order");
    let order_remote_id = format!("{prefix}-order-remote");
    let payment_id = format!("{prefix}-payment");
    let adjustment_id = format!("{prefix}-adjustment");
    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, items, total_amount, status, sync_status,
                 order_context, created_at, updated_at
             ) VALUES (?1, ?2, '[]', 9.50, 'ready', 'synced', ?3,
                       '2026-08-26T07:00:00Z', '2026-08-26T07:00:00Z')",
        params![order_id, order_remote_id, order_context],
    )
    .expect("seed semantic matrix order");
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, currency, status,
                 sync_status, sync_state, created_at, updated_at
             ) VALUES (?1, ?2, 'cash', 9.50, 950, 'EUR', 'completed',
                       'failed', 'failed', '2026-08-26T07:00:00Z',
                       '2026-08-26T07:00:00Z')",
        params![payment_id, order_id],
    )
    .expect("seed semantic matrix payment");
    conn.execute(
        "INSERT INTO payment_adjustments (
                 id, payment_id, order_id, adjustment_type, amount, reason,
                 sync_state, created_at, updated_at
             ) VALUES (?1, ?2, ?3, 'refund', 1.00,
                       'semantic matrix private adjustment', 'failed',
                       '2026-08-26T07:00:00Z', '2026-08-26T07:00:00Z')",
        params![adjustment_id, payment_id, order_id],
    )
    .expect("seed semantic matrix adjustment");
    SemanticMatrixGraph {
        order_remote_id,
        payment_id,
        adjustment_id,
    }
}

fn semantic_matrix_record_id<'a>(family: &str, graph: &'a SemanticMatrixGraph) -> &'a str {
    match family {
        "orders" => graph.order_remote_id.as_str(),
        "payments" | "order_payments" => graph.payment_id.as_str(),
        "payment_adjustments" => graph.adjustment_id.as_str(),
        _ => panic!("unsupported semantic matrix family: {family}"),
    }
}

fn seed_semantic_matrix_queue_row(
    conn: &Connection,
    queue_id: &str,
    table_name: &str,
    record_id: &str,
) {
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, last_attempt, error_message, retry_delay_ms,
                 priority, module_type, conflict_strategy, version,
                 claim_generation, status
             ) VALUES (?1, ?2, ?3, 'INSERT', ?4, 'semantic-matrix-org',
                       '2000-01-01T00:00:00Z', 3, '2000-01-01T00:00:00Z',
                       'semantic matrix private error', 64000, 100,
                       'semantic-matrix', 'manual', 7, 4, 'failed')",
        params![
            queue_id,
            table_name,
            record_id,
            format!("semantic-matrix-private-payload-{queue_id}")
        ],
    )
    .expect("seed semantic matrix queue row");
}

fn semantic_matrix_variants(value: &str) -> Vec<(&'static str, String)> {
    vec![
        ("exact", value.to_string()),
        ("uppercase", value.to_ascii_uppercase()),
        ("ascii-space", format!(" {value} ")),
        ("tab", format!("\t{value}\t")),
        ("nbsp", format!("\u{00a0}{value}\u{00a0}")),
        ("em-space", format!("\u{2003}{value}\u{2003}")),
    ]
}

fn enqueue_test_item(
    conn: &Connection,
    table_name: &str,
    operation: &str,
    record_id: &str,
    data: Value,
) -> String {
    seed_shared_scope(conn);
    enqueue(
        conn,
        &EnqueueInput {
            table_name: table_name.to_string(),
            record_id: record_id.to_string(),
            operation: operation.to_string(),
            data: data.to_string(),
            organization_id: "org-1".to_string(),
            priority: None,
            module_type: Some("customers".to_string()),
            conflict_strategy: Some("manual".to_string()),
            version: Some(1),
        },
    )
    .expect("enqueue test item")
}

fn capacity_enqueue_input(record_id: &str) -> EnqueueInput {
    EnqueueInput {
        table_name: "orders".to_string(),
        record_id: record_id.to_string(),
        operation: "INSERT".to_string(),
        data: "{}".to_string(),
        organization_id: "org-1".to_string(),
        priority: None,
        module_type: Some("orders".to_string()),
        conflict_strategy: Some("server-wins".to_string()),
        version: Some(1),
    }
}

/// Bulk-insert rows directly so capacity tests do not pay the
/// per-`enqueue` capacity COUNT + info! log 5,000 times.
fn insert_raw_queue_rows(conn: &Connection, count: i64, status: &str) {
    let now = Utc::now().to_rfc3339();
    let mut stmt = conn
        .prepare(
            "INSERT INTO parity_sync_queue
                    (id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, retry_delay_ms, priority, module_type,
                     conflict_strategy, version, status)
                 VALUES (?1, 'orders', ?2, 'INSERT', '{}', 'org-1', ?3, 0, 1000, 0,
                         'orders', 'server-wins', 1, ?4)",
        )
        .expect("prepare bulk queue insert");
    for index in 0..count {
        stmt.execute(params![
            Uuid::new_v4().to_string(),
            format!("rec-{status}-{index}"),
            now,
            status
        ])
        .expect("insert raw queue row");
    }
}

#[test]
fn enqueue_rejects_when_replayable_rows_reach_raised_cap() {
    let conn = test_connection();
    insert_raw_queue_rows(&conn, MAX_QUEUE_SIZE - 1, "pending");

    // One slot left: the MAX_QUEUE_SIZE-th replayable row is accepted...
    enqueue_test_item(&conn, "orders", "INSERT", "last-slot", json!({}));

    // ...and the next is rejected fail-closed with the same queue-full
    // error contract callers roll transactions back on.
    let error = enqueue(&conn, &capacity_enqueue_input("over-cap"))
        .expect_err("enqueue past the replayable cap must fail closed");
    assert!(
        error.contains("Sync queue is full"),
        "unexpected error: {error}"
    );
    assert!(
        error.contains(&format!("({MAX_QUEUE_SIZE}/{MAX_QUEUE_SIZE})")),
        "error should report usage against the raised cap: {error}"
    );
}

#[test]
fn conflict_and_failed_rows_do_not_consume_replayable_capacity() {
    let conn = test_connection();
    // Replayable usage of MAX_QUEUE_SIZE - 1, split across both
    // replayable statuses to prove `processing` still counts.
    insert_raw_queue_rows(&conn, MAX_QUEUE_SIZE - 100, "pending");
    insert_raw_queue_rows(&conn, 99, "processing");
    // A pile of conflicts and dead-letters that previously squeezed
    // checkout capacity must no longer consume the final slot.
    insert_raw_queue_rows(&conn, 300, "conflict");
    insert_raw_queue_rows(&conn, 200, "failed");

    enqueue_test_item(&conn, "orders", "INSERT", "final-slot", json!({}));

    let error = enqueue(&conn, &capacity_enqueue_input("over-cap"))
        .expect_err("replayable rows alone must still enforce the cap");
    assert!(
        error.contains("Sync queue is full"),
        "unexpected error: {error}"
    );
}

#[test]
fn enqueue_fails_closed_when_conflict_ceiling_is_reached() {
    let conn = test_connection();
    insert_raw_queue_rows(&conn, MAX_CONFLICT_ROWS - 1, "conflict");

    // Below the ceiling, conflicts never block domain writes.
    enqueue_test_item(&conn, "orders", "INSERT", "ok-below-ceiling", json!({}));

    insert_raw_queue_rows(&conn, 1, "conflict");
    let error = enqueue(&conn, &capacity_enqueue_input("conflict-wall"))
        .expect_err("enqueue at the conflict ceiling must fail closed");
    assert!(
        error.contains("conflict backlog is full"),
        "unexpected error: {error}"
    );
    assert!(
        error.contains(&format!("({MAX_CONFLICT_ROWS}/{MAX_CONFLICT_ROWS})")),
        "error should report usage against the conflict ceiling: {error}"
    );
}

#[test]
fn capacity_warning_fires_at_eighty_percent_of_replayable_cap() {
    let conn = test_connection();
    let threshold = MAX_QUEUE_SIZE * CAPACITY_WARNING_PERCENT / 100;
    insert_raw_queue_rows(&conn, threshold - 1, "pending");

    assert!(
        capacity_warning(&conn)
            .expect("inspect capacity below threshold")
            .is_none(),
        "no warning expected below the threshold"
    );

    insert_raw_queue_rows(&conn, 1, "pending");
    let warning = capacity_warning(&conn)
        .expect("inspect capacity at threshold")
        .expect("warning must fire at 80% of the replayable cap");
    assert_eq!(warning.replayable, threshold);
    assert_eq!(warning.max_replayable, MAX_QUEUE_SIZE);
    assert_eq!(warning.replayable_percent, CAPACITY_WARNING_PERCENT);
    assert_eq!(warning.conflicts, 0);
    assert_eq!(warning.max_conflicts, MAX_CONFLICT_ROWS);
}

#[test]
fn capacity_warning_fires_at_eighty_percent_of_conflict_ceiling() {
    let conn = test_connection();
    let threshold = MAX_CONFLICT_ROWS * CAPACITY_WARNING_PERCENT / 100;
    insert_raw_queue_rows(&conn, threshold, "conflict");

    let warning = capacity_warning(&conn)
        .expect("inspect conflict capacity")
        .expect("warning must fire at 80% of the conflict ceiling");
    assert_eq!(warning.conflicts, threshold);
    assert_eq!(warning.conflict_percent, CAPACITY_WARNING_PERCENT);
    // A conflict-driven warning must not fabricate replayable pressure.
    assert_eq!(warning.replayable, 0);
}

/// Π1 (21/10/2026): a canonical repair row is claimed only while the pass
/// holds a repair lease. Without one it is skipped, pending and untouched,
/// and the generic rows behind it are still claimed.
#[test]
fn repair_rows_are_claimed_only_with_the_repair_gate_open() {
    let conn = test_connection();
    crate::db::set_setting(
        &conn,
        "terminal",
        "group_organization_id",
        "11111111-1111-4111-8111-111111111111",
    )
    .unwrap();
    let repair_id = "44444444-4444-4444-8444-444444444444";
    let operation_id = "66666666-6666-4666-8666-666666666666";
    enqueue_repair_with_fixed_id(
        &conn,
        operation_id,
        repair_id,
        &EnqueueInput {
            table_name: "repairs".to_string(),
            record_id: repair_id.to_string(),
            operation: "INSERT".to_string(),
            data: "ciphertext-only".to_string(),
            organization_id: "11111111-1111-4111-8111-111111111111".to_string(),
            priority: Some(10),
            module_type: Some("repairs".to_string()),
            conflict_strategy: Some("manual".to_string()),
            version: Some(1),
        },
    )
    .expect("queue a canonical repair row");
    let generic = enqueue(
        &conn,
        &EnqueueInput {
            table_name: "customers".to_string(),
            record_id: "customer-behind-the-repair".to_string(),
            operation: "UPDATE".to_string(),
            data: "{}".to_string(),
            organization_id: "11111111-1111-4111-8111-111111111111".to_string(),
            priority: Some(0),
            module_type: Some("customers".to_string()),
            conflict_strategy: None,
            version: None,
        },
    )
    .expect("queue a generic row");
    assert!(has_pending_canonical_repair_rows(&conn).unwrap());

    let claimed = dequeue_due_by_with_repair_gate(&conn, None, false)
        .unwrap()
        .0
        .expect("the generic row is still claimed");
    assert_eq!(claimed.id, generic);
    assert!(dequeue_due_by_with_repair_gate(&conn, None, false)
        .unwrap()
        .0
        .is_none());
    let untouched: (String, i64, i64, Option<String>) = conn
        .query_row(
            "SELECT status, attempts, claim_generation, last_attempt
                   FROM parity_sync_queue WHERE id = ?1",
            [operation_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(untouched, ("pending".to_string(), 0, 0, None));

    let claimed = dequeue_due_by_with_repair_gate(&conn, None, true)
        .unwrap()
        .0
        .expect("claimed once the repair lease is held");
    assert_eq!(claimed.id, operation_id);
}

#[test]
fn generic_enqueue_rejects_every_semantic_reserved_repair_owner_without_mutation() {
    let conn = test_connection();
    let before_usage = capacity_usage(&conn).expect("read empty queue capacity");
    let variants = [
        (Some("REPAIRS"), "orders"),
        (Some(" repairs "), "orders"),
        (Some("\trepairs\r\n"), "orders"),
        (Some("\u{2003}repairs\u{2003}"), "orders"),
        (Some("orders"), "REPAIRS"),
        (Some("orders"), " repairs "),
        (Some("orders"), "\trepair_attachments\n"),
        (Some("orders"), "\u{2003}repair_attachments\u{2003}"),
    ];

    for (index, (module_type, table_name)) in variants.into_iter().enumerate() {
        let sentinel = format!("private-repair-like-payload-{index}");
        let error = enqueue(
            &conn,
            &EnqueueInput {
                table_name: table_name.to_string(),
                record_id: format!("reserved-owner-{index}"),
                operation: "INSERT".to_string(),
                data: sentinel.clone(),
                organization_id: "reserved-owner-org".to_string(),
                priority: Some(1),
                module_type: module_type.map(str::to_string),
                conflict_strategy: Some("server-wins".to_string()),
                version: Some(1),
            },
        )
        .expect_err("semantic repair owner must require the native producer");
        assert_eq!(error, "REPAIR_NATIVE_PRODUCER_REQUIRED");
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM parity_sync_queue WHERE data = ?1",
                [sentinel],
                |row| row.get::<_, i64>(0),
            )
            .expect("count rejected payload rows"),
            0,
            "rejected variant {index} mutated SQLite"
        );
        let after_usage = capacity_usage(&conn).expect("read capacity after rejection");
        assert_eq!(
            (after_usage.replayable, after_usage.conflicts),
            (before_usage.replayable, before_usage.conflicts),
            "rejected variant {index} consumed queue capacity"
        );
    }

    let generic_id = enqueue(
        &conn,
        &EnqueueInput {
            table_name: " CuStOmErS ".to_string(),
            record_id: "mixed-case-generic-control".to_string(),
            operation: "INSERT".to_string(),
            data: "{\"control\":true}".to_string(),
            organization_id: "mixed-case-generic-org".to_string(),
            priority: Some(1),
            module_type: Some(" OrDeRs ".to_string()),
            conflict_strategy: Some("server-wins".to_string()),
            version: Some(1),
        },
    )
    .expect("unrelated mixed-case identifiers preserve generic behavior");
    assert_eq!(
        conn.query_row(
            "SELECT table_name, module_type FROM parity_sync_queue WHERE id = ?1",
            [generic_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .expect("read generic control row"),
        (" CuStOmErS ".to_string(), " OrDeRs ".to_string())
    );
}

async fn spawn_mock_http_server(
    responses: Vec<MockResponse>,
) -> (
    String,
    mpsc::UnboundedReceiver<CapturedRequest>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let address = listener.local_addr().expect("mock server address");
    let (tx, rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(async move {
        for response in responses {
            let (mut stream, _) = tokio::time::timeout(Duration::from_secs(15), listener.accept())
                .await
                .expect("queue did not send the expected mock request within 15s")
                .expect("accept request");
            let captured = read_http_request(&mut stream).await;
            tx.send(captured).expect("send captured request");
            write_http_response(&mut stream, &response)
                .await
                .expect("write mock response");
        }
    });

    (format!("http://{}", address), rx, handle)
}

async fn spawn_blocked_first_response_server(
    first_response: MockResponse,
) -> (
    String,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<Vec<CapturedRequest>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind blocked-response server");
    let address = listener
        .local_addr()
        .expect("blocked-response server address");
    let (observed_tx, observed_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let handle = tokio::spawn(async move {
        let (mut first_stream, _) =
            tokio::time::timeout(Duration::from_secs(15), listener.accept())
                .await
                .expect("queue did not send the expected first request within 15s")
                .expect("accept first request");
        let first = read_http_request(&mut first_stream).await;
        observed_tx
            .send(())
            .expect("signal blocked first response observed");
        release_rx.await.expect("release blocked first response");
        write_http_response(&mut first_stream, &first_response)
            .await
            .expect("write blocked first response");

        let mut requests = vec![first];
        if let Ok(Ok((mut extra_stream, _))) =
            tokio::time::timeout(Duration::from_millis(500), listener.accept()).await
        {
            let extra = read_http_request(&mut extra_stream).await;
            write_http_response(
                &mut extra_stream,
                &MockResponse::json(
                    200,
                    r#"{"success":true,"data":{"id":"unexpected-follow-up"},"version":2}"#,
                ),
            )
            .await
            .expect("write unexpected follow-up response");
            requests.push(extra);
        }
        requests
    });

    (format!("http://{address}"), observed_rx, release_tx, handle)
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> CapturedRequest {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    let mut header_end = None;
    let mut content_length = 0_usize;

    loop {
        let read = stream.read(&mut chunk).await.expect("read request");
        assert!(read > 0, "request closed before mock server read completed");
        buffer.extend_from_slice(&chunk[..read]);

        if header_end.is_none() {
            header_end = find_bytes(&buffer, b"\r\n\r\n");
            if let Some(index) = header_end {
                let headers_text = String::from_utf8_lossy(&buffer[..index + 4]).to_string();
                content_length = parse_content_length(&headers_text);
            }
        }

        if let Some(index) = header_end {
            let total_length = index + 4 + content_length;
            if buffer.len() >= total_length {
                let request_text =
                    String::from_utf8(buffer[..total_length].to_vec()).expect("utf8 request");
                return parse_request_text(&request_text);
            }
        }
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn parse_content_length(headers_text: &str) -> usize {
    headers_text
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0)
}

fn parse_request_text(request_text: &str) -> CapturedRequest {
    let mut sections = request_text.splitn(2, "\r\n\r\n");
    let header_block = sections.next().unwrap_or_default();
    let body = sections.next().unwrap_or_default().to_string();
    let mut header_lines = header_block.lines();
    let request_line = header_lines.next().unwrap_or_default().to_string();
    let headers = header_lines
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_ascii_lowercase(), value.trim().to_string()))
        })
        .collect::<HashMap<_, _>>();

    CapturedRequest {
        request_line,
        headers,
        body,
    }
}

async fn write_http_response(
    stream: &mut tokio::net::TcpStream,
    response: &MockResponse,
) -> Result<(), std::io::Error> {
    let reason = match response.status_code {
        200 => "OK",
        401 => "Unauthorized",
        409 => "Conflict",
        429 => "Too Many Requests",
        _ => "OK",
    };
    let retry_after = response
        .retry_after_secs
        .map(|secs| format!("Retry-After: {secs}\r\n"))
        .unwrap_or_default();
    let response_text = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
            response.status_code,
            reason,
            retry_after,
            response.body.len(),
            response.body
        );
    stream.write_all(response_text.as_bytes()).await?;
    stream.flush().await
}

#[test]
fn resolve_customers_endpoint_uses_customer_routes() {
    let insert_customer = queue_item(
        "customers",
        "INSERT",
        "cust-1",
        serde_json::json!({ "name": "Ada", "phone": "1234" }),
    );
    let update_customer = queue_item(
        "customers",
        "UPDATE",
        "cust-1",
        serde_json::json!({ "name": "Ada Lovelace" }),
    );
    let insert_address = queue_item(
        "customer_addresses",
        "INSERT",
        "addr-1",
        serde_json::json!({
            "customer_id": "cust-1",
            "street_address": "Main St 42"
        }),
    );
    let update_address = queue_item(
        "customer_addresses",
        "UPDATE",
        "addr-1",
        serde_json::json!({
            "customer_id": "cust-1",
            "notes": "Ring once"
        }),
    );

    assert_eq!(resolve_endpoint(&insert_customer), "/api/pos/customers");
    assert_eq!(
        resolve_endpoint(&update_customer),
        "/api/pos/customers/cust-1"
    );
    assert_eq!(
        resolve_endpoint(&insert_address),
        "/api/pos/customers/cust-1/addresses"
    );
    assert_eq!(
        resolve_endpoint(&update_address),
        "/api/pos/customers/cust-1/addresses/addr-1"
    );
}

#[test]
fn table_status_request_adds_a_durable_event_id_without_changing_the_queued_action() {
    let (fixture, conn) = FileBackedTestDb::new("table-status-event");
    crate::db::set_setting(&conn, "terminal", "__ignore_keyring", "1")
        .expect("disable keyring reads");
    seed_terminal_context(&conn);
    let original = json!({
        "status": "available",
        "expected_updated_at": "2026-10-08T09:05:43.025944+00:00",
        "updated_at": "2026-10-08T09:06:15.276150100+00:00"
    });
    let id = enqueue(
        &conn,
        &EnqueueInput {
            table_name: "restaurant_tables".to_string(),
            record_id: "table-1".to_string(),
            operation: "UPDATE".to_string(),
            data: original.to_string(),
            organization_id: "org-1".to_string(),
            priority: Some(0),
            module_type: Some("operations".to_string()),
            conflict_strategy: Some("server-wins".to_string()),
            version: Some(1),
        },
    )
    .expect("enqueue legacy table status action");
    let before = full_queue_row_fingerprint(&conn, &id);
    let item = peek(&conn)
        .expect("peek queued action")
        .expect("queued action");
    let RequestPreparation::Ready(first) =
        prepare_request(&conn, &item).expect("prepare table status")
    else {
        panic!("table status request must be ready");
    };
    let mut body: Value =
        serde_json::from_str(first.body.as_deref().expect("body")).expect("parse body");
    assert_eq!(first.endpoint, "/api/pos/tables/table-1");
    assert_eq!(first.method, Method::PATCH);
    assert_eq!(body["client_event_id"], format!("pos-tauri-table:{id}"));
    body.as_object_mut()
        .expect("object")
        .remove("client_event_id");
    assert_eq!(
        body, original,
        "business fields and captured revision must stay unchanged"
    );
    assert_eq!(full_queue_row_fingerprint(&conn, &id), before);
    drop(conn);

    let reopened = Connection::open(&fixture.path).expect("reopen queue after restart");
    let item = peek(&reopened)
        .expect("peek after restart")
        .expect("original action retained");
    let RequestPreparation::Ready(replay) =
        prepare_request(&reopened, &item).expect("prepare replay")
    else {
        panic!("table status replay must be ready");
    };
    assert_eq!(
        replay.body, first.body,
        "restart must preserve exact replay identity and payload"
    );
    assert_eq!(full_queue_row_fingerprint(&reopened, &id), before);
}

#[test]
fn table_status_request_preserves_captured_event_ids_and_fills_only_blank_ids() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    for captured in [
        json!(null),
        json!(""),
        json!("   "),
        json!("captured-event-1"),
    ] {
        let original = json!({
            "status": "cleaning",
            "expected_updated_at": "2026-10-08T09:05:43.025944+00:00",
            "client_event_id": captured
        });
        let item = queue_item("restaurant_tables", "UPDATE", "table-1", original.clone());
        let RequestPreparation::Ready(spec) =
            prepare_request(&conn, &item).expect("prepare status")
        else {
            panic!("table status request must be ready");
        };
        let body: Value =
            serde_json::from_str(spec.body.as_deref().expect("body")).expect("parse body");
        let expected = if captured.as_str().is_some_and(|id| !id.trim().is_empty()) {
            captured.clone()
        } else {
            json!("pos-tauri-table:queue-1")
        };
        assert_eq!(body["client_event_id"], expected);
        assert_eq!(body["expected_updated_at"], original["expected_updated_at"]);
        assert_eq!(item.data, original.to_string());
    }
}

#[test]
fn reservation_replay_waits_for_create_and_retargets_edits_after_ack() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let doc = json!({"id":"local-res","organization_id":"org-1","branch_id":TEST_BRANCH_ID,"status":"confirmed","table_id":"table-2"});
    conn.execute("INSERT INTO reservation_local_identity(local_id,organization_id,branch_id,data) VALUES('local-res','org-1',?2,?1)",params![doc.to_string(),TEST_BRANCH_ID]).unwrap();
    let update = queue_item(
        "reservations",
        "UPDATE",
        "local-res",
        json!({"status":"cancelled","cancellation_reason":"Guest called","branch_id":TEST_BRANCH_ID}),
    );
    assert!(matches!(
        prepare_request(&conn, &update).unwrap(),
        RequestPreparation::WaitingForParent { .. }
    ));
    let create = queue_item(
        "reservations",
        "INSERT",
        "local-res",
        json!({"customerName":"Guest","branch_id":TEST_BRANCH_ID}),
    );
    let RequestPreparation::Ready(spec) = prepare_request(&conn, &create).unwrap() else {
        panic!("create ready")
    };
    assert_eq!(
        serde_json::from_str::<Value>(spec.body.as_deref().unwrap()).unwrap()["clientRequestId"],
        "local-res"
    );
    let reply = json!({"success":true,"reservation":{"id":"canonical-res","organization_id":"org-1","branch_id":TEST_BRANCH_ID,"status":"pending"}});
    apply_success(&conn, &create, Some(&reply)).unwrap();
    let RequestPreparation::Ready(spec) = prepare_request(&conn, &update).unwrap() else {
        panic!("update ready after ack")
    };
    assert_eq!(spec.endpoint, "/api/pos/reservations/canonical-res");
    assert_eq!(
        serde_json::from_str::<Value>(spec.body.as_deref().unwrap()).unwrap(),
        json!({"status":"cancelled","cancellation_reason":"Guest called"})
    );
}

// Vertical salon follow-ups item 3 (21/10/2026): a reservation status
// change refused after another till's change.
const REFUSED_RESERVATION: &str = "33333333-aaaa-4aaa-8aaa-333333333333";

fn reservation_keyring() -> crate::tests::fake_keyring::Guard {
    crate::tests::fake_keyring::install_seeded([
        ("terminal_id".to_string(), TEST_TERMINAL_ID.to_string()),
        ("organization_id".to_string(), "org-1".to_string()),
        ("branch_id".to_string(), TEST_BRANCH_ID.to_string()),
    ])
}

/// This till confirmed the reservation offline; meanwhile another till
/// cancelled it on the server.
fn seed_refused_reservation(conn: &Connection, intent: &Value) -> String {
    seed_terminal_context(conn);
    let doc = json!({"id":REFUSED_RESERVATION,"organization_id":"org-1","branch_id":TEST_BRANCH_ID,"status":"confirmed","customer_name":"Guest","notes":"Window seat","table_id":"table-2"});
    conn.execute(
        "INSERT INTO reservation_local_identity(local_id,server_id,organization_id,branch_id,data)
             VALUES(?1,?1,'org-1',?2,?3)",
        params![REFUSED_RESERVATION, TEST_BRANCH_ID, doc.to_string()],
    )
    .unwrap();
    enqueue_reservation_change(conn, intent)
}

fn enqueue_reservation_change(conn: &Connection, intent: &Value) -> String {
    enqueue(
        conn,
        &EnqueueInput {
            table_name: "reservations".into(),
            record_id: REFUSED_RESERVATION.into(),
            operation: "UPDATE".into(),
            data: intent.to_string(),
            organization_id: "org-1".into(),
            priority: Some(0),
            module_type: Some("hospitality".into()),
            conflict_strategy: Some("manual".into()),
            version: Some(1),
        },
    )
    .unwrap()
}

fn confirm_intent() -> Value {
    json!({"id":REFUSED_RESERVATION,"status":"confirmed","organization_id":"org-1","branch_id":TEST_BRANCH_ID})
}

fn server_cancelled_reservation() -> Value {
    json!({"id":REFUSED_RESERVATION,"organization_id":"org-1","branch_id":TEST_BRANCH_ID,"status":"cancelled","cancelled_at":"2026-10-21T09:00:00Z","cancellation_reason":"Guest called the other till","customer_name":"Guest","notes":null,"table_id":"table-2","updated_at":"2026-10-21T09:00:00Z"})
}

fn local_reservation_doc(conn: &Connection) -> Value {
    let text: String = conn
        .query_row(
            "SELECT data FROM reservation_local_identity WHERE local_id=?1",
            [REFUSED_RESERVATION],
            |r| r.get(0),
        )
        .unwrap();
    serde_json::from_str(&text).unwrap()
}

fn queue_row(conn: &Connection, id: &str) -> (String, Option<String>, String, i64) {
    conn.query_row(
        "SELECT status, error_message, data, attempts FROM parity_sync_queue WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .unwrap()
}

#[test]
fn reservation_status_refusal_matches_only_refused_status_intents() {
    let status_item = queue_item("reservations", "UPDATE", "res-1", confirm_intent());
    let coded = r#"{"success":false,"error":"Invalid status transition","code":"RESERVATION_STATUS_TRANSITION_INVALID","details":"Cannot transition from 'cancelled' to 'confirmed'"}"#;
    let refusal = reservation_status_refusal(400, coded, &status_item).expect("coded 400");
    assert!(refusal.server_row.is_none());
    assert_eq!(
        refusal.detail.as_deref(),
        Some("Cannot transition from 'cancelled' to 'confirmed'")
    );
    // An older server sends only the sentence.
    let legacy = r#"{"success":false,"error":"Invalid status transition","details":"x"}"#;
    assert!(reservation_status_refusal(400, legacy, &status_item).is_some());
    // A stale revision on a status intent carries the current row.
    let changed = json!({"success":false,"error":"RESERVATION_CHANGED","code":"RESERVATION_CHANGED","reservation":server_cancelled_reservation()}).to_string();
    let refusal = reservation_status_refusal(409, &changed, &status_item).expect("409");
    assert_eq!(refusal.server_row, Some(server_cancelled_reservation()));

    // Everything else keeps its existing path.
    let other_400 = r#"{"success":false,"error":"Validation failed"}"#;
    assert!(reservation_status_refusal(400, other_400, &status_item).is_none());
    assert!(reservation_status_refusal(409, other_400, &status_item).is_none());
    assert!(reservation_status_refusal(429, coded, &status_item).is_none());
    assert!(reservation_status_refusal(500, coded, &status_item).is_none());
    let details_item = queue_item(
        "reservations",
        "UPDATE",
        "res-1",
        json!({"notes":"Window seat"}),
    );
    assert!(reservation_status_refusal(400, legacy, &details_item).is_none());
    assert!(reservation_status_refusal(409, &changed, &details_item).is_none());
    let create = queue_item("reservations", "INSERT", "res-1", confirm_intent());
    assert!(reservation_status_refusal(400, coded, &create).is_none());
    for table in ["appointments", "rooms", "orders"] {
        let other = queue_item(table, "UPDATE", "res-1", confirm_intent());
        assert!(reservation_status_refusal(400, coded, &other).is_none());
        assert!(reservation_status_refusal(400, legacy, &other).is_none());
    }
}

#[tokio::test]
#[serial_test::serial]
async fn reservation_status_refused_400_keeps_draft_shows_server_row_and_never_retries() {
    let _keyring = reservation_keyring();
    let conn = test_connection();
    let queue_id = seed_refused_reservation(&conn, &confirm_intent());
    let conn = std::sync::Mutex::new(conn);
    let (url, mut requests, server) = spawn_mock_http_server(vec![
            MockResponse::json(
                400,
                r#"{"success":false,"error":"Invalid status transition","code":"RESERVATION_STATUS_TRANSITION_INVALID","details":"Cannot transition from 'cancelled' to 'confirmed'"}"#,
            ),
            MockResponse::json(
                200,
                json!({"success":true,"reservation":server_cancelled_reservation()}).to_string(),
            ),
        ])
        .await;

    let result = process_queue(&conn, &url, "api-key").await.unwrap();
    assert_eq!(
        (result.processed, result.failed, result.conflicts),
        (0, 0, 1)
    );
    assert_eq!(result.errors[0].error.as_str(), RESERVATION_STATUS_REJECTED);
    let patch = requests.recv().await.unwrap();
    assert!(patch.request_line.starts_with(&format!(
        "PATCH /api/pos/reservations/{REFUSED_RESERVATION} "
    )));
    let read = requests.recv().await.unwrap();
    assert!(read
        .request_line
        .starts_with(&format!("GET /api/pos/reservations/{REFUSED_RESERVATION} ")));
    assert_eq!(
        read.headers.get("x-terminal-id").map(String::as_str),
        Some(TEST_TERMINAL_ID)
    );
    server.await.unwrap();
    {
        let db = conn.lock().unwrap();
        let (status, reason, data, _) = queue_row(&db, &queue_id);
        assert_eq!(status, "conflict");
        assert_eq!(
            reason.as_deref(),
            Some("RESERVATION_STATUS_REJECTED: Cannot transition from 'cancelled' to 'confirmed'")
        );
        // The original payload is the draft, untouched.
        assert_eq!(
            serde_json::from_str::<Value>(&data).unwrap(),
            confirm_intent()
        );
        let (entity, payload, resolution): (String, String, String) = db
            .query_row(
                "SELECT entity_type, discarded_payload, resolution FROM conflict_audit_log
                      WHERE entity_id=?1",
                [REFUSED_RESERVATION],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (entity.as_str(), resolution.as_str()),
            ("reservations", "manual")
        );
        assert_eq!(
            serde_json::from_str::<Value>(&payload).unwrap(),
            confirm_intent()
        );
        // The local document is the server row again.
        assert_eq!(local_reservation_doc(&db), server_cancelled_reservation());
    }

    // Never retried: the next pass sends nothing.
    let again = process_queue(&conn, &url, "api-key").await.unwrap();
    assert_eq!((again.processed, again.failed, again.conflicts), (0, 0, 0));
    assert!(
        requests.recv().await.is_none(),
        "a parked draft was replayed"
    );
    assert_eq!(queue_row(&conn.lock().unwrap(), &queue_id).0, "conflict");
}

#[tokio::test]
#[serial_test::serial]
async fn reservation_status_409_changed_uses_the_row_it_carries() {
    let _keyring = reservation_keyring();
    let conn = test_connection();
    let queue_id = seed_refused_reservation(&conn, &confirm_intent());
    let conn = std::sync::Mutex::new(conn);
    let changed = json!({"success":false,"error":"RESERVATION_CHANGED","code":"RESERVATION_CHANGED","message":"The reservation was changed on another terminal. Review it and try again.","reservation":server_cancelled_reservation()});
    let (url, mut requests, server) =
        spawn_mock_http_server(vec![MockResponse::json(409, changed.to_string())]).await;

    let result = process_queue(&conn, &url, "api-key").await.unwrap();
    assert_eq!(
        (result.processed, result.failed, result.conflicts),
        (0, 0, 1)
    );
    requests.recv().await.unwrap();
    server.await.unwrap();
    assert!(requests.recv().await.is_none(), "the 409 row needs no read");
    let db = conn.lock().unwrap();
    let (status, reason, _, _) = queue_row(&db, &queue_id);
    assert_eq!(status, "conflict");
    assert!(reason.unwrap().starts_with(RESERVATION_STATUS_REJECTED));
    assert_eq!(local_reservation_doc(&db), server_cancelled_reservation());
}

#[tokio::test]
#[serial_test::serial]
async fn reservation_status_refusal_on_exact_retry_stays_one_request() {
    let _keyring = reservation_keyring();
    let conn = test_connection();
    let queue_id = seed_refused_reservation(&conn, &confirm_intent());
    // A row parked as `failed` by the generic 4xx path before this fix.
    conn.execute(
        "UPDATE parity_sync_queue SET status='failed', attempts=1,
                    error_message='HTTP_400_CLIENT_ERROR' WHERE id=?1",
        [&queue_id],
    )
    .unwrap();
    let conn = std::sync::Mutex::new(conn);
    let (url, mut requests, server) = spawn_mock_http_server(vec![MockResponse::json(
        400,
        r#"{"success":false,"error":"Invalid status transition"}"#,
    )])
    .await;

    let result =
        process_queue_renderer_safe_item_with_claim_gate(&conn, &url, "api-key", &queue_id, || {
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        (result.processed, result.failed, result.conflicts),
        (0, 0, 1)
    );
    requests.recv().await.unwrap();
    server.await.unwrap();
    assert!(
        requests.recv().await.is_none(),
        "exact retry is one request"
    );
    let db = conn.lock().unwrap();
    let (status, reason, _, _) = queue_row(&db, &queue_id);
    assert_eq!(status, "conflict");
    assert_eq!(
        reason.as_deref(),
        Some("RESERVATION_STATUS_REJECTED: Invalid status transition")
    );
    // No server row was read; the overlay stops applying the draft instead.
    assert_eq!(local_reservation_doc(&db)["status"], "confirmed");
}

#[test]
fn reservation_refusal_keeps_newer_queued_edits_and_takes_server_status() {
    let _keyring = reservation_keyring();
    let conn = test_connection();
    let refused_id = seed_refused_reservation(&conn, &confirm_intent());
    let notes = json!({"id":REFUSED_RESERVATION,"notes":"Birthday cake","organization_id":"org-1","branch_id":TEST_BRANCH_ID});
    enqueue_reservation_change(&conn, &notes);
    conn.execute(
        "UPDATE reservation_local_identity SET data=json_set(data,'$.notes','Birthday cake')",
        [],
    )
    .unwrap();
    let mut refused = queue_item(
        "reservations",
        "UPDATE",
        REFUSED_RESERVATION,
        confirm_intent(),
    );
    refused.id = refused_id;
    assert!(
        refresh_reservation_document(&conn, &refused, &server_cancelled_reservation()).unwrap()
    );
    let doc = local_reservation_doc(&conn);
    assert_eq!(doc["status"], "cancelled");
    assert_eq!(doc["cancelled_at"], "2026-10-21T09:00:00Z");
    assert_eq!(doc["cancellation_reason"], "Guest called the other till");
    assert_eq!(
        doc["notes"], "Birthday cake",
        "the queued edit stays visible"
    );

    // A row of another organization or branch is never written.
    let mut foreign = server_cancelled_reservation();
    foreign["branch_id"] = json!("99999999-9999-4999-8999-999999999999");
    assert!(!refresh_reservation_document(&conn, &refused, &foreign).unwrap());
    foreign = server_cancelled_reservation();
    foreign["organization_id"] = json!("org-2");
    assert!(!refresh_reservation_document(&conn, &refused, &foreign).unwrap());
}

#[tokio::test]
#[serial_test::serial]
async fn ordinary_client_errors_keep_the_generic_failed_path() {
    let _keyring = reservation_keyring();
    let conn = test_connection();
    // A reservation details change and another entity's status change.
    let details_id = seed_refused_reservation(
        &conn,
        &json!({"id":REFUSED_RESERVATION,"notes":"Window seat","organization_id":"org-1","branch_id":TEST_BRANCH_ID}),
    );
    let room_id = enqueue(
        &conn,
        &EnqueueInput {
            table_name: "rooms".into(),
            record_id: "room-1".into(),
            operation: "UPDATE".into(),
            data: json!({"status":"cleaning"}).to_string(),
            organization_id: "org-1".into(),
            priority: Some(0),
            module_type: Some("hospitality".into()),
            conflict_strategy: Some("manual".into()),
            version: Some(1),
        },
    )
    .unwrap();
    let before = local_reservation_doc(&conn);
    let conn = std::sync::Mutex::new(conn);
    let refused = r#"{"success":false,"error":"Invalid status transition"}"#;
    let (url, mut requests, server) = spawn_mock_http_server(vec![
        MockResponse::json(400, refused),
        MockResponse::json(400, refused),
    ])
    .await;

    let result = process_queue(&conn, &url, "api-key").await.unwrap();
    assert_eq!(
        (result.processed, result.failed, result.conflicts),
        (0, 2, 0)
    );
    requests.recv().await.unwrap();
    requests.recv().await.unwrap();
    server.await.unwrap();
    assert!(requests.recv().await.is_none(), "no server read for these");
    let db = conn.lock().unwrap();
    for id in [&details_id, &room_id] {
        let (status, reason, _, _) = queue_row(&db, id);
        assert_eq!(
            (status.as_str(), reason.as_deref()),
            ("failed", Some("HTTP_400_CLIENT_ERROR"))
        );
    }
    assert_eq!(local_reservation_doc(&db), before);
    let conflicts: i64 = db
        .query_row("SELECT COUNT(*) FROM conflict_audit_log", [], |r| r.get(0))
        .unwrap();
    assert_eq!(conflicts, 0);
}

#[test]
fn table_status_request_keeps_other_entity_and_delete_contracts_unchanged() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let original = json!({"status": "available"});
    let item = queue_item("reservations", "UPDATE", "reservation-1", original);
    let RequestPreparation::Ready(spec) =
        prepare_request(&conn, &item).expect("prepare reservation")
    else {
        panic!("reservation must be ready");
    };
    assert_eq!(spec.body.as_deref(), Some(item.data.as_str()));

    let item = queue_item("restaurant_tables", "DELETE", "table-1", json!({}));
    let RequestPreparation::Ready(spec) = prepare_request(&conn, &item).expect("prepare deletion")
    else {
        panic!("deletion must be ready");
    };
    assert_eq!(spec.method, Method::DELETE);
    assert!(spec.body.is_none());
}

#[test]
fn resolve_customers_endpoint_falls_back_when_customer_id_missing() {
    let address_item = queue_item(
        "customer_addresses",
        "UPDATE",
        "addr-1",
        serde_json::json!({ "notes": "Ring once" }),
    );

    assert_eq!(
        resolve_endpoint(&address_item),
        "/api/pos/sync/customer_addresses/addr-1"
    );
}

#[test]
fn prepare_customer_replay_preserves_explicit_non_greek_country_context() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let item = queue_item(
        "customers",
        "INSERT",
        "customer-de",
        json!({
            "name": "Berlin",
            "phone": "030 901820",
            "phone_country_code": "DE"
        }),
    );

    let RequestPreparation::Ready(spec) =
        prepare_request(&conn, &item).expect("prepare explicit country replay")
    else {
        panic!("explicit country replay must be ready")
    };
    let body: Value =
        serde_json::from_str(spec.body.as_deref().expect("body")).expect("parse body");
    assert_eq!(body["phone"], "030 901820");
    assert_eq!(body["phone_country_code"], "DE");
}

#[test]
fn prepare_customer_replay_upgrades_legacy_international_without_country_guess() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let item = queue_item(
        "customers",
        "INSERT",
        "customer-intl",
        json!({ "name": "Berlin", "phone": "+49 30 901820" }),
    );

    let RequestPreparation::Ready(spec) =
        prepare_request(&conn, &item).expect("prepare legacy international replay")
    else {
        panic!("international replay must be ready")
    };
    let body: Value =
        serde_json::from_str(spec.body.as_deref().expect("body")).expect("parse body");
    assert_eq!(body["phone"], "+49 30 901820");
    assert_eq!(body.get("phone_country_code"), Some(&Value::Null));
}

#[test]
fn prepare_customer_replay_parks_legacy_national_without_country() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let item = queue_item(
        "customers",
        "UPDATE",
        "customer-gb",
        json!({ "phone": "020 7946 0018", "version": 4 }),
    );

    match prepare_request(&conn, &item).expect("classify legacy national replay") {
        RequestPreparation::ManualResolution { reason_code } => {
            assert_eq!(reason_code, "CUSTOMER_PHONE_COUNTRY_CONTEXT_REQUIRED")
        }
        other => panic!("expected manual resolution, got {other:?}"),
    }
}

#[test]
fn prepare_customer_replay_parks_unsupported_country_for_insert_and_update() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    for operation in ["INSERT", "UPDATE"] {
        let item = queue_item(
            "customers",
            operation,
            &format!("customer-zz-{operation}"),
            json!({
                "name": "Unsupported context",
                "phone": "020 7946 0018",
                "phone_country_code": "ZZ"
            }),
        );

        match prepare_request(&conn, &item).expect("classify unsupported country replay") {
            RequestPreparation::ManualResolution { reason_code } => {
                assert_eq!(reason_code, "CUSTOMER_PHONE_COUNTRY_CONTEXT_INVALID")
            }
            other => panic!("expected manual resolution, got {other:?}"),
        }
    }
}

#[test]
fn customer_manual_resolution_parking_survives_reopen_and_is_not_requeued() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let path = std::env::temp_dir().join(format!(
        "the-small-customer-country-{}.sqlite",
        Uuid::new_v4()
    ));
    let item_id = {
        let conn = Connection::open(&path).expect("open queue database");
        crate::db::run_migrations_for_test(&conn);
        create_tables(&conn).expect("create queue tables");
        let id = enqueue_test_item(
            &conn,
            "customers",
            "INSERT",
            "legacy-national",
            json!({ "name": "Legacy", "phone": "020 7946 0018" }),
        );
        let claimed = dequeue(&conn).expect("dequeue").expect("claimed row");
        park_customer_phone_country_resolution(
            &conn,
            &claimed.id,
            claimed.claim_generation,
            "CUSTOMER_PHONE_COUNTRY_CONTEXT_REQUIRED",
        )
        .expect("park manual resolution");
        id
    };

    {
        let reopened = Connection::open(&path).expect("reopen queue database");
        assert!(dequeue(&reopened).expect("dequeue after restart").is_none());
        let (status, attempts, error): (String, i64, String) = reopened
            .query_row(
                "SELECT status, attempts, error_message FROM parity_sync_queue WHERE id = ?1",
                params![item_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("read parked row");
        assert_eq!(status, "conflict");
        assert_eq!(attempts, 0);
        assert_eq!(error, "CUSTOMER_PHONE_COUNTRY_CONTEXT_REQUIRED");
        assert!(!error.contains("020"));
    }

    let _ = std::fs::remove_file(path);
}

#[test]
fn unsupported_customer_country_parking_survives_reopen_without_pii() {
    let path = std::env::temp_dir().join(format!(
        "the-small-customer-unsupported-country-{}.sqlite",
        Uuid::new_v4()
    ));
    let item_id = {
        let conn = Connection::open(&path).expect("open queue database");
        crate::db::run_migrations_for_test(&conn);
        create_tables(&conn).expect("create queue tables");
        // `prepare_request` resolves the terminal before it reaches any
        // table-specific preparer and returns Failed without one, so this
        // test asserted a ManualResolution it could never reach. It has
        // been failing on master for that reason; seeding the terminal
        // restores the coverage it was written for.
        crate::db::set_setting(&conn, "terminal", "terminal_id", "terminal-test")
            .expect("seed terminal id");
        let id = enqueue_test_item(
            &conn,
            "customers",
            "UPDATE",
            "legacy-unsupported",
            json!({
                "phone": "020 7946 0018",
                "phone_country_code": "ZZ",
                "version": 4
            }),
        );
        let claimed = dequeue(&conn).expect("dequeue").expect("claimed row");
        let RequestPreparation::ManualResolution { reason_code } =
            prepare_request(&conn, &claimed).expect("classify unsupported context")
        else {
            panic!("unsupported country must require manual resolution")
        };
        park_customer_phone_country_resolution(
            &conn,
            &claimed.id,
            claimed.claim_generation,
            &reason_code,
        )
        .expect("park manual resolution");
        id
    };

    {
        let reopened = Connection::open(&path).expect("reopen queue database");
        assert!(dequeue(&reopened).expect("dequeue after restart").is_none());
        let (status, attempts, error): (String, i64, String) = reopened
            .query_row(
                "SELECT status, attempts, error_message FROM parity_sync_queue WHERE id = ?1",
                params![item_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("read parked row");
        assert_eq!(status, "conflict");
        assert_eq!(attempts, 0);
        assert_eq!(error, "CUSTOMER_PHONE_COUNTRY_CONTEXT_INVALID");
        assert!(!error.contains("020"));
        assert!(!error.contains("ZZ"));
    }

    let _ = std::fs::remove_file(path);
}

#[test]
fn customer_address_placeholder_ids_include_legacy_fallbacks() {
    assert!(is_local_placeholder_id(
        "legacy:08eaf112-25c4-4ae0-93c4-b8acd74d3e67"
    ));
    assert!(is_local_placeholder_id("LEGACY:customer-1"));
    assert!(!is_local_placeholder_id(
        "2ba6e969-99c7-42c8-a185-19b58e1e4531"
    ));
}

#[test]
fn prepare_customer_address_request_keeps_canonical_patch_intent_after_cache_refresh() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let address_id = "2ba6e969-99c7-42c8-a185-19b58e1e4531";
    // These are the sparse bodies captured by customer_update_address before
    // an offline defer. A later cache pull must not change the queued intent.
    for payload in [
        json!({ "customer_id": "cust-1", "floor_number": "2", "expected_version": 4 }),
        json!({ "customer_id": "cust-1", "coordinates": null, "expected_version": 4 }),
        json!({
            "customer_id": "cust-1", "coordinates": { "lat": 40.62, "lng": 22.96 },
            "latitude": 40.62, "longitude": 22.96, "place_id": "selected-point",
            "expected_version": 4
        }),
    ] {
        let item = queue_item("customer_addresses", "UPDATE", address_id, payload.clone());
        let original_data = item.data.clone();
        for cached_point in [json!(null), json!({ "lat": 40.61, "lng": 22.95 })] {
            seed_customer_cache(
                &conn,
                "cust-1",
                json!({
                    "id": address_id, "street_address": "Synthetic Street 42", "city": "Athens",
                    "coordinates": cached_point, "latitude": 40.61, "longitude": 22.95,
                    "place_id": "cached-point", "address_fingerprint": "cached-fingerprint",
                    "floor_number": "1", "version": 9
                }),
            );
            let request = match prepare_request(&conn, &item).expect("prepare canonical patch") {
                RequestPreparation::Ready(spec) => spec,
                other => panic!("expected ready request, got {other:?}"),
            };
            assert_eq!(request.method, Method::PATCH);
            assert_eq!(
                request.endpoint,
                format!("/api/pos/customers/cust-1/addresses/{address_id}")
            );
            let body: Value =
                serde_json::from_str(request.body.as_deref().expect("body")).expect("JSON");
            assert_eq!(
                body, payload,
                "canonical PATCH must preserve omissions and explicit clears"
            );
            assert_eq!(
                item.data, original_data,
                "replay must not rewrite the durable mutation"
            );
        }
    }
}

#[test]
fn prepare_customer_address_request_keeps_new_address_selected_point() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let payload = json!({
        "customer_id": "cust-1", "street_address": "Synthetic Street 42", "city": "Athens",
        "coordinates": { "lat": 40.62, "lng": 22.96 }, "latitude": 40.62, "longitude": 22.96,
        "place_id": "selected-point", "formatted_address": "Synthetic Street 42, Athens",
        "resolved_street_number": "42", "address_fingerprint": "selected-fingerprint"
    });
    let item = queue_item("customer_addresses", "INSERT", "local-new", payload.clone());
    let request = match prepare_request(&conn, &item).expect("prepare address insert") {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };
    assert_eq!(request.method, Method::POST);
    assert_eq!(request.endpoint, "/api/pos/customers/cust-1/addresses");
    let body: Value = serde_json::from_str(request.body.as_deref().expect("body")).expect("JSON");
    assert_eq!(body, payload);
}

#[test]
fn prepare_customer_address_request_recreate_respects_explicit_location_intent() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    for point in [
        json!({ "coordinates": null }),
        json!({ "latitude": null, "longitude": null }),
        json!({ "coordinates": { "lat": 40.62, "lng": 22.96 } }),
        json!({ "latitude": 40.62, "longitude": 22.96 }),
    ] {
        seed_customer_cache(
            &conn,
            "cust-1",
            json!({
                "id": "local-new", "street_address": "Synthetic Street 42", "city": "Athens",
                "coordinates": { "lat": 40.61, "lng": 22.95 }, "latitude": 40.61, "longitude": 22.95,
                "place_id": "cached-place", "address_fingerprint": "cached-fingerprint"
            }),
        );
        let mut payload = point.clone();
        payload["customer_id"] = json!("cust-1");
        let item = queue_item("customer_addresses", "UPDATE", "local-new", payload);
        let request = match prepare_request(&conn, &item).expect("prepare placeholder update") {
            RequestPreparation::Ready(spec) => spec,
            other => panic!("expected ready request, got {other:?}"),
        };
        assert_eq!(request.method, Method::POST);
        let body: Value =
            serde_json::from_str(request.body.as_deref().expect("body")).expect("JSON");
        assert_eq!(body["street_address"], "Synthetic Street 42");
        assert_eq!(body["city"], "Athens");
        for key in ["coordinates", "latitude", "longitude"] {
            assert_eq!(body.get(key), point.get(key), "{key}: {body}");
        }
        assert!(
            body.get("place_id").is_none(),
            "old point proof must not follow a new point"
        );
        assert!(body.get("address_fingerprint").is_none());
    }
}

#[test]
fn prepare_customer_replay_preserves_first_address_selected_point() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let payload = json!({
        "name": "Synthetic Customer", "phone_country_code": null,
        "address": "Synthetic Street 42", "city": "Athens",
        "coordinates": { "lat": 40.62, "lng": 22.96 }, "latitude": 40.62, "longitude": 22.96,
        "place_id": "selected-point", "formatted_address": "Synthetic Street 42, Athens",
        "resolved_street_number": "42", "address_fingerprint": "selected-fingerprint"
    });
    let item = queue_item("customers", "INSERT", "local-customer", payload.clone());
    let request = match prepare_request(&conn, &item).expect("prepare customer insert") {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };
    assert_eq!(request.method, Method::POST);
    assert_eq!(request.endpoint, "/api/pos/customers");
    let body: Value = serde_json::from_str(request.body.as_deref().expect("body")).expect("JSON");
    assert_eq!(body, payload);
}

#[test]
fn prepare_customer_address_request_recreates_placeholder_updates_from_cache() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    seed_customer_cache(
        &conn,
        "cust-1",
        json!({
            "id": "local-new",
            "street_address": "Main St 42",
            "city": "Athens",
            "coordinates": { "lat": 40.61, "lng": 22.95 }
        }),
    );

    let item = queue_item(
        "customer_addresses",
        "UPDATE",
        "local-new",
        json!({
            "customer_id": "cust-1",
            "coordinates": { "lat": 40.61, "lng": 22.95 },
            "latitude": 40.61,
            "longitude": 22.95
        }),
    );

    let request = match prepare_request(&conn, &item).expect("prepare request") {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };

    assert_eq!(request.endpoint, "/api/pos/customers/cust-1/addresses");
    assert_eq!(request.method, Method::POST);

    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    assert_eq!(
        body.get("street_address").and_then(Value::as_str),
        Some("Main St 42")
    );
    assert_eq!(body.get("id"), None);
    assert_eq!(
        body.get("customer_id").and_then(Value::as_str),
        Some("cust-1")
    );
}

#[test]
fn prepare_customer_address_request_recreates_legacy_fallback_updates() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    seed_customer_cache(
        &conn,
        "cust-legacy",
        json!({
            "id": "legacy:cust-legacy",
            "street_address": "I. Kondylaki 10",
            "city": "Thessaloniki",
            "postal_code": "542 48",
            "floor_number": "3"
        }),
    );

    let item = queue_item(
        "customer_addresses",
        "UPDATE",
        "legacy:cust-legacy",
        json!({
            "customer_id": "cust-legacy",
            "street_address": "I. Kondylaki 10",
            "city": "Thessaloniki",
            "postal_code": "542 48",
            "floor_number": "3"
        }),
    );

    let request = match prepare_request(&conn, &item).expect("prepare request") {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };

    assert_eq!(request.endpoint, "/api/pos/customers/cust-legacy/addresses");
    assert_eq!(request.method, Method::POST);

    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    assert_eq!(
        body.get("street_address").and_then(Value::as_str),
        Some("I. Kondylaki 10")
    );
    assert_eq!(body.get("id"), None);
    assert_eq!(
        body.get("customer_id").and_then(Value::as_str),
        Some("cust-legacy")
    );
}

#[test]
fn retry_failed_customer_address_not_found_items_requeues_placeholder_updates() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    seed_customer_cache(
        &conn,
        "cust-1",
        json!({
            "id": "local-new",
            "street_address": "Main St 42",
            "city": "Athens",
            "coordinates": { "lat": 40.61, "lng": 22.95 }
        }),
    );

    let queue_id = enqueue_test_item(
        &conn,
        "customer_addresses",
        "UPDATE",
        "local-new",
        json!({
            "customer_id": "cust-1",
            "coordinates": { "lat": 40.61, "lng": 22.95 }
        }),
    );
    conn.execute(
        "UPDATE parity_sync_queue
             SET status = 'failed',
                 error_message = ?1
             WHERE id = ?2",
        params![
            "HTTP 404: {\"success\":false,\"error\":\"Address not found\"}",
            queue_id.as_str()
        ],
    )
    .expect("seed failed customer address parity row");

    let result = retry_failed_customer_address_not_found_items_limited(&conn, 1)
        .expect("retry failed customer address rows");

    assert_eq!(result.retried, 1);

    let (status, payload): (String, String) = conn
        .query_row(
            "SELECT status, data FROM parity_sync_queue WHERE id = ?1",
            params![queue_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("load updated queue row");
    assert_eq!(status, "pending");

    let payload = serde_json::from_str::<Value>(&payload).expect("parse updated payload");
    assert_eq!(
        payload.get("street_address").and_then(Value::as_str),
        Some("Main St 42")
    );
}

#[test]
fn retry_failed_customer_address_not_found_items_requeues_legacy_fallback_updates() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    seed_customer_cache(
        &conn,
        "cust-legacy",
        json!({
            "id": "legacy:cust-legacy",
            "street_address": "I. Kondylaki 10",
            "city": "Thessaloniki"
        }),
    );

    let queue_id = enqueue_test_item(
        &conn,
        "customer_addresses",
        "UPDATE",
        "legacy:cust-legacy",
        json!({
            "customer_id": "cust-legacy",
            "street_address": "I. Kondylaki 10",
            "city": "Thessaloniki"
        }),
    );
    conn.execute(
        "UPDATE parity_sync_queue
             SET status = 'failed',
                 error_message = ?1
             WHERE id = ?2",
        params![
            "HTTP 404: {\"success\":false,\"error\":\"Address not found\"}",
            queue_id.as_str()
        ],
    )
    .expect("seed failed legacy customer address row");

    let result = retry_failed_customer_address_not_found_items_limited(&conn, 1)
        .expect("retry failed legacy customer address row");

    assert_eq!(result.retried, 1);

    let (status, payload): (String, String) = conn
        .query_row(
            "SELECT status, data FROM parity_sync_queue WHERE id = ?1",
            params![queue_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("load repaired queue row");
    assert_eq!(status, "pending");

    let payload = serde_json::from_str::<Value>(&payload).expect("parse repaired payload");
    assert_eq!(
        payload.get("street_address").and_then(Value::as_str),
        Some("I. Kondylaki 10")
    );
}

#[test]
fn prepare_customer_address_request_recreates_placeholder_updates_from_recent_order_fallback() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    seed_customer_cache(
        &conn,
        "cust-order-fallback",
        json!({
            "id": "local-new",
            "city": "Athens"
        }),
    );
    // W4e Step 0: dual-populate (12.5 → 1250).
    conn.execute(
            "INSERT INTO orders (
                id, customer_id, items, total_amount, total_amount_cents, status, sync_status,
                delivery_address, delivery_city, delivery_postal_code, delivery_floor,
                delivery_notes, name_on_ringer, created_at, updated_at
             ) VALUES (
                'ord-address-fallback', 'cust-order-fallback', '[]', 12.5, 1250, 'completed', 'synced',
                'Order Street 9', 'Athens', '11742', '2', 'Use side door', 'Papadopoulos',
                datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed recent order address fallback");

    let item = queue_item(
        "customer_addresses",
        "UPDATE",
        "local-new",
        json!({
            "customer_id": "cust-order-fallback",
            "city": "Athens"
        }),
    );

    let request = match prepare_request(&conn, &item).expect("prepare request") {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };

    assert_eq!(
        request.endpoint,
        "/api/pos/customers/cust-order-fallback/addresses"
    );
    assert_eq!(request.method, Method::POST);

    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    assert_eq!(
        body.get("street_address").and_then(Value::as_str),
        Some("Order Street 9")
    );
    assert_eq!(body.get("city").and_then(Value::as_str), Some("Athens"));
    assert_eq!(
        body.get("postal_code").and_then(Value::as_str),
        Some("11742")
    );
    assert_eq!(
        body.get("name_on_ringer").and_then(Value::as_str),
        Some("Papadopoulos")
    );
}

#[test]
fn retry_failed_customer_address_missing_street_items_requeues_from_recent_order_fallback() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    seed_customer_cache(
        &conn,
        "cust-order-fallback",
        json!({
            "id": "local-new",
            "city": "Athens"
        }),
    );
    // W4e Step 0: dual-populate (8.4 → 840).
    conn.execute(
            "INSERT INTO orders (
                id, customer_id, items, total_amount, total_amount_cents, status, sync_status,
                delivery_address, delivery_city, delivery_postal_code, created_at, updated_at
             ) VALUES (
                'ord-address-fallback-2', 'cust-order-fallback', '[]', 8.4, 840, 'completed', 'synced',
                'Retry Street 5', 'Athens', '11743', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed order fallback");

    let queue_id = enqueue_test_item(
        &conn,
        "customer_addresses",
        "UPDATE",
        "local-new",
        json!({
            "customer_id": "cust-order-fallback",
            "city": "Athens"
        }),
    );
    conn.execute(
        "UPDATE parity_sync_queue
             SET status = 'failed',
                 error_message = ?1
             WHERE id = ?2",
        params![
            "Customer address recreate is missing street_address details",
            queue_id.as_str()
        ],
    )
    .expect("seed failed customer address recreate row");

    let result = retry_failed_customer_address_not_found_items_limited(&conn, 1)
        .expect("retry failed customer address rows");

    assert_eq!(result.retried, 1);

    let (status, payload): (String, String) = conn
        .query_row(
            "SELECT status, data FROM parity_sync_queue WHERE id = ?1",
            params![queue_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("load updated queue row");
    assert_eq!(status, "pending");

    let payload = serde_json::from_str::<Value>(&payload).expect("parse updated payload");
    assert_eq!(
        payload.get("street_address").and_then(Value::as_str),
        Some("Retry Street 5")
    );
}

pub(crate) fn seed_failed_customer_address_default_conflict_row(
    conn: &Connection,
    record_id: &str,
    error_message: &str,
) -> String {
    db::set_setting(conn, "terminal", "organization_id", "org-1").unwrap();
    let queue_id = enqueue_test_item(
        conn,
        "customer_addresses",
        "UPDATE",
        record_id,
        json!({
            "customer_id": "cust-1",
            "is_default": true,
            "street_address": "Main St 42",
        }),
    );
    conn.execute(
        "UPDATE parity_sync_queue
             SET status = 'failed',
                 error_message = ?1
             WHERE id = ?2",
        params![error_message, queue_id.as_str()],
    )
    .expect("seed failed customer address default-conflict parity row");
    queue_id
}

pub(crate) fn complete_automatic_address_retry_for_test(conn: &Connection) {
    seed_terminal_context(conn);
    let id = seed_failed_customer_address_default_conflict_row(
        conn,
        "your-private-address",
        "CUSTOMER_ADDRESS_DEFAULT_CONFLICT",
    );
    assert_eq!(
        retry_failed_customer_address_default_conflict_items_limited(conn, 1)
            .unwrap()
            .retried,
        1
    );
    let item = dequeue(conn).unwrap().unwrap();
    assert_eq!(item.id, id);
    assert!(with_live_generic_claim(conn, &item, |conn| {
        record_customer_address_default_recovery_outcome(conn, &id, "resolved")?;
        mark_success(conn, &id, item.claim_generation)
    })
    .unwrap()
    .is_some());
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM parity_sync_queue WHERE id=?1",
            [&id],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}

#[test]
fn retry_failed_customer_address_default_conflict_items_requeues_known_unique_index_signature() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let queue_id = seed_failed_customer_address_default_conflict_row(
            &conn,
            "addr-1",
            "HTTP 500: duplicate key value violates unique constraint \"idx_customer_addresses_default_unique\"",
        );

    let original_payload: String = conn
        .query_row(
            "SELECT data FROM parity_sync_queue WHERE id = ?1",
            params![queue_id.as_str()],
            |row| row.get(0),
        )
        .expect("load original payload");

    let result = retry_failed_customer_address_default_conflict_items_limited(&conn, 5)
        .expect("retry known default-address conflict rows");
    assert_eq!(result.retried, 1);

    let (status, payload): (String, String) = conn
        .query_row(
            "SELECT status, data FROM parity_sync_queue WHERE id = ?1",
            params![queue_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("load updated queue row");
    assert_eq!(status, "pending");
    assert_eq!(payload, original_payload, "payload must never be rewritten");

    let guard = read_customer_address_default_recovery_guard(&conn, queue_id.as_str());
    assert_eq!(guard.attempts, 1);
    assert!(guard.last_probe_at.is_some());
}

#[test]
fn schedule_customer_address_default_retry_requeues_only_the_named_item() {
    // Support's targeted remedy (task 13.6) reuses the owner with its
    // matcher, guard and bookkeeping, but touches exactly one queue row.
    let conn = test_connection();
    seed_terminal_context(&conn);
    let target = seed_failed_customer_address_default_conflict_row(
        &conn,
        "addr-target",
        "HTTP 409: CUSTOMER_ADDRESS_DEFAULT_CONFLICT",
    );
    let other = seed_failed_customer_address_default_conflict_row(
        &conn,
        "addr-other",
        "HTTP 409: CUSTOMER_ADDRESS_DEFAULT_CONFLICT",
    );
    let result =
        schedule_customer_address_default_retry(&conn, target.as_str()).expect("targeted retry");
    assert_eq!(result.retried, 1);
    let status = |id: &str| -> String {
        conn.query_row(
            "SELECT status FROM parity_sync_queue WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(status(target.as_str()), "pending");
    assert_eq!(status(other.as_str()), "failed");
    assert_eq!(
        read_customer_address_default_recovery_guard(&conn, target.as_str()).attempts,
        1
    );
    assert_eq!(
        read_customer_address_default_recovery_guard(&conn, other.as_str()).attempts,
        0
    );
    // An unknown or ineligible id schedules nothing.
    assert_eq!(
        schedule_customer_address_default_retry(&conn, "your-unknown-id")
            .unwrap()
            .retried,
        0
    );
}

#[test]
fn retry_failed_customer_address_default_conflict_items_requeues_stable_codes() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let conflict_id = seed_failed_customer_address_default_conflict_row(
        &conn,
        "addr-conflict",
        "HTTP 409: CUSTOMER_ADDRESS_DEFAULT_CONFLICT",
    );
    let retry_id = seed_failed_customer_address_default_conflict_row(
        &conn,
        "addr-retry",
        "HTTP 409: CUSTOMER_ADDRESS_DEFAULT_RETRY",
    );

    let result = retry_failed_customer_address_default_conflict_items_limited(&conn, 5)
        .expect("retry known default-address conflict rows");
    assert_eq!(result.retried, 2);

    for queue_id in [conflict_id, retry_id] {
        let status: String = conn
            .query_row(
                "SELECT status FROM parity_sync_queue WHERE id = ?1",
                params![queue_id.as_str()],
                |row| row.get(0),
            )
            .expect("load updated queue row");
        assert_eq!(status, "pending");
    }
}

#[test]
fn retry_failed_customer_address_default_conflict_items_excludes_unrelated_failures() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let generic_500 = seed_failed_customer_address_default_conflict_row(
        &conn,
        "addr-500",
        "HTTP 500: internal error",
    );
    let bare_23505 = seed_failed_customer_address_default_conflict_row(
            &conn,
            "addr-23505",
            "HTTP 500: duplicate key value violates unique constraint \"uq_customer_addresses_fingerprint\"",
        );
    let auth_error = seed_failed_customer_address_default_conflict_row(
        &conn,
        "addr-auth",
        "HTTP 401: invalid terminal credentials",
    );
    let privacy_error = seed_failed_customer_address_default_conflict_row(
        &conn,
        "addr-privacy",
        "HTTP 403: privacy erasure in progress",
    );
    let version_conflict = seed_failed_customer_address_default_conflict_row(
        &conn,
        "addr-version",
        "HTTP 409: version conflict, expected_version mismatch",
    );

    let result = retry_failed_customer_address_default_conflict_items_limited(&conn, 5)
        .expect("retry known default-address conflict rows");
    assert_eq!(result.retried, 0);

    for queue_id in [
        generic_500,
        bare_23505,
        auth_error,
        privacy_error,
        version_conflict,
    ] {
        let status: String = conn
            .query_row(
                "SELECT status FROM parity_sync_queue WHERE id = ?1",
                params![queue_id.as_str()],
                |row| row.get(0),
            )
            .expect("load unchanged queue row");
        assert_eq!(
            status, "failed",
            "unrelated failures must never be auto-reset"
        );
    }
}

#[test]
fn retry_failed_customer_address_default_conflict_items_respects_persisted_cooldown() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let queue_id = seed_failed_customer_address_default_conflict_row(
        &conn,
        "addr-cooldown",
        "CUSTOMER_ADDRESS_DEFAULT_RETRY",
    );

    let first = retry_failed_customer_address_default_conflict_items_limited(&conn, 5)
        .expect("first probe");
    assert_eq!(first.retried, 1);

    // The replay failed again immediately (still within the same
    // cooldown window) -- a fresh app instance reading the persisted
    // guard must still refuse a second immediate probe.
    conn.execute(
        "UPDATE parity_sync_queue
             SET status = 'failed', error_message = ?1
             WHERE id = ?2",
        params!["CUSTOMER_ADDRESS_DEFAULT_RETRY", queue_id.as_str()],
    )
    .expect("re-fail row after first probe");

    let second = retry_failed_customer_address_default_conflict_items_limited(&conn, 5)
        .expect("second probe attempt within cooldown");
    assert_eq!(
        second.retried, 0,
        "cooldown must block an immediate second probe"
    );

    let status: String = conn
        .query_row(
            "SELECT status FROM parity_sync_queue WHERE id = ?1",
            params![queue_id.as_str()],
            |row| row.get(0),
        )
        .expect("load queue row");
    assert_eq!(status, "failed");

    let guard = read_customer_address_default_recovery_guard(&conn, queue_id.as_str());
    assert_eq!(
        guard.attempts, 1,
        "attempts must not increase without a scheduled probe"
    );
}

#[test]
fn retry_failed_customer_address_default_conflict_items_respects_persisted_cap_across_reconnect() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let queue_id = seed_failed_customer_address_default_conflict_row(
        &conn,
        "addr-cap",
        "CUSTOMER_ADDRESS_DEFAULT_CONFLICT",
    );

    // Simulate a guard already at its cap from probes issued before an
    // app restart, with the cooldown long expired -- persisted state
    // (not an in-memory counter) must still stop a new probe.
    let stale_probe_at = Utc::now() - ChronoDuration::hours(1);
    write_customer_address_default_recovery_guard(
        &conn,
        queue_id.as_str(),
        CustomerAddressDefaultRecoveryGuard {
            attempts: CUSTOMER_ADDRESS_DEFAULT_RECOVERY_MAX_PROBES,
            last_probe_at: Some(stale_probe_at),
        },
    )
    .expect("seed exhausted guard");

    let result = retry_failed_customer_address_default_conflict_items_limited(&conn, 5)
        .expect("probe attempt after cap exhausted");
    assert_eq!(
        result.retried, 0,
        "cap must survive a persisted-state reload"
    );

    let status: String = conn
        .query_row(
            "SELECT status FROM parity_sync_queue WHERE id = ?1",
            params![queue_id.as_str()],
            |row| row.get(0),
        )
        .expect("load queue row");
    assert_eq!(status, "failed");

    // Manual retry (the existing staff-triggered path) must remain
    // usable even after the automatic recipe's cap is spent.
    retry_item(&conn, queue_id.as_str()).expect("manual retry stays available past the cap");
    let manual_status: String = conn
        .query_row(
            "SELECT status FROM parity_sync_queue WHERE id = ?1",
            params![queue_id.as_str()],
            |row| row.get(0),
        )
        .expect("load queue row after manual retry");
    assert_eq!(manual_status, "pending");
}

#[test]
fn customer_address_default_recovery_malformed_guard_and_ineligible_rows_fail_closed() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    for (index, raw) in [
        "broken",
        "{}",
        r#"{"attempts":-1}"#,
        r#"{"attempts":0,"lastProbeAt":"bad"}"#,
    ]
    .iter()
    .enumerate()
    {
        let id = seed_failed_customer_address_default_conflict_row(
            &conn,
            &format!("bad-{index}"),
            "CUSTOMER_ADDRESS_DEFAULT_CONFLICT",
        );
        db::set_setting(
            &conn,
            CUSTOMER_ADDRESS_DEFAULT_RECOVERY_SETTING_CATEGORY,
            &customer_address_default_recovery_guard_key(&id),
            raw,
        )
        .unwrap();
    }
    for error in [
        "CUSTOMER_ADDRESS_DEFAULT_CONFLICT privacy erasure",
        "CUSTOMER_ADDRESS_DEFAULT_CONFLICT HTTP 403",
        "CUSTOMER_ADDRESS_DEFAULT_CONFLICT version conflict",
        "PREFIX_CUSTOMER_ADDRESS_DEFAULT_CONFLICT_SUFFIX",
    ] {
        seed_failed_customer_address_default_conflict_row(
            &conn,
            &Uuid::new_v4().to_string(),
            error,
        );
    }
    for (column, value) in [
        ("module_type", "payment"),
        ("organization_id", "other-org"),
        ("operation", "DELETE"),
        ("status", "conflict"),
        ("data", "{}"),
        ("data", "bad-json"),
    ] {
        let id = seed_failed_customer_address_default_conflict_row(
            &conn,
            &Uuid::new_v4().to_string(),
            "CUSTOMER_ADDRESS_DEFAULT_CONFLICT",
        );
        conn.execute(
            &format!("UPDATE parity_sync_queue SET {column} = ?1 WHERE id = ?2"),
            params![value, id],
        )
        .unwrap();
    }
    assert_eq!(
        retry_failed_customer_address_default_conflict_items_limited(&conn, 100)
            .unwrap()
            .retried,
        0
    );
    assert_eq!(
        conn.query_row("SELECT count(*) FROM recovery_action_log", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn customer_address_default_recovery_guard_or_audit_failure_rolls_back_everything() {
    for trigger in [
            "CREATE TRIGGER reject_guard BEFORE INSERT ON local_settings WHEN NEW.setting_category = 'recovery_probe' AND NEW.setting_key NOT LIKE 'preimage:%' BEGIN SELECT RAISE(ABORT, 'test guard failure'); END;",
            "CREATE TRIGGER reject_audit BEFORE INSERT ON recovery_action_log BEGIN SELECT RAISE(ABORT, 'test audit failure'); END;",
            "CREATE TRIGGER reject_queue BEFORE UPDATE ON parity_sync_queue BEGIN SELECT RAISE(ABORT, 'test queue failure'); END;"
        ] {
            let conn = test_connection();
            seed_terminal_context(&conn);
            let id = seed_failed_customer_address_default_conflict_row(&conn, "atomic", "CUSTOMER_ADDRESS_DEFAULT_CONFLICT");
            let before = full_queue_row_fingerprint(&conn, &id);
            conn.execute_batch(trigger).unwrap();
            assert!(retry_failed_customer_address_default_conflict_items_limited(&conn, 1).is_err());
            assert_eq!(full_queue_row_fingerprint(&conn, &id), before);
            assert_eq!(conn.query_row("SELECT count(*) FROM local_settings WHERE setting_category = 'recovery_probe'", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
            assert_eq!(conn.query_row("SELECT count(*) FROM recovery_action_log", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        }
}

#[test]
fn customer_address_default_recovery_budget_survives_real_database_reopen() {
    let (file, mut conn) = FileBackedTestDb::new("default-recovery-restart");
    db::set_setting(&conn, "terminal", "__ignore_keyring", "1").unwrap();
    seed_terminal_context(&conn);
    let id = seed_failed_customer_address_default_conflict_row(
        &conn,
        "restart",
        "CUSTOMER_ADDRESS_DEFAULT_CONFLICT",
    );
    for attempt in 1..=CUSTOMER_ADDRESS_DEFAULT_RECOVERY_MAX_PROBES {
        assert_eq!(
            retry_failed_customer_address_default_conflict_items_limited(&conn, 1)
                .unwrap()
                .retried,
            1
        );
        conn.execute("UPDATE parity_sync_queue SET status = 'failed', error_message = 'CUSTOMER_ADDRESS_DEFAULT_CONFLICT' WHERE id = ?1", [&id]).unwrap();
        drop(conn);
        conn = Connection::open(&file.path).unwrap();
        assert_eq!(
            read_customer_address_default_recovery_guard(&conn, &id).attempts,
            attempt
        );
        assert_eq!(
            retry_failed_customer_address_default_conflict_items_limited(&conn, 1)
                .unwrap()
                .retried,
            0
        );
        write_customer_address_default_recovery_guard(
            &conn,
            &id,
            CustomerAddressDefaultRecoveryGuard {
                attempts: attempt,
                last_probe_at: Some(Utc::now() - ChronoDuration::hours(1)),
            },
        )
        .unwrap();
    }
    drop(conn);
    let conn = Connection::open(&file.path).unwrap();
    assert_eq!(
        retry_failed_customer_address_default_conflict_items_limited(&conn, 1)
            .unwrap()
            .retried,
        0
    );
    let preimage_key: String = conn
        .query_row(
            "SELECT json_extract(payload_json, '$.snapshotKey') FROM recovery_action_log LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let preimage: Value = serde_json::from_str(
        &db::get_setting(
            &conn,
            CUSTOMER_ADDRESS_DEFAULT_RECOVERY_SETTING_CATEGORY,
            &preimage_key,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(preimage["status"], "failed");
    assert_eq!(
        preimage["error_message"],
        "CUSTOMER_ADDRESS_DEFAULT_CONFLICT"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn customer_address_default_recovery_replay_only_confirms_authoritative_success() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);
    let id = seed_failed_customer_address_default_conflict_row(
        &conn,
        "11111111-1111-4111-8111-111111111111",
        "CUSTOMER_ADDRESS_DEFAULT_CONFLICT",
    );
    // The historical default strategy used to silently acknowledge this 409.
    conn.execute(
        "UPDATE parity_sync_queue SET conflict_strategy = 'server-wins' WHERE id = ?1",
        [&id],
    )
    .unwrap();
    let original: String = conn
        .query_row(
            "SELECT data FROM parity_sync_queue WHERE id = ?1",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    let conn = std::sync::Mutex::new(conn);
    let (url, mut requests, server) = spawn_mock_http_server(vec![
        MockResponse::json(
            409,
            r#"{"success":false,"code":"CUSTOMER_ADDRESS_DEFAULT_RETRY"}"#,
        ),
        MockResponse::json(200, r#"{"success":false}"#),
        MockResponse::json(200, r#"{"success":true}"#),
    ])
    .await;
    let result = process_queue(&conn, &url, "api-key").await.unwrap();
    assert_eq!(result.processed, 0);
    assert_eq!(result.failed, 1);
    requests.recv().await.unwrap();
    {
        let db = conn.lock().unwrap();
        let (status, data): (String, String) = db
            .query_row(
                "SELECT status, data FROM parity_sync_queue WHERE id = ?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "failed");
        assert_eq!(data, original);
        let (success, outcome): (i64, String) = db
            .query_row(
                "SELECT success, json_extract(payload_json, '$.outcome') FROM recovery_action_log",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((success, outcome.as_str()), (0, "failed"));
    }
    // A reconnect tick cannot bypass cooldown or count scheduling as healing.
    assert_eq!(
        process_queue(&conn, &url, "api-key")
            .await
            .unwrap()
            .processed,
        0
    );
    retry_item(&conn.lock().unwrap(), &id).unwrap();
    assert_eq!(
        process_queue(&conn, &url, "api-key")
            .await
            .unwrap()
            .processed,
        0
    );
    requests.recv().await.unwrap();
    {
        let db = conn.lock().unwrap();
        assert!(full_queue_row_fingerprint(&db, &id).is_some());
        assert_eq!(
            db.query_row(
                "SELECT json_extract(payload_json, '$.outcome') FROM recovery_action_log",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "unknown"
        );
        retry_item(&db, &id).unwrap();
    }
    assert_eq!(
        process_queue(&conn, &url, "api-key")
            .await
            .unwrap()
            .processed,
        1
    );
    requests.recv().await.unwrap();
    {
        let db = conn.lock().unwrap();
        assert!(full_queue_row_fingerprint(&db, &id).is_none());
        let (success, outcome): (i64, String) = db
            .query_row(
                "SELECT success, json_extract(payload_json, '$.outcome') FROM recovery_action_log",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((success, outcome.as_str()), (1, "resolved"));
    }
    clear_terminal_identity();
    server.await.unwrap();
}

#[test]
fn is_customer_address_default_write_conflict_error_matches_only_known_signature() {
    assert!(is_customer_address_default_write_conflict_error(
        "duplicate key value violates unique constraint \"idx_customer_addresses_default_unique\""
    ));
    assert!(is_customer_address_default_write_conflict_error(
        "CUSTOMER_ADDRESS_DEFAULT_CONFLICT"
    ));
    assert!(is_customer_address_default_write_conflict_error(
        "CUSTOMER_ADDRESS_DEFAULT_RETRY"
    ));

    assert!(!is_customer_address_default_write_conflict_error(
        "HTTP 500: internal server error"
    ));
    assert!(!is_customer_address_default_write_conflict_error(
        "duplicate key value violates unique constraint \"uq_customer_addresses_fingerprint\""
    ));
    assert!(!is_customer_address_default_write_conflict_error(
        "invalid terminal credentials"
    ));
    assert!(!is_customer_address_default_write_conflict_error(
        "privacy erasure in progress"
    ));
    assert!(!is_customer_address_default_write_conflict_error(
        "version conflict, expected_version mismatch"
    ));
}

#[test]
fn is_replay_conflict_response_excludes_default_address_write_conflicts() {
    let item = queue_item(
        "customer_addresses",
        "UPDATE",
        "addr-1",
        json!({ "customer_id": "cust-1", "is_default": true }),
    );

    assert!(
        !is_replay_conflict_response(409, "CUSTOMER_ADDRESS_DEFAULT_RETRY", &item),
        "the advisory-lock retry signal must not be auto-resolved as success"
    );
    assert!(!is_replay_conflict_response(
        409,
        "CUSTOMER_ADDRESS_DEFAULT_CONFLICT",
        &item
    ));
    assert!(is_replay_conflict_response(
        409,
        "version conflict, expected_version mismatch",
        &item
    ));
}

#[test]
fn apply_success_updates_customer_address_cache_with_remote_id() {
    let conn = test_connection();
    seed_customer_cache(
        &conn,
        "cust-1",
        json!({
            "id": "local-new",
            "street_address": "Main St 42",
            "city": "Athens",
            "coordinates": { "lat": 40.61, "lng": 22.95 }
        }),
    );

    let item = queue_item(
        "customer_addresses",
        "UPDATE",
        "local-new",
        json!({
            "customer_id": "cust-1",
            "coordinates": { "lat": 40.61, "lng": 22.95 }
        }),
    );

    apply_success(
        &conn,
        &item,
        Some(&json!({
            "address": {
                "id": "addr-remote-1",
                "customer_id": "cust-1",
                "street_address": "Main St 42",
                "city": "Athens",
                "coordinates": { "lat": 40.61, "lng": 22.95 },
                "version": 2
            }
        })),
    )
    .expect("apply customer address success");

    let cache = crate::db::get_setting(&conn, "local", "customer_cache_v1")
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .expect("customer cache");
    let address_id = cache
        .get(0)
        .and_then(|customer| customer.get("addresses"))
        .and_then(Value::as_array)
        .and_then(|addresses| addresses.first())
        .and_then(|address| address.get("id"))
        .and_then(Value::as_str);

    assert_eq!(address_id, Some("addr-remote-1"));
}

/// Server change fd3f6665c (founder's rule, 30/09/2026): with no payment
/// record on the server yet, an order write that named money answers 200
/// with `ledger_authoritative` and `ignored_client_fields`. That means
/// "no payment record on the server yet", not a failure: the order write
/// is done, the label this till's own rows back stays, and the payment
/// keeps its own queue row. The till never reads the answer's status.
#[test]
fn an_order_write_answered_with_its_payment_claim_ignored_is_done() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (
                 id, items, total_amount, total_amount_cents, status, payment_status,
                 sync_status, created_at, updated_at
             ) VALUES ('order-claim-ignored', '[]', 9.0, 900, 'completed', 'paid',
                       'pending', datetime('now'), datetime('now'))",
        [],
    )
    .expect("seed order");
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status,
                 sync_status, sync_state, created_at, updated_at
             ) VALUES ('pay-claim-ignored', 'order-claim-ignored', 'card', 9.0, 900,
                       'completed', 'pending', 'waiting_parent', datetime('now'), datetime('now'))",
        [],
    )
    .expect("seed payment");
    enqueue_payload_item(
        &conn,
        "payments",
        "pay-claim-ignored",
        "INSERT",
        &json!({ "paymentId": "pay-claim-ignored", "orderId": "order-claim-ignored" }),
        Some(1),
        Some("payment"),
        Some("manual"),
        Some(1),
    )
    .expect("queue the payment");

    let answer = json!({
        "success": true,
        "data": { "id": "remote-claim-ignored", "payment_status": "pending" },
        "ledger_authoritative": true,
        "ignored_client_fields": ["payment_status"],
    });
    for operation in ["INSERT", "UPDATE"] {
        let item = queue_item(
            "orders",
            operation,
            "order-claim-ignored",
            json!({ "orderId": "order-claim-ignored", "paymentStatus": "paid" }),
        );
        apply_success(&conn, &item, Some(&answer)).expect("an order write that is done");
    }

    let (payment_status, sync_status, remote_id): (String, String, Option<String>) = conn
        .query_row(
            "SELECT payment_status, sync_status, supabase_id FROM orders
                 WHERE id = 'order-claim-ignored'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(payment_status, "paid", "the label its own rows back stays");
    assert_eq!(sync_status, "synced");
    assert_eq!(remote_id.as_deref(), Some("remote-claim-ignored"));
    let payment_queue: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE table_name = 'payments' AND record_id = 'pay-claim-ignored'
                   AND status = 'pending'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        payment_queue, 1,
        "the payment still goes out on its own row"
    );
}

const PLATFORM_HELD_REFUSAL: &str = r#"{"success":false,"code":"PLATFORM_HELD_ORDER","error":"PLATFORM_HELD_ORDER: the delivery platform already holds this order's money"}"#;

/// A synced delivery order with one completed 13.00 card payment queued.
fn seed_queued_platform_payment(conn: &Connection, payment_id: &str) -> String {
    seed_terminal_context(conn);
    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, items, total_amount, total_amount_cents, status,
                 payment_status, sync_status, created_at, updated_at
             ) VALUES ('order-platform-held', 'remote-order-platform-held', '[]', 13.0, 1300,
                       'delivered', 'paid', 'synced', datetime('now'), datetime('now'))",
        [],
    )
    .expect("seed order");
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, currency, status,
                 sync_status, sync_state, created_at, updated_at
             ) VALUES (?1, 'order-platform-held', 'card', 13.0, 1300, 'EUR', 'completed',
                       'pending', 'pending', datetime('now'), datetime('now'))",
        params![payment_id],
    )
    .expect("seed payment");
    enqueue_test_item(
        conn,
        "payments",
        "INSERT",
        payment_id,
        json!({
            "paymentId": payment_id,
            "orderId": "order-platform-held",
            "method": "card",
            "amount": 13.0
        }),
    )
}

/// Item D (founder decision 30/09/2026): the server refuses cash/card on
/// money the delivery platform holds with `409 PLATFORM_HELD_ORDER`, only
/// to a terminal that declares it can take that answer. The money already
/// moved at the till: the payment is set aside for review (never a
/// conflict row, which held the pre-Z sync as PARITY_SYNC_PARTIAL), its
/// queue rows close, its order waits for the ledger restore, and the Z
/// asks for the money to be given back, saying why.
#[tokio::test]
#[serial_test::serial]
async fn a_platform_held_refusal_sets_the_payment_aside_instead_of_parking_it() {
    clear_terminal_identity();
    let conn = test_connection();
    let queue_id = seed_queued_platform_payment(&conn, "pay-platform-held");
    let conn = std::sync::Mutex::new(conn);
    let (base_url, mut requests, server) =
        spawn_mock_http_server(vec![MockResponse::json(409, PLATFORM_HELD_REFUSAL)]).await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");
    assert_eq!(
        (result.processed, result.failed, result.conflicts),
        (1, 0, 0)
    );

    let request = requests.recv().await.expect("captured payment post");
    assert_eq!(request.request_line, "POST /api/pos/payments HTTP/1.1");
    assert_eq!(
        request
            .headers
            .get("x-pos-capabilities")
            .map(String::as_str),
        Some("platform-held-refusal-v1"),
        "the terminal declares it can take the refusal"
    );

    {
        let conn = conn.lock().expect("lock db");
        let (status, reason): (String, Option<String>) = conn
            .query_row(
                "SELECT status, json_extract(metadata, '$.duplicate_review.reason')
                 FROM order_payments WHERE id = 'pay-platform-held'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "duplicate_review");
        assert_eq!(reason.as_deref(), Some("platform_held"));
        let queued: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE id = ?1 OR record_id = 'pay-platform-held'",
                params![queue_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(queued, 0, "its queue rows are closed");
        assert_eq!(
            crate::payment_review::orders_awaiting_ledger_restore(&conn, 25).unwrap(),
            vec!["order-platform-held".to_string()],
            "the next sync pass mirrors the order's server payments"
        );
        let blockers =
            crate::payment_integrity::load_payments_need_review_blockers(&conn, "", None).unwrap();
        assert_eq!(blockers.len(), 1);
        assert_eq!(blockers[0].reason_variant.as_deref(), Some("platform_held"));
    }

    clear_terminal_identity();
    server.await.expect("mock server task");
}

/// Any other 409 on a payment keeps today's handling: a conflict row for
/// review, the payment untouched.
#[tokio::test]
#[serial_test::serial]
async fn another_payment_409_keeps_the_conflict_handling() {
    clear_terminal_identity();
    let conn = test_connection();
    let queue_id = seed_queued_platform_payment(&conn, "pay-other-409");
    let conn = std::sync::Mutex::new(conn);
    let (base_url, _requests, server) = spawn_mock_http_server(vec![MockResponse::json(
            409,
            r#"{"success":false,"code":"PAYMENT_CONFLICT","error":"Payment conflicts with the server"}"#,
        )])
        .await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");
    assert_eq!(result.conflicts, 1);

    {
        let conn = conn.lock().expect("lock db");
        let queue_status: String = conn
            .query_row(
                "SELECT status FROM parity_sync_queue WHERE id = ?1",
                params![queue_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(queue_status, "conflict");
        let status: String = conn
            .query_row(
                "SELECT status FROM order_payments WHERE id = 'pay-other-409'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "completed");
    }

    clear_terminal_identity();
    server.await.expect("mock server task");
}

const UNIT_SHIFTS_OPEN_REFUSAL: &str = r#"{"success":false,"code":"Z_REPORT_UNIT_SHIFTS_OPEN","error":"Close the phone shifts before the Z: Maria (waiter, Phone 1)","open_shifts":[{"id":"phone-shift-1","staff_name":"Maria","role_type":"waiter","terminal_id":"phone-1","terminal_name":"Phone 1"}]}"#;

/// A stored Z queued for the server, as `ensure_z_report_sync_queue_row`
/// queues it.
fn seed_queued_z_report(conn: &Connection, z_report_id: &str) -> String {
    seed_terminal_context(conn);
    conn.execute(
        "INSERT INTO staff_shifts (
                id, staff_id, staff_name, role_type, branch_id, terminal_id,
                check_in_time, status, created_at, updated_at
             )
             VALUES ('shift-z-unit', 'staff-z', 'Staff Z', 'cashier', ?1, ?2,
                datetime('now'), 'closed', datetime('now'), datetime('now'))",
        params![TEST_BRANCH_ID, TEST_TERMINAL_ID],
    )
    .expect("seed shift");
    conn.execute(
        "INSERT INTO z_reports (
                id, shift_id, branch_id, terminal_id, report_date, generated_at,
                sync_state, created_at, updated_at
             )
             VALUES (?1, 'shift-z-unit', ?2, ?3, '2026-10-14',
                datetime('now'), 'pending', datetime('now'), datetime('now'))",
        params![z_report_id, TEST_BRANCH_ID, TEST_TERMINAL_ID],
    )
    .expect("seed z report");
    enqueue_payload_item(
        conn,
        "z_reports",
        z_report_id,
        "INSERT",
        &json!({
            "terminal_id": TEST_TERMINAL_ID,
            "branch_id": TEST_BRANCH_ID,
            "report_date": "2026-10-14",
            "report_data": { "periodEnd": "2026-10-14T23:00:00Z" },
        }),
        Some(1),
        Some("z_report"),
        Some("manual"),
        Some(1),
    )
    .expect("queue the z report")
}

fn queued_z_row(
    conn: &Connection,
    queue_id: &str,
) -> (String, i64, Option<String>, Option<String>) {
    conn.query_row(
        "SELECT status, attempts, error_message, next_retry_at
             FROM parity_sync_queue WHERE id = ?1",
        params![queue_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )
    .expect("queued z row")
}

/// Founder rule 13/10/2026: the server holds a Z while a phone shift of
/// the unit is open (`409 Z_REPORT_UNIT_SHIFTS_OPEN`), only for a Main
/// that declares it can take that answer. The queued Z is neither a
/// conflict nor a failure: it waits a minute at a time, without spending
/// its retry budget, with the server's sentence naming the shifts, and
/// goes through once the phones close.
#[tokio::test]
#[serial_test::serial]
async fn a_z_held_for_open_phone_shifts_waits_and_never_parks() {
    clear_terminal_identity();
    let conn = test_connection();
    let queue_id = seed_queued_z_report(&conn, "z-unit-held");
    let conn = std::sync::Mutex::new(conn);
    let refusals = usize::try_from(MAX_RETRY_ATTEMPTS).unwrap() + 2;
    let mut responses: Vec<MockResponse> = (0..refusals)
        .map(|_| MockResponse::json(409, UNIT_SHIFTS_OPEN_REFUSAL))
        .collect();
    responses.push(MockResponse::json(200, r#"{"success":true}"#));
    let (base_url, mut requests, server) = spawn_mock_http_server(responses).await;

    let before = Utc::now();
    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");
    assert_eq!(
        (
            result.processed,
            result.failed,
            result.conflicts,
            result.dead_lettered
        ),
        (0, 0, 0, 0),
        "a held Z is neither a failure nor a conflict"
    );
    assert!(
        result
            .errors
            .iter()
            .any(|error| error.error == "Z_REPORT_UNIT_SHIFTS_OPEN"),
        "the pass reports why the Z waits: {:?}",
        result.errors
    );
    let request = requests.recv().await.expect("captured z submission");
    assert_eq!(
        request.request_line,
        "POST /api/pos/z-report/submit HTTP/1.1"
    );
    assert_eq!(
        request
            .headers
            .get("x-pos-capabilities")
            .map(String::as_str),
        Some("unit-shifts-z-gate-v1"),
        "the Main declares it can take the refusal"
    );

    {
        let db = conn.lock().expect("lock db");
        let (status, attempts, reason, next_retry) = queued_z_row(&db, &queue_id);
        assert_eq!(status, "pending");
        assert_eq!(attempts, 0, "waiting never spends the retry budget");
        assert_eq!(
            reason.as_deref(),
            Some("Z_REPORT_UNIT_SHIFTS_OPEN: Maria (Phone 1)")
        );
        let next_retry = chrono::DateTime::parse_from_rfc3339(&next_retry.expect("backoff"))
            .expect("rfc3339 backoff")
            .with_timezone(&Utc);
        let wait = (next_retry - before).num_seconds();
        assert!(
            (Z_REPORT_UNIT_SHIFTS_RETRY_SECS - 2..=Z_REPORT_UNIT_SHIFTS_RETRY_SECS + 2)
                .contains(&wait),
            "asks again after a minute, waited {wait}s"
        );
        let (sync_state, last_error): (String, Option<String>) = db
            .query_row(
                "SELECT sync_state, sync_last_error FROM z_reports WHERE id = 'z-unit-held'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(sync_state, "pending");
        assert_eq!(last_error, reason);
        assert_eq!(
            z_reports_waiting_for_unit_shifts(&db).unwrap(),
            vec![reason.unwrap()]
        );
    }

    // Refused again and again, past the whole retry budget: still waiting.
    for _ in 1..refusals {
        {
            let db = conn.lock().expect("lock db");
            assert_eq!(wake_z_reports_waiting_for_unit_shifts(&db).unwrap(), 1);
        }
        let result = process_queue(&conn, &base_url, "api-key")
            .await
            .expect("process queue");
        assert_eq!((result.failed, result.conflicts), (0, 0));
        requests.recv().await.expect("captured z submission");
        let db = conn.lock().expect("lock db");
        let (status, attempts, _, _) = queued_z_row(&db, &queue_id);
        assert_eq!((status.as_str(), attempts), ("pending", 0));
    }

    // The phones closed: the Z goes through.
    {
        let db = conn.lock().expect("lock db");
        assert_eq!(wake_z_reports_waiting_for_unit_shifts(&db).unwrap(), 1);
    }
    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");
    assert_eq!(result.processed, 1);
    {
        let db = conn.lock().expect("lock db");
        let sync_state: String = db
            .query_row(
                "SELECT sync_state FROM z_reports WHERE id = 'z-unit-held'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sync_state, "applied");
        assert!(z_reports_waiting_for_unit_shifts(&db).unwrap().is_empty());
    }

    clear_terminal_identity();
    server.await.expect("mock server task");
}

/// Any other 409 on a Z keeps today's handling: a conflict for review.
#[tokio::test]
#[serial_test::serial]
async fn another_z_409_keeps_the_conflict_handling() {
    clear_terminal_identity();
    let conn = test_connection();
    let queue_id = seed_queued_z_report(&conn, "z-other-409");
    let conn = std::sync::Mutex::new(conn);
    let (base_url, _requests, server) = spawn_mock_http_server(vec![MockResponse::json(
            409,
            r#"{"success":false,"code":"Z_REPORT_WINDOW_CONFLICT","error":"Another Z covers this window"}"#,
        )])
        .await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");
    assert_eq!(result.conflicts, 1);
    {
        let db = conn.lock().expect("lock db");
        let (status, _, _, _) = queued_z_row(&db, &queue_id);
        assert_eq!(status, "conflict");
        assert_eq!(wake_z_reports_waiting_for_unit_shifts(&db).unwrap(), 0);
    }

    clear_terminal_identity();
    server.await.expect("mock server task");
}

#[test]
fn apply_success_marks_z_report_applied() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO staff_shifts (
                id, staff_id, staff_name, role_type, branch_id, terminal_id,
                check_in_time, status, created_at, updated_at
             )
             VALUES ('shift-z', 'staff-z', 'Staff Z', 'cashier', 'branch-1', 'term-1',
                datetime('now'), 'closed', datetime('now'), datetime('now'))",
        [],
    )
    .expect("seed shift");
    conn.execute(
        "INSERT INTO z_reports (
                id, shift_id, branch_id, terminal_id, report_date, generated_at,
                sync_state, sync_retry_count, created_at, updated_at
             )
             VALUES ('z-local-1', 'shift-z', 'branch-1', 'term-1', '2026-04-27',
                datetime('now'), 'syncing', 2, datetime('now'), datetime('now'))",
        [],
    )
    .expect("seed z report");

    let item = queue_item(
        "z_reports",
        "INSERT",
        "z-local-1",
        json!({ "id": "z-local-1" }),
    );
    apply_success(&conn, &item, Some(&json!({ "success": true }))).expect("apply z-report success");

    let (sync_state, retry_count, last_error): (String, i64, Option<String>) = conn
        .query_row(
            "SELECT sync_state, sync_retry_count, sync_last_error
                 FROM z_reports
                 WHERE id = 'z-local-1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("load z report");

    assert_eq!(sync_state, "applied");
    assert_eq!(retry_count, 0);
    assert!(last_error.is_none());
}

#[test]
fn resolve_financial_endpoints_use_live_pos_routes() {
    let mut payment_item = queue_item(
        "payments",
        "INSERT",
        "payment-1",
        serde_json::json!({ "paymentId": "payment-1" }),
    );
    payment_item.module_type = "financial".to_string();

    let mut adjustment_item = queue_item(
        "payment_adjustments",
        "INSERT",
        "adj-1",
        serde_json::json!({ "adjustmentId": "adj-1" }),
    );
    adjustment_item.module_type = "financial".to_string();

    let mut driver_item = queue_item(
        "driver_earnings",
        "INSERT",
        "earning-1",
        serde_json::json!({ "id": "earning-1" }),
    );
    driver_item.module_type = "financial".to_string();

    assert_eq!(resolve_endpoint(&payment_item), "/api/pos/payments");
    assert_eq!(
        resolve_endpoint(&adjustment_item),
        "/api/pos/payments/adjustments/sync"
    );
    assert_eq!(resolve_endpoint(&driver_item), "/api/pos/financial/sync");
}

#[test]
fn operating_currency_outbox_replays_original_and_preserves_legacy_absence() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    for currency in [Some("CHF"), None] {
        let mut payload =
            json!({"shiftId":"currency-shift","branchId":TEST_BRANCH_ID,"roleType":"cashier"});
        if let Some(code) = currency {
            payload["currency"] = json!(code);
        }
        let item = queue_item("staff_shifts", "INSERT", "currency-shift", payload.clone());
        let RequestPreparation::Ready(spec) =
            prepare_shift_request(&conn, &item, &payload, TEST_TERMINAL_ID).unwrap()
        else {
            panic!("expected ready")
        };
        let body: Value = serde_json::from_str(spec.body.as_deref().unwrap()).unwrap();
        assert_eq!(
            body["events"][0]["data"]
                .get("currency")
                .and_then(Value::as_str),
            currency
        );
        let item = queue_item(
            "shift_expenses",
            "INSERT",
            "currency-expense",
            payload.clone(),
        );
        let RequestPreparation::Ready(spec) =
            prepare_financial_request(&conn, &item, &payload, TEST_TERMINAL_ID).unwrap()
        else {
            panic!("expected ready")
        };
        let body: Value = serde_json::from_str(spec.body.as_deref().unwrap()).unwrap();
        assert_eq!(
            body["items"][0]["payload"]
                .get("currency")
                .and_then(Value::as_str),
            currency
        );
    }
}

#[test]
fn wt_payment_sync_preserves_the_waiter_receipt_stamp() {
    let raw: Value = serde_json::from_str(include_str!(
        "../../../../shared/pos/waiter-tips/__fixtures__/waiter-tips-wire.json"
    ))
    .unwrap();
    let mut payload = raw["receiptStamp"]["valid"][0].clone();
    payload["metadata"] = json!({"receipt_note": "keep this"});
    let metadata = merge_recorded_payment_metadata(&payload, json!({}));
    for (key, expected) in raw["receiptStamp"]["valid"][0].as_object().unwrap() {
        assert_eq!(metadata[key], *expected);
    }
    assert_eq!(metadata["receipt_note"], "keep this");
}

#[test]
fn prepare_shift_request_wraps_staff_shift_payload_for_admin_sync_endpoint() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    let mut item = queue_item(
        "staff_shifts",
        "INSERT",
        "shift-1",
        json!({
            "shiftId": "shift-1",
            "staffId": "staff-1",
            "branchId": TEST_BRANCH_ID,
            "terminalId": TEST_TERMINAL_ID,
            "roleType": "driver",
            "openingCash": 100.0,
            "checkInTime": "2026-04-27T16:01:35Z"
        }),
    );
    item.module_type = "shifts".to_string();

    let prepared = prepare_request(&conn, &item).expect("prepare shift request");
    let RequestPreparation::Ready(spec) = prepared else {
        panic!("shift request should be ready");
    };
    assert_eq!(spec.endpoint, "/api/pos/shifts/sync");
    assert_eq!(spec.method, Method::POST);

    let body: Value = serde_json::from_str(spec.body.as_deref().expect("body")).expect("json body");
    assert_eq!(body["terminal_id"], TEST_TERMINAL_ID);
    assert_eq!(body["branch_id"], TEST_BRANCH_ID);
    assert_eq!(body["events"][0]["event_type"], "shift_open");
    assert_eq!(body["events"][0]["shift_id"], "shift-1");
    assert_eq!(body["events"][0]["data"]["roleType"], "driver");
    assert_eq!(body["events"][0]["data"]["efoodDayStartEligible"], false);
    assert!(
        body["events"][0]["idempotency_key"]
            .as_str()
            .unwrap_or_default()
            .ends_with(":insert"),
        "idempotency key should be operation-specific: {body}"
    );
}

#[test]
fn prepare_shift_request_classifies_close_and_transfer_updates() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    let mut close_item = queue_item(
        "staff_shifts",
        "UPDATE",
        "shift-close",
        json!({
            "shiftId": "shift-close",
            "branchId": TEST_BRANCH_ID,
            "terminalId": TEST_TERMINAL_ID,
            "checkOutTime": "2026-04-27T18:01:35Z"
        }),
    );
    close_item.module_type = "shifts".to_string();
    let close_body: Value = match prepare_request(&conn, &close_item).expect("prepare close") {
        RequestPreparation::Ready(spec) => {
            serde_json::from_str(spec.body.as_deref().expect("close body")).unwrap()
        }
        other => panic!("unexpected close prep: {other:?}"),
    };
    assert_eq!(close_body["events"][0]["event_type"], "shift_close");

    let mut transfer_item = queue_item(
        "staff_shifts",
        "UPDATE",
        "shift-transfer",
        json!({
            "shiftId": "shift-transfer",
            "branchId": TEST_BRANCH_ID,
            "terminalId": TEST_TERMINAL_ID,
            "isTransferPending": true
        }),
    );
    transfer_item.module_type = "shifts".to_string();
    let transfer_body: Value =
        match prepare_request(&conn, &transfer_item).expect("prepare transfer") {
            RequestPreparation::Ready(spec) => {
                serde_json::from_str(spec.body.as_deref().expect("transfer body")).unwrap()
            }
            other => panic!("unexpected transfer prep: {other:?}"),
        };
    assert_eq!(transfer_body["events"][0]["event_type"], "shift_transfer");
}

fn seed_workflow_table_payment(conn: &Connection) -> String {
    seed_terminal_context(conn);
    conn.execute_batch("INSERT INTO orders (id, supabase_id, items, total_amount, status, sync_status, table_number, created_at, updated_at)
            VALUES ('workflow-order', 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa', '[{\"id\":\"line\",\"quantity\":3}]', 30, 'pending', 'synced', 'T01', datetime('now'), datetime('now'));
            INSERT INTO order_payments (id, order_id, method, amount, amount_cents, currency, status, sync_status, sync_state, table_session_id, created_at, updated_at)
            VALUES ('workflow-payment', 'workflow-order', 'cash', 10, 1000, 'EUR', 'completed', 'pending', 'syncing', '11111111-1111-4111-8111-111111111111', datetime('now'), datetime('now'));"
        ).expect("seed workflow payment");
    enqueue_test_item(
        conn,
        "payments",
        "INSERT",
        "workflow-payment",
        json!({
            "paymentId": "workflow-payment", "orderId": "workflow-order", "amount": 10,
            "method": "cash", "tableSessionId": "11111111-1111-4111-8111-111111111111"
        }),
    )
}

#[test]
fn table_snapshot_moves_identity_without_replacing_full_order_and_fences_merged_payment() {
    let conn = test_connection();
    let queue_id = seed_workflow_table_payment(&conn);
    conn.execute(
        "UPDATE parity_sync_queue SET status = 'processing', claim_generation = 7 WHERE id = ?1",
        [&queue_id],
    )
    .unwrap();
    let owner = "22222222-2222-4222-8222-222222222222";
    let mut snapshot = json!({"session": {
        "id": "33333333-3333-4333-8333-333333333333", "primary_table_id": "TB01",
        "order": {"id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa", "table_session_id": owner,
            "table_id": "table-T02", "table_display_number": "T02", "total_amount": 10,
            "order_items": [{"id": "line", "quantity": 1}]}
    }});
    apply_table_session_snapshot(&conn, &snapshot).unwrap();
    let stored: (String, String, f64, String) = conn.query_row("SELECT table_session_id, table_number, total_amount, items FROM orders WHERE id = 'workflow-order'", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))).unwrap();
    assert_eq!(
        (&stored.0, stored.1.as_str(), stored.2),
        (&owner.to_string(), "T02", 30.0)
    );
    assert_eq!(
        serde_json::from_str::<Value>(&stored.3).unwrap()[0]["quantity"],
        3
    );
    snapshot["session"]["id"] = json!(owner);
    snapshot["session"]["metadata"] =
        json!({"merged_session_ids": ["11111111-1111-4111-8111-111111111111"]});
    apply_table_session_snapshot(&conn, &snapshot).unwrap();
    let (status, generation, raw): (String, i64, String) = conn
        .query_row(
            "SELECT status, claim_generation, data FROM parity_sync_queue WHERE id = ?1",
            [&queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!((status.as_str(), generation), ("pending", 8));
    let body: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(body["tableSessionId"], owner);
    assert_eq!(body["table_session_id"], owner);
    assert_eq!(
        conn.query_row(
            "SELECT table_session_id FROM order_payments WHERE id = 'workflow-payment'",
            [],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        owner
    );
    mark_success(&conn, &queue_id, 7).unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE id = ?1",
            [&queue_id],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
}

#[test]
fn table_snapshot_does_not_mutate_protected_repair_order_or_payment() {
    let conn = test_connection();
    let queue_id = seed_workflow_table_payment(&conn);
    conn.execute(
        "UPDATE orders SET order_context = 'repair_settlement' WHERE id = 'workflow-order'",
        [],
    )
    .unwrap();
    let prior = full_queue_row_fingerprint(&conn, &queue_id);
    let owner = "22222222-2222-4222-8222-222222222222";
    let result = apply_table_session_snapshot(&conn, &json!({"session": {
            "id": owner, "metadata": {"merged_session_ids": ["11111111-1111-4111-8111-111111111111"]},
            "order": {"id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa", "table_session_id": owner}
        }})).unwrap();
    assert_eq!(result["applied"], false);
    assert_eq!(full_queue_row_fingerprint(&conn, &queue_id), prior);
    assert!(conn
        .query_row(
            "SELECT table_session_id FROM orders WHERE id = 'workflow-order'",
            [],
            |row| row.get::<_, Option<String>>(0)
        )
        .unwrap()
        .is_none());
    assert_eq!(
        conn.query_row(
            "SELECT table_session_id FROM order_payments WHERE id = 'workflow-payment'",
            [],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        "11111111-1111-4111-8111-111111111111"
    );
}

#[test]
fn table_snapshot_canonicalizes_offline_payment_session_alias() {
    let conn = test_connection();
    let queue_id = seed_workflow_table_payment(&conn);
    let alias = "local-table-session:workflow-order";
    conn.execute(
        "UPDATE orders SET table_session_id = ?1 WHERE id = 'workflow-order'",
        [alias],
    )
    .unwrap();
    conn.execute(
        "UPDATE order_payments SET table_session_id = ?1 WHERE id = 'workflow-payment'",
        [alias],
    )
    .unwrap();
    conn.execute(
        "UPDATE parity_sync_queue SET data = json_set(data, '$.tableSessionId', ?1) WHERE id = ?2",
        params![alias, queue_id],
    )
    .unwrap();
    let owner = "22222222-2222-4222-8222-222222222222";
    apply_table_session_snapshot(&conn, &json!({"session": {
            "id": owner, "order": {"id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa", "table_session_id": owner}
        }})).unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT table_session_id FROM order_payments WHERE id = 'workflow-payment'",
            [],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        owner
    );
    let raw: String = conn
        .query_row(
            "SELECT data FROM parity_sync_queue WHERE id = ?1",
            [&queue_id],
            |row| row.get(0),
        )
        .unwrap();
    let payload: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(payload["tableSessionId"], owner);
    assert_eq!(payload["table_session_id"], owner);
}

#[test]
fn payment_queue_mirror_tracks_backoff_parent_wait_terminal_and_retry() {
    let conn = test_connection();
    let queue_id = seed_workflow_table_payment(&conn);
    conn.execute(
        "UPDATE parity_sync_queue SET status = 'processing', claim_generation = 7 WHERE id = ?1",
        [&queue_id],
    )
    .unwrap();
    mark_failure(&conn, &queue_id, "HTTP_503_SERVER_ERROR", 7).unwrap();
    let read = || {
        conn.query_row("SELECT sync_state, sync_retry_count, sync_last_error, sync_next_retry_at FROM order_payments WHERE id = 'workflow-payment'", [], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, Option<String>>(2)?, row.get::<_, Option<String>>(3)?))).unwrap()
    };
    assert_eq!(read().0, "pending");
    assert_eq!(read().1, 1);
    assert!(read().3.is_some());
    mark_deferred(&conn, &queue_id, "Waiting for parent order sync", 7).unwrap();
    assert_eq!(read().0, "waiting_parent");
    conn.execute("UPDATE parity_sync_queue SET status = 'failed', error_message = 'HTTP_422_CLIENT_ERROR' WHERE id = ?1", [&queue_id]).unwrap();
    reconcile_payment_queue_mirrors(&conn, None).unwrap();
    assert_eq!(read().0, "failed");
    assert_eq!(read().2.as_deref(), Some("HTTP_422_CLIENT_ERROR"));
    assert!(read().3.is_none());
    assert!(conn
        .query_row(
            "SELECT next_retry_at FROM parity_sync_queue WHERE id = ?1",
            [&queue_id],
            |row| row.get::<_, Option<String>>(0)
        )
        .unwrap()
        .is_none());
    conn.execute("UPDATE parity_sync_queue SET status = 'pending', attempts = 0, error_message = NULL WHERE id = ?1", [&queue_id]).unwrap();
    reconcile_payment_queue_mirrors(&conn, Some(&queue_id)).unwrap();
    assert_eq!(read(), ("pending".to_string(), 0, None, None));
}

#[test]
fn crash_retry_transient_outage_beyond_ten_preserves_original_payment_and_event() {
    let conn = test_connection();
    let id = seed_workflow_table_payment(&conn);
    // It is a payment's row: the monetary class (Ω9 rules below).
    conn.execute(
        "UPDATE parity_sync_queue SET module_type = 'payment' WHERE id = ?1",
        [&id],
    )
    .unwrap();
    let original: String = conn
        .query_row(
            "SELECT data FROM parity_sync_queue WHERE id=?1",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    for code in [
        "NETWORK_ERROR",
        "HTTP_503_SERVER_ERROR",
        "HTTP_504_SERVER_ERROR",
    ] {
        conn.execute("UPDATE parity_sync_queue SET status='processing',attempts=10,claim_generation=7 WHERE id=?1",[&id]).unwrap();
        let outcome = mark_failure(&conn, &id, code, 7).unwrap();
        assert!(outcome.applied);
        assert!(!outcome.transitioned_to_dead_letter);
        let row: (String, i64, String, Option<String>) = conn
            .query_row(
                "SELECT status,attempts,data,next_retry_at FROM parity_sync_queue WHERE id=?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(row.0, "pending");
        assert_eq!(row.1, 11);
        assert_eq!(row.2, original);
        assert!(row.3.is_some());
    }

    // Offline week Ω9 (22/10/2026): a 500 on money no longer dead-letters
    // after ten tries. It keeps retrying with backoff for 24 h from its
    // first 500, the payment and its event untouched.
    conn.execute("UPDATE parity_sync_queue SET status='processing',attempts=10,claim_generation=7 WHERE id=?1",[&id]).unwrap();
    let within = mark_failure(&conn, &id, "HTTP_500_SERVER_ERROR", 7).unwrap();
    assert!(within.applied);
    assert!(!within.transitioned_to_dead_letter);
    assert!(within.monetary_notice.is_none());
    let (status, attempts, data, stored): (String, i64, String, String) = conn
        .query_row(
            "SELECT status,attempts,data,error_message FROM parity_sync_queue WHERE id=?1",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!((status.as_str(), attempts), ("pending", 11));
    assert_eq!(data, original);
    let first_500 = monetary_500_since(&stored).expect("the first 500 is stamped");
    assert!(Utc::now().signed_duration_since(first_500) < ChronoDuration::minutes(1));

    // A later 500 keeps the first one's time: the window does not slide.
    conn.execute("UPDATE parity_sync_queue SET status='processing',attempts=30,claim_generation=7 WHERE id=?1",[&id]).unwrap();
    assert!(
        !mark_failure(&conn, &id, "HTTP_500_SERVER_ERROR", 7)
            .unwrap()
            .transitioned_to_dead_letter
    );
    let restamped: String = conn
        .query_row(
            "SELECT error_message FROM parity_sync_queue WHERE id=?1",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(restamped, stored);

    // 24 h after its first 500 it dead-letters as before, with the notice.
    let day_ago = (Utc::now() - ChronoDuration::hours(25)).format(MONETARY_500_SINCE_FORMAT);
    conn.execute(
            "UPDATE parity_sync_queue SET status='processing',attempts=40,claim_generation=7,error_message=?2 WHERE id=?1",
            params![id, format!("{HTTP_500_SERVER_ERROR}{MONETARY_500_SINCE_MARKER}{day_ago}")],
        )
        .unwrap();
    let expired = mark_failure(&conn, &id, "HTTP_500_SERVER_ERROR", 7).unwrap();
    assert!(expired.transitioned_to_dead_letter);
    assert_eq!(
        expired.monetary_notice,
        Some(MonetaryDeadLetter {
            category: MonetaryDeadLetterCategory::Payment
        })
    );
    let (status, stored, data): (String, String, String) = conn
        .query_row(
            "SELECT status,error_message,data FROM parity_sync_queue WHERE id=?1",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (status.as_str(), stored.as_str()),
        ("failed", "HTTP_500_SERVER_ERROR")
    );
    assert_eq!(data, original);

    // A row outside the monetary class is unchanged: dead at ten tries.
    let customer = enqueue_test_item(
        &conn,
        "customers",
        "UPDATE",
        "customer-500",
        json!({"id": "customer-500", "name": "Ten tries"}),
    );
    conn.execute("UPDATE parity_sync_queue SET status='processing',attempts=10,claim_generation=7 WHERE id=?1",[&customer]).unwrap();
    assert!(
        mark_failure(&conn, &customer, "HTTP_500_SERVER_ERROR", 7)
            .unwrap()
            .transitioned_to_dead_letter
    );
}

#[test]
fn crash_retry_prior_exhausted_transport_survives_restart_and_keeps_scope_and_cooldown() {
    let disk = crate::tests::harness::TestDb::open();
    let id;
    let original;
    {
        let conn = disk.state.conn.lock().unwrap();
        db::set_setting(&conn, "terminal", "__ignore_keyring", "1").unwrap();
        db::set_setting(&conn, "terminal", "organization_id", "org-1").unwrap();
        id = seed_workflow_table_payment(&conn);
        original = conn
            .query_row(
                "SELECT data FROM parity_sync_queue WHERE id=?1",
                [&id],
                |r| r.get::<_, String>(0),
            )
            .unwrap();
        conn.execute("UPDATE parity_sync_queue SET status='failed',attempts=10,error_message='NETWORK_ERROR',next_retry_at=NULL WHERE id=?1",[&id]).unwrap();
        let other = enqueue_test_item(
            &conn,
            "customers",
            "UPDATE",
            "other-org",
            json!({"id":"other-org"}),
        );
        conn.execute("UPDATE parity_sync_queue SET organization_id='other-org',status='failed',attempts=10,error_message='NETWORK_ERROR' WHERE id=?1",[other]).unwrap();
        let permanent = enqueue_test_item(
            &conn,
            "customers",
            "UPDATE",
            "permanent",
            json!({"id":"permanent"}),
        );
        conn.execute("UPDATE parity_sync_queue SET status='failed',attempts=10,error_message='HTTP_500_SERVER_ERROR' WHERE id=?1",[permanent]).unwrap();
    }
    let disk = disk.restart();
    {
        let conn = disk.state.conn.lock().unwrap();
        let before_resume = Utc::now();
        resume_exhausted_transport_items(&conn).unwrap();
        let after_resume = Utc::now();
        let row: (String, i64, String, String) = conn
            .query_row(
                "SELECT status,attempts,data,next_retry_at FROM parity_sync_queue WHERE id=?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            (row.0.as_str(), row.1, row.2.as_str()),
            ("pending", 10, original.as_str())
        );
        let scheduled = chrono::DateTime::parse_from_rfc3339(&row.3)
            .unwrap()
            .with_timezone(&Utc);
        // The owner doubles its minimum 30s delay, then adds <1s jitter.
        // Compare against the scheduling window, preserving the complete
        // 60s cooldown even when reading/asserting the row takes longer.
        assert!(scheduled >= before_resume + ChronoDuration::seconds(60));
        assert!(scheduled <= after_resume + ChronoDuration::milliseconds(60_999));
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM parity_sync_queue WHERE status='failed'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            2
        );
        let audit: String = conn
            .query_row(
                "SELECT before_json FROM sync_retry_schedule_audit_v1 WHERE queue_id=?1",
                [&id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&audit).unwrap()["status"],
            json!("failed")
        );
        assert_eq!(
            conn.query_row(
                "SELECT sync_state FROM order_payments WHERE id='workflow-payment'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "pending"
        );
    }
    let disk = disk.restart();
    let conn = disk.state.conn.lock().unwrap();
    let before: String = conn
        .query_row(
            "SELECT next_retry_at FROM parity_sync_queue WHERE id=?1",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    resume_exhausted_transport_items(&conn).unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT next_retry_at FROM parity_sync_queue WHERE id=?1",
            [&id],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        before
    );
}

#[tokio::test]
#[serial_test::serial]
async fn payment_422_is_terminal_in_queue_and_payment_mirror() {
    let conn = test_connection();
    let queue_id = seed_workflow_table_payment(&conn);
    let conn = std::sync::Arc::new(std::sync::Mutex::new(conn));
    let (base_url, _requests, server) = spawn_mock_http_server(vec![MockResponse::json(
        422,
        r#"{"error":"Payment validation rejected"}"#,
    )])
    .await;
    let result = process_queue(&conn, &base_url, "api-key").await.unwrap();
    server.await.unwrap();
    assert_eq!(result.failed, 1);
    let db = conn.lock().unwrap();
    assert_eq!(
        db.query_row(
            "SELECT status, next_retry_at FROM parity_sync_queue WHERE id = ?1",
            [&queue_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        )
        .unwrap(),
        ("failed".to_string(), None)
    );
    assert_eq!(db.query_row("SELECT sync_state, sync_last_error, sync_next_retry_at FROM order_payments WHERE id = 'workflow-payment'", [], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?))).unwrap(), ("failed".to_string(), "HTTP_422_CLIENT_ERROR".to_string(), None));
}

#[test]
fn salon_staff_shift_dispatch_preserves_stable_identity_and_delete_body() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let id = "44444444-4444-4444-8444-444444444444";
    for (operation, method) in [
        ("INSERT", Method::POST),
        ("UPDATE", Method::PATCH),
        ("DELETE", Method::DELETE),
    ] {
        let payload = if operation == "DELETE" {
            json!({"shift_id": id})
        } else {
            json!({"id": id, "shift_id": id, "staff_id": "staff-1", "start_time": "2026-09-08T10:00:00Z"})
        };
        let item = queue_item("salon_staff_shifts", operation, id, payload.clone());
        let RequestPreparation::Ready(request) = prepare_request(&conn, &item).unwrap() else {
            panic!("staff schedule request not ready");
        };
        assert_eq!(request.endpoint, "/api/pos/staff-schedule");
        assert_eq!(request.method, method);
        assert_eq!(
            serde_json::from_str::<Value>(request.body.as_ref().unwrap()).unwrap(),
            payload
        );
    }
}

#[test]
fn menu_combo_availability_toggles_use_the_pos_sync_route() {
    let combo_item = queue_item(
        "menu_combos",
        "UPDATE",
        "combo-1",
        serde_json::json!({ "is_active": false }),
    );
    assert_eq!(
        resolve_special_entity_endpoint(&combo_item).as_deref(),
        Some("/api/pos/sync/menu_combos/combo-1")
    );
}

#[test]
fn resolve_special_entity_endpoints_use_live_routes() {
    let inventory_item = queue_item(
        "inventory_adjustments",
        "INSERT",
        "prod-1",
        serde_json::json!({ "product_id": "prod-1", "adjustment": 5 }),
    );
    let coupon_insert = queue_item(
        "coupons",
        "INSERT",
        "coupon-1",
        serde_json::json!({ "id": "coupon-1", "code": "SAVE10" }),
    );
    let coupon_update = queue_item(
        "coupons",
        "UPDATE",
        "coupon-1",
        serde_json::json!({ "id": "coupon-1", "is_active": false }),
    );
    let reservation_item = queue_item(
        "reservations",
        "UPDATE",
        "reservation-1",
        serde_json::json!({ "status": "confirmed" }),
    );
    let appointment_item = queue_item(
        "appointments",
        "UPDATE",
        "appointment-1",
        serde_json::json!({ "status": "completed" }),
    );
    let staff_shift_item = queue_item(
        "salon_staff_shifts",
        "INSERT",
        "shift-1",
        serde_json::json!({ "staff_id": "staff-1" }),
    );
    let drive_thru_item = queue_item(
        "drive_thru_orders",
        "UPDATE",
        "dto-1",
        serde_json::json!({ "status": "serving" }),
    );
    let room_item = queue_item(
        "rooms",
        "UPDATE",
        "room-101",
        serde_json::json!({ "status": "occupied" }),
    );
    let room_checkin_item = queue_item(
        "room_checkins",
        "INSERT",
        "5e0e7c6a-9f1d-4d5c-8a3b-2f4f6f8d9a1b",
        serde_json::json!({
            "room_id": "room-101",
            "guest_name": "Maria Papadopoulou",
            "client_request_id": "5e0e7c6a-9f1d-4d5c-8a3b-2f4f6f8d9a1b"
        }),
    );
    let product_item = queue_item(
        "products",
        "UPDATE",
        "product-1",
        serde_json::json!({ "quantity": 9 }),
    );
    let restaurant_table_item = queue_item(
        "restaurant_tables",
        "UPDATE",
        "table-1",
        serde_json::json!({ "status": "occupied" }),
    );

    assert_eq!(resolve_endpoint(&inventory_item), "/api/pos/inventory");
    assert_eq!(resolve_endpoint(&coupon_insert), "/api/pos/coupons");
    assert_eq!(
        resolve_endpoint(&coupon_update),
        "/api/pos/coupons/coupon-1"
    );
    assert_eq!(
        resolve_endpoint(&reservation_item),
        "/api/pos/reservations/reservation-1"
    );
    assert_eq!(
        resolve_endpoint(&appointment_item),
        "/api/pos/appointments/appointment-1/status"
    );
    assert_eq!(
        resolve_endpoint(&staff_shift_item),
        "/api/pos/staff-schedule"
    );
    assert_eq!(resolve_endpoint(&drive_thru_item), "/api/pos/drive-through");
    assert_eq!(resolve_endpoint(&room_item), "/api/pos/rooms/room-101");
    assert_eq!(
        resolve_endpoint(&room_checkin_item),
        "/api/pos/rooms/room-101/checkin",
        "room check-ins must target the payload's room, not the record_id replay key"
    );
    assert_eq!(
        resolve_endpoint(&product_item),
        "/api/pos/products/product-1"
    );
    assert_eq!(
        resolve_endpoint(&restaurant_table_item),
        "/api/pos/tables/table-1"
    );
}

#[test]
fn prepare_order_request_normalizes_legacy_insert_payloads() {
    let conn = test_connection();
    let item = queue_item(
        "orders",
        "INSERT",
        "order-legacy-1",
        json!({
            "clientOrderId": "client-order-1",
            "branchId": TEST_BRANCH_ID,
            "orderType": "pickup",
            "paymentData": {
                "method": "wallet"
            },
            "paymentStatus": "paid",
            "total": 15.75,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "quantity": 2,
                "price": 7.5,
                "name": "Club Sandwich",
                "notes": "No onions",
                "customizations": [
                    {
                        "customizationId": "extra-cheese",
                        "name": "Extra Cheese"
                    }
                ]
            }]
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };

    assert_eq!(request.endpoint, "/api/pos/orders");
    assert_eq!(request.method, Method::POST);
    assert_eq!(request.terminal_id, TEST_TERMINAL_ID);

    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    assert_eq!(
        body.get("client_order_id").and_then(Value::as_str),
        Some("client-order-1")
    );
    assert_eq!(
        body.get("branch_id").and_then(Value::as_str),
        Some(TEST_BRANCH_ID)
    );
    assert_eq!(
        body.get("order_type").and_then(Value::as_str),
        Some("pickup")
    );
    assert_eq!(
        body.get("payment_method").and_then(Value::as_str),
        Some("digital_wallet")
    );
    // No payment row on this terminal backs the legacy `paid`: the create
    // names no money (founder's rule, 30/09/2026).
    assert_eq!(
        body.get("payment_status").and_then(Value::as_str),
        Some("pending")
    );
    assert_eq!(
        body.get("total_amount").and_then(Value::as_f64),
        Some(15.75)
    );

    let items = body
        .get("items")
        .and_then(Value::as_array)
        .expect("items array");
    assert_eq!(items.len(), 1);
    assert_eq!(
        items[0].get("menu_item_id").and_then(Value::as_str),
        Some(TEST_MENU_ITEM_ID)
    );
    assert_eq!(items[0].get("quantity").and_then(Value::as_i64), Some(2));
    assert_eq!(
        items[0].get("unit_price").and_then(Value::as_f64),
        Some(7.5)
    );
    assert_eq!(
        items[0].get("total_price").and_then(Value::as_f64),
        Some(15.0)
    );
    let customizations = items[0]
        .get("customizations")
        .and_then(Value::as_object)
        .expect("customizations object");
    assert_eq!(
        customizations.get("extra-cheese"),
        Some(&json!({
            "customizationId": "extra-cheese",
            "name": "Extra Cheese"
        }))
    );
}

#[test]
fn prepare_order_request_recovers_missing_order_tip_from_completed_payment() {
    let conn = test_connection();
    conn.execute(
            "INSERT INTO orders (
                id, items, total_amount, total_amount_cents, subtotal, subtotal_cents,
                tip_amount, tip_amount_cents, status, order_type, payment_status,
                sync_status, branch_id, created_at, updated_at
             ) VALUES (
                'order-missing-tip',
                '[{\"menu_item_id\":\"00000000-0000-0000-0000-000000000001\",\"name\":\"Crepe\",\"quantity\":1,\"unit_price\":11.5,\"total_price\":11.5}]',
                12.0, 1200, 11.5, 1150,
                0.0, 0, 'pending', 'delivery', 'paid',
                'pending', ?1, datetime('now'), datetime('now')
             )",
            params![TEST_BRANCH_ID],
        )
        .expect("seed tipped order whose order payload lost the tip");
    conn.execute(
        "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                tip_amount, tip_amount_cents, sync_status, sync_state,
                created_at, updated_at
             ) VALUES (
                'payment-missing-order-tip', 'order-missing-tip', 'card',
                12.0, 1200, 'EUR', 'completed',
                0.5, 50, 'pending', 'waiting_parent',
                datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed completed payment with durable tip");

    let item = queue_item(
        "orders",
        "INSERT",
        "order-missing-tip",
        json!({
            "branchId": TEST_BRANCH_ID,
            "orderType": "delivery",
            "paymentMethod": "card",
            "paymentStatus": "paid",
            "totalAmount": 12.0,
            "subtotal": 11.5,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "quantity": 1,
                "price": 11.5,
                "name": "Crepe"
            }]
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare repaired tipped order request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };
    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");

    assert_eq!(body.get("tip_amount").and_then(Value::as_f64), Some(0.5));
    assert_eq!(
        body.get("tip_amount_cents").and_then(Value::as_i64),
        Some(50)
    );
    assert_eq!(
        body.get("total_amount_cents").and_then(Value::as_i64),
        Some(1200)
    );
    let repaired_tip_cents: i64 = conn
        .query_row(
            "SELECT tip_amount_cents FROM orders WHERE id = 'order-missing-tip'",
            [],
            |row| row.get(0),
        )
        .expect("read repaired local order tip");
    assert_eq!(repaired_tip_cents, 50);
}

#[test]
fn prepare_order_request_recovers_a_total_only_tip_with_the_canonical_vat_stored() {
    // 07/10/2026: every order stores its real VAT. Prices include it, so
    // the tip inference never adds the stored VAT on top of the subtotal;
    // adding it made the expected tip negative and dropped the tip.
    let conn = test_connection();
    conn.execute(
            "INSERT INTO orders (
                id, items, total_amount, total_amount_cents, subtotal, subtotal_cents,
                tax_amount, tax_amount_cents, tip_amount, tip_amount_cents, status,
                order_type, payment_status, sync_status, branch_id, created_at, updated_at
             ) VALUES (
                'order-vat-tip',
                '[{\"menu_item_id\":\"00000000-0000-0000-0000-000000000001\",\"name\":\"Crepe\",\"quantity\":1,\"unit_price\":11.5,\"total_price\":11.5}]',
                12.0, 1200, 11.5, 1150, 2.23, 223, 0.0, 0, 'pending', 'delivery', 'paid',
                'pending', ?1, datetime('now'), datetime('now')
             )",
            params![TEST_BRANCH_ID],
        )
        .expect("seed order storing its canonical VAT");
    conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                tip_amount, tip_amount_cents, sync_status, sync_state, created_at, updated_at
             ) VALUES ('payment-vat-tip', 'order-vat-tip', 'card', 12.0, 1200, 'EUR',
                'completed', 0.5, 50, 'pending', 'waiting_parent', datetime('now'), datetime('now'))",
            [],
        )
        .expect("seed tipped payment");
    let item = queue_item(
        "orders",
        "INSERT",
        "order-vat-tip",
        json!({
            "branchId": TEST_BRANCH_ID, "orderType": "delivery", "paymentMethod": "card",
            "paymentStatus": "paid", "totalAmount": 12.0, "subtotal": 11.5,
            "items": [{"menuItemId": TEST_MENU_ITEM_ID, "quantity": 1, "price": 11.5, "name": "Crepe"}]
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).unwrap();
    let body = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID).unwrap() {
        RequestPreparation::Ready(spec) => {
            serde_json::from_str::<Value>(spec.body.as_deref().unwrap()).unwrap()
        }
        other => panic!("expected ready request, got {other:?}"),
    };
    assert_eq!(body["tip_amount_cents"], 50);
    assert_eq!(body["total_amount_cents"], 1200);
    assert_eq!(body["subtotal_cents"], 1150);
    assert_eq!(body["tax_amount_cents"], 223);
}

#[test]
fn order_line_replay_preserves_vertical_and_fiscal_fields() {
    let conn = test_connection();
    let cases = [
        json!({"name":"Weighed retail", "menu_item_id":TEST_MENU_ITEM_ID,
                "retail_product_id":TEST_MENU_ITEM_ID, "quantity":0.35,
                "unit_price":12.0, "total_price":4.2}),
        json!({"name":"Reduced VAT", "menu_item_id":TEST_MENU_ITEM_ID, "quantity":1,
                "unit_price":11.3, "total_price":11.3, "vat_category_code":"gr_reduced_13",
                "price_includes_vat":false, "tax_exemption_reason":"recorded reason",
                "fiscal_document_profile":"recorded profile"}),
        json!({"name":"Variant", "menu_item_id":TEST_MENU_ITEM_ID, "quantity":1,
                "unit_price":12.0, "total_price":12.0, "retail_product_id":TEST_MENU_ITEM_ID,
                "retail_variant_id":"33333333-3333-4333-8333-333333333333",
                "appointment_id":null, "is_manual":false}),
        json!({"name":"Service", "quantity":1, "unit_price":30.0, "total_price":30.0,
                "service_id":"44444444-4444-4444-8444-444444444444",
                "appointment_id":"55555555-5555-4555-8555-555555555555", "staff_id":"66666666-6666-4666-8666-666666666666"}),
        json!({"name":"Manual deposit", "quantity":1, "unit_price":5.0,
                "total_price":5.0, "is_manual":true, "line_role":"deposit"}),
    ];
    for original in cases {
        // Exercise both aliases through INSERT, legacy PATCH and the atomic editor.
        for camel_case in [false, true] {
            let mut source = original.clone();
            if original["name"] == "Weighed retail" {
                source["quantity"] = json!(0.3504);
            }
            if camel_case {
                let object = source.as_object_mut().unwrap();
                for (snake, camel) in [
                    ("retail_product_id", "retailProductId"),
                    ("retail_variant_id", "retailVariantId"),
                    ("service_id", "serviceId"),
                    ("appointment_id", "appointmentId"),
                    ("staff_id", "staffId"),
                    ("line_role", "lineRole"),
                    ("is_manual", "isManual"),
                    ("vat_class", "vatClass"),
                    ("vat_category_code", "vatCategoryCode"),
                    ("price_includes_vat", "priceIncludesVat"),
                    ("tax_exemption_reason", "taxExemptionReason"),
                    ("fiscal_document_profile", "fiscalDocumentProfile"),
                ] {
                    if let Some(value) = object.remove(snake) {
                        object.insert(camel.to_string(), value);
                    }
                }
            }
            let items = json!([source]);
            let payload = json!({"branch_id":TEST_BRANCH_ID, "order_type":"pickup",
                    "items":items, "total_amount":original["total_price"]});
            let insert = build_order_insert_body(&conn, "vertical-replay", &payload).unwrap();
            let update = normalize_order_update_items_for_request(&items, None, None)
                .expect("explicit vertical/manual identities must survive updates");
            let edit_payload = json!({"client_event_id":"vertical-edit", "expected_version":1,
                    "status":"pending", "items":items});
            conn.execute(
                "INSERT OR IGNORE INTO orders (id, supabase_id, items, total_amount, status)
                    VALUES ('vertical-replay', 'remote-vertical-replay', '[]', 0, 'pending')",
                [],
            )
            .unwrap();
            let queue = queue_item("orders", "UPDATE", "vertical-replay", edit_payload.clone());
            let edit = match prepare_order_request(&conn, &queue, &edit_payload, TEST_TERMINAL_ID)
                .unwrap()
            {
                RequestPreparation::Ready(spec) => {
                    serde_json::from_str::<Value>(spec.body.as_deref().unwrap()).unwrap()
                }
                other => panic!("expected identified edit: {other:?}"),
            };
            for line in [&insert["items"][0], &update[0], &edit["items"][0]] {
                for (key, expected) in original.as_object().unwrap() {
                    assert_eq!(&line[key], expected, "{key}, camel={camel_case}: {line}");
                }
            }
            assert_eq!(insert["total_amount"], original["total_price"]);
        }
    }
}

#[test]
fn order_line_replay_rounds_quantity_to_millesimals_and_keeps_fractional_discount_math() {
    let items = json!([{"menu_item_id":TEST_MENU_ITEM_ID, "quantity":0.3504,
            "unit_price":10.0, "original_unit_price":12.0, "total_price":3.5}]);
    let normalized = normalize_order_insert_items(&items);
    assert_eq!(normalized[0]["quantity"], 0.35);
    assert_eq!(normalized[0]["total_price"], 3.5);
    let updated = normalize_order_update_items_for_request(&items, Some(0.7), Some(4.2))
        .expect("fractional original subtotal matches");
    assert_eq!(updated[0]["quantity"], 0.35);
    assert_eq!(updated[0]["unit_price"], 12.0);
    assert_eq!(updated[0]["total_price"], 4.2);
    let without_total = normalize_order_insert_items(&json!([
        {"quantity":0.35, "unit_price":12.0},
        {"quantity":0.35, "total_price":4.2}
    ]));
    assert_eq!(without_total[0]["total_price"], 4.2);
    assert!((without_total[1]["unit_price"].as_f64().unwrap() - 12.0).abs() < 1e-12);
}

#[test]
fn vat_replay_uses_delivery_platform_never_recovery_origin() {
    let conn = test_connection();
    crate::db::set_setting(&conn, "tax", "vat_country", "CH").unwrap();
    crate::db::set_setting(
        &conn,
        "tax",
        "vat_channel_default_takeaway",
        "ch_reduced_26",
    )
    .unwrap();
    crate::db::set_setting(
        &conn,
        "tax",
        "vat_channel_default_platform",
        "ch_exempt_platform",
    )
    .unwrap();
    let mut payload = json!({"branch_id":TEST_BRANCH_ID,"order_type":"pickup","source":"qr_recovery","ghost_source":"kiosk_recovery","items":[{"menu_item_id":TEST_MENU_ITEM_ID,"quantity":1,"unit_price":10.26,"vat_class":"food"}]});
    let own = build_order_insert_body(&conn, "origin-vat", &payload).unwrap();
    assert_eq!(own["platform"], Value::Null);
    assert_eq!(
        order_insert_vat(&conn, "origin-vat", &payload)
            .unwrap()
            .tax_amount_cents,
        26
    );
    payload["plugin"] = json!("wolt");
    let platform = build_order_insert_body(&conn, "platform-vat", &payload).unwrap();
    assert_eq!(platform["platform"], "wolt");
    assert_eq!(
        order_insert_vat(&conn, "platform-vat", &payload)
            .unwrap()
            .tax_amount_cents,
        0
    );
}

#[test]
fn order_line_replay_vat_uses_the_same_fractional_reduced_rate_lines_as_insert() {
    let conn = test_connection();
    let payload = json!({"branch_id":TEST_BRANCH_ID, "order_type":"pickup", "items":[{
        "menu_item_id":TEST_MENU_ITEM_ID, "quantity":0.35, "unit_price":12.0,
        "total_price":4.2, "vatCategoryCode":"gr_reduced_13", "priceIncludesVat":true
    }]});
    let body = build_order_insert_body(&conn, "fractional-vat", &payload).unwrap();
    let vat = order_insert_vat(&conn, "fractional-vat", &payload).unwrap();
    let from_body = crate::fiscal::greece_vat::calculate_order_vat_from_order_body(
        &body,
        &crate::fiscal::greece_vat::branch_vat_settings(&conn),
    );
    assert_eq!(body["subtotal"], 4.2);
    assert_eq!(body["total_amount"], 4.2);
    assert_eq!(vat.tax_amount_cents, 48); // 4.20 - 4.20 / 1.13
    assert_eq!(vat.tax_amount_cents, from_body.tax_amount_cents);
    assert_eq!(vat.breakdown.lines, from_body.breakdown.lines);
}

#[test]
fn order_insert_body_names_the_branch_vat_country_and_its_vat() {
    let conn = test_connection();
    // The renderer used to hard-code GR; the branch's profile decides.
    let payload = json!({"branch_id":TEST_BRANCH_ID, "order_type":"pickup", "country_code":"GR",
    "items":[
        {"menu_item_id":TEST_MENU_ITEM_ID, "quantity":1, "unit_price":10.0, "total_price":10.0,
         "name":"Crepe", "vat_category_code":"ch_reduced_26"},
        {"menu_item_id":null, "quantity":1, "unit_price":5.0, "total_price":5.0,
         "name":"Manual", "vat_category_code":null, "is_manual":true}
    ]});
    let body = build_order_insert_body(&conn, "swiss-order", &payload).unwrap();
    assert_eq!(
        body["country_code"], "GR",
        "without tax.vat_country the order keeps what it carried"
    );
    let greek = order_insert_vat(&conn, "swiss-order", &payload).unwrap();
    // A Swiss code in a Greek branch takes the branch default (24%).
    assert_eq!(greek.tax_amount_cents, 194 + 97);

    crate::db::set_setting(&conn, "tax", "vat_country", "ch").unwrap();
    crate::db::set_setting(&conn, "tax", "vat_default_category_code", "ch_standard_81").unwrap();
    let body = build_order_insert_body(&conn, "swiss-order", &payload).unwrap();
    assert_eq!(body["country_code"], "CH");
    let swiss = order_insert_vat(&conn, "swiss-order", &payload).unwrap();
    let rates: Vec<f64> = swiss
        .breakdown
        .lines
        .iter()
        .map(|line| line.vat_rate)
        .collect();
    // The crepe at its own 2.6%, the manual line at the branch's 8.1%.
    assert_eq!(rates, vec![2.6, 8.1]);
    assert_eq!(swiss.tax_amount_cents, 25 + 37);

    crate::db::set_setting(&conn, "tax", "vat_registered", "false").unwrap();
    let unregistered = order_insert_vat(&conn, "swiss-order", &payload).unwrap();
    assert_eq!(unregistered.tax_amount_cents, 0);
    assert!(unregistered
        .breakdown
        .lines
        .iter()
        .all(|line| line.vat_category_code == "pos_receipt_zero"));
}

#[test]
fn order_line_replay_legacy_menu_body_is_byte_identical() {
    let conn = test_connection();
    let payload = json!({"branch_id":TEST_BRANCH_ID, "order_type":"pickup", "items":[{
        "menuItemId":TEST_MENU_ITEM_ID, "quantity":2, "price":6.0, "name":"Coffee",
        "notes":"No sugar", "customizations":[], "originalUnitPrice":7.0, "isPriceOverridden":true
    }]});
    let body = build_order_insert_body(&conn, "legacy-menu", &payload).unwrap();
    let expected = json!({
        "client_order_id":"legacy-menu", "branch_id":TEST_BRANCH_ID,
        "items":[{"menu_item_id":TEST_MENU_ITEM_ID, "quantity":2, "unit_price":6.0,
            "total_price":12.0, "name":"Coffee", "notes":"No sugar", "customizations":{},
            "original_unit_price":7.0, "is_price_overridden":true}],
        "order_type":"pickup", "payment_status":"pending", "payment_method":"cash",
        "total_amount":12.0, "total_amount_cents":1200, "subtotal":12.0, "subtotal_cents":1200,
        "tax_amount":0.0, "tax_amount_cents":0, "tax_rate":null,
        "delivery_fee":0.0, "delivery_fee_cents":0, "discount_percentage":0.0,
        "discount_amount":0.0, "discount_amount_cents":0, "manual_discount_mode":null,
        "manual_discount_value":null, "coupon_id":null, "coupon_code":null,
        "coupon_discount_amount":0.0, "coupon_discount_amount_cents":0, "tip_amount":0.0,
        "tip_amount_cents":0, "country_code":null, "pricing_mode":null, "customer_id":null,
        "customer_name":null, "customer_phone":null, "customer_email":null, "order_number":null,
        "status":"pending", "table_number":null, "table_id":null, "table_session_id":null,
        "guest_count":null, "delivery_address":null, "delivery_address_id":null, "delivery_city":null,
        "delivery_postal_code":null, "delivery_floor":null, "delivery_notes":null,
        "delivery_latitude":null, "delivery_longitude":null, "delivery_address_fingerprint":null,
        "delivery_zone_id":null, "name_on_ringer":null, "notes":null, "is_ghost":false,
        "ghost_source":null, "room_id":null, "ghost_metadata":null
    });
    assert_eq!(body.to_string(), expected.to_string());
}

#[test]
fn a_missing_total_is_never_inflated_by_the_stored_vat() {
    let money = OrderInsertMoney::from_sources(&[&json!({
        "items": [{"name": "Crepe", "quantity": 1, "unit_price": 10.0, "total_price": 10.0}],
        "subtotal": 10.0,
        "tax_amount": 1.94,
        "delivery_fee": 2.0,
        "discount_amount": 1.0
    })])
    .unwrap();
    assert_eq!(
        money.total_amount, 11.0,
        "items - discount + fee; VAT included"
    );
}

#[test]
fn order_insert_vat_is_the_server_vat_of_the_body_the_till_sends() {
    let conn = test_connection();
    conn.execute(
            "INSERT INTO orders (id, items, total_amount, subtotal, discount_amount, delivery_fee,
                tip_amount, status, order_type, sync_status, branch_id, created_at, updated_at)
             VALUES ('order-vat-body', ?1, 24.65, 22.6, 0.75, 1.8, 1.0, 'pending', 'delivery',
                'pending', ?2, datetime('now'), datetime('now'))",
            params![
                json!([
                    {"menu_item_id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1", "name": "Crepe", "quantity": 1, "unit_price": 8.5},
                    {"menu_item_id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa2", "name": "Waffle", "quantity": 1, "unit_price": 9.4},
                    {"menu_item_id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa3", "name": "Juice", "quantity": 2, "unit_price": 2.35}
                ])
                .to_string(),
                TEST_BRANCH_ID
            ],
        )
        .unwrap();
    let payload = json!({"orderType": "delivery", "tipAmount": 1.0});
    let body = build_order_insert_body(&conn, "order-vat-body", &payload).unwrap();
    let settings = crate::fiscal::greece_vat::branch_vat_settings(&conn);
    let from_body =
        crate::fiscal::greece_vat::calculate_order_vat_from_order_body(&body, &settings);
    let till = order_insert_vat(&conn, "order-vat-body", &payload).unwrap();
    // The body also carries the tip, a line outside VAT that shares no
    // discount: the VAT and every VAT-bearing line are the same.
    let vat_lines = |vat: &crate::fiscal::greece_vat::GreeceOrderVatResult| {
        vat.breakdown
            .lines
            .iter()
            .filter(|line| line.line_kind != crate::fiscal::greece_vat::FiscalLineKind::Tip)
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(till.tax_amount_cents, from_body.tax_amount_cents);
    assert_eq!(vat_lines(&till), vat_lines(&from_body));
    // The shared vector `delivery_order_full`.
    assert_eq!(till.tax_amount_cents, 444);
    assert_eq!(
        order_insert_vat(&conn, "order-vat-body", &Value::Null)
            .unwrap()
            .tax_amount_cents,
        444,
        "the local row alone gives the same VAT"
    );
}

fn seed_vat_ack_order(conn: &Connection, id: &str) {
    conn.execute(
        "INSERT INTO orders (id, items, total_amount, total_amount_cents, subtotal,
                tax_amount, tax_amount_cents, status, order_type, sync_status, branch_id,
                created_at, updated_at)
             VALUES (?1, '[]', 13.0, 1300, 13.0, 2.52, 252, 'pending', 'pickup', 'pending', ?2,
                datetime('now'), datetime('now'))",
        params![id, TEST_BRANCH_ID],
    )
    .unwrap();
}

fn stored_vat_cents(conn: &Connection, id: &str) -> i64 {
    conn.query_row(
        "SELECT tax_amount_cents FROM orders WHERE id = ?1",
        [id],
        |row| row.get(0),
    )
    .unwrap()
}

#[test]
fn insert_ack_adopts_the_server_vat_for_the_same_money_only() {
    let conn = test_connection();
    let answer = |total: f64| {
        json!({"success": true, "data": {
            "id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa", "total_amount": total,
            "total_amount_cents": (total * 100.0).round() as i64,
            "tax_amount": 2.51, "tax_amount_cents": 251,
            "tax_breakdown": [{"vatCategoryCode": "gr_standard_24"}]
        }})
    };
    let insert = |id: &str| queue_item("orders", "INSERT", id, json!({"orderId": id}));

    seed_vat_ack_order(&conn, "ack-vat-same");
    apply_success(&conn, &insert("ack-vat-same"), Some(&answer(13.0))).unwrap();
    assert_eq!(
        stored_vat_cents(&conn, "ack-vat-same"),
        251,
        "the server's VAT"
    );
    let (tax, synced): (f64, String) = conn
        .query_row(
            "SELECT tax_amount, sync_status FROM orders WHERE id = 'ack-vat-same'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((tax, synced.as_str()), (2.51, "synced"));
    let buckets: String = conn
        .query_row(
            "SELECT tax_breakdown FROM orders WHERE id='ack-vat-same'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&buckets).unwrap(),
        answer(13.0)["data"]["tax_breakdown"]
    );

    // Another total: the answer is about other money.
    seed_vat_ack_order(&conn, "ack-vat-other-total");
    apply_success(&conn, &insert("ack-vat-other-total"), Some(&answer(14.0))).unwrap();
    assert_eq!(stored_vat_cents(&conn, "ack-vat-other-total"), 252);

    // A later local change waits to sync: the answer is about an older
    // version of the order.
    seed_vat_ack_order(&conn, "ack-vat-later-edit");
    enqueue_payload_item(
        &conn,
        "orders",
        "ack-vat-later-edit",
        "UPDATE",
        &json!({"orderId": "ack-vat-later-edit", "status": "pending"}),
        Some(0),
        Some("orders"),
        Some("server-wins"),
        Some(1),
    )
    .unwrap();
    apply_success(&conn, &insert("ack-vat-later-edit"), Some(&answer(13.0))).unwrap();
    assert_eq!(stored_vat_cents(&conn, "ack-vat-later-edit"), 252);
}

#[test]
fn insert_ack_vat_refused_by_the_collection_guard_still_acknowledges_the_order() {
    let conn = test_connection();
    seed_vat_ack_order(&conn, "ack-vat-guarded");
    conn.execute(
        "INSERT INTO ecr_devices (id, name, device_type, protocol, connection_type)
             VALUES ('register', 'Register', 'cash_register', 'cap_driver', 'network')",
        [],
    )
    .unwrap();
    conn.execute(
            "INSERT INTO ecr_transactions (id, device_id, order_id, transaction_type, amount, status, started_at)
             VALUES ('collect-attempt', 'register', 'ack-vat-guarded:collect-outstanding:gen',
                'fiscal_receipt', 1300, 'processing', datetime('now'))",
            [],
        )
        .unwrap();
    let answer = json!({"success": true, "data": {
        "id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaab", "total_amount": 13.0, "tax_amount_cents": 251
    }});
    apply_success(
        &conn,
        &queue_item("orders", "INSERT", "ack-vat-guarded", json!({})),
        Some(&answer),
    )
    .expect("the acknowledgement itself succeeds");
    let (cents, sync_status, remote): (i64, String, Option<String>) = conn
            .query_row(
                "SELECT tax_amount_cents, sync_status, supabase_id FROM orders WHERE id = 'ack-vat-guarded'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
    assert_eq!(cents, 252, "the guard keeps the till's own computation");
    assert_eq!(sync_status, "synced");
    assert_eq!(
        remote.as_deref(),
        Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaab")
    );
}

#[test]
fn prepare_order_request_preserves_string_table_numbers() {
    let conn = test_connection();
    let item = queue_item(
        "orders",
        "INSERT",
        "order-table-t1",
        json!({
            "branchId": TEST_BRANCH_ID,
            "orderType": "dine-in",
            "paymentMethod": Value::Null,
            "paymentStatus": "pending",
            "tableNumber": "T1",
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "quantity": 1,
                "price": 11.0,
                "name": "Water"
            }]
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };

    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    assert_eq!(body.get("table_number").and_then(Value::as_str), Some("T1"));
    assert_eq!(
            body.get("payment_method").and_then(Value::as_str),
            Some("cash"),
            "pending dine-in table saves keep payment_status pending but send a method for old admin validators"
        );
}

#[test]
fn prepare_order_request_omits_empty_fiscal_receipt_number_on_insert() {
    let conn = test_connection();
    let item = queue_item(
        "orders",
        "INSERT",
        "order-no-fiscal-receipt",
        json!({
            "branchId": TEST_BRANCH_ID,
            "orderType": "pickup",
            "paymentMethod": "cash",
            "paymentStatus": "pending",
            "fiscalReceiptNumber": Value::Null,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "quantity": 1,
                "price": 8.5,
                "name": "Toast"
            }]
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };

    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    assert_eq!(body.get("fiscal_receipt_number"), None);
}

#[test]
fn prepare_order_request_sends_the_register_number_as_local_order_number() {
    let conn = test_connection();
    let insert_body = |record_id: &str, order_number: &str| {
        let item = queue_item(
            "orders",
            "INSERT",
            record_id,
            json!({
                "branchId": TEST_BRANCH_ID,
                "orderType": "delivery",
                "paymentMethod": "cash",
                "paymentStatus": "paid",
                "orderNumber": order_number,
                "displayOrderNumber": order_number,
                "items": [{
                    "menuItemId": TEST_MENU_ITEM_ID,
                    "quantity": 1,
                    "price": 5.0,
                    "name": "Crepe"
                }]
            }),
        );
        let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");
        let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
            .expect("prepare request")
        {
            RequestPreparation::Ready(spec) => spec,
            other => panic!("expected ready request, got {other:?}"),
        };
        serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
            .expect("parse request body")
    };

    // Order #00044 (2026-09-21): the cloud row kept only the server hash, so
    // nobody could find the order by the number on its receipt.
    let body = insert_body("order-register-number", "ORD-21092026-00044");
    assert_eq!(
        body.get("local_order_number").and_then(Value::as_str),
        Some("ORD-21092026-00044")
    );
    assert_eq!(
        body.get("display_order_number"),
        None,
        "servers before local_order_number answer a register number there with a 400"
    );

    let body = insert_body(
        "order-server-hash",
        "ORD-20260921-553ddc57e2d750e596a800e3cfaf38fb",
    );
    assert_eq!(body.get("local_order_number"), None);
}

#[test]
fn register_order_number_for_sync_sends_only_register_numbers() {
    assert_eq!(
        register_order_number_for_sync([Some(" ord-21092026-00044 ")]),
        Some("ORD-21092026-00044".to_string())
    );
    assert_eq!(
        register_order_number_for_sync([
            Some("ORD-20260921-553ddc57e2d750e596a800e3cfaf38fb"),
            Some("ORD-21092026-00044"),
        ]),
        Some("ORD-21092026-00044".to_string())
    );
    for rejected in [
        "M1-0042",
        "ORD-2109-00044",
        "ORD-21092026-044",
        "ORD-21092026-0000044",
        "KSK-21092026-00044",
        "ORD-21092026-00044-2",
        "",
    ] {
        assert_eq!(
            register_order_number_for_sync([Some(rejected)]),
            None,
            "{rejected}"
        );
    }
    assert_eq!(register_order_number_for_sync([None, None]), None);
}

#[test]
fn failed_table_number_type_rows_are_auto_retryable() {
    assert!(is_retryable_legacy_order_insert_error(
            "sync_queue load_local_order_insert_fallback: Invalid column type Text at index: 14, name: table_number"
        ));
}

#[test]
fn failed_null_payment_method_order_rows_are_auto_retryable() {
    assert!(is_retryable_legacy_order_insert_error(
            "HTTP 400: {\"success\":false,\"error\":\"Validation failed\",\"details\":[{\"field\":\"payment_method\",\"message\":\"Expected 'cash' | 'card', received null\"}]}"
        ));
}

#[test]
fn failed_missing_payment_method_order_rows_are_auto_retryable() {
    assert!(is_retryable_legacy_order_insert_error(
            "HTTP 400: {\"success\":false,\"error\":\"Validation failed\",\"details\":[{\"field\":\"payment_method\",\"message\":\"Required\"}]}"
        ));
}

#[test]
fn failed_invalid_payment_method_order_rows_are_auto_retryable() {
    assert!(is_retryable_legacy_order_insert_error(
            "HTTP 400: {\"success\":false,\"error\":\"Validation failed\",\"details\":[{\"field\":\"payment_method\",\"message\":\"Invalid input\"}]}"
        ));
}

#[test]
fn prepare_order_update_omits_pending_payment_method() {
    let conn = test_connection();
    conn.execute(
            "INSERT INTO orders (
                 id, supabase_id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at
             ) VALUES (
                 'order-table-update-pending-payment', 'remote-order-table-update-pending-payment',
                 '[]', 22.0, 2200, 'pending', 'synced', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed synced table order");
    let item = queue_item(
        "orders",
        "UPDATE",
        "order-table-update-pending-payment",
        json!({
            "orderId": "order-table-update-pending-payment",
            "status": "pending",
            "orderType": "dine-in",
            "paymentMethod": "pending",
            "paymentStatus": "pending",
            "totalAmount": 22.0,
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };

    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    assert_eq!(
        body.get("payment_status").and_then(Value::as_str),
        Some("pending")
    );
    assert_eq!(body.get("payment_method"), None);
}

#[test]
fn prepare_order_request_forwards_fiscal_receipt_number_updates() {
    let conn = test_connection();
    conn.execute(
            "INSERT INTO orders (
                 id, supabase_id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at
             ) VALUES (
                 'order-fiscal-receipt', 'remote-order-fiscal-receipt',
                 '[]', 22.0, 2200, 'completed', 'synced', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed synced fiscal order");
    let item = queue_item(
        "orders",
        "UPDATE",
        "order-fiscal-receipt",
        json!({
            "orderId": "order-fiscal-receipt",
            "status": "completed",
            "fiscalReceiptNumber": "FISC-000123",
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };

    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    assert_eq!(
        body.get("fiscal_receipt_number").and_then(Value::as_str),
        Some("FISC-000123")
    );
}

/// 29/09/2026: an item edit of a card-paid order whose local payment row
/// was missing pushed the local `pending`; the server copied it over its
/// own ledger-backed `paid`. A write that does not name a payment status
/// now carries the local one only when it records money.
#[test]
fn prepare_order_update_never_pushes_the_local_default_pending() {
    let conn = test_connection();
    for (order_id, payment_status) in [
        ("order-local-pending", "pending"),
        ("order-local-paid", "paid"),
        ("order-local-partial", "partially_paid"),
    ] {
        conn.execute(
                "INSERT INTO orders (
                     id, supabase_id, items, total_amount, total_amount_cents, status,
                     payment_status, sync_status, created_at, updated_at
                 ) VALUES (
                     ?1, ?2, '[]', 7.0, 700, 'completed', ?3, 'synced', datetime('now'), datetime('now')
                 )",
                params![order_id, format!("remote-{order_id}"), payment_status],
            )
            .expect("seed synced order");
    }
    // The labels are backed by this terminal's own ledger.
    for (payment_id, order_id, cents) in [
        ("pay-local-paid", "order-local-paid", 700_i64),
        ("pay-local-partial", "order-local-partial", 300),
    ] {
        conn.execute(
            "INSERT INTO order_payments (
                     id, order_id, method, amount, amount_cents, status,
                     sync_status, sync_state, created_at, updated_at
                 ) VALUES (?1, ?2, 'cash', ?3, ?4, 'completed', 'synced', 'applied',
                           datetime('now'), datetime('now'))",
            params![payment_id, order_id, cents as f64 / 100.0, cents],
        )
        .expect("seed completed payment");
    }

    let body_for = |order_id: &str, payload: Value| -> Value {
        let item = queue_item("orders", "UPDATE", order_id, payload);
        let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");
        let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
            .expect("prepare request")
        {
            RequestPreparation::Ready(spec) => spec,
            other => panic!("expected ready request, got {other:?}"),
        };
        serde_json::from_str(request.body.as_deref().expect("request body"))
            .expect("parse request body")
    };
    // An item edit names no payment status: the hydration fallback reads
    // the local row.
    let items_only = |order_id: &str| {
        json!({
            "orderId": order_id,
            "status": "completed",
            "items": [{ "name": "Crepe", "quantity": 1, "unit_price": 7.0, "total_price": 7.0 }],
            "orderNotes": "no sugar",
        })
    };

    let pending = body_for("order-local-pending", items_only("order-local-pending"));
    assert!(
        pending.get("payment_status").is_none(),
        "the local default must not overwrite the server's ledger: {pending}"
    );
    let paid = body_for("order-local-paid", items_only("order-local-paid"));
    assert_eq!(
        paid.get("payment_status").and_then(Value::as_str),
        Some("paid")
    );
    let partial = body_for("order-local-partial", items_only("order-local-partial"));
    assert_eq!(
        partial.get("payment_status").and_then(Value::as_str),
        Some("partially_paid")
    );

    // A write that names the status explicitly (an explicit void) still
    // carries it, `pending` included.
    let mut explicit = items_only("order-local-pending");
    explicit["paymentStatus"] = json!("pending");
    let explicit = body_for("order-local-pending", explicit);
    assert_eq!(
        explicit.get("payment_status").and_then(Value::as_str),
        Some("pending")
    );
}

/// Founder's rule, 30/09/2026 (the server side is fd3f6665c): no order is
/// registered as paid without a payment record. An order write never
/// names money this terminal's own ledger does not hold, and the legacy
/// `completed` label goes as `paid`: the PATCH schema answers 400 to it.
#[test]
fn order_writes_never_claim_money_the_local_ledger_does_not_hold() {
    let conn = test_connection();
    for (order_id, total_cents, payment_status) in [
        ("order-bare-paid", 900_i64, "paid"),
        ("order-bare-partial", 900, "partially_paid"),
        ("order-held-completed", 900, "completed"),
        ("order-comp", 0, "paid"),
    ] {
        conn.execute(
                "INSERT INTO orders (
                     id, supabase_id, items, total_amount, total_amount_cents, status,
                     payment_status, sync_status, created_at, updated_at
                 ) VALUES (
                     ?1, ?2, '[]', ?3, ?4, 'completed', ?5, 'synced', datetime('now'), datetime('now')
                 )",
                params![
                    order_id,
                    format!("remote-{order_id}"),
                    total_cents as f64 / 100.0,
                    total_cents,
                    payment_status
                ],
            )
            .expect("seed synced order");
    }
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status,
                 sync_status, sync_state, created_at, updated_at
             ) VALUES ('pay-held-completed', 'order-held-completed', 'cash', 9.0, 900,
                       'completed', 'synced', 'applied', datetime('now'), datetime('now'))",
        [],
    )
    .expect("seed the payment behind the completed label");

    let prepare = |operation: &str, order_id: &str, payload: Value| -> Value {
        let item = queue_item("orders", operation, order_id, payload);
        let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");
        let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
            .expect("prepare request")
        {
            RequestPreparation::Ready(spec) => spec,
            other => panic!("expected ready request, got {other:?}"),
        };
        serde_json::from_str(request.body.as_deref().expect("request body"))
            .expect("parse request body")
    };
    let edit = |order_id: &str, payment_status: Option<&str>| {
        let mut payload = json!({
            "orderId": order_id,
            "status": "completed",
            "items": [{ "name": "Crepe", "quantity": 1, "unit_price": 9.0, "total_price": 9.0 }],
        });
        if let Some(payment_status) = payment_status {
            payload["paymentStatus"] = json!(payment_status);
        }
        payload
    };

    for (order_id, named) in [
        ("order-bare-paid", None),
        ("order-bare-paid", Some("paid")),
        ("order-bare-partial", None),
        ("order-bare-partial", Some("partially_paid")),
    ] {
        let body = prepare("UPDATE", order_id, edit(order_id, named));
        assert!(
            body.get("payment_status").is_none(),
            "{order_id} ({named:?}) holds no payment row: {body}"
        );
    }
    let completed = prepare(
        "UPDATE",
        "order-held-completed",
        edit("order-held-completed", Some("completed")),
    );
    assert_eq!(completed["payment_status"], "paid", "{completed}");
    let hydrated = prepare(
        "UPDATE",
        "order-held-completed",
        edit("order-held-completed", None),
    );
    assert_eq!(hydrated["payment_status"], "paid", "{hydrated}");
    let comp = prepare("UPDATE", "order-comp", edit("order-comp", Some("paid")));
    assert_eq!(comp["payment_status"], "paid", "nothing to collect: {comp}");

    let create = prepare(
        "INSERT",
        "order-create-claim",
        json!({
            "clientOrderId": "order-create-claim",
            "branchId": TEST_BRANCH_ID,
            "orderType": "pickup",
            "paymentStatus": "completed",
            "total": 9.0,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "quantity": 1,
                "price": 9.0,
                "name": "Crepe"
            }]
        }),
    );
    assert_eq!(create["payment_status"], "pending", "{create}");
}

/// Tomikro 7c2f75dd (30/09/2026 22:08, desktop 1.4.119): an edit raised a
/// paid order from 10.20 to 15.20 and recorded the 5.00 difference. The
/// order update went first (payments wait for their parent order update)
/// and said `paid`, because this till's rows covered 15.20; the server
/// labelled the order paid for 10 s with only 10.20 recorded. If the 5.00
/// POST had been lost, the gap would have stayed. Founder rule
/// (30/09/2026, 01/10/2026): order → payment → grid; an order update
/// names money only when the SERVER already holds the rows behind it.
#[test]
fn order_update_withholds_paid_until_server_holds_the_difference() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, items, total_amount, total_amount_cents, status,
                 payment_status, sync_status, created_at, updated_at
             ) VALUES ('order-7c2f', 'remote-order-7c2f', '[]', 15.2, 1520, 'completed',
                       'paid', 'pending', datetime('now'), datetime('now'))",
        [],
    )
    .expect("seed the edited order");
    for (payment_id, amount_cents, sync_state, remote_id) in [
        (
            "pay-held-1020",
            1020_i64,
            "applied",
            Some("remote-pay-1020"),
        ),
        ("pay-difference-500", 500, "pending", None),
    ] {
        conn.execute(
            "INSERT INTO order_payments (
                     id, order_id, method, amount, amount_cents, status,
                     sync_status, sync_state, remote_payment_id, created_at, updated_at
                 ) VALUES (?1, 'order-7c2f', 'cash', ?2, ?3, 'completed',
                           ?4, ?5, ?6, datetime('now'), datetime('now'))",
            params![
                payment_id,
                amount_cents as f64 / 100.0,
                amount_cents,
                if sync_state == "applied" {
                    "synced"
                } else {
                    "pending"
                },
                sync_state,
                remote_id
            ],
        )
        .expect("seed payment");
    }

    let prepare = |payment_status: &str| -> Value {
        let item = queue_item(
            "orders",
            "UPDATE",
            "order-7c2f",
            json!({
                "orderId": "order-7c2f",
                "status": "completed",
                "paymentStatus": payment_status,
                "totalAmount": 15.2,
                "items": [
                    { "name": "Crepe", "quantity": 1, "unit_price": 10.2, "total_price": 10.2 },
                    { "name": "Juice", "quantity": 1, "unit_price": 5.0, "total_price": 5.0 }
                ],
            }),
        );
        let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");
        let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
            .expect("prepare request")
        {
            RequestPreparation::Ready(spec) => spec,
            other => panic!("expected ready request, got {other:?}"),
        };
        serde_json::from_str(request.body.as_deref().expect("request body"))
            .expect("parse request body")
    };

    let before = prepare("paid");
    assert!(
        before.get("payment_status").is_none(),
        "the server holds 10.20 of 15.20: no paid claim before the 5.00 lands: {before}"
    );
    assert_eq!(
        before["total_amount"],
        json!(15.2),
        "the edit itself still goes: {before}"
    );
    let partial = prepare("partially_paid");
    assert_eq!(
        partial["payment_status"], "partially_paid",
        "10.20 the server holds backs a partial claim: {partial}"
    );
    // The legacy `partial` is the same claim (round 2 review, Android
    // isMoneyClaimStatus): sent as the schema's `partially_paid`.
    let legacy_partial = prepare("PARTIAL");
    assert_eq!(
        legacy_partial["payment_status"], "partially_paid",
        "{legacy_partial}"
    );

    // The 5.00 lands on the server (its POST answered with its id).
    conn.execute(
        "UPDATE order_payments
             SET sync_status = 'synced', sync_state = 'applied',
                 remote_payment_id = 'remote-pay-500'
             WHERE id = 'pay-difference-500'",
        [],
    )
    .expect("the difference syncs");
    let after = prepare("paid");
    assert_eq!(after["payment_status"], "paid", "{after}");

    // Money given back is no backing, synced or not: a refund of the
    // 10.20 leaves 5.00 held of 15.20.
    conn.execute(
        "INSERT INTO payment_adjustments (
                 id, payment_id, order_id, adjustment_type, amount, amount_cents,
                 reason, sync_state, created_at, updated_at
             ) VALUES ('refund-1020', 'pay-held-1020', 'order-7c2f', 'refund', 10.2, 1020,
                       'test', 'pending', datetime('now'), datetime('now'))",
        [],
    )
    .expect("seed the refund");
    let refunded = prepare("paid");
    assert!(refunded.get("payment_status").is_none(), "{refunded}");
}

/// A 1.4.119 placeholder row (guessed from the order's own label, no
/// server id) is no record of money: it never backs a claim, though it
/// says `applied`.
#[test]
fn order_update_never_claims_money_on_a_placeholder_row() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, items, total_amount, total_amount_cents, status,
                 payment_status, sync_status, created_at, updated_at
             ) VALUES ('order-placeholder', 'remote-order-placeholder', '[]', 9.0, 900,
                       'completed', 'paid', 'synced', datetime('now'), datetime('now'))",
        [],
    )
    .expect("seed order");
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, payment_origin,
                 sync_status, sync_state, created_at, updated_at
             ) VALUES ('placeholder-9', 'order-placeholder', 'cash', 9.0, 900, 'completed',
                       'sync_reconstructed', 'synced', 'applied',
                       datetime('now'), datetime('now'))",
        [],
    )
    .expect("seed the placeholder");
    let item = queue_item(
        "orders",
        "UPDATE",
        "order-placeholder",
        json!({ "orderId": "order-placeholder", "status": "completed", "paymentStatus": "paid" }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");
    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };
    let body: Value = serde_json::from_str(request.body.as_deref().expect("request body")).unwrap();
    assert!(body.get("payment_status").is_none(), "{body}");
}

/// Round 2 review (01/10/2026): the legacy `partial` label is a money
/// claim too (Android `paymentClaim.isMoneyClaimStatus`). It was
/// forwarded unchecked: with no row the server holds, it is left out like
/// any other unbacked claim.
#[test]
fn order_update_withholds_an_unbacked_legacy_partial_claim() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, items, total_amount, total_amount_cents, status,
                 payment_status, sync_status, created_at, updated_at
             ) VALUES ('order-partial', 'remote-order-partial', '[]', 12.0, 1200,
                       'preparing', 'partial', 'pending', datetime('now'), datetime('now'))",
        [],
    )
    .expect("seed order");
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status,
                 sync_status, sync_state, created_at, updated_at
             ) VALUES ('pay-unsent-4', 'order-partial', 'cash', 4.0, 400, 'completed',
                       'pending', 'pending', datetime('now'), datetime('now'))",
        [],
    )
    .expect("seed an unsent payment");
    let item = queue_item(
        "orders",
        "UPDATE",
        "order-partial",
        json!({ "orderId": "order-partial", "status": "preparing", "paymentStatus": "partial" }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");
    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };
    let body: Value = serde_json::from_str(request.body.as_deref().expect("request body")).unwrap();
    assert!(
        body.get("payment_status").is_none(),
        "the server holds none of it: no partial claim ahead of the payment: {body}"
    );
}

/// Shared rule R3 (round 3, 01/10/2026): an order create's legacy
/// `partial` label is `partially_paid`, gated like it. It read as no claim
/// at all (`pending`), so a create backed by this till's own rows named
/// nothing while the same label on an update named `partially_paid`.
#[test]
fn order_insert_sends_a_backed_partial_claim_as_partially_paid() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (
                 id, items, total_amount, total_amount_cents, status,
                 payment_status, sync_status, created_at, updated_at
             ) VALUES ('order-partial-insert', '[]', 15.0, 1500, 'pending', 'partial',
                       'pending', datetime('now'), datetime('now'))",
        [],
    )
    .expect("seed order");
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status,
                 sync_status, sync_state, created_at, updated_at
             ) VALUES ('pay-partial-insert', 'order-partial-insert', 'cash', 5.0, 500,
                       'completed', 'pending', 'pending', datetime('now'), datetime('now'))",
        [],
    )
    .expect("seed the till's payment");
    let item = queue_item(
        "orders",
        "INSERT",
        "order-partial-insert",
        json!({
            "clientOrderId": "client-order-partial",
            "branchId": TEST_BRANCH_ID,
            "orderType": "pickup",
            "paymentStatus": "partial",
            "paymentMethod": "cash",
            "total": 15.0,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "quantity": 2,
                "price": 7.5,
                "name": "Club Sandwich"
            }]
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");
    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };
    let body: Value = serde_json::from_str(request.body.as_deref().expect("request body")).unwrap();
    assert_eq!(body["payment_status"], json!("partially_paid"), "{body}");
}

#[test]
fn prepare_order_update_omits_manual_items_for_legacy_admin_patch() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, items, total_amount, total_amount_cents,
                 subtotal, subtotal_cents, status, sync_status, created_at, updated_at
             ) VALUES (
                 'order-table-manual-update', 'remote-order-table-manual-update',
                 '[]', 22.0, 2200, 22.0, 2200, 'pending', 'synced', datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed synced table order");
    let item = queue_item(
        "orders",
        "UPDATE",
        "order-table-manual-update",
        json!({
            "orderId": "order-table-manual-update",
            "status": "pending",
            "orderType": "dine-in",
            "paymentStatus": "pending",
            "subtotal": 22.0,
            "subtotal_cents": 2200,
            "totalAmount": 22.0,
            "total_amount_cents": 2200,
            "items": [{
                "menuItemId": Value::Null,
                "menu_item_id": Value::Null,
                "quantity": 2,
                "unit_price": 11.0,
                "total_price": 22.0,
                "name": "Manual item",
                "customizations": []
            }]
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };

    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    assert_eq!(body.get("items"), None);
    assert_eq!(body.get("total_amount").and_then(Value::as_f64), Some(22.0));
    assert_eq!(
        body.get("total_amount_cents").and_then(Value::as_i64),
        Some(2200)
    );
    assert_eq!(body.get("subtotal").and_then(Value::as_f64), Some(22.0));
    assert_eq!(
        body.get("subtotal_cents").and_then(Value::as_i64),
        Some(2200)
    );
    assert_eq!(
        body.get("payment_status").and_then(Value::as_str),
        Some("pending")
    );
    assert_eq!(body.get("status").and_then(Value::as_str), Some("pending"));
}

#[test]
fn prepare_order_update_sends_discounted_menu_items_as_pre_discount_lines() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, items, total_amount, total_amount_cents,
                 subtotal, subtotal_cents, status, payment_status, sync_status,
                 created_at, updated_at
             ) VALUES (
                 'order-discounted-menu-update', 'remote-order-discounted-menu-update',
                 '[]', 29.4, 2940, 31.5, 3150, 'pending', 'paid', 'synced',
                 datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed synced discounted menu order");
    let item = queue_item(
        "orders",
        "UPDATE",
        "order-discounted-menu-update",
        json!({
            "orderId": "order-discounted-menu-update",
            "status": "pending",
            "paymentStatus": "paid",
            "discountAmount": 2.1,
            "discountAmountCents": 210,
            "subtotal": 31.5,
            "subtotalCents": 3150,
            "totalAmount": 29.4,
            "totalAmountCents": 2940,
            "items": [
                {
                    "menu_item_id": TEST_MENU_ITEM_ID,
                    "quantity": 1,
                    "unit_price": 18.9,
                    "total_price": 18.9,
                    "original_unit_price": 21.0,
                    "is_price_overridden": true,
                    "name": "Prosciutto Pizza"
                },
                {
                    "menu_item_id": "33333333-3333-3333-3333-333333333333",
                    "quantity": 1,
                    "unit_price": 10.5,
                    "total_price": 10.5,
                    "name": "Chocolate Fondant"
                }
            ]
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };

    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    assert_eq!(body.get("subtotal").and_then(Value::as_f64), Some(31.5));
    assert_eq!(body.get("total_amount").and_then(Value::as_f64), Some(29.4));
    assert_eq!(
        body.get("discount_amount").and_then(Value::as_f64),
        Some(2.1)
    );

    let items = body
        .get("items")
        .and_then(Value::as_array)
        .expect("items should be forwarded");
    assert_eq!(
        items[0].get("unit_price").and_then(Value::as_f64),
        Some(21.0)
    );
    assert_eq!(
        items[0].get("total_price").and_then(Value::as_f64),
        Some(21.0)
    );
    assert_eq!(
        items[0].get("original_unit_price").and_then(Value::as_f64),
        Some(21.0)
    );
    assert_eq!(
        items[0].get("is_price_overridden").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        items[1].get("unit_price").and_then(Value::as_f64),
        Some(10.5)
    );
}

#[test]
fn prepare_order_update_uses_repaired_payload_when_local_subtotal_defaults_to_zero() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, items, total_amount, total_amount_cents,
                 subtotal, subtotal_cents, status, payment_status, sync_status,
                 created_at, updated_at
             ) VALUES (
                 'order-repaired-payment-update', 'remote-order-repaired-payment-update',
                 '[]', 29.4, 2940, 0.0, 0, 'pending', 'paid', 'synced',
                 datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed synced table order with legacy zero subtotal");
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status,
                 sync_status, sync_state, created_at, updated_at
             ) VALUES ('pay-repaired-payment-update', 'order-repaired-payment-update',
                       'card', 29.4, 2940, 'completed', 'synced', 'applied',
                       datetime('now'), datetime('now'))",
        [],
    )
    .expect("seed the payment behind the paid label");
    let item = queue_item(
        "orders",
        "UPDATE",
        "order-repaired-payment-update",
        json!({
            "orderId": "order-repaired-payment-update",
            "status": "pending",
            "paymentStatus": "paid",
            "discountAmount": 2.1,
            "discountAmountCents": 210,
            "subtotal": 31.5,
            "subtotalCents": 3150,
            "totalAmount": 29.4,
            "totalAmountCents": 2940
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };

    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    assert_eq!(body.get("subtotal").and_then(Value::as_f64), Some(31.5));
    assert_eq!(
        body.get("subtotal_cents").and_then(Value::as_i64),
        Some(3150)
    );
    assert_eq!(body.get("total_amount").and_then(Value::as_f64), Some(29.4));
    assert_eq!(
        body.get("total_amount_cents").and_then(Value::as_i64),
        Some(2940)
    );
    assert_eq!(
        body.get("discount_amount").and_then(Value::as_f64),
        Some(2.1)
    );
    assert_eq!(
        body.get("discount_amount_cents").and_then(Value::as_i64),
        Some(210)
    );
    assert_eq!(
        body.get("payment_status").and_then(Value::as_str),
        Some("paid")
    );
}

#[test]
fn prepare_order_request_defaults_payment_method_and_recomputes_total_amount() {
    let conn = test_connection();
    let item = queue_item(
        "orders",
        "INSERT",
        "order-legacy-2",
        json!({
            "branchId": TEST_BRANCH_ID,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "quantity": 2,
                "price": 6.5,
                "name": "Fries"
            }],
            "taxAmount": 1.2,
            "deliveryFee": 0.5,
            "discountAmount": 0.7
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };

    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    assert_eq!(
        body.get("payment_method").and_then(Value::as_str),
        Some("cash")
    );
    assert_eq!(body.get("subtotal").and_then(Value::as_f64), Some(13.0));
    assert_eq!(body.get("tax_amount").and_then(Value::as_f64), Some(1.2));
    assert_eq!(body.get("delivery_fee").and_then(Value::as_f64), Some(0.5));
    assert_eq!(
        body.get("discount_amount").and_then(Value::as_f64),
        Some(0.7)
    );
    // Prices include VAT (07/10/2026): the missing total is the items less
    // the discount plus the fee, the total the server computes. Adding the
    // tax on top (14.00) was refused as a total mismatch.
    assert_eq!(body.get("total_amount").and_then(Value::as_f64), Some(12.8));
    assert_eq!(
        body.get("client_order_id").and_then(Value::as_str),
        Some("order-legacy-2")
    );

    let items = body
        .get("items")
        .and_then(Value::as_array)
        .expect("items array");
    assert_eq!(items[0].get("customizations"), Some(&Value::Null));
}

#[test]
fn prepare_order_request_defaults_tip_amount_to_zero() {
    let conn = test_connection();
    let item = queue_item(
        "orders",
        "INSERT",
        "order-legacy-tip-1",
        json!({
            "branchId": TEST_BRANCH_ID,
            "orderType": "pickup",
            "paymentMethod": "cash",
            "tipAmount": Value::Null,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "quantity": 1,
                "price": 5.0,
                "name": "Coffee"
            }]
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };

    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    assert_eq!(body.get("tip_amount").and_then(Value::as_f64), Some(0.0));
}

#[test]
fn prepare_order_request_uses_record_id_when_client_order_id_missing() {
    let conn = test_connection();
    let item = queue_item(
        "orders",
        "INSERT",
        "order-legacy-3",
        json!({
            "branchId": TEST_BRANCH_ID,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "quantity": 1,
                "price": 8.0,
                "name": "Soup"
            }]
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };
    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");

    assert_eq!(
        body.get("client_order_id").and_then(Value::as_str),
        Some("order-legacy-3")
    );
}

#[test]
fn prepare_order_request_forwards_delivery_conversion_update_fields() {
    let conn = test_connection();
    conn.execute(
            "INSERT INTO orders (
                id, supabase_id, items, total_amount, total_amount_cents,
                customer_name, customer_phone, delivery_address, order_type,
                delivery_fee, delivery_fee_cents, status, sync_status, created_at, updated_at
             ) VALUES (
                'order-convert-1', 'remote-order-convert-1',
                '[{\"menu_item_id\":\"00000000-0000-0000-0000-000000000001\",\"quantity\":1,\"unit_price\":12.0,\"total_price\":12.0,\"name\":\"Crepe\",\"customizations\":[{\"optionId\":\"extra-honey\",\"name\":\"Extra Honey\"}]}]',
                12.80, 1280,
                'Anon', '6974011314', 'Xenofontos 36', 'delivery',
                0.80, 80, 'pending', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed synced order");

    let item = queue_item(
        "orders",
        "UPDATE",
        "order-convert-1",
        json!({
            "orderId": "order-convert-1",
            "orderType": "delivery",
            "customerId": "33333333-3333-3333-3333-333333333333",
            "customerName": "Anon",
            "customerPhone": "6974011314",
            "customerEmail": Value::Null,
            "deliveryAddress": "Xenofontos 36",
            "deliveryCity": "Athens",
            "deliveryPostalCode": "10557",
            "deliveryFloor": "1",
            "deliveryNotes": "Ring",
            "nameOnRinger": "Anon",
            "deliveryFee": 0.8,
            "delivery_fee_cents": 80,
            "totalAmount": 12.8,
            "total_amount_cents": 1280,
            "driverId": Value::Null,
            "driverName": Value::Null,
            "items": [{
                "menu_item_id": TEST_MENU_ITEM_ID,
                "quantity": 1,
                "unit_price": 12.0,
                "name": "Crepe",
                "customizations": [{
                    "optionId": "extra-honey",
                    "name": "Extra Honey"
                }]
            }]
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };

    assert_eq!(request.endpoint, "/api/pos/orders");
    assert_eq!(request.method, Method::PATCH);

    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    assert_eq!(
        body.get("id").and_then(Value::as_str),
        Some("remote-order-convert-1")
    );
    assert_eq!(body.get("status").and_then(Value::as_str), Some("pending"));
    assert_eq!(
        body.get("order_type").and_then(Value::as_str),
        Some("delivery")
    );
    assert_eq!(
        body.get("customer_id").and_then(Value::as_str),
        Some("33333333-3333-3333-3333-333333333333")
    );
    assert_eq!(
        body.get("delivery_address").and_then(Value::as_str),
        Some("Xenofontos 36")
    );
    assert_eq!(body.get("delivery_fee").and_then(Value::as_f64), Some(0.8));
    assert_eq!(
        body.get("delivery_fee_cents").and_then(Value::as_i64),
        Some(80)
    );
    assert_eq!(body.get("total_amount").and_then(Value::as_f64), Some(12.8));
    assert_eq!(
        body.get("total_amount_cents").and_then(Value::as_i64),
        Some(1280)
    );
    assert!(body.get("driver_id").is_none());
    assert!(body.get("driver_name").is_none());
    assert_eq!(
        body.get("items").and_then(Value::as_array).map(Vec::len),
        Some(1)
    );
    let customizations = body
        .get("items")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| item.get("customizations"))
        .and_then(Value::as_object)
        .expect("update item customizations should be object");
    assert_eq!(
        customizations.get("extra-honey"),
        Some(&json!({
            "optionId": "extra-honey",
            "name": "Extra Honey"
        }))
    );
}

#[test]
fn prepare_order_request_omits_driver_id_on_delivery_status_replay() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (
                id, supabase_id, items, total_amount, total_amount_cents,
                order_type, status, sync_status, created_at, updated_at
             ) VALUES (
                'order-driver-replay', 'remote-order-driver-replay',
                '[]', 9.20, 920, 'delivery', 'delivered', 'pending',
                datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed synced delivery order");

    let item = queue_item(
        "orders",
        "UPDATE",
        "order-driver-replay",
        json!({
            "orderId": "order-driver-replay",
            "orderType": "delivery",
            "status": "delivered",
            "driverId": "b96b6236-8164-4881-b45f-b75c1c79859c",
            "driverName": "Driver Name",
            "deliveryNotes": Value::Null,
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };

    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    assert_eq!(request.method, Method::PATCH);
    assert_eq!(
        body.get("id").and_then(Value::as_str),
        Some("remote-order-driver-replay")
    );
    assert_eq!(
        body.get("status").and_then(Value::as_str),
        Some("delivered")
    );
    assert!(
        body.get("driver_id").is_none(),
        "stale local driver ids must not be replayed to admin status PATCH"
    );
    assert_eq!(
        body.get("driver_name").and_then(Value::as_str),
        Some("Driver Name")
    );
}

/// Founder request (Tomikro 26/10/2026): a driver change sends the driver
/// who carried the order, id and name, so the server's order follows its
/// earning. Only the change does; a plain status replay still omits it.
#[test]
fn prepare_order_request_sends_the_new_driver_of_a_driver_change() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (
                id, supabase_id, items, total_amount, total_amount_cents,
                order_type, status, sync_status, created_at, updated_at
             ) VALUES (
                'order-driver-change', 'remote-order-driver-change',
                '[]', 9.20, 920, 'delivery', 'delivered', 'pending',
                datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed delivered order");

    let item = queue_item(
        "orders",
        "UPDATE",
        "order-driver-change",
        json!({
            "orderId": "order-driver-change",
            "orderType": "delivery",
            "status": "delivered",
            "driverId": "b96b6236-8164-4881-b45f-b75c1c79859c",
            "driverName": "Driver Who Carried It",
            "driverReassigned": true,
            "previousDriverId": "0b5c9a0e-2d3f-4c55-8f1e-1c2d3e4f5a6b",
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");
    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };
    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");

    assert_eq!(
        body.get("driver_id").and_then(Value::as_str),
        Some("b96b6236-8164-4881-b45f-b75c1c79859c")
    );
    assert_eq!(
        body.get("driver_name").and_then(Value::as_str),
        Some("Driver Who Carried It")
    );
    for local_marker in ["driverReassigned", "previousDriverId"] {
        assert!(
            body.get(local_marker).is_none(),
            "{local_marker} must not leak into the API schema"
        );
    }
}

#[test]
fn prepare_order_reset_request_explicitly_clears_remote_driver() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (
                id, supabase_id, items, total_amount, total_amount_cents,
                order_type, status, sync_status, created_at, updated_at
             ) VALUES (
                'order-reset-driver', 'remote-order-reset-driver',
                '[]', 9.20, 920, 'delivery', 'pending', 'pending',
                datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed reset delivery order");

    let item = queue_item(
        "orders",
        "UPDATE",
        "order-reset-driver",
        json!({
            "orderId": "order-reset-driver",
            "orderType": "delivery",
            "status": "pending",
            "driverId": Value::Null,
            "driverName": Value::Null,
            "resetToActive": true,
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare reset request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready reset request, got {other:?}"),
    };
    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse reset request body");

    assert_eq!(body.get("status").and_then(Value::as_str), Some("pending"));
    assert_eq!(body.get("driver_id"), Some(&Value::Null));
    assert_eq!(body.get("driver_name"), Some(&Value::Null));
    assert!(
        body.get("resetToActive").is_none(),
        "local reset marker must not leak into the API schema"
    );
}

#[test]
fn order_update_replay_status_only_does_not_hydrate_local_order_payload() {
    let conn = test_connection();
    conn.execute(
            "INSERT INTO orders (
                id, supabase_id, items, total_amount, total_amount_cents,
                subtotal, subtotal_cents, delivery_fee, delivery_fee_cents,
                customer_name, customer_phone, delivery_address, order_type,
                status, payment_status, sync_status, created_at, updated_at
             ) VALUES (
                'order-sparse-update', 'remote-order-sparse-update',
                '[{\"menu_item_id\":\"00000000-0000-0000-0000-000000000001\",\"quantity\":1,\"unit_price\":7.0,\"total_price\":7.0,\"name\":\"Crepe\"}]',
                7.40, 740, 7.00, 700, 0.40, 40,
                'Anon', '6974011314', 'Xenofontos 36', 'delivery',
                'pending', 'partially_paid', 'pending', datetime('now'), '2026-04-27T19:10:02Z'
             )",
            [],
        )
        .expect("seed local delivery order");

    let item = queue_item(
        "orders",
        "UPDATE",
        "order-sparse-update",
        json!({
            "orderId": "order-sparse-update",
            "status": "pending"
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };
    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");

    assert_eq!(
        body.get("id").and_then(Value::as_str),
        Some("remote-order-sparse-update")
    );
    assert_eq!(body.get("status").and_then(Value::as_str), Some("pending"));
    assert!(
        body.get("order_type").is_none(),
        "status-only replay must not hydrate fallback order type"
    );
    assert!(
        body.get("total_amount").is_none(),
        "status-only replay must not hydrate fallback totals"
    );
    assert!(
        body.get("total_amount_cents").is_none(),
        "status-only replay must not hydrate fallback cents totals"
    );
    assert!(
        body.get("delivery_fee").is_none(),
        "status-only replay must not hydrate fallback delivery fee"
    );
    assert!(
        body.get("delivery_address").is_none(),
        "status-only replay must not hydrate fallback address"
    );
    assert!(
        body.get("items").is_none(),
        "status-only replay must not hydrate fallback order_items"
    );
}

#[test]
fn prepare_order_request_uses_repaired_remote_order_id_when_local_order_rolled_over() {
    let conn = test_connection();
    let item = queue_item(
        "orders",
        "UPDATE",
        "order-rolled-over",
        json!({
            "orderId": "order-rolled-over",
            "remoteOrderId": "remote-order-rolled-over",
            "status": "completed",
            "paymentStatus": "paid",
            "totalAmount": 7.7,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "name": "Water",
                "quantity": 1,
                "unit_price": 1.0,
                "total_price": 1.0
            }]
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };
    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");

    assert_eq!(request.method, Method::PATCH);
    assert_eq!(
        body.get("id").and_then(Value::as_str),
        Some("remote-order-rolled-over")
    );
    assert_eq!(
        body.get("status").and_then(Value::as_str),
        Some("completed")
    );
    assert_eq!(body.get("total_amount").and_then(Value::as_f64), Some(7.7));
    assert_eq!(
        body.get("items").and_then(Value::as_array).map(Vec::len),
        Some(1)
    );
}

#[test]
fn prepare_order_request_marks_missing_parent_update_as_stale() {
    let conn = test_connection();
    let item = queue_item(
        "orders",
        "UPDATE",
        "order-missing-parent",
        json!({
            "orderId": "order-missing-parent",
            "status": "completed",
            "totalAmount": 7.7,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "name": "Water",
                "quantity": 1,
                "unit_price": 1.0,
                "total_price": 1.0
            }]
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request =
        prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID).expect("prepare request");

    match request {
        RequestPreparation::Failed { reason } => {
            assert_eq!(reason, STALE_ORDER_UPDATE_PARENT_WAIT_REASON);
        }
        other => panic!("expected stale missing-parent failure, got {other:?}"),
    }
}

#[test]
fn header_correction_wire_keeps_customer_nulls_type_and_canonical_version() {
    let conn = test_connection();
    conn.execute("INSERT INTO orders(id,supabase_id,items,total_amount,status,payment_status,sync_status,created_at,updated_at) VALUES('headers','remote-headers','[]',11.5,'pending','paid','pending','now','now')",[]).unwrap();
    let payload = json!({"client_event_id":"header-event","expected_version":7,"status":"pending","orderType":"delivery","customerId":null,"customerName":"Selected","deliveryAddressId":null,"deliveryAddress":"Street","deliveryLatitude":null,"deliveryLongitude":null,"deliveryZoneId":null,"totalAmount":11.5,"deliveryFee":0});
    let item = queue_item("orders", "UPDATE", "headers", payload.clone());
    assert!(is_monetary_item(&item));
    let RequestPreparation::Ready(spec) =
        prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID).unwrap()
    else {
        panic!("header request unavailable")
    };
    let body: Value = serde_json::from_str(spec.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["expected_version"], 7);
    assert_eq!(body["order_type"], "delivery");
    assert_eq!(body["customer_name"], "Selected");
    for key in [
        "customer_id",
        "delivery_address_id",
        "delivery_latitude",
        "delivery_longitude",
        "delivery_zone_id",
    ] {
        assert!(body.get(key).unwrap().is_null(), "{key}");
    }
    assert!(body.get("payment_status").is_none());
}

#[test]
fn prepare_order_request_identified_edit_replays_frozen_body_after_local_mutation() {
    let conn = test_connection();
    conn.execute(
            "INSERT INTO orders (id, supabase_id, items, total_amount, total_amount_cents,
                subtotal, subtotal_cents, status, payment_status, sync_status, created_at, updated_at)
             VALUES ('order-frozen-edit', 'remote-frozen-edit', '[]', 10.5, 1050,
                10.5, 1050, 'pending', 'paid', 'pending', datetime('now'), datetime('now'))",
            [],
        ).expect("seed edited local order");
    let mut item = queue_item(
        "orders",
        "UPDATE",
        "order-frozen-edit",
        json!({
            "orderId": "order-frozen-edit",
            "client_event_id": "edit-event-frozen",
            "expected_version": 7,
            "status": "pending",
            "orderType": "pickup",
            "orderNotes": "Original edit notes",
            "totalAmount": 10.5,
            "total_amount_cents": 1050,
            "subtotal": 10.5,
            "subtotal_cents": 1050,
            "deliveryFee": 0,
            "delivery_fee_cents": 0,
            "discountAmount": 0,
            "discount_amount_cents": 0,
            "manual_discount_mode": null,
            "manual_discount_value": null,
            "paymentStatus": "paid",
            "paymentMethod": "cash",
            "items": [
                {"id": "edit-renderer-synthetic", "source_order_item_id": "00000000-0000-0000-0000-000000000031",
                 "menu_item_id": TEST_MENU_ITEM_ID, "name": "Original", "quantity": 1,
                 "unit_price": 6.0, "total_price": 6.0, "price_includes_vat": true},
                {"id": "local-new-line", "menu_item_id": TEST_MENU_ITEM_ID,
                 "name": "Added", "quantity": 1, "unit_price": 4.5, "total_price": 4.5}
            ]
        }),
    );
    item.created_at = "2026-10-05T12:00:00Z".to_string();
    let payload: Value = serde_json::from_str(&item.data).expect("parse frozen edit");
    let prepare = || match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare identified edit")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };
    let original = prepare();
    let body: Value =
        serde_json::from_str(original.body.as_deref().expect("body")).expect("parse outgoing body");
    assert_eq!(body["expected_version"], 7);
    assert_eq!(body["client_event_id"], "edit-event-frozen");
    assert_eq!(
        body["items"][0]["id"],
        "00000000-0000-0000-0000-000000000031"
    );
    assert!(body["items"][1].get("id").is_none());
    assert_eq!(body["items"][0]["price_includes_vat"], true);
    assert_eq!(body["total_amount_cents"], 1050);
    assert_eq!(body["delivery_fee_cents"], 0);
    assert_eq!(body["manual_discount_mode"], Value::Null);
    assert_eq!(body["order_notes"], "Original edit notes");
    assert!(
        body.get("payment_status").is_none(),
        "server ledger owns the money claim"
    );

    conn.execute(
        "UPDATE orders SET total_amount=99, total_amount_cents=9900, subtotal=97,
                subtotal_cents=9700, delivery_fee=2, delivery_fee_cents=200,
                discount_amount=5, discount_amount_cents=500, status='cancelled',
                payment_status='refunded', order_type='delivery', customer_name='Later customer',
                items='[]', sync_status='synced' WHERE id='order-frozen-edit'",
        [],
    )
    .expect("simulate later local edit");
    conn.execute(
        "INSERT INTO parity_sync_queue (id, table_name, record_id, operation, data,
                organization_id, created_at, attempts, retry_delay_ms, priority, module_type,
                conflict_strategy, version, status)
             VALUES ('later-cancel', 'orders', 'order-frozen-edit', 'UPDATE', ?1, 'org-1',
                '2026-10-05T12:01:00Z', 0, 1000, 0, 'orders', 'server-wins', 1, 'pending')",
        [json!({"orderId":"order-frozen-edit", "status":"cancelled"}).to_string()],
    )
    .expect("queue later cancellation");
    let replay = prepare();
    assert_eq!(
        replay.body, original.body,
        "exact replay cannot acquire a new server hash"
    );
    assert_eq!(replay.method, Method::PATCH);
    assert_eq!(replay.endpoint, "/api/pos/orders");
}

#[test]
fn prepare_order_request_identified_edit_refuses_missing_frozen_status() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (id, supabase_id, items, total_amount, status)
             VALUES ('edit-no-status', 'remote-edit-no-status', '[]', 6, 'pending')",
        [],
    )
    .expect("seed parent");
    let item = queue_item(
        "orders",
        "UPDATE",
        "edit-no-status",
        json!({
            "client_event_id": "edit-no-status-event", "expected_version": 1,
            "items": [{"menu_item_id": TEST_MENU_ITEM_ID, "quantity":1, "unit_price":6}]
        }),
    );
    let payload = serde_json::from_str(&item.data).expect("parse payload");
    match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID).expect("prepare") {
        RequestPreparation::Failed { reason } => assert!(reason.contains("missing status")),
        other => panic!("must not hydrate changing parent status: {other:?}"),
    }
}

#[test]
fn prepare_order_request_identified_edit_is_not_rebased_by_failed_status_cleanup() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (id, supabase_id, items, total_amount, status, sync_status)
             VALUES ('edit-conflict', 'remote-edit-conflict', '[]', 6, 'cancelled', 'synced')",
        [],
    )
    .expect("seed changed parent");
    let payload = json!({"client_event_id":"edit-conflict-event", "expected_version":1,
        "status":"pending", "items":[{"menu_item_id":TEST_MENU_ITEM_ID,"quantity":1,"unit_price":6}]
    })
    .to_string();
    conn.execute(
            "INSERT INTO parity_sync_queue (id, table_name, record_id, operation, data,
                organization_id, created_at, attempts, retry_delay_ms, priority, module_type,
                conflict_strategy, version, status, error_message)
             VALUES ('failed-edit', 'orders', 'edit-conflict', 'UPDATE', ?1, 'org-1',
                '2026-10-05T12:01:00Z', 1, 1000, 0, 'orders', 'server-wins', 1, 'failed',
                'HTTP 400: Invalid status transition: Cannot transition from cancelled to pending')",
            [&payload],
        ).expect("seed failed identified edit");
    assert_eq!(
        cleanup_superseded_synced_order_status_updates_in_transaction(&conn).expect("cleanup"),
        0
    );
    let retained: (String, String) = conn
        .query_row(
            "SELECT data, status FROM parity_sync_queue WHERE id='failed-edit'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read unchanged event");
    assert_eq!(retained, (payload, "failed".into()));
}

#[test]
fn prepare_order_request_identified_edit_keeps_complete_manual_and_fractional_lines() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (id, supabase_id, items, total_amount, status)
             VALUES ('edit-manual-line', 'remote-edit-manual-line', '[]', 4.5, 'pending')",
        [],
    )
    .expect("seed parent");
    let item = queue_item(
        "orders",
        "UPDATE",
        "edit-manual-line",
        json!({
            "client_event_id":"edit-manual-event", "expected_version":1, "status":"pending",
            "items":[{"id":"00000000-0000-0000-0000-000000000032", "menu_item_id":null,
                "name":"Measured manual item", "quantity":0.5, "unit_price":9, "total_price":4.5}]
        }),
    );
    let payload = serde_json::from_str(&item.data).expect("parse payload");
    match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID).expect("prepare") {
        RequestPreparation::Ready(spec) => {
            let body: Value =
                serde_json::from_str(spec.body.as_deref().expect("body")).expect("parse body");
            assert_eq!(
                body["items"][0]["id"],
                "00000000-0000-0000-0000-000000000032"
            );
            assert_eq!(body["items"][0]["quantity"], 0.5);
            assert_eq!(body["items"][0]["unit_price"], 9.0);
            assert!(body["items"][0]["menu_item_id"].is_null());
        }
        other => panic!("atomic editor requires the complete snapshot: {other:?}"),
    }
}

#[test]
fn prepare_order_request_prefers_current_local_order_over_stale_payload() {
    let conn = test_connection();
    conn.execute(
            "INSERT INTO orders (
                id, supabase_id, items, total_amount, total_amount_cents,
                subtotal, subtotal_cents, delivery_fee, delivery_fee_cents,
                customer_name, customer_phone, delivery_address, order_type,
                status, payment_status, sync_status, created_at, updated_at
             ) VALUES (
                'order-stale-payload', 'remote-order-stale-payload',
                '[{\"menu_item_id\":\"00000000-0000-0000-0000-000000000001\",\"quantity\":1,\"unit_price\":6.0,\"total_price\":6.0,\"name\":\"Chicken\"}]',
                7.56, 756, 6.00, 600, 1.56, 156,
                'Mparoutas', '2310840576', 'Asklipiou 10', 'delivery',
                'pending', 'partially_paid', 'pending', datetime('now'), '2026-04-27T20:04:22Z'
             )",
            [],
        )
        .expect("seed local delivery order");

    let item = queue_item(
        "orders",
        "UPDATE",
        "order-stale-payload",
        json!({
            "orderId": "order-stale-payload",
            "status": "pending",
            "orderType": "pickup",
            "totalAmount": 6.0,
            "total_amount_cents": 600,
            "deliveryFee": 0.0,
            "delivery_fee_cents": 0
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };
    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");

    assert_eq!(
        body.get("order_type").and_then(Value::as_str),
        Some("delivery")
    );
    assert_eq!(
        body.get("total_amount_cents").and_then(Value::as_i64),
        Some(756)
    );
    assert_eq!(
        body.get("delivery_fee_cents").and_then(Value::as_i64),
        Some(156)
    );
    assert_eq!(
        body.get("delivery_address").and_then(Value::as_str),
        Some("Asklipiou 10")
    );
}

#[test]
fn prepare_order_request_rebases_stale_metadata_update_to_newer_queued_cancellation() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (
                id, supabase_id, items, total_amount, status, sync_status,
                created_at, updated_at
             ) VALUES (
                'order-cancel-race', 'remote-order-cancel-race', '[]',
                27.0, 'cancelled', 'pending', datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed locally cancelled order");

    conn.execute(
        "INSERT INTO parity_sync_queue (
                id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, retry_delay_ms, priority, module_type,
                conflict_strategy, version, status
             ) VALUES (
                'queue-stale-assignment', 'orders', 'order-cancel-race', 'UPDATE',
                ?1, 'org-1', '2026-07-30T08:12:13.961442600+00:00',
                0, 1000, 0, 'orders', 'server-wins', 1, 'pending'
             ), (
                'queue-newer-cancellation', 'orders', 'order-cancel-race', 'UPDATE',
                ?2, 'org-1', '2026-07-30T08:12:22.574601000+00:00',
                0, 1000, 0, 'orders', 'server-wins', 1, 'pending'
             )",
        params![
            json!({
                "orderId": "order-cancel-race",
                "orderType": "delivery",
                "status": "delivered",
                "driverId": "driver-wolt",
                "driverName": "WOLT WOLT",
                "deliveryNotes": null
            })
            .to_string(),
            json!({
                "orderId": "order-cancel-race",
                "status": "cancelled",
                "cancellationReason": "Operator cancelled",
                "cancelled_at": "2026-07-30T08:12:22.574601000+00:00"
            })
            .to_string()
        ],
    )
    .expect("seed ordered status updates");

    let item = dequeue(&conn)
        .expect("dequeue stale assignment")
        .expect("stale assignment row");
    assert_eq!(item.id, "queue-stale-assignment");
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse assignment payload");

    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare stale assignment replay")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };
    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");

    assert_eq!(
        body.get("status").and_then(Value::as_str),
        Some("cancelled")
    );
    assert_eq!(
        body.get("driver_name").and_then(Value::as_str),
        Some("WOLT WOLT")
    );
}

#[test]
fn prepare_order_request_keeps_cancellation_before_queued_reactivation() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (
                id, supabase_id, items, total_amount, status, sync_status,
                created_at, updated_at
             ) VALUES (
                'order-reactivation-race', 'remote-order-reactivation-race', '[]',
                27.0, 'pending', 'pending', datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed locally reactivated order");

    conn.execute(
        "INSERT INTO parity_sync_queue (
                id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, retry_delay_ms, priority, module_type,
                conflict_strategy, version, status
             ) VALUES (
                'queue-cancellation', 'orders', 'order-reactivation-race', 'UPDATE',
                ?1, 'org-1', '2026-07-30T08:12:13.961442600+00:00',
                0, 1000, 0, 'orders', 'server-wins', 1, 'pending'
             ), (
                'queue-reactivation', 'orders', 'order-reactivation-race', 'UPDATE',
                ?2, 'org-1', '2026-07-30T08:12:22.574601000+00:00',
                0, 1000, 0, 'orders', 'server-wins', 1, 'pending'
             )",
        params![
            json!({
                "orderId": "order-reactivation-race",
                "status": "cancelled",
                "cancellationReason": "Operator cancelled"
            })
            .to_string(),
            json!({
                "orderId": "order-reactivation-race",
                "status": "pending",
                "cancellationReason": null,
                "cancelled_at": null
            })
            .to_string()
        ],
    )
    .expect("seed cancellation and reactivation");

    let item = dequeue(&conn)
        .expect("dequeue cancellation")
        .expect("cancellation row");
    assert_eq!(item.id, "queue-cancellation");
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse cancellation payload");

    let request = match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare cancellation replay")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };
    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");

    assert_eq!(
        body.get("status").and_then(Value::as_str),
        Some("cancelled")
    );
}

#[test]
fn cleanup_superseded_synced_order_status_updates_rebases_failed_metadata_row() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (
                id, supabase_id, items, total_amount, status, sync_status,
                created_at, updated_at
             ) VALUES (
                'order-failed-cancel-race', 'remote-order-failed-cancel-race', '[]',
                27.0, 'cancelled', 'synced', datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed synced cancelled order");

    conn.execute(
            "INSERT INTO parity_sync_queue (
                id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, last_attempt, error_message, retry_delay_ms,
                priority, module_type, conflict_strategy, version, status
             ) VALUES (
                'queue-failed-assignment', 'orders', 'order-failed-cancel-race', 'UPDATE',
                ?1, 'org-1', '2026-07-30T08:12:13.961442600+00:00',
                1, '2026-07-30T08:12:57.962983400+00:00',
                'HTTP 400: Invalid status transition: Cannot transition from cancelled to delivered',
                2248, 0, 'orders', 'server-wins', 1, 'failed'
             )",
            params![json!({
                "orderId": "order-failed-cancel-race",
                "orderType": "delivery",
                "status": "delivered",
                "driverId": "driver-wolt",
                "driverName": "WOLT WOLT",
                "deliveryNotes": null
            })
            .to_string()],
        )
        .expect("seed failed stale assignment");

    let handled = cleanup_superseded_synced_order_status_updates(&conn)
        .expect("repair failed stale assignment");
    assert_eq!(handled, 1);

    let (status, data, attempts, error_message): (String, String, i64, Option<String>) = conn
        .query_row(
            "SELECT status, data, attempts, error_message
                 FROM parity_sync_queue
                 WHERE id = 'queue-failed-assignment'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("read repaired assignment row");
    let payload = serde_json::from_str::<Value>(&data).expect("parse repaired payload");

    assert_eq!(status, "pending");
    assert_eq!(attempts, 0);
    assert_eq!(error_message, None);
    assert_eq!(
        payload.get("status").and_then(Value::as_str),
        Some("cancelled")
    );
    assert_eq!(
        payload.get("driverName").and_then(Value::as_str),
        Some("WOLT WOLT")
    );
    assert_eq!(
        payload.get("syncRecoveryReason").and_then(Value::as_str),
        Some(SUPERSEDED_ORDER_STATUS_REBASE_REASON)
    );
}

#[test]
#[serial_test::serial]
fn renderer_claim_atomically_rechecks_repair_settlement_ownership_after_writer_commit() {
    let (fixture, setup) = FileBackedTestDb::new("renderer-claim-owner-race");
    setup
        .execute_batch(
            "INSERT INTO orders (
                     id, supabase_id, items, total_amount, status, sync_status,
                     order_context, created_at, updated_at
                 ) VALUES (
                     'race-repair-order', 'race-repair-remote', '[]', 9.50,
                     'pending', 'pending', NULL, datetime('now'), datetime('now')
                 ), (
                     'race-normal-order', 'race-normal-remote', '[]', 4.79,
                     'pending', 'pending', NULL, datetime('now'), datetime('now')
                 );

                 INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, retry_delay_ms, priority, module_type,
                     conflict_strategy, version, claim_generation, status
                 ) VALUES (
                     'race-repair-queue', ' Orders ', 'race-repair-remote', 'UPDATE',
                     '{\"status\":\"ready\"}', 'org-race', '2026-08-26T07:00:00Z',
                     0, 1000, 100, ' Orders ', 'server-wins', 1, 0, 'pending'
                 ), (
                     'race-normal-queue', 'orders', 'race-normal-order', 'UPDATE',
                     '{\"status\":\"ready\"}', 'org-race', '2026-08-26T07:00:01Z',
                     0, 1000, 1, 'orders', 'server-wins', 1, 0, 'pending'
                 );",
        )
        .expect("seed claim race");
    let repair_before = full_queue_row_fingerprint(&setup, "race-repair-queue");

    let mut writer = fixture.open_race_connection();
    let worker = fixture.open_race_connection();
    let transaction = writer
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .expect("begin competing owner update");
    transaction
        .execute(
            "UPDATE orders
                 SET order_context = '  RePaIr_SeTtLeMeNt  '
                 WHERE id = 'race-repair-order'",
            [],
        )
        .expect("stage repair settlement ownership");

    RENDERER_RACE_WAITING_ON_WRITE.store(false, std::sync::atomic::Ordering::SeqCst);
    let claim = std::thread::spawn(move || renderer_dequeue(&worker));
    wait_until_renderer_write_is_blocked();
    transaction
        .commit()
        .expect("commit repair settlement owner");

    let claimed = claim
        .join()
        .expect("join renderer claimant")
        .expect("claim queue row")
        .expect("normal row remains claimable");
    assert_eq!(claimed.id, "race-normal-queue");
    assert_eq!(claimed.status, "processing");
    assert_eq!(claimed.claim_generation, 1);
    assert_eq!(
        full_queue_row_fingerprint(&setup, "race-repair-queue"),
        repair_before,
        "claim-time ownership change must leave the settlement queue row byte-for-byte unchanged"
    );
}

#[test]
#[serial_test::serial]
fn superseded_cleanup_rechecks_repair_settlement_ownership_at_delete_boundary() {
    let (fixture, setup) = FileBackedTestDb::new("renderer-cleanup-owner-race");
    setup
        .execute_batch(
            "INSERT INTO orders (
                     id, supabase_id, items, total_amount, status, sync_status,
                     order_context, created_at, updated_at
                 ) VALUES (
                     'cleanup-race-order', 'cleanup-race-remote', '[]', 9.50,
                     'completed', 'synced', NULL, datetime('now'), datetime('now')
                 );

                 INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, last_attempt, error_message, retry_delay_ms,
                     priority, module_type, conflict_strategy, version, claim_generation, status
                 ) VALUES (
                     'cleanup-race-queue', 'orders', 'cleanup-race-order', 'UPDATE',
                     '{\"orderId\":\"cleanup-race-order\",\"status\":\"pending\"}',
                     'org-race', '2026-08-26T07:00:00Z', 1,
                     '2026-08-26T07:01:00Z', 'HTTP 400: Invalid status transition',
                     1000, 1, 'orders', 'server-wins', 1, 0, 'failed'
                 );",
        )
        .expect("seed cleanup race");
    let queue_before = full_queue_row_fingerprint(&setup, "cleanup-race-queue");

    let mut writer = fixture.open_race_connection();
    let worker = fixture.open_race_connection();
    let transaction = writer
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .expect("begin competing cleanup owner update");
    transaction
        .execute(
            "UPDATE orders
                 SET order_context = '  REPAIR_SETTLEMENT  '
                 WHERE id = 'cleanup-race-order'",
            [],
        )
        .expect("stage cleanup repair ownership");

    RENDERER_RACE_WAITING_ON_WRITE.store(false, std::sync::atomic::Ordering::SeqCst);
    let cleanup =
        std::thread::spawn(move || cleanup_superseded_synced_order_status_updates(&worker));
    wait_until_renderer_write_is_blocked();
    transaction.commit().expect("commit cleanup repair owner");

    assert_eq!(
        cleanup
            .join()
            .expect("join cleanup worker")
            .expect("run superseded cleanup"),
        0
    );
    assert_eq!(
        full_queue_row_fingerprint(&setup, "cleanup-race-queue"),
        queue_before,
        "cleanup mutation must revalidate ownership after waiting for the writer"
    );
}

#[test]
fn renderer_surfaces_and_mutators_exclude_normalized_repair_financial_owners() {
    let conn = test_connection();
    conn.execute_batch(
        "INSERT INTO orders (
                 id, supabase_id, items, total_amount, status, sync_status,
                 order_context, created_at, updated_at
             ) VALUES (
                 'renderer-owner-repair', 'renderer-owner-repair-remote', '[]', 9.50,
                 'ready', 'synced', '  RePaIr_SeTtLeMeNt  ', datetime('now'), datetime('now')
             ), (
                 'renderer-owner-normal', 'renderer-owner-normal-remote', '[]', 4.79,
                 'pending', 'pending', NULL, datetime('now'), datetime('now')
             );

             INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, currency, status,
                 sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 'renderer-owner-repair-payment', 'renderer-owner-repair', 'cash',
                 9.50, 950, 'EUR', 'completed', 'failed', 'failed',
                 datetime('now'), datetime('now')
             ), (
                 'renderer-owner-normal-payment', 'renderer-owner-normal', 'cash',
                 4.79, 479, 'EUR', 'completed', 'failed', 'failed',
                 datetime('now'), datetime('now')
             );

             INSERT INTO payment_adjustments (
                 id, payment_id, order_id, adjustment_type, amount, reason,
                 sync_state, created_at, updated_at
             ) VALUES (
                 'renderer-owner-repair-adjustment', 'renderer-owner-repair-payment',
                 'renderer-owner-repair', 'refund', 1.00, 'repair adjustment sentinel',
                 'failed', datetime('now'), datetime('now')
             );",
    )
    .expect("seed renderer ownership graph");

    for (id, table_name, record_id, status, priority, module_type) in [
        (
            "renderer-case-module-repair",
            " Orders ",
            "renderer-owner-repair-remote",
            "pending",
            100,
            " Repairs ",
        ),
        (
            "renderer-owned-order",
            " Orders ",
            "renderer-owner-repair-remote",
            "pending",
            90,
            " Orders ",
        ),
        (
            "renderer-owned-payment",
            " Payments ",
            "renderer-owner-repair-payment",
            "failed",
            80,
            "payments",
        ),
        (
            "renderer-owned-order-payment",
            " order_payments ",
            "renderer-owner-repair-payment",
            "conflict",
            70,
            "payments",
        ),
        (
            "renderer-owned-adjustment",
            " Payment_Adjustments ",
            "renderer-owner-repair-adjustment",
            "failed",
            60,
            "payments",
        ),
        (
            "renderer-normal-order",
            "orders",
            "renderer-owner-normal",
            "pending",
            2,
            "orders",
        ),
        (
            "renderer-normal-payment",
            "payments",
            "renderer-owner-normal-payment",
            "failed",
            1,
            "payments",
        ),
    ] {
        conn.execute(
            "INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, last_attempt, error_message, next_retry_at,
                     retry_delay_ms, priority, module_type, conflict_strategy, version,
                     claim_generation, status
                 ) VALUES (
                     ?1, ?2, ?3, 'UPDATE', '{\"sentinel\":true}', 'renderer-owner-org',
                     '2026-08-26T07:00:00Z', 5, '2026-08-26T07:01:00Z',
                     'renderer owner error sentinel', NULL,
                     64000, ?5, ?6, 'manual', 7, 4, ?4
                 )",
            params![id, table_name, record_id, status, priority, module_type],
        )
        .expect("seed renderer queue ownership row");
    }

    let repair_queue_ids = [
        "renderer-case-module-repair",
        "renderer-owned-order",
        "renderer-owned-payment",
        "renderer-owned-order-payment",
        "renderer-owned-adjustment",
    ];
    let repair_queue_before = repair_queue_ids
        .iter()
        .map(|id| full_queue_row_fingerprint(&conn, id))
        .collect::<Vec<_>>();
    let payment_before = full_order_payment_row_fingerprint(&conn, "renderer-owner-repair-payment");
    let adjustment_before: (String, String, String, String, f64, String) = conn
        .query_row(
            "SELECT id, payment_id, order_id, adjustment_type, amount, reason
                 FROM payment_adjustments
                 WHERE id = 'renderer-owner-repair-adjustment'",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .expect("fingerprint repair adjustment");

    assert_eq!(
        renderer_peek(&conn)
            .expect("peek renderer queue")
            .map(|item| item.id),
        Some("renderer-normal-order".to_string())
    );
    assert_eq!(
        renderer_get_length(&conn).expect("renderer queue length"),
        2
    );
    let status = renderer_get_status(&conn).expect("renderer queue status");
    assert_eq!(
        (
            status.total,
            status.pending,
            status.failed,
            status.conflicts
        ),
        (2, 1, 1, 0)
    );
    let actionable = renderer_list_actionable_items(
        &conn,
        &QueueListQuery {
            module_type: None,
            limit: Some(50),
        },
    )
    .expect("list renderer queue")
    .into_iter()
    .map(|item| item.id)
    .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        actionable,
        [
            "renderer-normal-order".to_string(),
            "renderer-normal-payment".to_string()
        ]
        .into_iter()
        .collect()
    );

    assert_eq!(
        renderer_retry_item(&conn, "renderer-case-module-repair").unwrap_err(),
        "REPAIR_TYPED_CONFLICT_REQUIRED"
    );
    for item_id in [
        "renderer-owned-order",
        "renderer-owned-payment",
        "renderer-owned-order-payment",
        "renderer-owned-adjustment",
    ] {
        assert_eq!(
            renderer_retry_item(&conn, item_id).unwrap_err(),
            "REPAIR_SETTLEMENT_ROUTE_REQUIRED"
        );
    }
    assert_eq!(
        renderer_retry_items_by_module(&conn, "payments")
            .expect("retry normal payment module")
            .retried,
        1
    );

    for (entity_type, entity_id) in [
        ("orders", "renderer-owner-repair-remote"),
        ("payments", "renderer-owner-repair-payment"),
        ("payment_adjustments", "renderer-owner-repair-adjustment"),
        ("orders", "renderer-owner-normal"),
    ] {
        log_conflict(
            &conn,
            "UPDATE",
            entity_id,
            entity_type,
            1,
            2,
            "conflict payload sentinel",
            "manual",
            true,
            false,
        )
        .expect("seed conflict audit entry");
    }
    let renderer_conflicts =
        renderer_list_conflict_audit_entries(&conn, 50).expect("list renderer conflict audit");
    assert_eq!(renderer_conflicts.len(), 1);
    assert_eq!(renderer_conflicts[0].entity_id, "renderer-owner-normal");

    renderer_clear(&conn).expect("clear renderer-owned generic rows");
    let repair_queue_after = repair_queue_ids
        .iter()
        .map(|id| full_queue_row_fingerprint(&conn, id))
        .collect::<Vec<_>>();
    assert_eq!(repair_queue_after, repair_queue_before);
    assert_eq!(
        renderer_get_length(&conn).expect("renderer length after clear"),
        0
    );
    assert_eq!(
        full_order_payment_row_fingerprint(&conn, "renderer-owner-repair-payment"),
        payment_before
    );
    let adjustment_after: (String, String, String, String, f64, String) = conn
        .query_row(
            "SELECT id, payment_id, order_id, adjustment_type, amount, reason
                 FROM payment_adjustments
                 WHERE id = 'renderer-owner-repair-adjustment'",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .expect("read repair adjustment after renderer operations");
    assert_eq!(adjustment_after, adjustment_before);
}

#[test]
fn poison_inserted_after_outer_quarantine_is_counted_only_at_atomic_claim() {
    let conn = test_connection();
    let mut quarantined =
        quarantine_reserved_repair_lookalikes(&conn).expect("empty outer quarantine");
    assert_eq!(quarantined, 0);
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, last_attempt, retry_delay_ms, priority,
                 module_type, conflict_strategy, version, claim_generation, status
             ) VALUES (
                 'outer-recovery-gap-poison', '\u{2003}repairs\u{2003}',
                 'outer-recovery-gap-private-record', 'UPDATE',
                 'outer-recovery-gap-private-payload', 'outer-recovery-gap-org',
                 '2000-01-01T00:00:00Z', 2, '2000-01-01T00:00:00Z', 1000,
                 100, '\u{2003}orders\u{2003}', 'manual', 1, 6, 'processing'
             )",
        [],
    )
    .expect("insert poison between outer quarantine and recovery");
    let before_recovery = full_queue_row_fingerprint(&conn, "outer-recovery-gap-poison");
    assert_eq!(
        recover_stale_processing_items(&conn).expect("run semantically fenced recovery"),
        0
    );
    assert_eq!(
        full_queue_row_fingerprint(&conn, "outer-recovery-gap-poison"),
        before_recovery,
        "recovery must not hide an uncounted quarantine transition"
    );
    let (item, claim_quarantined) =
        dequeue_with_quarantine_count(&conn).expect("run counted atomic claim");
    quarantined += claim_quarantined;
    assert!(item.is_none());
    assert_eq!(quarantined, 1);
    assert_eq!(
        conn.query_row(
            "SELECT status, claim_generation FROM parity_sync_queue
                 WHERE id = 'outer-recovery-gap-poison'",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .expect("read recovery-gap quarantine"),
        ("failed".to_string(), 7)
    );
}

#[test]
fn terminal_auth_classifier_accepts_only_bounded_canonical_codes() {
    assert!(parse_parity_terminal_auth_failure(
        401,
        r#"{"success":false,"code":"terminal_inactive","terminalActive":false}"#,
    )
    .is_some());
    for (status, body) in [
        (
            401,
            r#"{"success":false,"error":"private auth sentinel"}"#.to_string(),
        ),
        (
            403,
            r#"{"success":false,"code":"private_provider_code"}"#.to_string(),
        ),
        (
            500,
            r#"{"success":false,"code":"terminal_inactive"}"#.to_string(),
        ),
        (
            401,
            format!(
                r#"{{"success":false,"code":"terminal_inactive","padding":"{}"}}"#,
                "x".repeat(17 * 1024)
            ),
        ),
    ] {
        assert!(
            parse_parity_terminal_auth_failure(status, &body).is_none(),
            "unbounded/noncanonical auth payload was classified"
        );
    }
}

#[tokio::test]
#[serial_test::serial]
async fn renderer_safe_preserves_repair_rows_while_internal_prepass_quarantines_lookalikes() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, items, total_amount, status, sync_status,
                 created_at, updated_at
             ) VALUES (
                 'order-renderer-repair-cleanup', 'remote-renderer-repair-cleanup',
                 '[]', 27.0, 'cancelled', 'synced', datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed synced order that activates superseded cleanup");

    for (id, table_name, record_id, module_type, data) in [
        (
            "repair-module-half-cleanup",
            "orders",
            "order-renderer-repair-cleanup",
            "repairs",
            json!({
                "orderId": "order-renderer-repair-cleanup",
                "orderType": "delivery",
                "status": "delivered",
                "driverName": "repair-module-half-driver-sentinel",
                "ciphertext": "repair-module-half-ciphertext-sentinel"
            })
            .to_string(),
        ),
        (
            "repair-exact-cleanup-control",
            "repairs",
            "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
            "repairs",
            json!({"ciphertext": "repair-exact-ciphertext-sentinel"}).to_string(),
        ),
        (
            "repair-table-half-cleanup-control",
            "repair_attachments",
            "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
            "orders",
            json!({"ciphertext": "repair-table-half-ciphertext-sentinel"}).to_string(),
        ),
    ] {
        conn.execute(
            "INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, last_attempt, error_message, next_retry_at,
                     retry_delay_ms, priority, module_type, conflict_strategy, version,
                     repair_aggregate_id, claim_generation, status
                 ) VALUES (
                     ?1, ?2, ?3, 'UPDATE', ?4, 'repair-renderer-private-org',
                     '2026-08-26T07:00:00Z', 7, '2026-08-26T07:01:00Z',
                     'HTTP 400: Invalid status transition: repair-renderer-private-error',
                     '2026-08-27T07:00:00Z',
                     64000, 9, ?5, 'server-wins', 11,
                     'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa', 5, 'failed'
                 )",
            params![id, table_name, record_id, data, module_type],
        )
        .expect("seed repair-shaped queue row");
    }

    let item_ids = [
        "repair-module-half-cleanup",
        "repair-exact-cleanup-control",
        "repair-table-half-cleanup-control",
    ];
    let before = item_ids
        .iter()
        .map(|item_id| full_queue_row_fingerprint(&conn, item_id))
        .collect::<Vec<_>>();
    let db = std::sync::Mutex::new(conn);

    let result = process_queue_renderer_safe(&db, "http://127.0.0.1:9", "test-api-key")
        .await
        .expect("renderer-safe process must not require repair transport");
    assert_eq!(result.processed, 0);

    let conn = db.lock().expect("lock queue after renderer-safe process");
    let after = item_ids
        .iter()
        .map(|item_id| full_queue_row_fingerprint(&conn, item_id))
        .collect::<Vec<_>>();
    assert_eq!(
        after, before,
        "renderer-safe pre-dequeue path mutated repair data"
    );
    drop(conn);

    let result = process_queue(&db, "http://127.0.0.1:9", "test-api-key")
        .await
        .expect("internal process must quarantine rather than rewrite malformed repair rows");
    assert_eq!(result.processed, 0);
    let conn = db.lock().expect("lock queue after internal process");
    assert_eq!(
        full_queue_row_fingerprint(&conn, "repair-exact-cleanup-control"),
        before[1],
        "internal prepass must preserve canonical native repair state"
    );
    for (id, expected_payload) in [
        (
            "repair-module-half-cleanup",
            json!({
                "orderId": "order-renderer-repair-cleanup",
                "orderType": "delivery",
                "status": "delivered",
                "driverName": "repair-module-half-driver-sentinel",
                "ciphertext": "repair-module-half-ciphertext-sentinel"
            })
            .to_string(),
        ),
        (
            "repair-table-half-cleanup-control",
            json!({"ciphertext": "repair-table-half-ciphertext-sentinel"}).to_string(),
        ),
    ] {
        let (status, error, next_retry_at, payload, generation): (
            String,
            Option<String>,
            Option<String>,
            String,
            i64,
        ) = conn
            .query_row(
                "SELECT status, error_message, next_retry_at, data, claim_generation
                       FROM parity_sync_queue WHERE id = ?1",
                [id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .expect("read internally quarantined lookalike");
        assert_eq!(status, "failed");
        assert_eq!(error.as_deref(), Some(REPAIR_RESERVED_OWNER_QUARANTINED));
        assert!(next_retry_at.is_none());
        assert_eq!(
            payload, expected_payload,
            "quarantine rewrote private payload"
        );
        assert_eq!(generation, 5, "an inactive failed row needs no claim fence");
    }
}

#[test]
fn clear_unsynced_items_deletes_only_generic_owned_rows() {
    let conn = test_connection();
    const REPAIR_ID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    for (id, table_name, module_type) in [
        ("clear-generic", "payments", "orders"),
        ("clear-module-half", "payments", "repairs"),
        ("clear-exact-repair", "repairs", "repairs"),
        ("clear-table-half", "repair_attachments", "orders"),
    ] {
        conn.execute(
            "INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, retry_delay_ms, priority, module_type,
                     conflict_strategy, version, repair_aggregate_id, status
                 ) VALUES (
                     ?1, ?2, 'co-keyed-payment', 'INSERT', '{\"sentinel\":true}',
                     'repair-clear-org', '2026-08-26T07:00:00Z', 3, 1000, 1,
                     ?3, 'manual', 4, ?4, 'failed'
                 )",
            params![id, table_name, module_type, REPAIR_ID],
        )
        .expect("seed clear ownership row");
    }
    let module_half_before =
        full_queue_row_fingerprint(&conn, "clear-module-half").expect("module-half row");
    let exact_before = full_queue_row_fingerprint(&conn, "clear-exact-repair").expect("exact row");
    let table_half_before =
        full_queue_row_fingerprint(&conn, "clear-table-half").expect("table-half row");

    assert_eq!(
        clear_unsynced_items(&conn, "payments", "co-keyed-payment")
            .expect("clear generic payment rows"),
        1
    );
    assert!(full_queue_row_fingerprint(&conn, "clear-generic").is_none());
    assert_eq!(
        full_queue_row_fingerprint(&conn, "clear-module-half").as_deref(),
        Some(module_half_before.as_str())
    );

    assert_eq!(
        clear_unsynced_items(&conn, "repairs", "co-keyed-payment")
            .expect("attempt exact repair clear"),
        0
    );
    assert_eq!(
        clear_unsynced_items(&conn, "repair_attachments", "co-keyed-payment")
            .expect("attempt table-half clear"),
        0
    );
    assert_eq!(
        full_queue_row_fingerprint(&conn, "clear-exact-repair").as_deref(),
        Some(exact_before.as_str())
    );
    assert_eq!(
        full_queue_row_fingerprint(&conn, "clear-table-half").as_deref(),
        Some(table_half_before.as_str())
    );
}

#[test]
fn generic_failed_requeue_preserves_all_repair_owned_shapes() {
    let conn = test_connection();
    const REPAIR_ID: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    for (id, table_name, module_type) in [
        ("requeue-generic", "orders", "orders"),
        ("requeue-module-half", "payments", "repairs"),
        ("requeue-exact", "repairs", "repairs"),
        ("requeue-table-half", "repair_attachments", "orders"),
    ] {
        conn.execute(
            "INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, last_attempt, error_message, next_retry_at,
                     retry_delay_ms, priority, module_type, conflict_strategy, version,
                     repair_aggregate_id, claim_generation, status
                 ) VALUES (
                     ?1, ?2, ?1, 'UPDATE', '{\"ciphertext\":\"private\"}',
                     'repair-requeue-org', '2026-08-26T07:00:00Z', 8,
                     '2026-08-26T07:01:00Z', 'HTTP 429 rate limit exceeded',
                     '2026-08-27T07:00:00Z', 64000, 5, ?3, 'manual', 9,
                     ?4, 6, 'failed'
                 )",
            params![id, table_name, module_type, REPAIR_ID],
        )
        .expect("seed failed ownership row");
    }
    let repair_ids = ["requeue-module-half", "requeue-exact", "requeue-table-half"];
    let repair_before = repair_ids
        .iter()
        .map(|id| full_queue_row_fingerprint(&conn, id))
        .collect::<Vec<_>>();
    let queue_ids = [
        "requeue-generic".to_string(),
        "requeue-module-half".to_string(),
        "requeue-exact".to_string(),
        "requeue-table-half".to_string(),
    ];

    let result = requeue_failed_items(&conn, &queue_ids, "test generic recovery")
        .expect("requeue generic rows");
    assert_eq!(result.retried, 1);
    let generic_status: String = conn
        .query_row(
            "SELECT status FROM parity_sync_queue WHERE id = 'requeue-generic'",
            [],
            |row| row.get(0),
        )
        .expect("generic status");
    assert_eq!(generic_status, "pending");
    let repair_after = repair_ids
        .iter()
        .map(|id| full_queue_row_fingerprint(&conn, id))
        .collect::<Vec<_>>();
    assert_eq!(repair_after, repair_before);
}

#[test]
fn stale_recovery_splits_generic_and_exact_native_from_unsafe_repair_shapes() {
    let conn = test_connection();
    const ORG_ID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const REPAIR_ID: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    const EXACT_ID: &str = "11111111-1111-4111-8111-111111111111";
    const MALFORMED_ID: &str = "22222222-2222-4222-8222-222222222222";
    for (id, table_name, module_type, record_id, operation, organization_id) in [
        (
            "stale-generic",
            "orders",
            "orders",
            "stale-generic",
            "UPDATE",
            "generic-stale-org",
        ),
        (EXACT_ID, "repairs", "repairs", REPAIR_ID, "INSERT", ORG_ID),
        (
            MALFORMED_ID,
            "repairs",
            "repairs",
            REPAIR_ID,
            "UPDATE",
            ORG_ID,
        ),
        (
            "stale-module-half",
            "payments",
            "repairs",
            "stale-module-half",
            "UPDATE",
            "repair-stale-org",
        ),
        (
            "stale-table-half",
            "repair_attachments",
            "orders",
            "stale-table-half",
            "UPDATE",
            "repair-stale-org",
        ),
    ] {
        conn.execute(
            "INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, last_attempt, retry_delay_ms, priority,
                     module_type, conflict_strategy, version, repair_aggregate_id,
                     claim_generation, status
                 ) VALUES (
                     ?1, ?2, ?4, ?5, '{\"ciphertext\":\"stale-private\"}',
                     ?6, '2026-08-20T07:00:00Z', 2,
                     '2026-08-20T07:01:00Z', 1000, 1, ?3, 'manual', 3,
                     ?7, 7, 'processing'
                 )",
            params![
                id,
                table_name,
                module_type,
                record_id,
                operation,
                organization_id,
                REPAIR_ID
            ],
        )
        .expect("seed stale ownership row");
    }
    let malformed_before = full_queue_row_fingerprint(&conn, MALFORMED_ID);
    assert_eq!(
        quarantine_reserved_repair_lookalikes(&conn).expect("quarantine stale semantic owners"),
        2
    );
    assert_eq!(
        recover_stale_processing_items(&conn).expect("recover stale rows"),
        2
    );
    for id in ["stale-generic", EXACT_ID] {
        let (status, generation): (String, i64) = conn
            .query_row(
                "SELECT status, claim_generation FROM parity_sync_queue WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("read recovered row");
        assert_eq!(status, "pending");
        assert_eq!(generation, 8);
    }
    assert_eq!(
        full_queue_row_fingerprint(&conn, MALFORMED_ID),
        malformed_before
    );
    for id in ["stale-module-half", "stale-table-half"] {
        let (status, generation, error, payload): (String, i64, Option<String>, String) = conn
            .query_row(
                "SELECT status, claim_generation, error_message, data
                       FROM parity_sync_queue WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("read quarantined stale lookalike");
        assert_eq!(status, "failed");
        assert_eq!(generation, 8, "stale processing claimant was not fenced");
        assert_eq!(error.as_deref(), Some(REPAIR_RESERVED_OWNER_QUARANTINED));
        assert_eq!(payload, "{\"ciphertext\":\"stale-private\"}");
    }
}

#[test]
fn internal_claim_quarantines_semantic_repair_lookalikes_and_fences_old_claims() {
    let conn = test_connection();
    let poison_rows = [
        (
            "poison-pending",
            "orders",
            " Repairs ",
            "pending",
            0_i64,
            100_i64,
        ),
        (
            "poison-processing",
            " REPAIRS ",
            "orders",
            "processing",
            7,
            90,
        ),
        (
            "poison-failed",
            "orders",
            "\u{2003}repairs\u{2003}",
            "failed",
            2,
            80,
        ),
        (
            "poison-conflict",
            "\trepair_attachments\n",
            "orders",
            "conflict",
            4,
            70,
        ),
    ];
    for (id, table_name, module_type, status, generation, priority) in poison_rows {
        conn.execute(
            "INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, last_attempt, error_message, next_retry_at,
                     retry_delay_ms, priority, module_type, conflict_strategy, version,
                     repair_aggregate_id, claim_generation, status
                 ) VALUES (
                     ?1, ?2, ?1, 'INSERT', 'PRIVATE_REPAIR_LOOKALIKE_SENTINEL',
                     'poison-org', '2000-01-01T00:00:00Z', 3,
                     '2000-01-01T00:01:00Z', 'legacy error', NULL,
                     1000, ?6, ?3, 'server-wins', 1, NULL, ?5, ?4
                 )",
            params![id, table_name, module_type, status, generation, priority],
        )
        .expect("seed semantic repair lookalike");
    }
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status
             ) VALUES (
                 'generic-control', ' CuStOmErS ', 'generic-control', 'INSERT',
                 '{\"terminal_id\":\"terminal-test\"}', 'generic-org',
                 '2026-08-27T00:00:00Z', 0, 1000, 1, ' OrDeRs ',
                 'server-wins', 1, 'pending'
             )",
        [],
    )
    .expect("seed unrelated generic control");

    let usage_before = capacity_usage(&conn).expect("capacity before quarantine");
    assert_eq!((usage_before.replayable, usage_before.conflicts), (3, 1));
    let claimed = dequeue(&conn)
        .expect("internal claim with quarantine preflight")
        .expect("generic control remains claimable");
    assert_eq!(claimed.id, "generic-control");

    for (id, _, _, _, old_generation, _) in poison_rows {
        let (status, generation, error): (String, i64, Option<String>) = conn
            .query_row(
                "SELECT status, claim_generation, error_message
                       FROM parity_sync_queue WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("read quarantined lookalike");
        assert_eq!(status, "failed", "{id} was not terminally quarantined");
        assert_eq!(
            generation,
            old_generation + if id == "poison-processing" { 1 } else { 0 },
            "only an active old claim needs generation fencing for {id}"
        );
        assert_eq!(error.as_deref(), Some("REPAIR_RESERVED_OWNER_QUARANTINED"));
        assert!(
            !error
                .as_deref()
                .unwrap_or_default()
                .contains("PRIVATE_REPAIR_LOOKALIKE_SENTINEL"),
            "quarantine error copied private payload for {id}"
        );
    }
    mark_success(&conn, "poison-processing", 7).expect("late old claimant is fenced");
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE id = 'poison-processing'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .expect("old claimant must not delete quarantine"),
        1
    );
    let usage_after = capacity_usage(&conn).expect("capacity after quarantine");
    assert_eq!((usage_after.replayable, usage_after.conflicts), (1, 0));

    let poison_before_retry = poison_rows
        .iter()
        .map(|(id, ..)| full_queue_row_fingerprint(&conn, id))
        .collect::<Vec<_>>();
    let renderer_items = renderer_list_actionable_items(
        &conn,
        &QueueListQuery {
            module_type: None,
            limit: Some(50),
        },
    )
    .expect("renderer list after quarantine");
    assert_eq!(
        renderer_items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        vec!["generic-control"]
    );
    assert_eq!(
        renderer_get_status(&conn).expect("renderer status").total,
        1
    );
    for (id, ..) in poison_rows {
        assert_eq!(
            renderer_retry_item(&conn, id)
                .expect_err("renderer cannot retry reserved-owner quarantine"),
            "REPAIR_TYPED_CONFLICT_REQUIRED"
        );
    }
    assert!(
        dequeue(&conn)
            .expect("idempotent quarantine pass")
            .is_none(),
        "quarantined poison became claimable on a second pass"
    );
    assert_eq!(
        poison_rows
            .iter()
            .map(|(id, ..)| full_queue_row_fingerprint(&conn, id))
            .collect::<Vec<_>>(),
        poison_before_retry,
        "quarantine/retry preflights must be idempotent"
    );
    renderer_clear(&conn).expect("clear renderer-owned generic row");
    assert_eq!(get_length(&conn).expect("internal queue length"), 4);
}

#[tokio::test]
async fn renderer_safe_processor_preserves_unicode_whitespace_repair_lookalike_without_http() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status
             ) VALUES (
                 'unicode-renderer-poison', '\u{2003}repairs\u{2003}',
                 'unicode-renderer-poison', 'INSERT',
                 '{\"terminal_id\":\"terminal-test\",\"private\":\"sentinel\"}',
                 'unicode-renderer-org', '2026-08-27T00:00:00Z', 0, 1000, 50,
                 'orders', 'server-wins', 1, 'pending'
             )",
        [],
    )
    .expect("seed Unicode-whitespace repair lookalike");
    let before = full_queue_row_fingerprint(&conn, "unicode-renderer-poison");
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind no-request server");
    let address = listener.local_addr().expect("no-request server address");
    let request_probe = tokio::spawn(async move {
        tokio::time::timeout(std::time::Duration::from_millis(250), listener.accept())
            .await
            .is_ok()
    });
    let db = std::sync::Mutex::new(conn);

    let result = process_queue_renderer_safe(&db, &format!("http://{address}"), "renderer-api-key")
        .await
        .expect("renderer-safe processor must ignore reserved owner");
    assert_eq!(result.processed, 0);
    assert_eq!(result.failed, 0);
    assert!(
        !request_probe.await.expect("join request probe"),
        "renderer-safe processing dispatched a repair lookalike"
    );
    let conn = db.lock().expect("lock queue after renderer-safe process");
    assert_eq!(
        full_queue_row_fingerprint(&conn, "unicode-renderer-poison"),
        before,
        "renderer-safe processing changed a reserved-owner row"
    );
}

#[tokio::test]
async fn internal_processor_quarantines_reserved_lookalike_before_http_dispatch() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, claim_generation, status
             ) VALUES (
                 'internal-dispatch-poison', '\trepairs\n',
                 'internal-dispatch-poison', 'INSERT',
                 '{\"terminal_id\":\"terminal-test\",\"private\":\"dispatch-sentinel\"}',
                 'internal-dispatch-org', '2026-08-27T00:00:00Z', 0, 1000, 50,
                 'orders', 'server-wins', 1, 0, 'pending'
             )",
        [],
    )
    .expect("seed reserved lookalike for internal processor");
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind no-request server");
    let address = listener.local_addr().expect("no-request server address");
    let request_probe = tokio::spawn(async move {
        tokio::time::timeout(std::time::Duration::from_millis(250), listener.accept())
            .await
            .is_ok()
    });
    let db = std::sync::Mutex::new(conn);

    let result = process_queue(&db, &format!("http://{address}"), "native-api-key")
        .await
        .expect("internal processor quarantines poison without transport");
    assert_eq!(result.processed, 0);
    assert_eq!(result.failed, 0);
    assert!(
        !request_probe.await.expect("join request probe"),
        "internal processing dispatched an untrusted repair lookalike"
    );
    let conn = db.lock().expect("lock queue after internal process");
    let (status, error): (String, Option<String>) = conn
        .query_row(
            "SELECT status, error_message FROM parity_sync_queue
                  WHERE id = 'internal-dispatch-poison'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read quarantined internal poison");
    assert_eq!(status, "failed");
    assert_eq!(error.as_deref(), Some("REPAIR_RESERVED_OWNER_QUARANTINED"));
}

#[tokio::test]
#[serial_test::serial]
async fn internal_prepass_preserves_module_half_payment_and_local_financial_row() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    conn.execute(
        "INSERT INTO orders (
                 id, items, total_amount, total_amount_cents, status, payment_status,
                 payment_transaction_id, sync_status, created_at, updated_at
             ) VALUES (
                 'repair-prepass-order', '[]', 9.50, 950, 'completed', 'paid',
                 'repair-prepass-valid', 'synced', datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed prepass order");
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, currency, status,
                 sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 'repair-prepass-stale', 'repair-prepass-order', 'cash', 0.55, 55,
                 'EUR', 'completed', 'failed', 'failed', datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed repair-owned payment");
    let queue_id = enqueue_test_item(
        &conn,
        "payments",
        "INSERT",
        "repair-prepass-stale",
        json!({
            "paymentId": "repair-prepass-stale",
            "orderId": "repair-prepass-order",
            "amount": 0.55
        }),
    );
    conn.execute(
            "UPDATE parity_sync_queue
             SET status = 'failed', module_type = 'repairs',
                 repair_aggregate_id = 'dddddddd-dddd-4ddd-8ddd-dddddddddddd',
                 attempts = 6,
                 error_message = ?1
             WHERE id = ?2",
            params![
                "HTTP 422: {\"success\":false,\"error\":\"Payment exceeds order total\",\"details\":\"Order total: 4.79, tip: 0, existing completed: 4.79, payment: 0.55\"}",
                queue_id.as_str()
            ],
        )
        .expect("mark module-half payment conflict");
    let payment_before = full_order_payment_row_fingerprint(&conn, "repair-prepass-stale");
    let db = std::sync::Mutex::new(conn);

    let result = process_queue(&db, "http://127.0.0.1:9", "test-api-key")
        .await
        .expect("run internal prepass");
    assert_eq!(result.processed, 0);
    let conn = db.lock().expect("lock after internal prepass");
    let (status, error, payload): (String, Option<String>, String) = conn
        .query_row(
            "SELECT status, error_message, data FROM parity_sync_queue WHERE id = ?1",
            [queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("read quarantined module-half payment row");
    assert_eq!(status, "failed");
    assert_eq!(error.as_deref(), Some(REPAIR_RESERVED_OWNER_QUARANTINED));
    assert_eq!(
        payload,
        json!({
            "paymentId": "repair-prepass-stale",
            "orderId": "repair-prepass-order",
            "amount": 0.55
        })
        .to_string(),
        "quarantine rewrote a private payment payload"
    );
    assert_eq!(
        full_order_payment_row_fingerprint(&conn, "repair-prepass-stale"),
        payment_before
    );
}

#[test]
fn prepare_order_request_consumes_superseded_synced_status_only_update() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (
                id, supabase_id, items, total_amount, status, sync_status,
                created_at, updated_at
             ) VALUES (
                'order-stale-restore', 'remote-order-stale-restore', '[]',
                27.0, 'completed', 'synced', datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed synced completed order");

    let item = queue_item(
        "orders",
        "UPDATE",
        "order-stale-restore",
        json!({
            "orderId": "order-stale-restore",
            "status": "pending",
            "cancellationReason": null,
            "cancellation_reason": null,
            "cancelledAt": null,
            "cancelled_at": null
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    match prepare_order_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare order update")
    {
        RequestPreparation::Consumed { reason } => {
            assert!(reason.contains(SUPERSEDED_ORDER_UPDATE_REASON));
            assert!(reason.contains("queued pending"));
            assert!(reason.contains("local completed"));
        }
        other => panic!("expected consumed stale restore row, got {other:?}"),
    }
}

#[test]
fn cleanup_superseded_synced_order_status_updates_removes_failed_restore_row() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (
                id, supabase_id, items, total_amount, status, sync_status,
                created_at, updated_at
             ) VALUES (
                'order-clean-stale-restore', 'remote-order-clean-stale-restore',
                '[]', 27.0, 'completed', 'synced', datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed synced completed order");
    let queue_id = enqueue_test_item(
        &conn,
        "orders",
        "UPDATE",
        "order-clean-stale-restore",
        json!({
            "orderId": "order-clean-stale-restore",
            "status": "pending",
            "cancellationReason": null,
            "cancellation_reason": null,
            "cancelledAt": null,
            "cancelled_at": null
        }),
    );
    conn.execute(
        "UPDATE parity_sync_queue
             SET status = 'failed',
                 error_message = 'HTTP 400: Invalid status transition'
             WHERE id = ?1",
        params![queue_id.as_str()],
    )
    .expect("mark parity row failed");

    let removed =
        cleanup_superseded_synced_order_status_updates(&conn).expect("cleanup stale restore rows");
    assert_eq!(removed, 1);

    let remaining: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE id = ?1",
            params![queue_id.as_str()],
            |row| row.get(0),
        )
        .expect("count remaining row");
    assert_eq!(remaining, 0);
}

#[test]
fn cleanup_superseded_synced_order_status_updates_keeps_unsynced_local_rows() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (
                id, supabase_id, items, total_amount, status, sync_status,
                created_at, updated_at
             ) VALUES (
                'order-unsynced-current-status', 'remote-order-unsynced-current-status',
                '[]', 27.0, 'completed', 'pending', datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed unsynced completed order");
    let queue_id = enqueue_test_item(
        &conn,
        "orders",
        "UPDATE",
        "order-unsynced-current-status",
        json!({
            "orderId": "order-unsynced-current-status",
            "status": "pending"
        }),
    );

    let removed =
        cleanup_superseded_synced_order_status_updates(&conn).expect("cleanup stale restore rows");
    assert_eq!(removed, 0);

    let remaining: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE id = ?1",
            params![queue_id.as_str()],
            |row| row.get(0),
        )
        .expect("count remaining row");
    assert_eq!(remaining, 1);
}

fn seed_aged_queue_row(
    conn: &Connection,
    queue_id: &str,
    table_name: &str,
    status: &str,
    age_days: i64,
) {
    let created_at = (Utc::now() - ChronoDuration::days(age_days))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, error_message, module_type, status
             ) VALUES (?1, ?2, ?1, 'UPDATE', ?3, 'org-1', ?4, 1,
                       'HTTP_400_CLIENT_ERROR', ?2, ?5)",
        params![
            queue_id,
            table_name,
            json!({ "orderId": queue_id, "status": "completed" }).to_string(),
            created_at,
            status
        ],
    )
    .expect("seed aged queue row");
}

/// Regression, Το Μικρό Παρίσι, desktop 1.4.156, 22/11/2026. Symptom: the
/// till logged "Sync queue items exceed the age threshold total=4" about
/// every 16 s while sync was healthy. Root cause: `check_age_warnings`
/// counted the order status rows `order_state::adopt` keeps as terminal
/// `superseded` evidence, which never sync again.
#[test]
fn age_warnings_ignore_old_superseded_order_status_rows() {
    let conn = test_connection();
    for index in 0..4 {
        seed_aged_queue_row(
            &conn,
            &format!("adopted-status-{index}"),
            "orders",
            "superseded",
            7,
        );
    }

    let warnings = check_age_warnings(&conn).expect("age warnings");
    assert!(
        warnings.is_empty(),
        "superseded rows never sync again: {warnings:?}"
    );
    // The rows stay as the adoption's evidence; the check only reads.
    let kept: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE status = 'superseded'",
            [],
            |row| row.get(0),
        )
        .expect("count superseded rows");
    assert_eq!(kept, 4);
}

#[test]
fn age_warnings_still_report_old_rows_that_can_sync() {
    let conn = test_connection();
    for status in ["pending", "failed", "conflict", "superseded"] {
        seed_aged_queue_row(&conn, &format!("old-{status}"), "orders", status, 3);
    }
    seed_aged_queue_row(&conn, "fresh-pending", "orders", "pending", 0);

    let warnings = check_age_warnings(&conn).expect("age warnings");
    assert_eq!(warnings.len(), 3, "{warnings:?}");
    for queue_id in ["old-pending", "old-failed", "old-conflict"] {
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains(&format!("Item {queue_id} "))),
            "{queue_id} is still owed to the server: {warnings:?}"
        );
    }
}

#[test]
fn loyalty_order_ended_is_terminal_only_for_the_exact_loyalty_refusal() {
    let item = queue_item("loyalty_transactions", "INSERT", "tx", json!({}));
    let body = json!({"success":false,"code":"LOYALTY_ORDER_ENDED"});
    assert!(is_loyalty_order_ended_response(&item, 409, Some(&body)));
    assert!(!is_loyalty_order_ended_response(&item, 500, Some(&body)));
    assert!(!is_loyalty_order_ended_response(
        &item,
        409,
        Some(&json!({"success":false,"code":"INSUFFICIENT_POINTS"}))
    ));
    assert!(!is_loyalty_order_ended_response(
        &queue_item("payments", "INSERT", "tx", json!({})),
        409,
        Some(&body)
    ));
    // Ω11: only a RELEASE op takes "an order owns this redemption" as final.
    let exists = json!({"success":false,"code":"LOYALTY_ORDER_EXISTS"});
    assert!(!is_loyalty_order_ended_response(&item, 409, Some(&exists)));
    let release = queue_item(
        "loyalty_transactions",
        "DELETE",
        "tx",
        json!({"transaction_type":"release","order_id":"checkout-1","customer_id":"customer-1"}),
    );
    assert!(is_loyalty_order_ended_response(
        &release,
        409,
        Some(&exists)
    ));
    assert!(is_loyalty_order_ended_response(&release, 409, Some(&body)));
    assert!(!is_loyalty_order_ended_response(
        &release,
        500,
        Some(&exists)
    ));
    let mismatch = json!({"success":false,"code":"LOYALTY_RELEASE_CUSTOMER_MISMATCH"});
    assert!(is_loyalty_order_ended_response(
        &release,
        409,
        Some(&mismatch)
    ));
    assert!(!is_loyalty_order_ended_response(
        &item,
        409,
        Some(&mismatch)
    ));
    // A legacy reservation of a released checkout: nothing was debited on
    // the server, so it retires and its local debit is reversed.
    let released = json!({"success":false,"code":"LOYALTY_REDEMPTION_RELEASED"});
    let legacy = queue_item(
        "loyalty_transactions",
        "INSERT",
        "tx",
        json!({"transaction_type":"redeem","checkout_reservation":true}),
    );
    assert!(is_loyalty_order_ended_response(
        &legacy,
        409,
        Some(&released)
    ));
    assert!(!is_loyalty_order_ended_response(
        &release,
        409,
        Some(&released)
    ));
}

/// Retail simulation (02/12/2026): the office's final «no points here».
#[test]
fn loyalty_programme_refusal_is_final_only_for_an_award_or_a_queued_redemption() {
    let earn = queue_item(
        "loyalty_transactions",
        "INSERT",
        "tx",
        json!({"transaction_type":"earn"}),
    );
    let coded = json!({"success":false,"code":"LOYALTY_PROGRAM_INACTIVE","error":"Loyalty program is not active for this organization"});
    let no_points = json!({"success":false,"code":"LOYALTY_NO_POINTS","error":"Purchase amount too small to earn points"});
    // An office before the codes said the same sentences.
    let legacy =
        json!({"success":false,"error":"Loyalty program is not active for this organization"});
    let legacy_no_points =
        json!({"success":false,"error":"Purchase amount too small to earn points"});
    for body in [&coded, &no_points, &legacy, &legacy_no_points] {
        assert!(is_loyalty_programme_refusal_response(
            &earn,
            400,
            Some(body)
        ));
        assert!(!is_loyalty_programme_refusal_response(
            &earn,
            500,
            Some(body)
        ));
        assert!(!is_loyalty_programme_refusal_response(
            &earn,
            409,
            Some(body)
        ));
        assert!(!is_loyalty_programme_refusal_response(
            &queue_item("payments", "INSERT", "tx", json!({})),
            400,
            Some(body)
        ));
    }
    let redeem = queue_item(
        "loyalty_transactions",
        "INSERT",
        "tx",
        json!({"transaction_type":"redeem"}),
    );
    assert!(is_loyalty_programme_refusal_response(
        &redeem,
        400,
        Some(&coded)
    ));
    let release = queue_item(
        "loyalty_transactions",
        "DELETE",
        "tx",
        json!({"transaction_type":"release","order_id":"checkout-1","customer_id":"customer-1"}),
    );
    assert!(!is_loyalty_programme_refusal_response(
        &release,
        400,
        Some(&coded)
    ));
    for other in [
        json!({"success":false,"error":"Customer not found"}),
        json!({"success":false,"code":"INSUFFICIENT_POINTS"}),
        json!({"success":true,"code":"LOYALTY_PROGRAM_INACTIVE"}),
    ] {
        assert!(!is_loyalty_programme_refusal_response(
            &earn,
            400,
            Some(&other)
        ));
    }
    assert!(!is_loyalty_programme_refusal_response(&earn, 400, None));
}

const AWARD: &str = "33333333-3333-4333-8333-333333333333";
const LOYALTY_CUSTOMER: &str = "44444444-4444-4444-8444-444444444444";

/// The retail simulation's till: +4 points to a customer of a store with
/// no programme, the award queued for the office.
fn seed_refused_award(conn: &Connection) -> String {
    seed_terminal_context(conn);
    seed_shared_scope(conn);
    conn.execute_batch(&format!(
            "INSERT INTO loyalty_customers (id, user_profile_id, customer_id, organization_id, points_balance, total_earned, tier)
             VALUES ('balance', '{LOYALTY_CUSTOMER}', '{LOYALTY_CUSTOMER}', 'org-1', 4, 4, 'bronze');
             INSERT INTO loyalty_transactions (id, customer_id, organization_id, points, transaction_type, order_id, sync_state)
             VALUES ('{AWARD}', '{LOYALTY_CUSTOMER}', 'org-1', 4, 'earn', 'order-1', 'pending');"
        ))
        .unwrap();
    enqueue(
        conn,
        &EnqueueInput {
            table_name: "loyalty_transactions".into(),
            record_id: AWARD.into(),
            operation: "INSERT".into(),
            data: json!({"id":AWARD,"customer_id":LOYALTY_CUSTOMER,"organization_id":"org-1",
                    "points":4,"amount":4.9,"transaction_type":"earn","order_id":"order-1"})
            .to_string(),
            organization_id: "org-1".into(),
            priority: Some(1),
            module_type: Some("loyalty".into()),
            conflict_strategy: Some("manual".into()),
            version: Some(1),
        },
    )
    .unwrap()
}

fn award_state(conn: &Connection) -> (i64, i64, Option<String>, i64) {
    conn.query_row(
        &format!(
            "SELECT (SELECT points_balance FROM loyalty_customers),
                        (SELECT total_earned FROM loyalty_customers),
                        (SELECT sync_last_error FROM loyalty_transactions WHERE id = '{AWARD}'),
                        (SELECT COUNT(*) FROM parity_sync_queue)"
        ),
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .unwrap()
}

const NO_PROGRAMME: &str = r#"{"success":false,"code":"LOYALTY_PROGRAM_INACTIVE","error":"Loyalty program is not active for this organization"}"#;

#[tokio::test]
#[serial_test::serial]
async fn an_award_refused_for_no_programme_retires_and_takes_its_points_back() {
    let _keyring = reservation_keyring();
    let conn = test_connection();
    seed_refused_award(&conn);
    let conn = std::sync::Mutex::new(conn);
    let (url, mut requests, server) =
        spawn_mock_http_server(vec![MockResponse::json(400, NO_PROGRAMME)]).await;

    let result = process_queue(&conn, &url, "api-key").await.unwrap();
    assert_eq!((result.processed, result.failed), (1, 0));
    let sent = requests.recv().await.unwrap();
    assert!(sent.request_line.starts_with("POST /api/pos/loyalty/earn "));
    server.await.unwrap();
    let db = conn.lock().unwrap();
    // The office awarded nothing: neither does the till, and nothing is
    // left to hold the Z.
    assert_eq!(
        award_state(&db),
        (0, 0, Some("LOYALTY_LOCAL_REVERSED".into()), 0)
    );
}

/// The simulation's row itself: parked `failed` as a bare 400 by the build
/// that dropped the office's answer, it held the Z for good.
#[tokio::test]
#[serial_test::serial]
async fn a_refused_award_parked_by_an_older_build_is_asked_once_and_retires() {
    let _keyring = reservation_keyring();
    let conn = test_connection();
    let queue_id = seed_refused_award(&conn);
    conn.execute(
        "UPDATE parity_sync_queue SET status = 'failed', attempts = 1,
                    error_message = 'HTTP_400_CLIENT_ERROR' WHERE id = ?1",
        [&queue_id],
    )
    .unwrap();
    let conn = std::sync::Mutex::new(conn);
    // An office before the codes answers with the sentence only.
    let (url, mut requests, server) = spawn_mock_http_server(vec![MockResponse::json(
        400,
        r#"{"success":false,"error":"Loyalty program is not active for this organization"}"#,
    )])
    .await;

    let result = process_queue(&conn, &url, "api-key").await.unwrap();
    assert_eq!((result.processed, result.failed), (1, 0));
    assert!(requests
        .recv()
        .await
        .unwrap()
        .request_line
        .starts_with("POST /api/pos/loyalty/earn "));
    server.await.unwrap();
    assert_eq!(
        award_state(&conn.lock().unwrap()),
        (0, 0, Some("LOYALTY_LOCAL_REVERSED".into()), 0)
    );
}

/// Once per row: a refusal of another kind parks the row again, and it is
/// not sent again on its own. The move is audited.
#[tokio::test]
#[serial_test::serial]
async fn a_parked_award_is_asked_again_only_once() {
    let _keyring = reservation_keyring();
    let conn = test_connection();
    let queue_id = seed_refused_award(&conn);
    conn.execute(
        "UPDATE parity_sync_queue SET status = 'failed', attempts = 1,
                    error_message = 'HTTP_400_CLIENT_ERROR' WHERE id = ?1",
        [&queue_id],
    )
    .unwrap();
    let conn = std::sync::Mutex::new(conn);
    let (url, mut requests, server) = spawn_mock_http_server(vec![MockResponse::json(
        400,
        r#"{"success":false,"error":"Customer not found"}"#,
    )])
    .await;
    process_queue(&conn, &url, "api-key").await.unwrap();
    requests.recv().await.unwrap();
    server.await.unwrap();
    {
        let db = conn.lock().unwrap();
        let (status, error, _, _) = queue_row(&db, &queue_id);
        assert_eq!(
            (status.as_str(), error.as_deref()),
            ("failed", Some("HTTP_400_CLIENT_ERROR"))
        );
        assert_eq!(
            award_state(&db),
            (4, 4, Some(LOYALTY_REFUSAL_RECHECKED.into()), 1)
        );
        let audits: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM sync_retry_schedule_audit_v1
                      WHERE queue_id = ?1 AND outcome = 'loyalty_refusal_recheck'",
                [&queue_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(audits, 1);
    }

    // Nothing listens there: a second send would change the row (a
    // transport failure), so an unchanged row was not sent.
    let parked = queue_row(&conn.lock().unwrap(), &queue_id);
    let (url, _requests, server) = spawn_mock_http_server(Vec::new()).await;
    server.await.unwrap();
    process_queue(&conn, &url, "api-key").await.unwrap();
    let db = conn.lock().unwrap();
    assert_eq!(
        queue_row(&db, &queue_id),
        parked,
        "the row is not sent again"
    );
}

/// A parked redemption is never sent again on its own: days later it could
/// debit points the customer has since spent.
#[tokio::test]
#[serial_test::serial]
async fn a_parked_redemption_is_not_sent_again() {
    let _keyring = reservation_keyring();
    let conn = test_connection();
    let queue_id = seed_refused_award(&conn);
    conn.execute_batch(&format!(
            "UPDATE loyalty_transactions SET transaction_type = 'redeem', points = -4 WHERE id = '{AWARD}';
             UPDATE parity_sync_queue SET status = 'failed', attempts = 1,
                    error_message = 'HTTP_400_CLIENT_ERROR';"
        ))
        .unwrap();
    let conn = std::sync::Mutex::new(conn);
    let parked = queue_row(&conn.lock().unwrap(), &queue_id);
    // Nothing listens there: a send would change the row.
    let (url, _requests, server) = spawn_mock_http_server(Vec::new()).await;
    server.await.unwrap();
    process_queue(&conn, &url, "api-key").await.unwrap();
    let db = conn.lock().unwrap();
    assert_eq!(queue_row(&db, &queue_id), parked);
    let marker: Option<String> = db
        .query_row(
            &format!("SELECT sync_last_error FROM loyalty_transactions WHERE id = '{AWARD}'"),
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(marker, None);
}

/// A coded refusal keeps its code, so an older build's bare 400 is the
/// only kind the once-more send looks at.
#[test]
fn a_loyalty_refusal_keeps_the_office_code() {
    assert_eq!(
        parity_client_error_code(
            "loyalty_transactions",
            400,
            r#"{"success":false,"code":"INSUFFICIENT_POINTS","error":"Not enough points"}"#
        ),
        "HTTP_400_CLIENT_ERROR:INSUFFICIENT_POINTS"
    );
}

/// Ω11 (22/10/2026): a released live redemption goes to the release route
/// under the checkout key it was debited with, never remapped to an order.
#[test]
fn loyalty_release_op_posts_the_checkout_key_to_the_release_route() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (id, client_request_id, items, total_amount, status, sync_status)
             VALUES ('checkout-1', 'other-request', '[]', 10, 'completed', 'synced')",
        [],
    )
    .unwrap();
    let payload = json!({"transaction_type":"release","order_id":"checkout-1",
            "customer_id":"customer-1","points":-100,"organization_id":"org-1"});
    let item = queue_item(
        "loyalty_transactions",
        "DELETE",
        "redemption",
        payload.clone(),
    );
    let RequestPreparation::Ready(spec) =
        prepare_loyalty_request(&conn, &item, &payload, TEST_TERMINAL_ID).unwrap()
    else {
        panic!("a release is sent at once");
    };
    assert_eq!(spec.endpoint, "/api/pos/loyalty/redeem/release");
    assert_eq!(spec.method, Method::POST);
    assert_eq!(
        serde_json::from_str::<Value>(spec.body.as_deref().unwrap()).unwrap(),
        json!({"order_id":"checkout-1","customer_id":"customer-1"})
    );
    let incomplete = json!({"transaction_type":"release","order_id":"checkout-1"});
    assert!(matches!(
        prepare_loyalty_request(&conn, &item, &incomplete, TEST_TERMINAL_ID).unwrap(),
        RequestPreparation::Failed { .. }
    ));
}

/// Ω11: a RELEASE op the server settles as final (the order ended or owns
/// the points) leaves the released row applied, so a loyalty snapshot can
/// run again, and changes no balance twice.
#[test]
fn retiring_a_loyalty_release_marks_the_released_row_applied_once() {
    let conn = test_connection();
    conn.execute_batch("INSERT INTO loyalty_customers (id, user_profile_id, customer_id, organization_id, points_balance, total_redeemed)
            VALUES ('balance', 'profile-1', 'customer-1', 'org-1', 120, 0);
            INSERT INTO loyalty_transactions (id, customer_id, organization_id, points, transaction_type, order_id, sync_state, sync_last_error)
            VALUES ('redemption', 'customer-1', 'org-1', -100, 'redeem', 'checkout-1', 'pending', 'LOYALTY_LOCAL_REVERSED');
            INSERT INTO parity_sync_queue (id, table_name, record_id, operation, data, organization_id)
            VALUES ('queue-1', 'loyalty_transactions', 'redemption', 'DELETE', '{\"transaction_type\":\"release\"}', 'org-1');").unwrap();
    let item = queue_item(
        "loyalty_transactions",
        "DELETE",
        "redemption",
        json!({"transaction_type":"release"}),
    );
    retire_ended_loyalty_item(&conn, &item).unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT sync_state FROM loyalty_transactions WHERE id = 'redemption'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "applied"
    );
    assert_eq!(
        conn.query_row("SELECT points_balance FROM loyalty_customers", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        120
    );
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn loyalty_order_ended_restores_debit_once_and_removes_the_queue_row() {
    let conn = test_connection();
    conn.execute_batch("INSERT INTO loyalty_customers (id, user_profile_id, customer_id, organization_id, points_balance, total_redeemed)
            VALUES ('balance', 'profile-1', 'customer-1', 'org-1', 20, 100);
            INSERT INTO loyalty_transactions (id, customer_id, organization_id, points, transaction_type)
            VALUES ('redemption', 'customer-1', 'org-1', -100, 'redeem');
            INSERT INTO parity_sync_queue (id, table_name, record_id, operation, data, organization_id)
            VALUES ('queue-1', 'loyalty_transactions', 'redemption', 'INSERT', '{}', 'org-1');").unwrap();
    let item = queue_item("loyalty_transactions", "INSERT", "redemption", json!({}));
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    retire_ended_loyalty_item(&conn, &item).unwrap();
    retire_ended_loyalty_item(&conn, &item).unwrap();
    conn.execute_batch("COMMIT").unwrap();
    assert_eq!(
        conn.query_row("SELECT points_balance FROM loyalty_customers", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        120
    );
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        conn.query_row("SELECT sync_state FROM loyalty_transactions", [], |r| {
            r.get::<_, String>(0)
        })
        .unwrap(),
        "applied"
    );
}

#[test]
fn loyalty_checkout_reservation_waits_until_its_scoped_order_is_saved() {
    let conn = test_connection();
    let payload = json!({"transaction_type":"redeem","points":-100,"order_id":"checkout-1","checkout_reservation":true});
    let item = queue_item(
        "loyalty_transactions",
        "INSERT",
        "redemption",
        payload.clone(),
    );
    assert!(matches!(
        prepare_loyalty_request(&conn, &item, &payload, TEST_TERMINAL_ID).unwrap(),
        RequestPreparation::WaitingForParent { .. }
    ));
    conn.execute("INSERT INTO orders (id, organization_id, client_request_id, items, total_amount) VALUES ('other-order', 'other-org', 'checkout-1', '[]', 10)", []).unwrap();
    assert!(matches!(
        prepare_loyalty_request(&conn, &item, &payload, TEST_TERMINAL_ID).unwrap(),
        RequestPreparation::WaitingForParent { .. }
    ));
    conn.execute(
        "UPDATE orders SET organization_id = 'org-1' WHERE id = 'other-order'",
        [],
    )
    .unwrap();
    assert!(matches!(
        prepare_loyalty_request(&conn, &item, &payload, TEST_TERMINAL_ID).unwrap(),
        RequestPreparation::Ready(_)
    ));
}

#[test]
fn prepare_loyalty_earn_sends_order_client_request_id_when_present() {
    let conn = test_connection();
    conn.execute(
            "INSERT INTO orders (id, client_request_id, items, total_amount, status, sync_status)
             VALUES ('order-loyalty-earn-1', 'client-req-loyalty-earn-1', '[]', 12.5, 'completed', 'synced')",
            [],
        )
        .expect("seed local order");

    let item = queue_item(
        "loyalty_transactions",
        "INSERT",
        "loyalty-row-earn-1",
        json!({
            "transaction_type": "earn",
            "customer_id": "customer-loyalty-1",
            "order_id": "order-loyalty-earn-1",
            "amount_cents": 1250,
            "description": "Visit award"
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_loyalty_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };

    assert_eq!(request.endpoint, "/api/pos/loyalty/earn");
    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    // The admin re-keys orders on sync ingest, so the POS-local order id
    // is unresolvable there. client_request_id is the value the order
    // sync sent as client_order_id, which the loyalty routes resolve.
    assert_eq!(
        body.get("order_id").and_then(Value::as_str),
        Some("client-req-loyalty-earn-1")
    );
    assert_eq!(
        body.get("idempotency_key").and_then(Value::as_str),
        Some("loyalty:loyalty-row-earn-1")
    );
}

#[test]
fn prepare_loyalty_redeem_sends_order_client_request_id_when_present() {
    let conn = test_connection();
    conn.execute(
            "INSERT INTO orders (id, client_request_id, items, total_amount, status, sync_status)
             VALUES ('order-loyalty-redeem-1', 'client-req-loyalty-redeem-1', '[]', 30.0, 'completed', 'synced')",
            [],
        )
        .expect("seed local order");

    let item = queue_item(
        "loyalty_transactions",
        "INSERT",
        "loyalty-row-redeem-1",
        json!({
            "transaction_type": "redeem",
            "customer_id": "customer-loyalty-2",
            "order_id": "order-loyalty-redeem-1",
            "points": -50,
            "description": "Redeem at checkout"
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_loyalty_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };

    assert_eq!(request.endpoint, "/api/pos/loyalty/redeem");
    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    assert_eq!(
        body.get("order_id").and_then(Value::as_str),
        Some("client-req-loyalty-redeem-1")
    );
    // The redeem sign flip is pre-existing behavior that must survive
    // the order-reference change.
    assert_eq!(body.get("points").and_then(Value::as_i64), Some(50));
    assert_eq!(
        body.get("idempotency_key").and_then(Value::as_str),
        Some("loyalty:loyalty-row-redeem-1")
    );
}

#[test]
fn prepare_loyalty_request_falls_back_to_local_order_id_without_client_request_id() {
    let conn = test_connection();
    // Pre-v12 rows have no client_request_id; the order sync sent the
    // local id as client_order_id for them, so the local id is the value
    // the server can still resolve.
    conn.execute(
        "INSERT INTO orders (id, items, total_amount, status, sync_status)
             VALUES ('order-loyalty-legacy-1', '[]', 8.0, 'completed', 'synced')",
        [],
    )
    .expect("seed local order");

    let item = queue_item(
        "loyalty_transactions",
        "INSERT",
        "loyalty-row-legacy-1",
        json!({
            "transaction_type": "earn",
            "customer_id": "customer-loyalty-3",
            "order_id": "order-loyalty-legacy-1",
            "amount_cents": 800
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_loyalty_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };

    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    assert_eq!(
        body.get("order_id").and_then(Value::as_str),
        Some("order-loyalty-legacy-1")
    );
}

#[test]
fn prepare_loyalty_request_ignores_blank_client_request_id() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO orders (id, client_request_id, items, total_amount, status, sync_status)
             VALUES ('order-loyalty-blank-1', '  ', '[]', 8.0, 'completed', 'synced')",
        [],
    )
    .expect("seed local order");

    let item = queue_item(
        "loyalty_transactions",
        "INSERT",
        "loyalty-row-blank-1",
        json!({
            "transaction_type": "earn",
            "customer_id": "customer-loyalty-4",
            "order_id": "order-loyalty-blank-1",
            "amount_cents": 400
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_loyalty_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };

    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    assert_eq!(
        body.get("order_id").and_then(Value::as_str),
        Some("order-loyalty-blank-1")
    );
}

#[test]
fn prepare_loyalty_request_keeps_payload_order_id_when_order_row_is_missing() {
    let conn = test_connection();
    // No local order row (e.g. replay after the order was pruned): send
    // the payload id unchanged; the admin route degrades to an unlinked
    // ledger row when it cannot resolve the id.
    let item = queue_item(
        "loyalty_transactions",
        "INSERT",
        "loyalty-row-orphan-1",
        json!({
            "transaction_type": "earn",
            "customer_id": "customer-loyalty-5",
            "order_id": "order-loyalty-gone-1",
            "amount_cents": 600
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_loyalty_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };

    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    assert_eq!(
        body.get("order_id").and_then(Value::as_str),
        Some("order-loyalty-gone-1")
    );
}

#[test]
fn prepare_loyalty_request_sends_null_order_id_for_orderless_transactions() {
    let conn = test_connection();
    let item = queue_item(
        "loyalty_transactions",
        "INSERT",
        "loyalty-row-orderless-1",
        json!({
            "transaction_type": "earn",
            "customer_id": "customer-loyalty-6",
            "amount_cents": 200,
            "description": "Birthday award"
        }),
    );
    let payload = serde_json::from_str::<Value>(&item.data).expect("parse payload");

    let request = match prepare_loyalty_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };

    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    assert_eq!(body.get("order_id"), Some(&Value::Null));
    // The order-less idempotency anchor is the local row id.
    assert_eq!(
        body.get("idempotency_key").and_then(Value::as_str),
        Some("loyalty:loyalty-row-orderless-1")
    );
}

fn paid_edit_ack_fixture(conn: &Connection) -> (SyncQueueItem, SyncQueueItem, Value, String) {
    seed_terminal_context(conn);
    db::set_setting(conn, "terminal", "organization_id", "org-1").unwrap();
    let remote = "44444444-4444-4444-8444-444444444444";
    let first = "22222222-2222-4222-8222-222222222222";
    let added = "55555555-5555-4555-8555-555555555555";
    let payment = "66666666-6666-4666-8666-666666666666";
    let items = json!([{"id":first,"name":"Original","quantity":1,"unit_price":6,"total_price":6},
            {"id":"renderer-transient-new","name":"Added","quantity":1,"unit_price":4.5,"total_price":4.5}]);
    conn.execute("INSERT INTO orders(id,supabase_id,organization_id,branch_id,terminal_id,items,total_amount,subtotal,tax_amount,discount_amount,delivery_fee,tip_amount,status,payment_status,order_type,sync_status,version,created_at,updated_at) VALUES('ack-order',?1,'org-1',?2,?3,?4,10.5,10.5,1.16,0,0,0,'pending','paid','pickup','pending',1,datetime('now'),datetime('now'))",
            params![remote,TEST_BRANCH_ID,TEST_TERMINAL_ID,items.to_string()]).unwrap();
    conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,sync_status,sync_state,remote_payment_id,idempotency_key,created_at,updated_at) VALUES('original-six','ack-order','card',6,600,'EUR','completed','synced','applied','77777777-7777-4777-8777-777777777777','original-key',datetime('now'),datetime('now'))",[]).unwrap();
    conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,sync_status,sync_state,idempotency_key,created_at,updated_at) VALUES(?1,'ack-order','cash',4.5,450,'EUR','completed','failed','failed','edit:ack-edit:payment:0',datetime('now'),datetime('now'))",[payment]).unwrap();
    let parent_body = json!({"orderId":"ack-order","client_event_id":"ack-edit","expected_version":3,"items":items,"status":"pending","totalAmount":10.5,"orderNotes":null,
            "settlement_context":{"kind":"pos_edit_settlement","version":1,"client_event_id":"ack-edit","action":"collect","currency":"EUR","original_total_cents":600,"original_paid_cents":600,"next_total_cents":1050,"payments":[{"payment_id":payment,"idempotency_key":"edit:ack-edit:payment:0","amount_cents":450,"currency":"EUR","payment_method":"cash","external_transaction_id":null,"metadata":{"payment_origin":"manual"}}],"refunds":[]}});
    let child_body = json!({"paymentId":payment,"orderId":"ack-order","amount":4.5,"amount_cents":450,"currency":"EUR","method":"cash","paymentOrigin":"manual","parentEditEventId":"ack-edit","parentEditOrderId":"ack-order"});
    let mut parent = queue_item("orders", "UPDATE", "ack-order", parent_body.clone());
    parent.id = enqueue_test_item(conn, "orders", "UPDATE", "ack-order", parent_body);
    parent.status = "processing".into();
    parent.claim_generation = 3;
    conn.execute(
        "UPDATE parity_sync_queue SET status='processing',claim_generation=3 WHERE id=?1",
        [&parent.id],
    )
    .unwrap();
    let mut child = queue_item("payments", "INSERT", payment, child_body.clone());
    child.id = enqueue_test_item(conn, "payments", "INSERT", payment, child_body);
    crate::edit_settlement_recovery::inspect(conn, "ack-edit", "ack-order").unwrap();
    let request=json!({"client_event_id":"ack-edit","orderId":"ack-order","expected_version":1,"items":items,"action":{"type":"collect"}}).to_string();
    conn.execute("INSERT INTO edit_settlement_attempts_v1(organization_id,branch_id,terminal_id,client_event_id,order_id,request_json,state,response_json,created_at) VALUES('org-1',?1,?2,'ack-edit','ack-order',?3,'applied','{\"success\":true,\"nextTotal\":10.5}',datetime('now'))",
            params![TEST_BRANCH_ID,TEST_TERMINAL_ID,request]).unwrap();
    // Real API ACK has data=canonical order, fresh UUIDs, fiscal totals and
    // no request event echo. Returned line ordering can differ.
    let answer = json!({"success":true,"data":{"id":remote,"organization_id":"org-1","branch_id":TEST_BRANCH_ID,"terminal_id":TEST_TERMINAL_ID,
            "version":4,"items":[{"id":added,"name":"Added","quantity":1,"unit_price":4.5,"total_price":4.5,"original_unit_price":4.5},
                {"id":first,"name":"Original","quantity":1,"unit_price":6,"total_price":6,"original_unit_price":6}],
            "total_amount":10.5,"subtotal":10.5,"tax_amount":2.03,"discount_amount":0,"delivery_fee":0,"tip_amount":0,"status":"pending","payment_status":"paid","order_type":"pickup","notes":null,"special_instructions":null,"currency":null}});
    (parent, child, answer, request)
}

#[test]
fn edit_ack_projects_real_response_then_failed_child_replays_same_receipt_and_next_preflight_succeeds(
) {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let conn = test_connection();
    let (parent, child, answer, journal) = paid_edit_ack_fixture(&conn);
    let wire = prepare_request(&conn, &parent).unwrap();
    match wire {
        RequestPreparation::Ready(spec) => {
            let sent: Value = serde_json::from_str(spec.body.as_deref().unwrap()).unwrap();
            assert_eq!(sent["expected_version"], 3);
            assert_eq!(sent["client_event_id"], "ack-edit");
            assert_eq!(
                sent["settlement_context"]["payments"][0]["payment_id"],
                child.record_id
            );
        }
        other => panic!("{other:?}"),
    }
    let payments_before: i64 = conn
        .query_row("SELECT COUNT(*) FROM order_payments", [], |r| r.get(0))
        .unwrap();
    with_live_generic_claim(&conn, &parent, |conn| {
        apply_success(conn, &parent, Some(&answer))?;
        mark_success(conn, &parent.id, parent.claim_generation)
    })
    .unwrap()
    .unwrap();
    let (items, version, remote_version, tax): (String, i64, i64, i64) = conn
        .query_row(
            "SELECT items,version,remote_version,tax_amount_cents FROM orders WHERE id='ack-order'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&items).unwrap(),
        answer["data"]["items"]
    );
    assert_eq!((version, remote_version, tax), (1, 4, 203));
    assert_eq!(
        conn.query_row(
            "SELECT request_json FROM edit_settlement_attempts_v1",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        journal
    );
    let original:(f64,String,String)=conn.query_row("SELECT amount,idempotency_key,remote_payment_id FROM order_payments WHERE id='original-six'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
    assert_eq!(
        original,
        (
            6.0,
            "original-key".into(),
            "77777777-7777-4777-8777-777777777777".into()
        )
    );
    // This is the live legacy shape: no key in its immutable outbox, key
    // durable on the failed receipt. Preparation must use that exact key.
    match prepare_request(&conn, &child).unwrap() {
        RequestPreparation::Ready(spec) => {
            let body: Value = serde_json::from_str(spec.body.as_deref().unwrap()).unwrap();
            assert_eq!(body["idempotency_key"], "edit:ack-edit:payment:0");
            assert_eq!(body["payment_id"], child.record_id);
            assert_eq!(body["amount_cents"], 450);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        conn.query_row(
            "SELECT data FROM parity_sync_queue WHERE id=?1",
            [&child.id],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        child.data
    );
    let mut claimed = child.clone();
    claimed.status = "processing".into();
    claimed.claim_generation = 1;
    conn.execute(
        "UPDATE parity_sync_queue SET status='processing',claim_generation=1 WHERE id=?1",
        [&child.id],
    )
    .unwrap();
    with_live_generic_claim(&conn, &claimed, |conn| {
        apply_success(
            conn,
            &claimed,
            Some(&json!({"success":true,"payment_id":child.record_id})),
        )?;
        mark_success(conn, &claimed.id, claimed.claim_generation)
    })
    .unwrap()
    .unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT sync_state FROM order_payments WHERE id=?1",
            [&child.record_id],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "applied"
    );
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM order_payments", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        payments_before
    );
    let original = crate::edit_settlement_recovery::capture_preflight(&conn, "ack-order").unwrap();
    let payments:Vec<Value>=original["payments"].as_array().unwrap().iter().map(|p|json!({"id":p["id"],"organization_id":"org-1","branch_id":TEST_BRANCH_ID,"order_id":answer["data"]["id"],"payment_method":p["method"],"amount_cents":p["amountCents"],"tip_amount_cents":p["tipCents"],"currency":p["currency"],"status":"completed","metadata":{"payment_origin":"manual"}})).collect();
    let canonical = json!({"order":answer["data"],"payments":payments,"adjustments":[],"retained_paid_cents":1050});
    assert_eq!(
        crate::edit_settlement_recovery::remember_canonical_preflight(
            &conn,
            "ack-order",
            "next-edit",
            &original,
            &canonical
        )
        .unwrap(),
        (4, 1)
    );
}

#[test]
fn edit_ack_preserves_newer_local_items_or_pending_mutation_and_rejects_foreign_or_changed_response(
) {
    let _keyring = crate::tests::fake_keyring::install_empty();
    for change in [
        "local_items",
        "new_queue",
        "foreign",
        "changed_item",
        "explicit_original",
        "explicit_null_note",
        "stale_claim",
    ] {
        let conn = test_connection();
        let (mut parent, _, mut answer, _) = paid_edit_ack_fixture(&conn);
        match change {
            "local_items" => {
                conn.execute("UPDATE orders SET items='[{\"name\":\"newer local edit\"}]' WHERE id='ack-order'",[]).unwrap();
            }
            "new_queue" => {
                conn.execute("INSERT INTO parity_sync_queue(id,table_name,record_id,operation,data,organization_id,created_at,status) VALUES('newer','orders','ack-order','UPDATE','{}','org-1',datetime('now'),'pending')",[]).unwrap();
            }
            "foreign" => answer["data"]["branch_id"] = json!("foreign"),
            "changed_item" => answer["data"]["items"][0]["quantity"] = json!(2),
            "explicit_original" => {
                let mut payload: Value = serde_json::from_str(&parent.data).unwrap();
                payload["items"][0]["original_unit_price"] = json!(6);
                payload["items"][0]["is_price_overridden"] = json!(false);
                parent.data = payload.to_string();
                conn.execute(
                    "UPDATE parity_sync_queue SET data=?1 WHERE id=?2",
                    params![parent.data, parent.id],
                )
                .unwrap();
                conn.execute(
                    "UPDATE orders SET items=?1 WHERE id='ack-order'",
                    [payload["items"].to_string()],
                )
                .unwrap();
                answer["data"]["items"][1]["original_unit_price"] = json!(7);
                answer["data"]["items"][1]["is_price_overridden"] = json!(true);
            }
            "explicit_null_note" => {
                let mut payload: Value = serde_json::from_str(&parent.data).unwrap();
                payload["items"][0]["notes"] = Value::Null;
                parent.data = payload.to_string();
                conn.execute(
                    "UPDATE parity_sync_queue SET data=?1 WHERE id=?2",
                    params![parent.data, parent.id],
                )
                .unwrap();
                conn.execute(
                    "UPDATE orders SET items=?1 WHERE id='ack-order'",
                    [payload["items"].to_string()],
                )
                .unwrap();
                answer["data"]["items"][1]["notes"] = json!("Unrequested retained note");
            }
            "stale_claim" => {
                conn.execute(
                    "UPDATE parity_sync_queue SET claim_generation=4 WHERE id=?1",
                    [&parent.id],
                )
                .unwrap();
            }
            _ => unreachable!(),
        }
        let before: (String, String, Option<i64>) = conn
            .query_row(
                "SELECT items,sync_status,remote_version FROM orders WHERE id='ack-order'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        let result = with_live_generic_claim(&conn, &parent, |c| {
            apply_success(c, &parent, Some(&answer))?;
            mark_success(c, &parent.id, parent.claim_generation)
        });
        // Fix 2 (06/10/2026): the server's canonical line metadata for the
        // same line identity, products, quantities and money is adopted
        // (it allocates discounts and keeps retained history); a changed
        // quantity or scope is still refused.
        let adopted = ["explicit_original", "explicit_null_note"].contains(&change);
        if ["foreign", "changed_item"].contains(&change) {
            assert!(result.is_err(), "{change}");
        } else {
            assert!(result.is_ok(), "{change}");
        }
        let after: (String, String, Option<i64>) = conn
            .query_row(
                "SELECT items,sync_status,remote_version FROM orders WHERE id='ack-order'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        if adopted {
            assert_eq!(
                serde_json::from_str::<Value>(&after.0).unwrap(),
                answer["data"]["items"],
                "{change}"
            );
            assert_eq!(after.2, Some(4), "{change}");
        } else {
            assert_eq!(after, before, "{change}");
        }
    }
}

#[test]
fn edit_ack_child_rejects_changed_persisted_or_payload_key() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    for changed in ["stored", "payload", "scope"] {
        let conn = test_connection();
        let (parent, child, answer, _) = paid_edit_ack_fixture(&conn);
        with_live_generic_claim(&conn, &parent, |c| {
            apply_success(c, &parent, Some(&answer))?;
            mark_success(c, &parent.id, parent.claim_generation)
        })
        .unwrap();
        let mut body: Value = serde_json::from_str(&child.data).unwrap();
        match changed {
            "stored" => {
                conn.execute("UPDATE order_payments SET idempotency_key='edit:another:payment:0' WHERE id=?1",[&child.record_id]).unwrap();
            }
            "payload" => body["idempotency_key"] = json!("payment:another"),
            "scope" => {
                conn.execute(
                    "UPDATE orders SET branch_id='elsewhere' WHERE id='ack-order'",
                    [],
                )
                .unwrap();
            }
            _ => unreachable!(),
        }
        assert!(
            prepare_payment_request(&conn, &child, &body, TEST_TERMINAL_ID).is_err(),
            "{changed}"
        );
    }
}

#[test]
fn edit_ack_keeps_explicit_order_and_kitchen_notes_separate_on_wire_and_mirror() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let conn = test_connection();
    let (mut parent, _, mut answer, _) = paid_edit_ack_fixture(&conn);
    let mut payload: Value = serde_json::from_str(&parent.data).unwrap();
    payload.as_object_mut().unwrap().remove("orderNotes");
    payload["notes"] = json!("Order note");
    payload["special_instructions"] = json!("Kitchen note");
    // Existing EUR 6 line repriced to EUR 5, plus a EUR 5.50 line: the
    // server preserves original price 6 and enriches its override flag.
    // The submitted request genuinely omitted both historical fields.
    payload["items"][0]["unit_price"] = json!(5);
    payload["items"][0]["total_price"] = json!(5);
    payload["items"][1]["unit_price"] = json!(5.5);
    payload["items"][1]["total_price"] = json!(5.5);
    parent.data = payload.to_string();
    conn.execute(
        "UPDATE parity_sync_queue SET data=?1 WHERE id=?2",
        params![parent.data, parent.id],
    )
    .unwrap();
    conn.execute("UPDATE orders SET notes='Order note',special_instructions='Kitchen note' WHERE id='ack-order'",[]).unwrap();
    conn.execute(
        "UPDATE orders SET items=?1 WHERE id='ack-order'",
        [payload["items"].to_string()],
    )
    .unwrap();
    answer["data"]["notes"] = json!("Order note");
    answer["data"]["special_instructions"] = json!("Kitchen note");
    answer["data"]["items"][1]["unit_price"] = json!(5);
    answer["data"]["items"][1]["total_price"] = json!(5);
    answer["data"]["items"][1]["is_price_overridden"] = json!(true);
    answer["data"]["items"][0]["unit_price"] = json!(5.5);
    answer["data"]["items"][0]["total_price"] = json!(5.5);
    answer["data"]["items"][0]["original_unit_price"] = json!(5.5);
    match prepare_request(&conn, &parent).unwrap() {
        RequestPreparation::Ready(spec) => {
            let body: Value = serde_json::from_str(spec.body.as_deref().unwrap()).unwrap();
            assert_eq!(body["notes"], "Order note");
            assert_eq!(body["special_instructions"], "Kitchen note");
            assert!(body.get("order_notes").is_none());
        }
        other => panic!("{other:?}"),
    }
    with_live_generic_claim(&conn, &parent, |c| {
        apply_success(c, &parent, Some(&answer))?;
        mark_success(c, &parent.id, parent.claim_generation)
    })
    .unwrap()
    .unwrap();
    let mirrored: Value = serde_json::from_str(
        &conn
            .query_row("SELECT items FROM orders WHERE id='ack-order'", [], |r| {
                r.get::<_, String>(0)
            })
            .unwrap(),
    )
    .unwrap();
    assert_eq!(mirrored[1]["original_unit_price"], 6);
    assert_eq!(mirrored[1]["is_price_overridden"], true);
    assert_eq!(
        conn.query_row(
            "SELECT notes,special_instructions,remote_version FROM orders WHERE id='ack-order'",
            [],
            |r| Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?
            ))
        )
        .unwrap(),
        ("Order note".into(), "Kitchen note".into(), 4)
    );
}

#[test]
fn prepare_payment_request_defers_while_parent_order_update_is_pending() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    conn.execute(
            "INSERT INTO orders (
                 id, supabase_id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at
             ) VALUES (
                 'order-payment-waits', 'remote-order-payment-waits', '[]', 7.5, 750, 'pending', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed order");
    conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 'pay-waits-for-order-update', 'order-payment-waits', 'cash', 0.5, 50, 'completed', 'pending', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed payment");
    enqueue_test_item(
        &conn,
        "orders",
        "UPDATE",
        "order-payment-waits",
        json!({
            "orderId": "order-payment-waits",
            "orderType": "delivery",
            "totalAmount": 7.5,
        }),
    );

    let payload = json!({
        "orderId": "order-payment-waits",
        "amount": 0.5,
        "method": "cash",
    });
    let item = queue_item(
        "payments",
        "INSERT",
        "pay-waits-for-order-update",
        payload.clone(),
    );
    let request = prepare_payment_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare payment request");

    // The order's own update is queued here: the payment waits for it
    // without spending its budget (06/10/2026).
    match request {
        RequestPreparation::WaitingForParent { reason } => {
            assert_eq!(reason, "Waiting for parent order update sync");
        }
        other => panic!("expected a budget-free parent wait, got {other:?}"),
    }

    let (sync_state, sync_error): (String, Option<String>) = conn
        .query_row(
            "SELECT sync_state, sync_last_error
                 FROM order_payments
                 WHERE id = 'pay-waits-for-order-update'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read payment state");
    assert_eq!(sync_state, "waiting_parent");
    assert_eq!(sync_error.as_deref(), Some("Order update not yet synced"));
}

#[test]
fn prepare_payment_request_includes_remote_and_local_payment_identity() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    conn.execute(
            "INSERT INTO orders (
                 id, supabase_id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at
             ) VALUES (
                 'order-payment-identity', 'remote-order-payment-identity', '[]', 10.4, 1040, 'completed', 'synced', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed order");
    conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, sync_status, sync_state, remote_payment_id, idempotency_key, created_at, updated_at
             ) VALUES (
                 'pay-identity', 'order-payment-identity', 'card', 10.4, 1040, 'completed', 'pending', 'pending', 'remote-payment-identity', 'legacy-payment-key', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed payment");

    let payload = json!({
        "paymentId": "pay-identity",
        "orderId": "order-payment-identity",
        "amount": 10.4,
        "method": "card",
        "remote_payment_id": "remote-payment-identity",
        "canonical_payment_id": "remote-payment-identity",
        "idempotency_key": "legacy-payment-key",
        "transactionRef": "CARD-IDENTITY-1",
    });
    let item = queue_item("payments", "INSERT", "pay-identity", payload.clone());
    let request = match prepare_payment_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare payment request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready payment request, got {other:?}"),
    };
    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");

    assert_eq!(
        body.get("remote_payment_id").and_then(Value::as_str),
        Some("remote-payment-identity")
    );
    assert_eq!(
        body.get("canonical_payment_id").and_then(Value::as_str),
        Some("remote-payment-identity")
    );
    assert_eq!(
        body.get("paymentId").and_then(Value::as_str),
        Some("pay-identity")
    );
    assert_eq!(
        body.pointer("/metadata/local_payment_id")
            .and_then(Value::as_str),
        Some("pay-identity")
    );
    assert_eq!(
        body.pointer("/metadata/local_order_id")
            .and_then(Value::as_str),
        Some("order-payment-identity")
    );
    assert_eq!(
        body.pointer("/metadata/legacy_idempotency_key")
            .and_then(Value::as_str),
        Some("legacy-payment-key")
    );
    assert_eq!(
        body.pointer("/metadata/canonical_idempotency_key")
            .and_then(Value::as_str),
        Some("payment:pay-identity")
    );
    assert_eq!(
        body.pointer("/metadata/transaction_ref")
            .and_then(Value::as_str),
        Some("CARD-IDENTITY-1")
    );
}

mod payment_collector_parity {
    use super::*;

    const SESSION: &str = "33333333-3333-4333-9333-333333333333";

    fn fixture() -> Connection {
        let conn = test_connection();
        seed_terminal_context(&conn);
        crate::db::set_setting(&conn, "terminal", "organization_id", "org-1").unwrap();
        conn.execute("INSERT INTO orders (id,supabase_id,organization_id,branch_id,terminal_id,
                staff_id,staff_shift_id,items,total_amount,total_amount_cents,status,payment_status,
                sync_status,created_at,updated_at) VALUES ('collector-order','remote-collector-order',
                'org-1',?1,?2,'original-waiter','original-waiter-shift','[]',21,2100,'pending','pending',
                'synced',datetime('now'),datetime('now'))", params![TEST_BRANCH_ID, TEST_TERMINAL_ID]).unwrap();
        conn.execute("INSERT INTO order_payments (id,order_id,method,amount,amount_cents,tip_amount,tip_amount_cents,currency,
                status,payment_origin,staff_id,staff_shift_id,table_session_id,sync_status,sync_state,
                created_at,updated_at) VALUES ('collector-payment','collector-order','cash',6,600,0.5,50,'CHF',
                'completed','manual','recorded-cashier','recorded-cashier-shift',?1,'pending','pending',
                datetime('now'),datetime('now'))", [SESSION]).unwrap();
        conn
    }

    fn payload() -> Value {
        json!({"paymentId":"collector-payment","orderId":"collector-order","method":"cash",
                "amount":6,"amount_cents":600,"currency":"CHF","tipAmount":0.5,
                "tableSessionId":SESSION,"seatNumber":2,"paymentOrigin":"manual",
                "staffId":"recorded-cashier","staffShiftId":"recorded-cashier-shift",
                "collectedBy":"cashier_drawer","metadata":{"receipt_note":"original-receipt"}})
    }

    fn prepared(conn: &Connection, payload: &Value) -> Value {
        let item = queue_item("payments", "INSERT", "collector-payment", payload.clone());
        let RequestPreparation::Ready(request) =
            prepare_payment_request(conn, &item, payload, TEST_TERMINAL_ID).unwrap()
        else {
            panic!("recorded receipt was not ready")
        };
        assert_eq!(request.endpoint, "/api/pos/payments");
        serde_json::from_str(request.body.as_deref().unwrap()).unwrap()
    }

    /// Salon simulation #77 (29/11/2026): a stylist tip («Υπάλληλος» → Αθηνά) was right on the till
    /// (`order_payments.tip_recipient_role = 'staff'`) but this request carried no recipient, so the
    /// server's payment row, other devices and the admin never knew whose tip it was.
    #[test]
    fn stylist_tip_recipient_reaches_the_request() {
        let mut payload = payload();
        payload["tipRecipientRole"] = json!("staff");
        payload["tipRecipientStaffId"] = json!("stylist-athina");
        let body = prepared(&fixture(), &payload);
        assert_eq!(body["metadata"]["tip_recipient_role"], "staff");
        assert_eq!(body["metadata"]["tip_recipient_staff_id"], "stylist-athina");
        assert_eq!(body["tip_amount"], 0.5);
    }

    #[test]
    fn stylist_tip_recipient_comes_from_the_recorded_payment_when_the_queued_body_lacks_it() {
        let conn = fixture();
        conn.execute("UPDATE order_payments SET tip_recipient_role='staff', tip_recipient_staff_id='stylist-athina'
                WHERE id='collector-payment'", []).unwrap();
        let body = prepared(&conn, &payload());
        assert_eq!(body["metadata"]["tip_recipient_role"], "staff");
        assert_eq!(body["metadata"]["tip_recipient_staff_id"], "stylist-athina");
    }

    /// Only the stylist recipient is added: cashier, driver and waiter receipts keep their frozen bodies.
    #[test]
    fn other_tip_recipients_are_not_added_to_the_request() {
        let conn = fixture();
        conn.execute("UPDATE order_payments SET tip_recipient_role='cashier', tip_recipient_staff_id='recorded-cashier'
                WHERE id='collector-payment'", []).unwrap();
        let mut payload = payload();
        payload["tipRecipientRole"] = json!("cashier");
        let body = prepared(&conn, &payload);
        assert!(body["metadata"].get("tip_recipient_role").is_none());
        assert!(body["metadata"].get("tip_recipient_staff_id").is_none());
    }

    #[test]
    fn recorded_collector_reaches_actual_request_without_changing_money_or_identity() {
        let body = prepared(&fixture(), &payload());
        assert_eq!(body["metadata"]["staff_id"], "recorded-cashier");
        assert_eq!(body["metadata"]["staff_shift_id"], "recorded-cashier-shift");
        assert_eq!(body["metadata"]["collected_by"], "cashier_drawer");
        assert_eq!(body["metadata"]["receipt_note"], "original-receipt");
        assert_eq!(body["order_id"], "remote-collector-order");
        assert_eq!(body["payment_id"], "collector-payment");
        assert_eq!(body["idempotency_key"], "payment:collector-payment");
        assert_eq!(
            body["metadata"]["canonical_idempotency_key"],
            "payment:collector-payment"
        );
        assert_eq!(body["table_session_id"], SESSION);
        assert_eq!(body["seat_number"], 2);
        assert_eq!(body["amount"].as_f64(), Some(6.0));
        assert_eq!(body["amount_cents"], 600);
        assert_eq!(body["tip_amount"], 0.5);
        assert_eq!(body["tip_amount_cents"], 50);
        assert_eq!(body["currency"], "CHF");
    }

    #[test]
    fn original_metadata_aliases_win_on_retained_replay_including_json_text() {
        let conn = fixture();
        for original in [
            json!({"staffId":"original-cashier","staffShiftId":"original-shift",
                "collectedBy":"cashier_drawer","provider":"original-provider"}),
            json!({"staff_id":"original-cashier","staff_shift_id":"original-shift",
                    "collected_by":"cashier_drawer","provider":"original-provider"}),
        ] {
            for metadata in [original.clone(), Value::String(original.to_string())] {
                let mut data = payload();
                data["metadata"] = metadata;
                let first = prepared(&conn, &data);
                crate::db::set_setting(&conn, "terminal", "active_staff_id", "later-cashier")
                    .unwrap();
                let replay = prepared(&conn, &data);
                assert_eq!(replay, first, "same retained event preserves its request");
                for (key, value) in original.as_object().unwrap() {
                    assert_eq!(&replay["metadata"][key], value);
                }
                for (snake, camel) in [
                    ("staff_id", "staffId"),
                    ("staff_shift_id", "staffShiftId"),
                    ("collected_by", "collectedBy"),
                ] {
                    if original.get(camel).is_some() {
                        assert!(replay["metadata"].get(snake).is_none());
                    }
                }
            }
        }
    }

    #[test]
    fn snake_case_recorded_collector_fills_missing_metadata() {
        let mut data = payload();
        for (camel, snake) in [
            ("staffId", "staff_id"),
            ("staffShiftId", "staff_shift_id"),
            ("collectedBy", "collected_by"),
        ] {
            let value = data.as_object_mut().unwrap().remove(camel).unwrap();
            data[snake] = value;
        }
        let body = prepared(&fixture(), &data);
        assert_eq!(body["metadata"]["staff_id"], "recorded-cashier");
        assert_eq!(body["metadata"]["staff_shift_id"], "recorded-cashier-shift");
        assert_eq!(body["metadata"]["collected_by"], "cashier_drawer");
    }

    #[test]
    fn missing_historical_collector_is_not_guessed_from_receipt_or_waiter_or_current_staff() {
        let conn = fixture();
        crate::db::set_setting(&conn, "terminal", "active_staff_id", "current-cashier").unwrap();
        let mut data = payload();
        for key in ["staffId", "staffShiftId", "collectedBy"] {
            data.as_object_mut().unwrap().remove(key);
        }
        data["order_staff_id"] = json!("original-waiter");
        data["order_staff_shift_id"] = json!("original-waiter-shift");
        let body = prepared(&conn, &data);
        for key in [
            "staff_id",
            "staffId",
            "staff_shift_id",
            "staffShiftId",
            "collected_by",
            "collectedBy",
        ] {
            assert!(
                body["metadata"].get(key).is_none(),
                "unknown collector stays unknown: {key}"
            );
        }
        assert_eq!(body["metadata"]["receipt_note"], "original-receipt");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn canonical_dispatch_sends_recorded_collector_and_keeps_parent_waiter() {
        let conn = fixture();
        let original = payload().to_string();
        crate::sync::upsert_payment_sync_queue_row(
            &conn,
            "collector-payment",
            &original,
            "pending",
            0,
            None,
            None,
            None,
            &Utc::now().to_rfc3339(),
        )
        .unwrap();
        let db = std::sync::Mutex::new(conn);
        let (base_url, mut requests, server) = spawn_mock_http_server(vec![MockResponse::json(
            200,
            r#"{"success":true,"payment_id":"canonical-collector-payment"}"#,
        )])
        .await;
        let outcome = process_queue(&db, &base_url, "test-api-key").await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("bounded fixture server")
            .unwrap();
        assert_eq!(outcome.processed, 1);
        let sent = requests.recv().await.unwrap();
        assert_eq!(sent.request_line, "POST /api/pos/payments HTTP/1.1");
        assert_eq!(
            sent.headers.get("x-terminal-id").map(String::as_str),
            Some(TEST_TERMINAL_ID)
        );
        let body: Value = serde_json::from_str(&sent.body).unwrap();
        assert_eq!(body["metadata"]["staff_id"], "recorded-cashier");
        assert_eq!(body["metadata"]["staff_shift_id"], "recorded-cashier-shift");
        assert_eq!(body["metadata"]["collected_by"], "cashier_drawer");
        assert_eq!(body["metadata"]["receipt_note"], "original-receipt");
        assert_eq!(body["idempotency_key"], "payment:collector-payment");
        assert_eq!(body["amount_cents"], 600);
        assert_eq!(body["tip_amount_cents"], 50);
        assert_eq!(body["table_session_id"], SESSION);
        assert_eq!(body["seat_number"], 2);
        let conn = db.lock().unwrap();
        let receipt: (String, String, String) = conn.query_row(
                "SELECT remote_payment_id,staff_id,staff_shift_id FROM order_payments WHERE id='collector-payment'",
                [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
        assert_eq!(
            receipt,
            (
                "canonical-collector-payment".into(),
                "recorded-cashier".into(),
                "recorded-cashier-shift".into()
            )
        );
        let money: (i64, i64, String) = conn.query_row(
                "SELECT amount_cents,tip_amount_cents,currency FROM order_payments WHERE id='collector-payment'",
                [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
        assert_eq!(money, (600, 50, "CHF".into()));
        let waiter: (String, String) = conn
            .query_row(
                "SELECT staff_id,staff_shift_id FROM orders WHERE id='collector-order'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            waiter,
            ("original-waiter".into(), "original-waiter-shift".into())
        );
    }
}

#[test]
fn prepare_payment_request_keeps_local_table_session_in_metadata() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    conn.execute(
            "INSERT INTO orders (
                 id, supabase_id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at
             ) VALUES (
                 'order-table-payment-local-session', 'remote-order-table-payment-local-session',
                 '[]', 22.0, 2200, 'completed', 'synced', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed table order");

    let payload = json!({
        "paymentId": "pay-table-local-session",
        "orderId": "order-table-payment-local-session",
        "amount": 11.0,
        "method": "cash",
        "tipAmount": 1.5,
        "tableSessionId": "local-table-session:order-table-payment-local-session",
        "seatNumber": 2,
    });
    let item = queue_item(
        "payments",
        "INSERT",
        "pay-table-local-session",
        payload.clone(),
    );
    let request = match prepare_payment_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare table payment request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready payment request, got {other:?}"),
    };
    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse payment request body");

    assert_eq!(body.get("table_session_id"), None);
    assert_eq!(
        body.pointer("/metadata/local_table_session_id")
            .and_then(Value::as_str),
        Some("local-table-session:order-table-payment-local-session")
    );
    assert_eq!(body.get("tip_amount").and_then(Value::as_f64), Some(1.5));
    assert_eq!(body.get("seat_number").and_then(Value::as_i64), Some(2));
}

#[test]
fn prepare_table_session_update_defers_local_placeholder_without_remote_mapping() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    // A close UPDATE keyed by the renderer's local placeholder, with no
    // prior INSERT-success mapping on the (also-missing) local order.
    let item = queue_item(
        "restaurant_table_sessions",
        "UPDATE",
        "local-table-session:34ccc66a-ab4d-4b1d-bef2-0869f42088c7",
        json!({
            "action": "close",
            "status": "closed",
            "release_status": "cleaning",
            "force": true,
            "branch_id": TEST_BRANCH_ID
        }),
    );

    match prepare_request(&conn, &item).expect("prepare table-session update") {
        RequestPreparation::Deferred { reason } => {
            assert_eq!(reason, "Waiting for remote table session id");
        }
        other => panic!(
            "expected local placeholder close to defer, not send the invalid \
                 /api/pos/table-sessions/local-table-session:... path; got {other:?}"
        ),
    }
}

#[test]
fn classifies_table_session_local_placeholder_uuid_error() {
    // The exact admin HTTP 500 observed in production for a close UPDATE that
    // was routed to /api/pos/table-sessions/local-table-session:... before the
    // deferral fix landed.
    let observed = r#"HTTP 500: {"success":false,"error":"invalid input syntax for type uuid: \"local-table-session:34ccc66a-ab4d-4b1d-bef2-0869f42088c7\""}"#;
    assert!(is_table_session_local_placeholder_uuid_error(observed));
    assert!(is_table_session_local_placeholder_uuid_error(
        "HTTP 405: Method Not Allowed"
    ));

    // A real-uuid syntax error that is NOT the local-placeholder path must not
    // be swept by this recovery.
    assert!(!is_table_session_local_placeholder_uuid_error(
        r#"HTTP 500: {"error":"invalid input syntax for type uuid: \"not-a-uuid\""}"#
    ));

    // Outstanding-balance / waiting-payment close failures belong to a
    // different recovery path and must stay out of scope here.
    assert!(!is_table_session_local_placeholder_uuid_error(
        r#"HTTP 409: {"error":"Table session has an outstanding balance"}"#
    ));
}

fn seed_failed_table_session_row(
    conn: &Connection,
    table_name: &str,
    operation: &str,
    record_id: &str,
    error_message: &str,
) -> String {
    let id = enqueue_test_item(
        conn,
        table_name,
        operation,
        record_id,
        json!({ "action": "close", "status": "closed" }),
    );
    conn.execute(
        "UPDATE parity_sync_queue
             SET status = 'failed', attempts = 10, error_message = ?2
             WHERE id = ?1",
        params![id, error_message],
    )
    .expect("seed failed parity row");
    id
}

#[test]
fn requeues_failed_local_placeholder_table_session_rows() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    // Matching row: close UPDATE keyed by the local placeholder, failed after
    // 10 attempts with the admin invalid-uuid error.
    let matching = seed_failed_table_session_row(
        &conn,
        "restaurant_table_sessions",
        "UPDATE",
        "local-table-session:34ccc66a-ab4d-4b1d-bef2-0869f42088c7",
        r#"HTTP 500: {"success":false,"error":"invalid input syntax for type uuid: \"local-table-session:34ccc66a-ab4d-4b1d-bef2-0869f42088c7\""}"#,
    );

    // A real-uuid session id failing for an unrelated reason: out of scope.
    let unrelated = seed_failed_table_session_row(
        &conn,
        "restaurant_table_sessions",
        "UPDATE",
        "11111111-1111-4111-8111-111111111111",
        r#"HTTP 409: {"error":"Table session has an outstanding balance"}"#,
    );

    // A payments row carrying a look-alike error must never be touched.
    let payment = seed_failed_table_session_row(
        &conn,
        "payments",
        "INSERT",
        "local-table-session:34ccc66a-ab4d-4b1d-bef2-0869f42088c7",
        r#"HTTP 500: {"error":"invalid input syntax for type uuid: \"local-table-session:34ccc66a-ab4d-4b1d-bef2-0869f42088c7\""}"#,
    );

    let result = retry_failed_table_session_local_placeholder_items_limited(
        &conn,
        MAX_AUTO_REQUEUE_ITEMS_PER_CYCLE,
    )
    .expect("requeue local placeholder table session rows");
    assert_eq!(result.retried, 1);

    let (status, attempts, error): (String, i64, Option<String>) = conn
        .query_row(
            "SELECT status, attempts, error_message FROM parity_sync_queue WHERE id = ?1",
            params![matching],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("read requeued row");
    assert_eq!(status, "pending");
    assert_eq!(attempts, 0);
    assert!(
        error.is_none(),
        "requeue must clear the stale error message"
    );

    // The unrelated table-session row and the payment row stay failed.
    for id in [unrelated, payment] {
        let status: String = conn
            .query_row(
                "SELECT status FROM parity_sync_queue WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .expect("read untouched row");
        assert_eq!(status, "failed", "row {id} must not be requeued");
    }
}

#[test]
fn requeue_local_placeholder_table_session_rows_respects_budget() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    for n in 0..3 {
        seed_failed_table_session_row(
            &conn,
            "restaurant_table_sessions",
            "UPDATE",
            &format!("local-table-session:order-{n}"),
            r#"HTTP 500: {"error":"invalid input syntax for type uuid: \"local-table-session:order\""}"#,
        );
    }

    // Zero budget is a no-op.
    let none = retry_failed_table_session_local_placeholder_items_limited(&conn, 0)
        .expect("zero-budget requeue");
    assert_eq!(none.retried, 0);

    // A budget below the candidate count caps how many rows are requeued.
    let capped = retry_failed_table_session_local_placeholder_items_limited(&conn, 2)
        .expect("capped requeue");
    assert_eq!(capped.retried, 2);

    let pending: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE status = 'pending'",
            [],
            |row| row.get(0),
        )
        .expect("count pending rows");
    assert_eq!(
        pending, 2,
        "budget must cap requeues to the remaining cycle budget"
    );
}

#[test]
fn table_session_insert_success_maps_remote_id_and_close_update_uses_it() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    // Local order created before the open INSERT round-tripped; its
    // table_session_id is still the local placeholder.
    conn.execute(
        "INSERT INTO orders (
                 id, items, total_amount, status, sync_status,
                 table_session_id, created_at, updated_at
             ) VALUES (
                 'local-table-order-9', '[]', 24.5, 'completed', 'synced',
                 'local-table-session:local-table-order-9', datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed local table order");

    // Open INSERT succeeds and returns the remote session UUID.
    let remote_session_id = "11111111-1111-4111-8111-111111111111";
    let insert_item = queue_item(
        "restaurant_table_sessions",
        "INSERT",
        "table-session-open-event-9",
        json!({
            "client_event_id": "table-session-open-event-9",
            "branch_id": TEST_BRANCH_ID,
            "primary_table_id": "table-9",
            "active_order_client_id": "local-table-order-9"
        }),
    );
    let response = json!({
        "success": true,
        "session": { "id": remote_session_id }
    });
    apply_success(&conn, &insert_item, Some(&response)).expect("apply table-session insert");

    let mapped: String = conn
        .query_row(
            "SELECT table_session_id FROM orders WHERE id = 'local-table-order-9'",
            [],
            |row| row.get(0),
        )
        .expect("read mapped table_session_id");
    assert_eq!(mapped, remote_session_id);

    // A later close UPDATE keyed by the local placeholder now resolves to
    // the remote UUID path.
    let close_item = queue_item(
        "restaurant_table_sessions",
        "UPDATE",
        "local-table-session:local-table-order-9",
        json!({
            "action": "close",
            "status": "closed",
            "release_status": "cleaning",
            "force": true,
            "branch_id": TEST_BRANCH_ID
        }),
    );
    match prepare_request(&conn, &close_item).expect("prepare table-session close") {
        RequestPreparation::Ready(spec) => {
            assert_eq!(
                spec.endpoint,
                format!("/api/pos/table-sessions/{remote_session_id}")
            );
            assert_eq!(spec.method, Method::PATCH);
        }
        other => panic!("expected resolved close request, got {other:?}"),
    }
}

#[test]
fn unresolved_paid_table_session_close_is_consumed_locally() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let local_order_id = "34ccc66a-ab4d-4b1d-bef2-0869f42088c7";
    let remote_order_id = "19b13a49-dc22-4dcf-b9c8-054afdf2a0e9";

    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, items, total_amount, status, sync_status,
                 payment_status, table_id, table_number, guest_count,
                 branch_id, client_request_id, created_at, updated_at
             ) VALUES (
                 ?1, ?2, '[]', 10.5, 'completed', 'synced',
                 'paid', '81193c14-1334-4fc6-b474-db14b7a0a53f', 'B01', 1,
                 ?3, '44a7bacf-d9e7-4e53-b3a2-e08928f964c4',
                 datetime('now'), datetime('now')
             )",
        params![local_order_id, remote_order_id, TEST_BRANCH_ID],
    )
    .expect("seed paid local table order");
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status,
                 sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 '846dca19-bcda-4937-9eac-0d3d5201506a', ?1, 'cash',
                 10.5, 1050, 'completed', 'synced', 'applied',
                 datetime('now'), datetime('now')
             )",
        params![local_order_id],
    )
    .expect("seed completed local payment");

    let close_item = queue_item(
        "restaurant_table_sessions",
        "UPDATE",
        &format!("local-table-session:{local_order_id}"),
        json!({
            "action": "close",
            "status": "closed",
            "release_status": "cleaning",
            "force": true,
            "client_event_id": "pos-tauri-table-close-local-table-session",
            "branch_id": TEST_BRANCH_ID
        }),
    );

    match prepare_request(&conn, &close_item).expect("prepare orphan close") {
        RequestPreparation::Consumed { reason } => {
            assert!(reason.contains(local_order_id));
            assert!(reason.contains(remote_order_id));
        }
        other => panic!("expected local consume outcome, got {other:?}"),
    }
}

/// 07/12/2026: a table paid before its order was uploaded (without
/// internet, or within seconds) opened again on the server, and the next
/// order on it was refused. The open its order had queued went out after
/// the payment had closed the check.
#[test]
fn a_queued_table_open_is_not_sent_once_its_order_is_paid_or_ended() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    conn.execute(
        "INSERT INTO orders (id, client_request_id, items, total_amount, status, sync_status,
                 branch_id, created_at, updated_at)
             VALUES ('local-order', 'client-order', '[]', 9.0, 'pending', 'pending', ?1,
                     datetime('now'), datetime('now'))",
        params![TEST_BRANCH_ID],
    )
    .expect("seed the table order");
    let is_sent = |action: &str, client_order_id: &str| {
        let item = queue_item(
            "restaurant_table_sessions",
            "INSERT",
            "pos-tauri-table-session-client-order",
            json!({
                "action": action,
                "table_id": "table-1",
                "active_order_id": "local-order",
                "active_order_client_id": client_order_id,
                "client_order_id": client_order_id,
                "branch_id": TEST_BRANCH_ID
            }),
        );
        match prepare_request(&conn, &item).expect("prepare the table open") {
            RequestPreparation::Ready(_) => true,
            RequestPreparation::Consumed { .. } => false,
            other => panic!("unexpected table open outcome {other:?}"),
        }
    };

    let remote = "19b13a49-dc22-4dcf-b9c8-054afdf2a0e9";
    for (supabase_id, status, payment_status, sent) in [
        // Not uploaded yet: the server answers that it waits for the order.
        (None, "pending", "paid", true),
        (Some(remote), "pending", "pending", true),
        (Some(remote), "ready", "partially_paid", true),
        (Some(remote), "pending", "paid", false),
        (Some(remote), "completed", "pending", false),
        (Some(remote), "cancelled", "pending", false),
    ] {
        conn.execute(
            "UPDATE orders SET supabase_id = ?1, status = ?2, payment_status = ?3",
            params![supabase_id, status, payment_status],
        )
        .expect("move the order on");
        for client_order_id in ["client-order", "local-order"] {
            assert_eq!(
                is_sent("open", client_order_id),
                sent,
                "{supabase_id:?} {status} {payment_status} {client_order_id}"
            );
        }
        assert!(is_sent("reopen", "client-order"));
    }

    // An order this till does not hold is the server's to judge.
    conn.execute("DELETE FROM orders", []).expect("forget it");
    assert!(is_sent("open", "client-order"));
}

/// Item D1 (fix review 30/09/2026): a queued table close sent without
/// `force` gets the server's 409 "outstanding balance" while the table's
/// own payment is still on this till. It used to spend a deferral each
/// round and escalate to `conflict` (a Z blocker) at 50 when that payment
/// row was stuck. Now it waits on the payment without spending its
/// budget; a close with nothing of its own in flight escalates as before.
fn seed_owing_table_close(conn: &Connection, payment_sync_state: &str) -> String {
    let session_id = "5d6e7f80-9a1b-4c2d-8e3f-405162738495";
    conn.execute(
        "INSERT INTO orders (id, items, total_amount, status, sync_status, payment_status,
                 table_session_id, branch_id, created_at, updated_at)
             VALUES ('order-owing-close', '[]', 13.0, 'completed', 'synced', 'paid', ?1, ?2,
                     datetime('now'), datetime('now'))",
        params![session_id, TEST_BRANCH_ID],
    )
    .expect("seed the table order");
    conn.execute(
        "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                 table_session_id, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-owing-close', 'order-owing-close', 'cash', 13.0, 1300, 'completed',
                     ?1, 'pending', ?2, datetime('now'), datetime('now'))",
        params![session_id, payment_sync_state],
    )
    .expect("seed the table's payment");
    let queue_id = enqueue(
        conn,
        &EnqueueInput {
            table_name: "restaurant_table_sessions".to_string(),
            record_id: session_id.to_string(),
            operation: "UPDATE".to_string(),
            data: json!({
                "action": "close",
                "status": "closed",
                "release_status": "cleaning",
                "branch_id": TEST_BRANCH_ID
            })
            .to_string(),
            organization_id: "org-1".to_string(),
            priority: Some(0),
            module_type: Some("table_service".to_string()),
            conflict_strategy: Some("server-wins".to_string()),
            version: Some(1),
        },
    )
    .expect("enqueue the close");
    // One deferral short of the cap.
    conn.execute(
        "UPDATE parity_sync_queue SET attempts = ?2 WHERE id = ?1",
        params![queue_id, MAX_DEFERRAL_CYCLES - 1],
    )
    .expect("age the close");
    queue_id
}

const OUTSTANDING_CLOSE_REFUSAL: &str =
    r#"{"success":false,"error":"Cannot close a table session with an outstanding balance"}"#;

#[test]
fn outstanding_money_response_only_defers_the_original_close() {
    let conn = test_connection();
    seed_owing_table_close(&conn, "pending");
    let mut item = list_actionable_items(
        &conn,
        &QueueListQuery {
            limit: Some(1),
            module_type: None,
        },
    )
    .unwrap()
    .pop()
    .unwrap();
    let body = "Cannot close a table session with outstanding money";
    assert!(is_table_session_close_waiting_payment_response(
        409, body, &item
    ));
    assert!(!is_table_session_close_waiting_payment_response(
        400, body, &item
    ));
    assert!(!is_table_session_close_waiting_payment_response(
        409,
        "Other conflict",
        &item
    ));
    item.operation = "DELETE".into();
    assert!(!is_table_session_close_waiting_payment_response(
        409, body, &item
    ));
    item.operation = "UPDATE".into();
    item.data = json!({"action":"whole_order_cancel"}).to_string();
    assert!(!is_table_session_close_waiting_payment_response(
        409, body, &item
    ));
}

#[tokio::test]
#[serial_test::serial]
async fn a_close_waiting_on_its_tables_local_payment_never_escalates() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);
    let queue_id = seed_owing_table_close(&conn, "pending");
    let conn = std::sync::Mutex::new(conn);
    let (base_url, _requests, server) =
        spawn_mock_http_server(vec![MockResponse::json(409, OUTSTANDING_CLOSE_REFUSAL)]).await;

    process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");

    let (status, attempts, error): (String, i64, Option<String>) = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT status, attempts, error_message FROM parity_sync_queue WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("the close row");
    assert_eq!(
        status, "pending",
        "never a conflict while its payment is on the way"
    );
    assert_eq!(attempts, MAX_DEFERRAL_CYCLES - 1, "no deferral spent");
    assert_eq!(
        error.as_deref(),
        Some(TABLE_SESSION_CLOSE_LOCAL_PAYMENT_WAIT_REASON)
    );
    server.abort();
}

#[tokio::test]
#[serial_test::serial]
async fn a_close_with_nothing_of_its_own_in_flight_still_escalates() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);
    // The table's payment already reached the server: the refusal is a
    // real balance on the server.
    let queue_id = seed_owing_table_close(&conn, "applied");
    let conn = std::sync::Mutex::new(conn);
    let (base_url, _requests, server) =
        spawn_mock_http_server(vec![MockResponse::json(409, OUTSTANDING_CLOSE_REFUSAL)]).await;

    process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");

    let status: String = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT status FROM parity_sync_queue WHERE id = ?1",
            params![queue_id],
            |row| row.get(0),
        )
        .expect("the close row");
    assert_eq!(status, "conflict");
    server.abort();
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_drains_obsolete_paid_table_session_close_without_http() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);
    let local_order_id = "34ccc66a-ab4d-4b1d-bef2-0869f42088c7";
    let remote_order_id = "19b13a49-dc22-4dcf-b9c8-054afdf2a0e9";

    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, items, total_amount, status, sync_status,
                 payment_status, table_id, table_number, guest_count,
                 branch_id, created_at, updated_at
             ) VALUES (
                 ?1, ?2, '[]', 10.5, 'completed', 'synced',
                 'paid', '81193c14-1334-4fc6-b474-db14b7a0a53f', 'B01', 1,
                 ?3, datetime('now'), datetime('now')
             )",
        params![local_order_id, remote_order_id, TEST_BRANCH_ID],
    )
    .expect("seed paid local table order");
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status,
                 sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 'pay-reconciled-close', ?1, 'cash', 10.5, 1050,
                 'completed', 'synced', 'applied', datetime('now'), datetime('now')
             )",
        params![local_order_id],
    )
    .expect("seed completed local payment");

    let queue_id = enqueue(
        &conn,
        &EnqueueInput {
            table_name: "restaurant_table_sessions".to_string(),
            record_id: format!("local-table-session:{local_order_id}"),
            operation: "UPDATE".to_string(),
            data: json!({
                "action": "close",
                "status": "closed",
                "release_status": "cleaning",
                "force": true,
                "branch_id": TEST_BRANCH_ID
            })
            .to_string(),
            organization_id: "org-1".to_string(),
            priority: Some(0),
            module_type: Some("table_service".to_string()),
            conflict_strategy: Some("server-wins".to_string()),
            version: Some(1),
        },
    )
    .expect("enqueue orphan close");

    let conn = std::sync::Mutex::new(conn);
    let result = process_queue(&conn, "http://127.0.0.1:9", "api-key")
        .await
        .expect("process queue");
    assert_eq!(result.processed, 1);
    assert_eq!(result.failed, 0);
    assert_eq!(result.conflicts, 0);

    let remaining: i64 = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE id = ?1",
            params![queue_id],
            |row| row.get(0),
        )
        .expect("read queue state");
    assert_eq!(remaining, 0);

    clear_terminal_identity();
}

#[test]
fn prepare_request_keeps_non_uuid_table_session_in_payment_metadata() {
    // Guard: the new table-session resolution path must not alter how the
    // payments path stows a non-UUID table session id into metadata.
    let conn = test_connection();
    seed_terminal_context(&conn);

    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, items, total_amount, total_amount_cents, status, sync_status,
                 created_at, updated_at
             ) VALUES (
                 'order-metadata-guard', 'remote-order-metadata-guard',
                 '[]', 18.0, 1800, 'completed', 'synced', datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed payment order");

    let item = queue_item(
        "payments",
        "INSERT",
        "pay-metadata-guard",
        json!({
            "paymentId": "pay-metadata-guard",
            "orderId": "order-metadata-guard",
            "amount": 18.0,
            "method": "cash",
            "tableSessionId": "local-table-session:order-metadata-guard"
        }),
    );

    let spec = match prepare_request(&conn, &item).expect("prepare payment via dispatcher") {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready payment request, got {other:?}"),
    };
    let body = serde_json::from_str::<Value>(spec.body.as_deref().expect("payment body"))
        .expect("parse payment body");

    assert_eq!(body.get("table_session_id"), None);
    assert_eq!(
        body.pointer("/metadata/local_table_session_id")
            .and_then(Value::as_str),
        Some("local-table-session:order-metadata-guard")
    );
}

/// B1 (fix review 30/09/2026): a payment set aside for review is never
/// sent again, whatever queue row still names it.
#[test]
fn prepare_request_consumes_a_set_aside_payment_without_sending_it() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    conn.execute_batch(
        "INSERT INTO orders (id, supabase_id, items, total_amount, total_amount_cents, status,
                 payment_status, sync_status, created_at, updated_at)
             VALUES ('order-set-aside', 'remote-order-set-aside', '[]', 13.0, 1300, 'completed',
                     'paid', 'synced', datetime('now'), datetime('now'));
             INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                 sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-set-aside', 'order-set-aside', 'cash', 13.0, 1300, 'completed',
                     'pending', 'syncing', datetime('now'), datetime('now'));",
    )
    .expect("seed");
    crate::payment_review::set_aside_already_paid_payment(
        &conn,
        "pay-set-aside",
        Some("srv-card"),
        "2026-09-30T10:06:00Z",
    )
    .expect("set aside");

    let item = queue_item(
        "payments",
        "INSERT",
        "pay-set-aside",
        json!({
            "paymentId": "pay-set-aside",
            "orderId": "order-set-aside",
            "amount": 13.0,
            "method": "cash"
        }),
    );
    match prepare_request(&conn, &item).expect("prepare") {
        RequestPreparation::Consumed { reason } => {
            assert!(reason.contains("set aside"), "{reason}")
        }
        other => panic!("a set-aside payment must never be sent, got {other:?}"),
    }
}

#[test]
fn prepare_payment_request_includes_settlement_adjustments() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    conn.execute(
            "INSERT INTO orders (
                 id, supabase_id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at
             ) VALUES (
                 'order-payment-settlement', 'remote-order-payment-settlement', '[]', 4.89, 489, 'completed', 'synced', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed order");
    conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 'pay-settlement', 'order-payment-settlement', 'card', 15.19, 1519, 'completed', 'pending', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed payment");

    let settlement_adjustment = json!({
        "adjustment_id": "adj-settlement",
        "payment_id": "pay-settlement",
        "order_id": "order-payment-settlement",
        "adjustment_type": "refund",
        "adjustment_context": "edit_settlement",
        "amount": 10.30,
        "amount_cents": 1030,
        "idempotency_key": "adjustment:adj-settlement",
    });
    let payload = json!({
        "paymentId": "pay-settlement",
        "orderId": "order-payment-settlement",
        "amount": 15.19,
        "method": "card",
        "settlement_adjustments": [settlement_adjustment],
    });
    let item = queue_item("payments", "INSERT", "pay-settlement", payload.clone());
    let request = match prepare_payment_request(&conn, &item, &payload, TEST_TERMINAL_ID)
        .expect("prepare payment request")
    {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready payment request, got {other:?}"),
    };
    let body = serde_json::from_str::<Value>(request.body.as_deref().expect("request body"))
        .expect("parse request body");
    let proof_rows = body
        .get("settlement_adjustments")
        .and_then(Value::as_array)
        .expect("settlement proof rows");

    assert_eq!(proof_rows.len(), 1);
    assert_eq!(
        proof_rows[0].get("amount_cents").and_then(Value::as_i64),
        Some(1030)
    );
    assert_eq!(
        body.pointer("/metadata/settlement_refund_total")
            .and_then(Value::as_f64),
        Some(10.3)
    );
    assert_eq!(
        body.pointer("/metadata/settlement_net_payment_amount")
            .and_then(Value::as_f64),
        Some(4.89)
    );
}

#[test]
fn retry_failed_legacy_order_insert_items_requeues_known_validation_failures() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    let queue_id = enqueue_test_item(
        &conn,
        "orders",
        "INSERT",
        "order-legacy-4",
        json!({
            "branchId": TEST_BRANCH_ID,
            "orderType": "pickup",
            "paymentData": {
                "method": "cash"
            },
            "total": 9.5,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "quantity": 1,
                "price": 9.5,
                "name": "Burger",
                "customizations": [{
                    "optionId": "well-done",
                    "name": "Well Done"
                }]
            }]
        }),
    );
    let unrelated_queue_id = enqueue_test_item(
        &conn,
        "orders",
        "INSERT",
        "order-legacy-5",
        json!({
            "branchId": TEST_BRANCH_ID,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "quantity": 1,
                "price": 4.0,
                "name": "Tea"
            }]
        }),
    );

    conn.execute(
            "UPDATE parity_sync_queue
             SET status = 'failed',
                 attempts = 3,
                 error_message = ?2
             WHERE id = ?1",
            params![
                queue_id,
                r#"HTTP 400: {"success":false,"error":"Validation failed","details":[{"field":"items.0.customizations","message":"Expected object, received array"},{"field":"order_type","message":"Required"},{"field":"payment_method","message":"Required"},{"field":"total_amount","message":"Required"}]}"#
            ],
        )
        .expect("seed failed legacy validation error");
    conn.execute(
        "UPDATE parity_sync_queue
             SET status = 'failed',
                 attempts = 2,
                 error_message = ?2
             WHERE id = ?1",
        params![
            unrelated_queue_id,
            "HTTP 400: some other validation failure"
        ],
    )
    .expect("seed unrelated failure");

    let result = retry_failed_legacy_order_insert_items_limited(&conn, 1)
        .expect("retry failed legacy order rows");
    assert_eq!(result.retried, 1);

    let retried_row: (String, i64, Option<String>) = conn
        .query_row(
            "SELECT status, attempts, error_message
                 FROM parity_sync_queue
                 WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("read retried queue row");
    assert_eq!(retried_row.0, "pending");
    assert_eq!(retried_row.1, 0);
    assert_eq!(retried_row.2, None);

    let unrelated_status: String = conn
        .query_row(
            "SELECT status FROM parity_sync_queue WHERE id = ?1",
            params![unrelated_queue_id],
            |row| row.get(0),
        )
        .expect("read unrelated queue row");
    assert_eq!(unrelated_status, "failed");
}

#[test]
fn retry_failed_order_update_requeues_customizations_shape_failures() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    let queue_id = enqueue_test_item(
        &conn,
        "orders",
        "UPDATE",
        "order-update-customizations",
        json!({
            "orderId": "order-update-customizations",
            "status": "pending",
            "items": [{
                "menu_item_id": TEST_MENU_ITEM_ID,
                "quantity": 1,
                "unit_price": 6.4,
                "name": "Crepe",
                "customizations": []
            }]
        }),
    );

    conn.execute(
            "UPDATE parity_sync_queue
             SET status = 'failed',
                 attempts = 1,
                 error_message = ?2
             WHERE id = ?1",
            params![
                queue_id,
                r#"HTTP 400: {"success":false,"error":"Validation failed","details":[{"field":"items.0.customizations","message":"Expected object, received array"}]}"#
            ],
        )
        .expect("seed failed update validation error");

    let result = retry_failed_legacy_order_insert_items_limited(&conn, 1)
        .expect("retry failed order update row");
    assert_eq!(result.retried, 1);

    let retried_row: (String, i64, Option<String>) = conn
        .query_row(
            "SELECT status, attempts, error_message
                 FROM parity_sync_queue
                 WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("read retried queue row");
    assert_eq!(retried_row.0, "pending");
    assert_eq!(retried_row.1, 0);
    assert_eq!(retried_row.2, None);
}

#[test]
fn retry_failed_legacy_order_insert_items_requeues_tip_amount_validation_failures() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    let queue_id = enqueue_test_item(
        &conn,
        "orders",
        "INSERT",
        "order-legacy-tip-2",
        json!({
            "branchId": TEST_BRANCH_ID,
            "orderType": "pickup",
            "paymentMethod": "cash",
            "tipAmount": Value::Null,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "quantity": 1,
                "price": 3.5,
                "name": "Tea"
            }]
        }),
    );

    conn.execute(
            "UPDATE parity_sync_queue
             SET status = 'failed',
                 attempts = 2,
                 error_message = ?2
             WHERE id = ?1",
            params![
                queue_id,
                r#"HTTP 400: {"success":false,"error":"Validation failed","details":[{"field":"tip_amount","message":"Expected number, received null"}]}"#
            ],
        )
        .expect("seed tip amount validation failure");

    let result = retry_failed_legacy_order_insert_items_limited(&conn, 1)
        .expect("retry failed legacy order rows");
    assert_eq!(result.retried, 1);

    let retried_row: (String, i64, Option<String>) = conn
        .query_row(
            "SELECT status, attempts, error_message
                 FROM parity_sync_queue
                 WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("read retried queue row");
    assert_eq!(retried_row.0, "pending");
    assert_eq!(retried_row.1, 0);
    assert_eq!(retried_row.2, None);
}

#[test]
fn retry_failed_legacy_order_insert_items_requeues_schema_cache_failures() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    let queue_id = enqueue_test_item(
        &conn,
        "orders",
        "INSERT",
        "order-schema-cache-1",
        json!({
            "branchId": TEST_BRANCH_ID,
            "orderType": "delivery",
            "paymentMethod": "cash",
            "countryCode": "gr",
            "pricingMode": "gross",
            "totalAmount": 4.79,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "quantity": 1,
                "price": 4.79,
                "name": "Crepe"
            }]
        }),
    );

    conn.execute(
            "UPDATE parity_sync_queue
             SET status = 'failed',
                 attempts = 4,
                 error_message = ?2
             WHERE id = ?1",
            params![
                queue_id,
                "HTTP 500: {\"success\":false,\"error\":\"Failed to create order\",\"details\":\"Failed to create order: Could not find the 'country_code' column of 'orders' in the schema cache\"}"
            ],
        )
        .expect("seed schema cache validation failure");

    let result = retry_failed_legacy_order_insert_items_limited(&conn, 1)
        .expect("retry failed legacy order rows");
    assert_eq!(result.retried, 1);

    let retried_row: (String, i64, Option<String>) = conn
        .query_row(
            "SELECT status, attempts, error_message
                 FROM parity_sync_queue
                 WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("read retried queue row");
    assert_eq!(retried_row.0, "pending");
    assert_eq!(retried_row.1, 0);
    assert_eq!(retried_row.2, None);
}

#[test]
fn retry_failed_legacy_order_insert_items_requeues_duplicate_order_number_failures() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    let queue_id = enqueue_test_item(
        &conn,
        "orders",
        "INSERT",
        "order-duplicate-number-1",
        json!({
            "branchId": TEST_BRANCH_ID,
            "orderType": "pickup",
            "paymentMethod": "cash",
            "totalAmount": 6.5,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "quantity": 1,
                "price": 6.5,
                "name": "Toast"
            }]
        }),
    );

    conn.execute(
            "UPDATE parity_sync_queue
             SET status = 'failed',
                 attempts = 3,
                 error_message = ?2
             WHERE id = ?1",
            params![
                queue_id,
                "HTTP 500: {\"success\":false,\"error\":\"Failed to create order\",\"details\":\"Failed to create order: duplicate key value violates unique constraint \\\"uq_orders_order_number\\\"\"}"
            ],
        )
        .expect("seed duplicate order number failure");

    let result = retry_failed_legacy_order_insert_items_limited(&conn, 1)
        .expect("retry failed legacy order rows");
    assert_eq!(result.retried, 1);

    let retried_row: (String, i64, Option<String>) = conn
        .query_row(
            "SELECT status, attempts, error_message
                 FROM parity_sync_queue
                 WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("read retried queue row");
    assert_eq!(retried_row.0, "pending");
    assert_eq!(retried_row.1, 0);
    assert_eq!(retried_row.2, None);
}

#[test]
fn retry_failed_legacy_order_insert_items_requeues_parent_customer_repair_failures() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    let queue_id = enqueue_test_item(
        &conn,
        "orders",
        "INSERT",
        "order-customer-parent-1",
        json!({
            "branchId": TEST_BRANCH_ID,
            "orderType": "delivery",
            "paymentMethod": "card",
            "customerId": "dac7359e-6f88-44df-bca9-2dee9898d0cf",
            "customerName": "WOLT",
            "customerPhone": "111",
            "totalAmount": 7.95,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "quantity": 1,
                "price": 7.95,
                "name": "Manual item",
                "customizations": {}
            }]
        }),
    );

    conn.execute(
            "UPDATE parity_sync_queue
             SET status = 'failed',
                 attempts = 50,
                 error_message = ?2
             WHERE id = ?1",
            params![
                queue_id,
                "HTTP 500: {\"success\":false,\"error\":\"Failed to create order\",\"details\":\"Customer not found in organization\"}"
            ],
        )
        .expect("seed customer parent validation failure");

    let result = retry_failed_legacy_order_insert_items_limited(&conn, 1)
        .expect("retry failed order parent customer row");
    assert_eq!(result.retried, 1);

    let retried_row: (String, i64, Option<String>) = conn
        .query_row(
            "SELECT status, attempts, error_message
                 FROM parity_sync_queue
                 WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("read retried queue row");
    assert_eq!(retried_row.0, "pending");
    assert_eq!(retried_row.1, 0);
    assert_eq!(retried_row.2, None);
}

#[test]
fn retry_failed_rate_limited_items_requeues_a_bounded_batch() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    let queue_ids: Vec<String> = (0..4)
        .map(|index| {
            enqueue_test_item(
                &conn,
                "orders",
                "INSERT",
                &format!("order-rate-limit-{index}"),
                json!({
                    "branchId": TEST_BRANCH_ID,
                    "orderType": "pickup",
                    "paymentMethod": "cash",
                    "totalAmount": 5.0 + index as f64,
                    "items": [{
                        "menuItemId": TEST_MENU_ITEM_ID,
                        "quantity": 1,
                        "price": 5.0 + index as f64,
                        "name": format!("Item {index}"),
                        "customizations": {}
                    }]
                }),
            )
        })
        .collect();

    for queue_id in &queue_ids {
        conn.execute(
                "UPDATE parity_sync_queue
                 SET status = 'failed',
                     error_message = ?2
                 WHERE id = ?1",
                params![
                    queue_id,
                    r#"HTTP 429: {"success":false,"error":"Rate limit exceeded. Maximum 20 requests per 60 seconds."}"#
                ],
            )
            .expect("seed rate-limited failure");
    }

    let result =
        retry_failed_rate_limited_items_limited(&conn, 2).expect("requeue rate-limited rows");
    assert_eq!(result.retried, 2);

    let pending_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE status = 'pending'",
            [],
            |row| row.get(0),
        )
        .expect("count pending rows");
    let failed_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE status = 'failed'",
            [],
            |row| row.get(0),
        )
        .expect("count failed rows");

    assert_eq!(pending_count, 2);
    assert_eq!(failed_count, 2);
}

#[test]
fn invalid_fiscal_issued_at_error_accepts_server_error_name_variants() {
    for error_name in [
        "InvalidFiscalReceiptInput",
        "Invalid FiscalReceiptInput",
        "Invalid Fiscal Receipt Input",
        "invalid_fiscal_receipt_input",
    ] {
        let error = format!(
            r#"HTTP 400: {{"error":"{error_name}","issues":[{{"validation":"datetime","message":"Invalid datetime","path":["issuedAt"]}}]}}"#
        );
        assert!(
            is_invalid_fiscal_issued_at_error(&error),
            "should match fiscal issuedAt datetime error variant: {error_name}"
        );
    }
}

#[test]
fn retry_failed_invalid_fiscal_issued_at_items_rewrites_payload_and_requeues() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let queue_id = enqueue(
        &conn,
        &EnqueueInput {
            table_name: "fiscal_submission".to_string(),
            record_id: "ord-fiscal-retry-date".to_string(),
            operation: "INSERT".to_string(),
            data: json!({
                "organizationId": "org-1",
                "branchId": TEST_BRANCH_ID,
                "orderId": "ord-fiscal-retry-date",
                "receiptNumber": "R-FISCAL-RETRY-DATE",
                "issuedAt": "2026-06-19 11:35:00",
                "totals": {
                    "netCents": 2540,
                    "vatCents": 610,
                    "grossCents": 3150,
                    "currency": "EUR"
                },
                "vatBreakdown": [],
                "lines": [],
                "payments": [],
                "metadata": {}
            })
            .to_string(),
            organization_id: "org-1".to_string(),
            priority: Some(100),
            module_type: Some("fiscal".to_string()),
            conflict_strategy: Some("last-write-wins".to_string()),
            version: Some(1),
        },
    )
    .expect("enqueue fiscal row");
    conn.execute(
            "UPDATE parity_sync_queue
             SET status = 'failed',
                 attempts = 10,
                 error_message = ?2
             WHERE id = ?1",
            params![
                queue_id.as_str(),
                r#"HTTP 400: {"error":"InvalidFiscalReceiptInput","issues":[{"code":"invalid_string","validation":"datetime","message":"Invalid datetime","path":["issuedAt"]}]}"#
            ],
        )
        .expect("seed invalid fiscal failure");

    let result = retry_failed_invalid_fiscal_issued_at_items_limited(&conn, 1)
        .expect("retry failed fiscal issuedAt rows");
    assert_eq!(result.retried, 1);

    let (status, attempts, error_message, data): (String, i64, Option<String>, String) = conn
        .query_row(
            "SELECT status, attempts, error_message, data
                 FROM parity_sync_queue
                 WHERE id = ?1",
            params![queue_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("read fiscal row");
    let payload = serde_json::from_str::<Value>(&data).expect("parse fiscal data");

    assert_eq!(status, "pending");
    assert_eq!(attempts, 0);
    assert_eq!(error_message, None);
    assert_eq!(
        payload.get("issuedAt").and_then(Value::as_str),
        Some("2026-06-19T11:35:00.000Z")
    );
}

#[test]
fn resolve_failed_payment_total_conflict_items_limited_voids_stale_overpay_rows_using_server_hint()
{
    let conn = test_connection();
    seed_terminal_context(&conn);

    // W4e Step 0: dual-populate (9.50 → 950, 4.79 → 479, 0.55 → 55).
    conn.execute(
        "INSERT INTO orders (
                id, items, total_amount, total_amount_cents, status, payment_status,
                payment_transaction_id, sync_status, created_at, updated_at
             ) VALUES (
                'ord-payment-stale', '[]', 9.50, 950, 'completed', 'paid',
                'pay-valid', 'synced', datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed order");
    conn.execute(
        "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                remote_payment_id, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                'pay-valid', 'ord-payment-stale', 'cash', 4.79, 479, 'EUR', 'completed',
                'remote-pay-valid', 'synced', 'applied', datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed canonical payment");
    conn.execute(
        "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, currency, status,
                sync_status, sync_state, created_at, updated_at
             ) VALUES (
                'pay-stale', 'ord-payment-stale', 'cash', 0.55, 55, 'EUR', 'completed',
                'failed', 'failed', datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed stale overpay");

    let queue_id = enqueue_test_item(
        &conn,
        "payments",
        "INSERT",
        "pay-stale",
        json!({
            "paymentId": "pay-stale",
            "orderId": "ord-payment-stale",
            "amount": 0.55
        }),
    );
    conn.execute(
            "UPDATE parity_sync_queue
             SET status = 'failed',
                 error_message = ?1
             WHERE id = ?2",
            params![
                "HTTP 422: {\"success\":false,\"error\":\"Payment exceeds order total\",\"details\":\"Order total: 4.79, tip: 0, existing completed: 4.79, payment: 0.55\"}",
                queue_id.as_str()
            ],
        )
        .expect("seed failed payment total conflict");

    let result = resolve_failed_payment_total_conflict_items_limited(&conn, 1)
        .expect("resolve payment total conflicts");
    assert_eq!(result.retried, 1);

    let (status, sync_status, sync_state): (String, String, String) = conn
        .query_row(
            "SELECT status, sync_status, sync_state
                 FROM order_payments
                 WHERE id = 'pay-stale'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("read stale payment row");
    assert_eq!(status, "voided");
    assert_eq!(sync_status, "synced");
    assert_eq!(sync_state, "applied");

    let remaining: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE id = ?1",
            params![queue_id.as_str()],
            |row| row.get(0),
        )
        .expect("count payment parity rows");
    assert_eq!(remaining, 0);
}

#[allow(clippy::too_many_arguments)]
fn seed_repair_aggregate_queue_row(
    conn: &Connection,
    id: &str,
    organization_id: &str,
    repair_id: &str,
    record_id: &str,
    version: i64,
    created_at: &str,
    priority: i64,
    status: &str,
    next_retry_at: Option<&str>,
    last_attempt: Option<&str>,
    claim_generation: i64,
) {
    let table_name = if record_id == repair_id {
        "repairs"
    } else {
        "repair_attachments"
    };
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, last_attempt, error_message, next_retry_at,
                 retry_delay_ms, priority, module_type, conflict_strategy, version,
                 repair_aggregate_id, claim_generation, status
             ) VALUES (?1, ?2, ?3, 'INSERT', 'opaque', ?4, ?5, 0, ?6, NULL, ?7,
                       1000, ?8, 'repairs', 'manual', ?9, ?10, ?11, ?12)",
        params![
            id,
            table_name,
            record_id,
            organization_id,
            created_at,
            last_attempt,
            next_retry_at,
            priority,
            version,
            repair_id,
            claim_generation,
            status,
        ],
    )
    .expect("seed repair aggregate queue row");
    if table_name == "repair_attachments" {
        conn.execute(
            "INSERT INTO repair_attachment_staging (
                     organization_id, branch_id, terminal_id, attachment_id, repair_id,
                     operation_id, queue_id, expected_version, scope_generation, file_key,
                     metadata_nonce, metadata_ciphertext, sha256_hex, mime_type, size_bytes,
                     state, created_at, updated_at
                 ) VALUES (
                     ?1, 'branch-test', 'terminal-test', ?2, ?3, ?4, ?4, ?5, 1,
                     'test-cipher.part', zeroblob(12), zeroblob(16),
                     'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
                     'image/jpeg', 1, 'queued', ?6, ?6
                 )",
            params![
                organization_id,
                record_id,
                repair_id,
                id,
                version,
                created_at
            ],
        )
        .expect("seed repair attachment staging binding");
    }
}

fn seed_generic_ordering_row(
    conn: &Connection,
    id: &str,
    organization_id: &str,
    created_at: &str,
    priority: i64,
) {
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, repair_aggregate_id, status
             ) VALUES (?1, 'orders', ?2, 'UPDATE', '{}', ?3, ?4, 1000, ?5,
                       'orders', 'server-wins', 1, NULL, 'pending')",
        params![
            id,
            format!("record-{id}"),
            organization_id,
            created_at,
            priority
        ],
    )
    .expect("seed generic ordering row");
}

#[test]
fn repair_aggregate_peek_and_dequeue_use_lexicographic_head_before_priority() {
    const ORG: &str = "11111111-1111-4111-8111-111111111111";
    const REPAIR: &str = "22222222-2222-4222-8222-222222222222";
    const ATTACHMENT: &str = "33333333-3333-4333-8333-333333333333";
    const ATTACHMENT_OP: &str = "44444444-4444-4444-8444-444444444444";
    const COMMAND_OP: &str = "55555555-5555-4555-8555-555555555555";
    let conn = test_connection();
    seed_repair_aggregate_queue_row(
        &conn,
        ATTACHMENT_OP,
        ORG,
        REPAIR,
        ATTACHMENT,
        1,
        "2026-08-26T10:01:00Z",
        90,
        "pending",
        None,
        None,
        0,
    );
    seed_repair_aggregate_queue_row(
        &conn,
        COMMAND_OP,
        ORG,
        REPAIR,
        REPAIR,
        2,
        "2026-08-26T09:00:00Z",
        100,
        "pending",
        None,
        None,
        0,
    );

    assert_eq!(
        peek(&conn).unwrap().expect("aggregate head").id,
        ATTACHMENT_OP,
        "lower expected version must win within an aggregate despite global priority/time"
    );
    let first = dequeue(&conn).unwrap().expect("claim aggregate head");
    assert_eq!(first.id, ATTACHMENT_OP);
    assert!(
        peek(&conn).unwrap().is_none(),
        "an in-flight row must freeze every successor in the same aggregate"
    );
    mark_success(&conn, ATTACHMENT_OP, first.claim_generation).unwrap();
    assert_eq!(
        peek(&conn).unwrap().expect("successor unlocked").id,
        COMMAND_OP
    );
}

#[test]
fn repair_aggregate_equal_version_orders_by_created_at_then_id() {
    const ORG: &str = "11111111-1111-4111-8111-111111111111";
    const REPAIR: &str = "22222222-2222-4222-8222-222222222222";
    const EARLY_ID: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    const TIE_LOW_ID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const TIE_HIGH_ID: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let conn = test_connection();
    for (id, created_at, priority) in [
        (EARLY_ID, "2026-08-26T09:59:00Z", 1),
        (TIE_HIGH_ID, "2026-08-26T10:00:00Z", 200),
        (TIE_LOW_ID, "2026-08-26T10:00:00Z", 100),
    ] {
        seed_repair_aggregate_queue_row(
            &conn, id, ORG, REPAIR, REPAIR, 7, created_at, priority, "pending", None, None, 0,
        );
    }
    assert_eq!(
        peek(&conn).unwrap().expect("earliest equal-version row").id,
        EARLY_ID,
        "created_at precedes id and global priority inside an aggregate"
    );
    conn.execute("DELETE FROM parity_sync_queue WHERE id = ?1", [EARLY_ID])
        .unwrap();
    assert_eq!(
        peek(&conn).unwrap().expect("id tie-break row").id,
        TIE_LOW_ID,
        "id is the deterministic final predecessor key when version/time tie"
    );
}

#[test]
fn repair_aggregate_unresolved_rows_and_later_conflict_block_only_their_stream() {
    const ORG: &str = "11111111-1111-4111-8111-111111111111";
    const BLOCKED_REPAIR: &str = "22222222-2222-4222-8222-222222222222";
    const OTHER_REPAIR: &str = "33333333-3333-4333-8333-333333333333";
    for (case, blocker_status, blocker_version, candidate_version, next_retry, last_attempt) in [
        (
            "pending_future_predecessor",
            "pending",
            1,
            2,
            Some("2099-01-01T00:00:00Z"),
            None,
        ),
        ("failed_predecessor", "failed", 1, 2, None, None),
        (
            "processing_later",
            "processing",
            2,
            1,
            None,
            Some("2026-08-26T10:00:00Z"),
        ),
        ("conflict_later", "conflict", 2, 1, None, None),
    ] {
        let conn = test_connection();
        let blocker_id = format!("{case}-blocker");
        let candidate_id = format!("{case}-candidate");
        let other_id = format!("{case}-other");
        seed_repair_aggregate_queue_row(
            &conn,
            &blocker_id,
            ORG,
            BLOCKED_REPAIR,
            BLOCKED_REPAIR,
            blocker_version,
            "2026-08-26T10:00:00Z",
            1,
            blocker_status,
            next_retry,
            last_attempt,
            3,
        );
        seed_repair_aggregate_queue_row(
            &conn,
            &candidate_id,
            ORG,
            BLOCKED_REPAIR,
            BLOCKED_REPAIR,
            candidate_version,
            "2026-08-26T10:01:00Z",
            100,
            "pending",
            None,
            None,
            0,
        );
        seed_repair_aggregate_queue_row(
            &conn,
            &other_id,
            ORG,
            OTHER_REPAIR,
            OTHER_REPAIR,
            0,
            "2026-08-26T10:02:00Z",
            1,
            "pending",
            None,
            None,
            0,
        );
        assert_eq!(
            peek(&conn).unwrap().expect("unblocked repair").id,
            other_id,
            "{case} must freeze only its own aggregate"
        );
    }
}

#[test]
fn repair_aggregate_ordering_is_org_scoped_and_preserves_generic_global_priority() {
    const ORG_A: &str = "11111111-1111-4111-8111-111111111111";
    const ORG_B: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const REPAIR_A: &str = "22222222-2222-4222-8222-222222222222";
    const REPAIR_B: &str = "33333333-3333-4333-8333-333333333333";
    let conn = test_connection();
    seed_repair_aggregate_queue_row(
        &conn,
        "org-b-conflict",
        ORG_B,
        REPAIR_A,
        REPAIR_A,
        9,
        "2026-08-26T09:00:00Z",
        1,
        "conflict",
        None,
        None,
        0,
    );
    seed_repair_aggregate_queue_row(
        &conn,
        "org-a-repair-a",
        ORG_A,
        REPAIR_A,
        REPAIR_A,
        0,
        "2026-08-26T10:00:00Z",
        50,
        "pending",
        None,
        None,
        0,
    );
    seed_repair_aggregate_queue_row(
        &conn,
        "org-a-repair-b",
        ORG_A,
        REPAIR_B,
        REPAIR_B,
        0,
        "2026-08-26T10:01:00Z",
        60,
        "pending",
        None,
        None,
        0,
    );
    seed_generic_ordering_row(
        &conn,
        "generic-high-priority",
        ORG_A,
        "2026-08-26T10:02:00Z",
        200,
    );

    assert_eq!(dequeue(&conn).unwrap().unwrap().id, "generic-high-priority");
    assert_eq!(
        peek(&conn).unwrap().unwrap().id,
        "org-a-repair-b",
        "priority remains global across unrelated eligible aggregates"
    );
    conn.execute(
        "DELETE FROM parity_sync_queue WHERE id = 'org-a-repair-b'",
        [],
    )
    .unwrap();
    assert_eq!(
        peek(&conn).unwrap().unwrap().id,
        "org-a-repair-a",
        "same aggregate id in another organization must not freeze this tenant"
    );
}

#[test]
fn repair_aggregate_reserved_owner_lookalikes_are_quarantined_before_claim() {
    const ORG: &str = "11111111-1111-4111-8111-111111111111";
    const REPAIR_A: &str = "22222222-2222-4222-8222-222222222222";
    const REPAIR_B: &str = "33333333-3333-4333-8333-333333333333";
    let conn = test_connection();
    seed_repair_aggregate_queue_row(
        &conn,
        "malformed-repair-module",
        ORG,
        REPAIR_A,
        REPAIR_A,
        0,
        "2026-08-26T10:00:00Z",
        200,
        "pending",
        None,
        None,
        0,
    );
    conn.execute(
        "UPDATE parity_sync_queue SET table_name = 'orders'
              WHERE id = 'malformed-repair-module'",
        [],
    )
    .unwrap();
    seed_repair_aggregate_queue_row(
        &conn,
        "malformed-repair-table",
        ORG,
        REPAIR_B,
        REPAIR_B,
        0,
        "2026-08-26T10:01:00Z",
        190,
        "pending",
        None,
        None,
        0,
    );
    conn.execute(
        "UPDATE parity_sync_queue SET module_type = 'orders'
              WHERE id = 'malformed-repair-table'",
        [],
    )
    .unwrap();
    seed_generic_ordering_row(
        &conn,
        "valid-generic-after-malformed",
        ORG,
        "2026-08-26T10:02:00Z",
        1,
    );

    assert_eq!(
        peek(&conn).unwrap().expect("valid generic candidate").id,
        "valid-generic-after-malformed"
    );
    assert_eq!(
        dequeue(&conn)
            .unwrap()
            .expect("claim valid generic only")
            .id,
        "valid-generic-after-malformed"
    );
    for id in ["malformed-repair-module", "malformed-repair-table"] {
        let (status, error): (String, Option<String>) = conn
            .query_row(
                "SELECT status, error_message FROM parity_sync_queue WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "failed");
        assert_eq!(error.as_deref(), Some(REPAIR_RESERVED_OWNER_QUARANTINED));
    }
}

#[test]
fn repair_aggregate_semantically_malformed_native_rows_are_never_claimable() {
    const ORG: &str = "11111111-1111-4111-8111-111111111111";
    const REPAIR: &str = "22222222-2222-4222-8222-222222222222";
    const ATTACHMENT: &str = "33333333-3333-4333-8333-333333333333";
    const INVALID_COMMAND: &str = "44444444-4444-4444-8444-444444444444";
    const UNBOUND_ATTACHMENT: &str = "55555555-5555-4555-8555-555555555555";
    let conn = test_connection();
    seed_repair_aggregate_queue_row(
        &conn,
        INVALID_COMMAND,
        ORG,
        REPAIR,
        REPAIR,
        0,
        "2026-08-26T10:00:00Z",
        200,
        "pending",
        None,
        None,
        0,
    );
    conn.execute(
        "UPDATE parity_sync_queue SET operation = 'UPDATE' WHERE id = ?1",
        [INVALID_COMMAND],
    )
    .expect("malform repair command operation");
    seed_repair_aggregate_queue_row(
        &conn,
        UNBOUND_ATTACHMENT,
        ORG,
        REPAIR,
        ATTACHMENT,
        1,
        "2026-08-26T10:01:00Z",
        190,
        "pending",
        None,
        None,
        0,
    );
    conn.execute(
        "DELETE FROM repair_attachment_staging WHERE operation_id = ?1",
        [UNBOUND_ATTACHMENT],
    )
    .expect("remove attachment binding");
    seed_generic_ordering_row(
        &conn,
        "valid-generic-after-semantic-malformation",
        ORG,
        "2026-08-26T10:02:00Z",
        1,
    );

    assert_eq!(
        dequeue(&conn).unwrap().expect("claim generic row only").id,
        "valid-generic-after-semantic-malformation"
    );
    assert!(peek(&conn).unwrap().is_none());
    for id in [INVALID_COMMAND, UNBOUND_ATTACHMENT] {
        assert_eq!(
            conn.query_row(
                "SELECT status FROM parity_sync_queue WHERE id = ?1",
                [id],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
            "pending"
        );
    }
}

#[test]
fn unbound_repair_quarantine_freezes_only_repairs_in_its_organization() {
    const ORG_A: &str = "11111111-1111-4111-8111-111111111111";
    const ORG_B: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const REPAIR_A: &str = "22222222-2222-4222-8222-222222222222";
    const REPAIR_B: &str = "33333333-3333-4333-8333-333333333333";
    let conn = test_connection();
    seed_repair_aggregate_queue_row(
        &conn,
        "org-a-unknown-aggregate",
        ORG_A,
        REPAIR_A,
        REPAIR_A,
        0,
        "2026-08-26T09:00:00Z",
        1,
        "conflict",
        None,
        None,
        0,
    );
    conn.execute(
        "UPDATE parity_sync_queue
                SET repair_aggregate_id = NULL,
                    error_message = 'REPAIR_AGGREGATE_ID_MISSING'
              WHERE id = 'org-a-unknown-aggregate'",
        [],
    )
    .unwrap();
    seed_repair_aggregate_queue_row(
        &conn,
        "org-a-valid-repair",
        ORG_A,
        REPAIR_A,
        REPAIR_A,
        1,
        "2026-08-26T10:00:00Z",
        200,
        "pending",
        None,
        None,
        0,
    );
    seed_repair_aggregate_queue_row(
        &conn,
        "org-b-valid-repair",
        ORG_B,
        REPAIR_B,
        REPAIR_B,
        0,
        "2026-08-26T10:01:00Z",
        50,
        "pending",
        None,
        None,
        0,
    );
    seed_generic_ordering_row(
        &conn,
        "org-a-valid-generic",
        ORG_A,
        "2026-08-26T10:02:00Z",
        100,
    );

    assert_eq!(dequeue(&conn).unwrap().unwrap().id, "org-a-valid-generic");
    assert_eq!(
        peek(&conn)
            .unwrap()
            .expect("other organization remains eligible")
            .id,
        "org-b-valid-repair"
    );
    conn.execute(
        "UPDATE parity_sync_queue
                SET repair_aggregate_id = 'not-a-canonical-uuid'
              WHERE id = 'org-a-unknown-aggregate'",
        [],
    )
    .unwrap();
    assert_eq!(
        peek(&conn)
            .unwrap()
            .expect("noncanonical binding still freezes org-A")
            .id,
        "org-b-valid-repair"
    );
    conn.execute(
        "DELETE FROM parity_sync_queue WHERE id = 'org-a-unknown-aggregate'",
        [],
    )
    .unwrap();
    assert_eq!(
        peek(&conn).unwrap().expect("org-A repair unlocked").id,
        "org-a-valid-repair"
    );
}

#[test]
fn repair_aggregate_stale_reclaim_restores_head_and_fences_late_ack() {
    const ORG: &str = "11111111-1111-4111-8111-111111111111";
    const REPAIR: &str = "22222222-2222-4222-8222-222222222222";
    const STALE_HEAD: &str = "66666666-6666-4666-8666-666666666666";
    const STALE_SUCCESSOR: &str = "77777777-7777-4777-8777-777777777777";
    let conn = test_connection();
    seed_repair_aggregate_queue_row(
        &conn,
        STALE_HEAD,
        ORG,
        REPAIR,
        REPAIR,
        1,
        "2000-01-01T00:00:00Z",
        1,
        "processing",
        None,
        Some("2000-01-01T00:00:00Z"),
        3,
    );
    seed_repair_aggregate_queue_row(
        &conn,
        STALE_SUCCESSOR,
        ORG,
        REPAIR,
        REPAIR,
        2,
        "2026-08-26T10:01:00Z",
        100,
        "pending",
        None,
        None,
        0,
    );

    assert_eq!(recover_stale_processing_items(&conn).unwrap(), 1);
    mark_success(&conn, STALE_HEAD, 3).expect("late ack is a fenced no-op");
    assert_eq!(
        peek(&conn).unwrap().expect("reclaimed aggregate head").id,
        STALE_HEAD
    );
    let claimed = dequeue(&conn).unwrap().expect("claim reclaimed head");
    assert_eq!(claimed.id, STALE_HEAD);
    assert_eq!(claimed.claim_generation, 5);
    assert_eq!(
        conn.query_row(
            "SELECT status FROM parity_sync_queue WHERE id = ?1",
            [STALE_SUCCESSOR],
            |row| row.get::<_, String>(0),
        )
        .unwrap(),
        "pending"
    );
}

static SEMANTIC_GAP_CLAIM_TRACE_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static SEMANTIC_GAP_CLAIM_BARRIERS: std::sync::OnceLock<(std::sync::Barrier, std::sync::Barrier)> =
    std::sync::OnceLock::new();
static SEMANTIC_GAP_PEEK_TRACE_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static SEMANTIC_GAP_PEEK_BARRIERS: std::sync::OnceLock<(std::sync::Barrier, std::sync::Barrier)> =
    std::sync::OnceLock::new();

fn pause_internal_claim_after_quarantine(sql: &str) {
    if SEMANTIC_GAP_CLAIM_TRACE_ENABLED.load(std::sync::atomic::Ordering::SeqCst)
        && sql.contains("UPDATE parity_sync_queue")
        && sql.contains("SET status = 'processing'")
    {
        let barriers = SEMANTIC_GAP_CLAIM_BARRIERS
            .get_or_init(|| (std::sync::Barrier::new(2), std::sync::Barrier::new(2)));
        barriers.0.wait();
        barriers.1.wait();
    }
}

fn pause_internal_peek_after_quarantine(sql: &str) {
    if SEMANTIC_GAP_PEEK_TRACE_ENABLED.load(std::sync::atomic::Ordering::SeqCst)
        && sql.contains("SELECT candidate.id")
        && sql.contains("ORDER BY candidate.priority DESC")
        && !sql.contains("UPDATE parity_sync_queue")
    {
        let barriers = SEMANTIC_GAP_PEEK_BARRIERS
            .get_or_init(|| (std::sync::Barrier::new(2), std::sync::Barrier::new(2)));
        barriers.0.wait();
        barriers.1.wait();
    }
}

fn seed_gap_generic_control(conn: &Connection, item_id: &str) {
    seed_shared_scope(conn);
    crate::db::set_setting(
        conn,
        "terminal",
        "group_organization_id",
        "semantic-gap-org",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, claim_generation, status
             ) VALUES (?1, 'customers', ?2, 'UPDATE', '{\"safe\":true}',
                       'semantic-gap-org', '2026-08-26T07:00:01Z', 0, 1000, 1,
                       'customers', 'manual', 1, 0, 'pending')",
        params![item_id, format!("{item_id}-record")],
    )
    .expect("seed semantic-gap generic control");
    crate::group_scope::record_queue_scope(conn, item_id, "customers", "semantic-gap-org").unwrap();
}

fn insert_gap_semantic_poison(conn: &Connection, prefix: &str) {
    for (suffix, status, generation) in [
        ("pending", "pending", 0_i64),
        ("processing", "processing", 7_i64),
    ] {
        conn.execute(
            "INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, retry_delay_ms, priority, module_type,
                     conflict_strategy, version, claim_generation, status
                 ) VALUES (?1, ?2, ?3, 'UPDATE', ?4, 'semantic-gap-org',
                           '2026-08-26T07:00:00Z', 0, 1000, 100, ?5,
                           'manual', 1, ?6, ?7)",
            params![
                format!("{prefix}-{suffix}"),
                "\u{2003}repairs\u{2003}",
                format!("{prefix}-{suffix}-record"),
                format!("private-gap-payload-{prefix}-{suffix}"),
                "\u{2003}orders\u{2003}",
                generation,
                status
            ],
        )
        .expect("insert semantic-gap poison");
    }
}

#[test]
#[serial_test::serial]
fn internal_claim_and_peek_fence_unicode_poison_inserted_after_quarantine() {
    let (claim_fixture, claim_setup) = FileBackedTestDb::new("semantic-gap-claim");
    seed_gap_generic_control(&claim_setup, "semantic-gap-claim-control");
    let mut claim_worker = claim_fixture.open_race_connection();
    crate::tests::trace_statements(
        &mut claim_worker,
        Some(pause_internal_claim_after_quarantine),
    );
    SEMANTIC_GAP_CLAIM_TRACE_ENABLED.store(true, std::sync::atomic::Ordering::SeqCst);
    let claim_thread = std::thread::spawn(move || dequeue(&claim_worker));
    let claim_barriers = SEMANTIC_GAP_CLAIM_BARRIERS
        .get_or_init(|| (std::sync::Barrier::new(2), std::sync::Barrier::new(2)));
    claim_barriers.0.wait();
    let blocked_insert = claim_setup.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, claim_generation, status
             ) VALUES (
                 'semantic-gap-claim-blocked', '\u{2003}repairs\u{2003}',
                 'semantic-gap-claim-blocked-record', 'UPDATE',
                 'private-gap-payload-blocked', 'semantic-gap-org',
                 '2026-08-26T07:00:00Z', 0, 1000, 100,
                 '\u{2003}orders\u{2003}', 'manual', 1, 0, 'pending'
             )",
        [],
    );
    assert!(
        matches!(
            &blocked_insert,
            Err(rusqlite::Error::SqliteFailure(code, _))
                if code.code == rusqlite::ErrorCode::DatabaseBusy
                    || code.code == rusqlite::ErrorCode::DatabaseLocked
        ),
        "BEGIN IMMEDIATE must fence insertion between quarantine and claim: {blocked_insert:?}"
    );
    claim_barriers.1.wait();
    let claimed = claim_thread
        .join()
        .expect("join semantic-gap claimant")
        .expect("semantic-gap dequeue")
        .expect("generic control remains claimable");
    SEMANTIC_GAP_CLAIM_TRACE_ENABLED.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(claimed.id, "semantic-gap-claim-control");
    insert_gap_semantic_poison(&claim_setup, "semantic-gap-claim-poison");
    let (next_item, newly_quarantined) =
        dequeue_with_quarantine_count(&claim_setup).expect("next atomic quarantine/claim pass");
    assert!(next_item.is_none());
    assert_eq!(
        newly_quarantined, 2,
        "the next atomic pass must authoritatively report both parked rows"
    );
    assert_eq!(
        claim_setup
            .query_row(
                "SELECT status, claim_generation FROM parity_sync_queue
                     WHERE id = 'semantic-gap-claim-poison-processing'",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .expect("read quarantined processing poison"),
        ("failed".to_string(), 8)
    );

    let (peek_fixture, peek_setup) = FileBackedTestDb::new("semantic-gap-peek");
    seed_gap_generic_control(&peek_setup, "semantic-gap-peek-control");
    let mut peek_worker = peek_fixture.open_race_connection();
    crate::tests::trace_statements(&mut peek_worker, Some(pause_internal_peek_after_quarantine));
    SEMANTIC_GAP_PEEK_TRACE_ENABLED.store(true, std::sync::atomic::Ordering::SeqCst);
    let peek_thread = std::thread::spawn(move || peek(&peek_worker));
    let peek_barriers = SEMANTIC_GAP_PEEK_BARRIERS
        .get_or_init(|| (std::sync::Barrier::new(2), std::sync::Barrier::new(2)));
    peek_barriers.0.wait();
    insert_gap_semantic_poison(&peek_setup, "semantic-gap-peek-poison");
    let peek_pending_before =
        full_queue_row_fingerprint(&peek_setup, "semantic-gap-peek-poison-pending");
    let peek_processing_before =
        full_queue_row_fingerprint(&peek_setup, "semantic-gap-peek-poison-processing");
    peek_barriers.1.wait();
    let peeked = peek_thread
        .join()
        .expect("join semantic-gap peeker")
        .expect("semantic-gap peek")
        .expect("generic control remains visible internally");
    SEMANTIC_GAP_PEEK_TRACE_ENABLED.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(peeked.id, "semantic-gap-peek-control");
    assert_eq!(
        full_queue_row_fingerprint(&peek_setup, "semantic-gap-peek-poison-pending"),
        peek_pending_before,
        "the statement-local peek predicate must not deserialize the gap poison"
    );
    assert_eq!(
        full_queue_row_fingerprint(&peek_setup, "semantic-gap-peek-poison-processing"),
        peek_processing_before
    );
    assert_eq!(
        quarantine_reserved_repair_lookalikes(&peek_setup).expect("quarantine peek-gap poison"),
        2
    );
    assert_eq!(
        peek_setup
            .query_row(
                "SELECT status, claim_generation FROM parity_sync_queue
                     WHERE id = 'semantic-gap-peek-poison-processing'",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .expect("read quarantined peek processing poison"),
        ("failed".to_string(), 8)
    );
}

#[test]
#[serial_test::serial]
fn repair_dequeue_claim_is_atomic_across_two_connections() {
    const ORG: &str = "11111111-1111-4111-8111-111111111111";
    const REPAIR: &str = "22222222-2222-4222-8222-222222222222";
    let directory = crate::tests::harness::TempDir::new();
    let state = crate::db::init(directory.path()).expect("create file-backed queue database");
    {
        let connection = state.conn.lock().expect("lock seed connection");
        seed_repair_aggregate_queue_row(
            &connection,
            "atomic-repair-head",
            ORG,
            REPAIR,
            REPAIR,
            0,
            "2026-08-26T10:00:00Z",
            100,
            "pending",
            None,
            None,
            0,
        );
    }
    let database_path = state.db_path.clone();
    drop(state);
    let start = std::sync::Arc::new(std::sync::Barrier::new(3));
    let workers = (0..2)
        .map(|_| {
            let path = database_path.clone();
            let start = start.clone();
            std::thread::spawn(move || {
                let connection = Connection::open(path).expect("open worker connection");
                connection
                    .execute_batch("PRAGMA busy_timeout = 5000; PRAGMA journal_mode = WAL;")
                    .expect("configure worker connection");
                start.wait();
                dequeue(&connection)
            })
        })
        .collect::<Vec<_>>();
    start.wait();
    let results = workers
        .into_iter()
        .map(|worker| worker.join().expect("join claim worker"))
        .collect::<Vec<_>>();
    let claimed = results
        .iter()
        .filter_map(|result| result.as_ref().ok().and_then(Option::as_ref))
        .collect::<Vec<_>>();
    assert!(
        results.iter().all(Result::is_ok),
        "both concurrent dequeue calls must complete: {results:?}"
    );
    assert_eq!(
        claimed.len(),
        1,
        "only one worker may claim the aggregate head"
    );
    assert_eq!(claimed[0].id, "atomic-repair-head");
    let verification = Connection::open(database_path).expect("open verification connection");
    assert_eq!(
        verification
            .query_row(
                "SELECT status, claim_generation FROM parity_sync_queue
                      WHERE id = 'atomic-repair-head'",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .unwrap(),
        ("processing".to_string(), 1)
    );
}

#[test]
fn dequeue_marks_item_processing_and_records_last_attempt() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let item_id = enqueue_test_item(
        &conn,
        "orders",
        "INSERT",
        "order-processing-1",
        json!({
            "branchId": TEST_BRANCH_ID,
            "orderType": "pickup",
            "paymentMethod": "cash",
            "totalAmount": 5,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "quantity": 1,
                "price": 5,
                "name": "Espresso"
            }]
        }),
    );

    let dequeued = dequeue(&conn).expect("dequeue item");
    let item = dequeued.expect("expected queued item");
    assert_eq!(item.id, item_id);

    let (status, last_attempt): (String, Option<String>) = conn
        .query_row(
            "SELECT status, last_attempt
                 FROM parity_sync_queue
                 WHERE id = ?1",
            params![item_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("query dequeued item");

    assert_eq!(status, "processing");
    assert!(last_attempt.is_some());
}

#[test]
fn recover_stale_processing_items_requeues_abandoned_rows() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let item_id = enqueue_test_item(
        &conn,
        "orders",
        "INSERT",
        "order-stale-processing-1",
        json!({
            "branchId": TEST_BRANCH_ID,
            "orderType": "pickup",
            "paymentMethod": "cash",
            "totalAmount": 5,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "quantity": 1,
                "price": 5,
                "name": "Espresso"
            }]
        }),
    );

    conn.execute(
        "UPDATE parity_sync_queue
             SET status = 'processing',
                 created_at = '2000-01-01T00:00:00Z',
                 last_attempt = NULL
             WHERE id = ?1",
        params![item_id],
    )
    .expect("mark stale processing row");

    let recovered = recover_stale_processing_items(&conn).expect("recover stale processing rows");
    assert_eq!(recovered, 1);

    let (status, last_attempt): (String, Option<String>) = conn
        .query_row(
            "SELECT status, last_attempt
                 FROM parity_sync_queue
                 WHERE id = ?1",
            params![item_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("query recovered row");

    assert_eq!(status, "pending");
    assert!(last_attempt.is_none());
}

async fn spawn_strict_order_insert_server() -> (
    String,
    mpsc::UnboundedReceiver<CapturedRequest>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind strict mock server");
    let address = listener.local_addr().expect("strict mock server address");
    let (tx, rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(async move {
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(15), listener.accept())
            .await
            .expect("queue did not send the expected strict request within 15s")
            .expect("accept request");
        let captured = read_http_request(&mut stream).await;
        tx.send(CapturedRequest {
            request_line: captured.request_line.clone(),
            headers: captured.headers.clone(),
            body: captured.body.clone(),
        })
        .expect("send captured request");

        let response = match serde_json::from_str::<Value>(&captured.body) {
            Ok(body)
                if captured.request_line == "POST /api/pos/orders HTTP/1.1"
                    && body.get("branch_id").and_then(Value::as_str) == Some(TEST_BRANCH_ID)
                    && body.get("order_type").and_then(Value::as_str).is_some()
                    && body.get("payment_method").and_then(Value::as_str).is_some()
                    && body.get("total_amount").and_then(Value::as_f64).is_some()
                    && body
                        .get("items")
                        .and_then(Value::as_array)
                        .and_then(|items| items.first())
                        .and_then(|item| item.get("customizations"))
                        .and_then(Value::as_object)
                        .is_some() =>
            {
                MockResponse::json(200, r#"{"success":true,"data":{"id":"remote-order-1"}}"#)
            }
            _ => MockResponse::json(
                400,
                r#"{"success":false,"error":"Validation failed","details":[{"field":"items.0.customizations","message":"Expected object, received array"},{"field":"order_type","message":"Required"},{"field":"payment_method","message":"Required"},{"field":"total_amount","message":"Required"}]}"#,
            ),
        };

        write_http_response(&mut stream, &response)
            .await
            .expect("write strict mock response");
    });

    (format!("http://{}", address), rx, handle)
}

#[tokio::test]
#[serial_test::serial]
async fn renderer_exact_retry_processes_only_the_selected_row_under_one_gate() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);
    let earlier_id = enqueue_test_item(
        &conn,
        "customers",
        "INSERT",
        "cust-earlier",
        json!({ "name": "Earlier Customer" }),
    );
    let target_id = enqueue_test_item(
        &conn,
        "customers",
        "INSERT",
        "cust-target",
        json!({ "name": "Target Customer" }),
    );
    conn.execute(
            "UPDATE parity_sync_queue
                SET priority = CASE id WHEN ?1 THEN 100 ELSE 1 END,
                    status = CASE id WHEN ?2 THEN 'failed' ELSE status END,
                    attempts = CASE id WHEN ?2 THEN 7 ELSE attempts END,
                    error_message = CASE id WHEN ?2 THEN 'manual retry sentinel' ELSE error_message END
              WHERE id IN (?1, ?2)",
            params![earlier_id, target_id],
        )
        .expect("arrange exact renderer retry order");
    let earlier_before = full_queue_row_fingerprint(&conn, &earlier_id);
    let conn = std::sync::Mutex::new(conn);
    let (base_url, mut requests, server) =
        spawn_mock_http_server(vec![MockResponse::json(200, r#"{"success":true}"#)]).await;
    let gate_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let gate_counter = gate_calls.clone();

    let result = process_queue_renderer_safe_item_with_claim_gate(
        &conn,
        &base_url,
        "api-key",
        &target_id,
        move || {
            gate_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        },
    )
    .await
    .expect("process exact renderer item");

    assert_eq!(result.processed, 1);
    assert_eq!(result.failed, 0);
    assert_eq!(gate_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    let request = requests.recv().await.expect("selected request");
    assert!(request.body.contains("Target Customer"));
    let connection = conn.lock().expect("inspect exact renderer retry");
    assert_eq!(
        full_queue_row_fingerprint(&connection, &earlier_id),
        earlier_before,
        "the higher-priority FIFO row was changed by an exact-ID retry"
    );
    assert!(full_queue_row_fingerprint(&connection, &target_id).is_none());
    drop(connection);
    server.await.expect("mock exact renderer server");
}

#[tokio::test]
async fn renderer_exact_retry_blocked_gate_is_byte_for_byte_zero_mutation() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let item_id = enqueue_test_item(
        &conn,
        "customers",
        "INSERT",
        "cust-blocked",
        json!({ "name": "Blocked Customer" }),
    );
    conn.execute(
        "UPDATE parity_sync_queue
                SET status = 'failed', attempts = 5, error_message = 'blocked sentinel'
              WHERE id = ?1",
        [&item_id],
    )
    .expect("arrange blocked exact retry");
    let before = full_queue_row_fingerprint(&conn, &item_id);
    let conn = std::sync::Mutex::new(conn);

    let result = process_queue_renderer_safe_item_with_claim_gate(
        &conn,
        "http://127.0.0.1:9",
        "unused-api-key",
        &item_id,
        || Err::<(), _>(ParityClaimGateBlock::Cancelled),
    )
    .await
    .expect("blocked exact retry returns bounded result");

    assert_eq!(result.batch_block, Some(ParityClaimGateBlock::Cancelled));
    assert_eq!(result.processed + result.failed + result.conflicts, 0);
    let connection = conn.lock().expect("inspect blocked exact retry");
    assert_eq!(full_queue_row_fingerprint(&connection, &item_id), before);
}

#[tokio::test]
#[serial_test::serial]
async fn renderer_exact_generic_409_is_one_request_conflict_and_preserves_unrelated_row() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);
    let target_id = enqueue_test_item(
        &conn,
        "customers",
        "UPDATE",
        "customer-exact-409",
        json!({ "name": "PRIVATE TARGET 409 PAYLOAD" }),
    );
    let unrelated_id = enqueue_test_item(
        &conn,
        "customers",
        "UPDATE",
        "customer-unrelated-409",
        json!({ "name": "PRIVATE UNRELATED 409 PAYLOAD" }),
    );
    conn.execute(
        "UPDATE parity_sync_queue
                SET status = 'failed', attempts = 2,
                    conflict_strategy = 'manual', error_message = 'retry sentinel'
              WHERE id IN (?1, ?2)",
        params![target_id, unrelated_id],
    )
    .expect("arrange exact 409 retry rows");
    let unrelated_before = full_queue_row_fingerprint(&conn, &unrelated_id);
    let conn = std::sync::Mutex::new(conn);
    let (base_url, observed, release, server) =
        spawn_blocked_first_response_server(MockResponse::json(
            409,
            r#"{"success":false,"error":"version conflict","private":"PRIVATE 409 RESPONSE"}"#,
        ))
        .await;

    let processor = process_queue_renderer_safe_item_with_claim_gate(
        &conn,
        &base_url,
        "api-key",
        &target_id,
        || Ok(()),
    );
    tokio::pin!(processor);
    tokio::select! {
        _ = observed => release.send(()).expect("release exact 409 response"),
        _ = &mut processor => panic!("exact 409 processor finished before sending its request"),
    }
    let result = processor.await.expect("classify exact generic 409");
    let requests = server.await.expect("join exact 409 server");

    assert_eq!(requests.len(), 1, "exact 409 retry made follow-up HTTP");
    assert_eq!(result.processed, 0);
    assert_eq!(result.failed, 0);
    assert_eq!(result.conflicts, 1);
    assert_eq!(result.errors.len(), 1);
    assert_eq!(result.errors[0].http_status, Some(409));
    let exposed = serde_json::to_string(&result).expect("serialize bounded exact 409 result");
    assert!(!exposed.contains("PRIVATE TARGET 409 PAYLOAD"));
    assert!(!exposed.contains("PRIVATE UNRELATED 409 PAYLOAD"));
    assert!(!exposed.contains("PRIVATE 409 RESPONSE"));
    let connection = conn.lock().expect("inspect exact 409 rows");
    assert_eq!(
        full_queue_row_fingerprint(&connection, &unrelated_id),
        unrelated_before,
        "exact 409 retry changed an unrelated actionable row"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn renderer_exact_generic_500_is_one_request_bounded_retry_and_preserves_unrelated_row() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);
    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, items, total_amount, total_amount_cents, status,
                 payment_status, sync_status, created_at, updated_at
             ) VALUES (
                 'order-exact-500', 'remote-order-exact-500', '[]', 29.4, 2940,
                 'pending', 'paid', 'pending', datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed fallback-prone exact order update");
    let target_id = enqueue_test_item(
        &conn,
        "orders",
        "UPDATE",
        "order-exact-500",
        json!({
            "orderId": "order-exact-500",
            "status": "pending",
            "paymentStatus": "paid",
            "totalAmount": 29.4,
            "items": [{
                "menu_item_id": TEST_MENU_ITEM_ID,
                "name": "PRIVATE TARGET 500 PAYLOAD",
                "quantity": 1,
                "unit_price": 29.4
            }]
        }),
    );
    let unrelated_id = enqueue_test_item(
        &conn,
        "customers",
        "UPDATE",
        "customer-unrelated-500",
        json!({ "name": "PRIVATE UNRELATED 500 PAYLOAD" }),
    );
    conn.execute(
        "UPDATE parity_sync_queue
                SET status = 'failed', attempts = 2, error_message = 'retry sentinel'
              WHERE id IN (?1, ?2)",
        params![target_id, unrelated_id],
    )
    .expect("arrange exact 500 retry rows");
    let unrelated_before = full_queue_row_fingerprint(&conn, &unrelated_id);
    let conn = std::sync::Mutex::new(conn);
    let (base_url, observed, release, server) =
            spawn_blocked_first_response_server(MockResponse::json(
                500,
                r#"{"success":false,"error":"Failed to update order","private":"PRIVATE 500 RESPONSE"}"#,
            ))
            .await;

    let processor = process_queue_renderer_safe_item_with_claim_gate(
        &conn,
        &base_url,
        "api-key",
        &target_id,
        || Ok(()),
    );
    tokio::pin!(processor);
    tokio::select! {
        _ = observed => release.send(()).expect("release exact 500 response"),
        _ = &mut processor => panic!("exact 500 processor finished before sending its request"),
    }
    let result = processor.await.expect("classify exact generic 500");
    let requests = server.await.expect("join exact 500 server");

    assert_eq!(requests.len(), 1, "exact 500 retry made follow-up HTTP");
    assert_eq!(result.processed, 0);
    assert_eq!(result.failed, 1);
    assert_eq!(result.conflicts, 0);
    assert_eq!(result.errors.len(), 1);
    assert_eq!(result.errors[0].http_status, Some(500));
    assert_eq!(result.errors[0].error, "HTTP_500_SERVER_ERROR");
    let exposed = serde_json::to_string(&result).expect("serialize bounded exact 500 result");
    assert!(!exposed.contains("PRIVATE TARGET 500 PAYLOAD"));
    assert!(!exposed.contains("PRIVATE UNRELATED 500 PAYLOAD"));
    assert!(!exposed.contains("PRIVATE 500 RESPONSE"));
    let connection = conn.lock().expect("inspect exact 500 rows");
    assert_eq!(
        full_queue_row_fingerprint(&connection, &unrelated_id),
        unrelated_before,
        "exact 500 retry changed an unrelated actionable row"
    );
    let target_after =
        full_queue_row_fingerprint(&connection, &target_id).expect("500 target remains retryable");
    assert!(target_after.contains("HTTP_500_SERVER_ERROR"));
    assert!(!target_after.contains("PRIVATE 500 RESPONSE"));
}

#[test]
fn renderer_module_retry_inventory_is_read_only_bounded_and_deterministic() {
    let conn = test_connection();
    let first = enqueue_test_item(&conn, "customers", "INSERT", "module-first", json!({}));
    let second = enqueue_test_item(&conn, "customers", "INSERT", "module-second", json!({}));
    let third = enqueue_test_item(&conn, "customers", "INSERT", "module-third", json!({}));
    conn.execute(
        "UPDATE parity_sync_queue
                SET priority = CASE id WHEN ?1 THEN 30 WHEN ?2 THEN 20 ELSE 10 END,
                    status = CASE id WHEN ?2 THEN 'failed' WHEN ?3 THEN 'conflict' ELSE status END
              WHERE id IN (?1, ?2, ?3)",
        params![first, second, third],
    )
    .expect("arrange module inventory ordering");
    let before = [
        full_queue_row_fingerprint(&conn, &first),
        full_queue_row_fingerprint(&conn, &second),
        full_queue_row_fingerprint(&conn, &third),
    ];

    assert_eq!(
        renderer_retryable_item_ids_by_module(&conn, "customers", 2)
            .expect("list bounded renderer module IDs"),
        vec![first.clone(), second.clone()]
    );
    assert_eq!(
        renderer_retryable_item_ids_by_module(&conn, "repairs", 10),
        Err("REPAIR_TYPED_CONFLICT_REQUIRED".to_string())
    );
    assert_eq!(
        [
            full_queue_row_fingerprint(&conn, &first),
            full_queue_row_fingerprint(&conn, &second),
            full_queue_row_fingerprint(&conn, &third),
        ],
        before,
        "read-only module enumeration changed queue rows"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_sends_terminal_id_header_on_parity_requests() {
    clear_terminal_identity();
    let conn = test_connection();
    for (key, value) in [
        ("group_organization_id", "org-1"),
        ("group_branch_id", ""),
        ("group_terminal_id", "terminal-test"),
    ] {
        crate::db::set_setting(&conn, "terminal", key, value).unwrap();
    }
    crate::db::set_setting(&conn, "terminal", "terminal_id", "terminal-test")
        .expect("store terminal id");
    let queue_id = enqueue_test_item(
        &conn,
        "customers",
        "INSERT",
        "cust-1",
        json!({ "name": "Ada Lovelace" }),
    );
    let conn = std::sync::Mutex::new(conn);
    let (base_url, mut requests, server) =
        spawn_mock_http_server(vec![MockResponse::json(200, r#"{"success":true}"#)]).await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");

    assert_eq!(result.processed, 1);
    assert_eq!(result.failed, 0);

    let request = requests.recv().await.expect("captured parity request");
    assert_eq!(request.request_line, "POST /api/pos/customers HTTP/1.1");
    assert_eq!(
        request.headers.get("x-terminal-id").map(String::as_str),
        Some("terminal-test")
    );
    assert_eq!(
        request.headers.get("x-pos-api-key").map(String::as_str),
        Some("api-key")
    );
    assert!(
        request.body.contains("\"name\":\"Ada Lovelace\""),
        "request body should preserve the queued payload"
    );

    let remaining: i64 = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE id = ?1",
            params![queue_id],
            |row| row.get(0),
        )
        .expect("read queue state");
    assert_eq!(remaining, 0);

    clear_terminal_identity();
    server.await.expect("mock server task");
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_reports_reconnect_telemetry_without_payload_or_api_key() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);
    crate::db::set_setting(&conn, "terminal", "organization_id", "org-telemetry")
        .expect("seed organization id");
    enqueue(
        &conn,
        &EnqueueInput {
            table_name: "orders".to_string(),
            record_id: "order-telemetry".to_string(),
            operation: "INSERT".to_string(),
            data: json!({
                "branchId": TEST_BRANCH_ID,
                "customerName": "Ada Lovelace",
                "customerPhone": "+15555550123",
                "orderType": "pickup",
                "paymentMethod": "cash",
                "totalAmount": 7.5,
                "items": [{
                    "menuItemId": TEST_MENU_ITEM_ID,
                    "quantity": 1,
                    "price": 7.5,
                    "name": "Americano",
                    "customizations": {}
                }]
            })
            .to_string(),
            organization_id: "org-telemetry".to_string(),
            priority: Some(0),
            module_type: Some("orders".to_string()),
            conflict_strategy: Some("server-wins".to_string()),
            version: Some(1),
        },
    )
    .expect("enqueue offline order");

    let conn = std::sync::Mutex::new(conn);
    let (base_url, mut requests, server) = spawn_mock_http_server(vec![MockResponse::json(
        200,
        r#"{"data":{"id":"remote-order"}}"#,
    )])
    .await;

    let result = process_queue(&conn, &base_url, "secret-api-key")
        .await
        .expect("process queue");

    assert_eq!(result.processed, 1);
    assert_eq!(result.telemetry.queue_depth_before, 1);
    assert_eq!(result.telemetry.queue_depth_after, 0);
    assert_eq!(result.telemetry.replay_attempts, 1);
    assert_eq!(result.telemetry.terminal_auth_failures, 0);
    assert_eq!(
        result.telemetry.scope.organization_id.as_deref(),
        Some("org-telemetry")
    );
    assert_eq!(
        result.telemetry.scope.terminal_id.as_deref(),
        Some(TEST_TERMINAL_ID)
    );
    assert!(
        result.telemetry.outcomes.iter().any(|outcome| {
            outcome.module_type == "orders" && outcome.status == "processed" && outcome.count == 1
        }),
        "processed order outcome should be grouped for diagnostics"
    );

    let telemetry_json =
        serde_json::to_string(&result.telemetry).expect("serialize telemetry snapshot");
    assert!(
        !telemetry_json.contains("Ada Lovelace"),
        "telemetry must not serialize queued payload PII"
    );
    assert!(
        !telemetry_json.contains("+15555550123"),
        "telemetry must not serialize queued payload phone numbers"
    );
    assert!(
        !telemetry_json.contains("secret-api-key"),
        "telemetry must not serialize POS API keys"
    );

    let request = requests.recv().await.expect("captured replay request");
    assert_eq!(request.request_line, "POST /api/pos/orders HTTP/1.1");

    clear_terminal_identity();
    server.await.expect("mock server task");
}

#[tokio::test]
async fn fetch_server_record_sends_terminal_id_header() {
    let item = queue_item(
        "customers",
        "UPDATE",
        "cust-1",
        json!({ "name": "Ada Lovelace" }),
    );
    let client = reqwest::Client::new();
    let (base_url, mut requests, server) = spawn_mock_http_server(vec![MockResponse::json(
        200,
        r#"{"data":{"id":"cust-remote-1"}}"#,
    )])
    .await;

    let server_record =
        fetch_server_record(&client, &base_url, "api-key", "terminal-test", &item).await;

    assert_eq!(
        server_record
            .as_ref()
            .and_then(|value| value.get("id"))
            .and_then(Value::as_str),
        Some("cust-remote-1")
    );

    let request = requests.recv().await.expect("captured fetch request");
    assert_eq!(
        request.request_line,
        "GET /api/pos/sync/customers/cust-1 HTTP/1.1"
    );
    assert_eq!(
        request.headers.get("x-terminal-id").map(String::as_str),
        Some("terminal-test")
    );
    assert_eq!(
        request.headers.get("x-pos-api-key").map(String::as_str),
        Some("api-key")
    );

    server.await.expect("mock server task");
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_marks_items_failed_when_terminal_context_is_missing() {
    clear_terminal_identity();
    let conn = test_connection();
    for (key, value) in [
        ("group_organization_id", "org-1"),
        ("group_branch_id", ""),
        ("group_terminal_id", "terminal-test"),
    ] {
        crate::db::set_setting(&conn, "terminal", key, value).unwrap();
    }
    let queue_id = enqueue_test_item(
        &conn,
        "customers",
        "INSERT",
        "cust-1",
        json!({ "name": "Ada Lovelace" }),
    );
    let conn = std::sync::Mutex::new(conn);

    let result = process_queue(&conn, "http://127.0.0.1:9", "api-key")
        .await
        .expect("process queue");

    assert_eq!(result.processed, 0);
    assert_eq!(result.failed, 1);
    assert_eq!(result.telemetry.replay_attempts, 1);
    assert_eq!(result.telemetry.terminal_auth_failures, 1);
    assert!(
        result.telemetry.outcomes.iter().any(|outcome| {
            outcome.module_type == "customers"
                && outcome.status == "failed"
                && outcome.error_class == "terminal_auth"
                && outcome.count == 1
        }),
        "missing terminal identity should be grouped as a terminal-auth failure"
    );
    assert!(result.errors.iter().any(|error| {
        error
            .error
            .contains("Parity sync request is missing terminal_id context")
    }));

    let (status, error_message): (String, Option<String>) = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT status, error_message FROM parity_sync_queue WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read failed queue item");
    assert_eq!(status, "failed");
    assert_eq!(
        error_message.as_deref(),
        Some("Parity sync request is missing terminal_id context")
    );

    clear_terminal_identity();
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_retries_failed_missing_terminal_context_items_after_fix() {
    clear_terminal_identity();
    let conn = test_connection();
    for (key, value) in [
        ("group_organization_id", "org-1"),
        ("group_branch_id", ""),
        ("group_terminal_id", "terminal-test"),
    ] {
        crate::db::set_setting(&conn, "terminal", key, value).unwrap();
    }
    crate::db::set_setting(&conn, "terminal", "terminal_id", "terminal-test")
        .expect("store terminal id");
    let queue_id = enqueue_test_item(
        &conn,
        "customers",
        "INSERT",
        "cust-1",
        json!({ "name": "Ada Lovelace" }),
    );
    conn.execute(
            "UPDATE parity_sync_queue
             SET status = 'failed',
                 attempts = 3,
                 error_message = ?2
             WHERE id = ?1",
            params![
                queue_id,
                r#"HTTP 401: {"success":false,"error":"Missing terminal_id","code":"missing_terminal_id"}"#
            ],
        )
        .expect("seed failed terminal context error");

    let conn = std::sync::Mutex::new(conn);
    let (base_url, mut requests, server) =
        spawn_mock_http_server(vec![MockResponse::json(200, r#"{"success":true}"#)]).await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");

    assert_eq!(result.processed, 1);
    assert_eq!(result.failed, 0);

    let request = requests.recv().await.expect("captured parity request");
    assert_eq!(
        request.headers.get("x-terminal-id").map(String::as_str),
        Some("terminal-test")
    );

    let remaining: i64 = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE id = ?1",
            params![queue_id],
            |row| row.get(0),
        )
        .expect("read queue state");
    assert_eq!(remaining, 0);

    clear_terminal_identity();
    server.await.expect("mock server task");
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_normalizes_legacy_order_insert_payloads_for_pos_orders() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);
    let queue_id = enqueue_test_item(
        &conn,
        "orders",
        "INSERT",
        "order-legacy-6",
        json!({
            "orderType": "pickup",
            "paymentData": {
                "method": "wallet"
            },
            "total": 18.0,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "quantity": 2,
                "price": 9.0,
                "name": "Pasta",
                "customizations": [{
                    "ingredient": {
                        "name": "Parmesan"
                    },
                    "amount": "extra"
                }]
            }]
        }),
    );
    let conn = std::sync::Mutex::new(conn);
    let (base_url, mut requests, server) = spawn_strict_order_insert_server().await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");

    assert_eq!(result.processed, 1);
    assert_eq!(result.failed, 0);

    let request = requests
        .recv()
        .await
        .expect("captured order insert request");
    assert_eq!(request.request_line, "POST /api/pos/orders HTTP/1.1");
    assert_eq!(
        request.headers.get("x-terminal-id").map(String::as_str),
        Some(TEST_TERMINAL_ID)
    );
    let body = serde_json::from_str::<Value>(&request.body).expect("parse request body");
    assert_eq!(
        body.get("branch_id").and_then(Value::as_str),
        Some(TEST_BRANCH_ID)
    );
    assert_eq!(
        body.get("order_type").and_then(Value::as_str),
        Some("pickup")
    );
    assert_eq!(
        body.get("payment_method").and_then(Value::as_str),
        Some("digital_wallet")
    );
    assert_eq!(body.get("total_amount").and_then(Value::as_f64), Some(18.0));
    assert_eq!(body.get("tip_amount").and_then(Value::as_f64), Some(0.0));
    assert!(
        body.get("items")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .and_then(|item| item.get("customizations"))
            .and_then(Value::as_object)
            .is_some(),
        "strict server should receive object customizations"
    );

    let remaining: i64 = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE id = ?1",
            params![queue_id],
            |row| row.get(0),
        )
        .expect("read queue state");
    assert_eq!(remaining, 0);

    clear_terminal_identity();
    server.await.expect("strict mock server task");
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_normalizes_fiscal_issued_at_before_submit() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);
    let queue_id = enqueue(
        &conn,
        &EnqueueInput {
            table_name: "fiscal_submission".to_string(),
            record_id: "ord-fiscal-date".to_string(),
            operation: "INSERT".to_string(),
            data: json!({
                "organizationId": "org-1",
                "branchId": TEST_BRANCH_ID,
                "orderId": "ord-fiscal-date",
                "receiptNumber": "R-FISCAL-DATE",
                "issuedAt": "2026-06-19 11:35:00",
                "totals": {
                    "netCents": 2540,
                    "vatCents": 610,
                    "grossCents": 3150,
                    "currency": "EUR"
                },
                "vatBreakdown": [],
                "lines": [],
                "payments": [],
                "metadata": {}
            })
            .to_string(),
            organization_id: "org-1".to_string(),
            priority: Some(100),
            module_type: Some("fiscal".to_string()),
            conflict_strategy: Some("last-write-wins".to_string()),
            version: Some(1),
        },
    )
    .expect("enqueue fiscal row");
    let conn = std::sync::Mutex::new(conn);
    let (base_url, mut requests, server) =
        spawn_mock_http_server(vec![MockResponse::json(200, r#"{"success":true}"#)]).await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");

    assert_eq!(result.processed, 1);
    assert_eq!(result.failed, 0);

    let request = requests.recv().await.expect("captured fiscal request");
    assert_eq!(
        request.request_line,
        "POST /api/plugins/fiscal/submit HTTP/1.1"
    );
    let body = serde_json::from_str::<Value>(&request.body).expect("parse fiscal body");
    assert_eq!(
        body.get("issuedAt").and_then(Value::as_str),
        Some("2026-06-19T11:35:00.000Z")
    );

    let remaining: i64 = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE id = ?1",
            params![queue_id],
            |row| row.get(0),
        )
        .expect("read queue state");
    assert_eq!(remaining, 0);

    clear_terminal_identity();
    server.await.expect("mock server task");
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_keeps_429_rows_pending_and_stops_the_batch() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);

    let first_queue_id = enqueue_test_item(
        &conn,
        "orders",
        "INSERT",
        "order-rate-limited-1",
        json!({
            "branchId": TEST_BRANCH_ID,
            "orderType": "pickup",
            "paymentMethod": "cash",
            "totalAmount": 7.5,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "quantity": 1,
                "price": 7.5,
                "name": "Americano",
                "customizations": {}
            }]
        }),
    );
    let second_queue_id = enqueue_test_item(
        &conn,
        "orders",
        "INSERT",
        "order-rate-limited-2",
        json!({
            "branchId": TEST_BRANCH_ID,
            "orderType": "pickup",
            "paymentMethod": "cash",
            "totalAmount": 8.0,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "quantity": 1,
                "price": 8.0,
                "name": "Latte",
                "customizations": {}
            }]
        }),
    );

    let conn = std::sync::Mutex::new(conn);
    let (base_url, mut requests, server) = spawn_mock_http_server(vec![MockResponse::json(
        429,
        r#"{"success":false,"error":"Rate limit exceeded. Maximum 20 requests per 60 seconds."}"#,
    )])
    .await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");

    assert_eq!(result.processed, 0);
    assert_eq!(result.failed, 1);

    let request = requests
        .recv()
        .await
        .expect("captured rate-limited request");
    assert_eq!(request.request_line, "POST /api/pos/orders HTTP/1.1");

    let first_row: (String, i64, Option<String>, Option<String>) = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT status, attempts, error_message, next_retry_at
                 FROM parity_sync_queue
                 WHERE id = ?1",
            params![first_queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("read first row");
    assert_eq!(first_row.0, "pending");
    assert_eq!(first_row.1, 0);
    assert_eq!(
        first_row.2.as_deref(),
        Some("HTTP_429_RATE_LIMITED"),
        "first row should preserve only the bounded rate-limit code"
    );
    assert!(
        first_row.3.is_some(),
        "first row should have a retry schedule"
    );

    let second_status: String = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT status FROM parity_sync_queue WHERE id = ?1",
            params![second_queue_id],
            |row| row.get(0),
        )
        .expect("read second row");
    assert_eq!(second_status, "pending");

    clear_terminal_identity();
    server.await.expect("mock server task");
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_defers_table_session_open_when_parent_order_is_not_synced() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);

    let queue_id = enqueue_test_item(
        &conn,
        "restaurant_table_sessions",
        "INSERT",
        "table-session-event-1",
        json!({
            "client_event_id": "table-session-event-1",
            "branch_id": TEST_BRANCH_ID,
            "primary_table_id": "table-1",
            "table_id": "table-1",
            "table_number": "T1",
            "guest_count": 2,
            "active_order_client_id": "local-table-order-1"
        }),
    );

    // Use the production owner: the generic customer fixture bypasses the
    // table first-dispatch refusal branch that caused the live backlog.
    conn.execute(
        "UPDATE parity_sync_queue SET module_type='table_service' WHERE id=?1",
        [&queue_id],
    )
    .unwrap();
    let conn = std::sync::Mutex::new(conn);
    let (base_url, mut requests, server) = spawn_mock_http_server(vec![MockResponse::json(
        409,
        r#"{"success":false,"error":"Waiting for parent order sync before opening table session"}"#,
    )])
    .await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");

    assert_eq!(result.processed, 0);
    assert_eq!(result.failed, 0);
    assert_eq!(result.conflicts, 0);

    let request = requests
        .recv()
        .await
        .expect("captured table-session request");
    assert_eq!(
        request.request_line,
        "POST /api/pos/table-sessions HTTP/1.1"
    );

    let row: (String, i64, Option<String>, Option<String>) = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT status, attempts, error_message, next_retry_at
                 FROM parity_sync_queue
                 WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("read deferred table-session row");
    assert_eq!(row.0, "pending");
    assert_eq!(row.1, 1);
    assert_eq!(row.2.as_deref(), Some("Waiting for parent order sync"));
    assert!(row.3.is_some(), "deferred row should have a retry time");

    clear_terminal_identity();
    server.await.expect("mock server task");
}

fn table_open_parent_wait_fixture() -> (Connection, SyncQueueItem) {
    let conn = test_connection();
    seed_foreground_table_scope(&conn);
    let payload = json!({"action":"open","active_order_id":"local-parent","table_id":"table-1",
            "client_event_id":"original-open","organization_id":"org-1","organizationId":"org-1",
            "branch_id":TEST_BRANCH_ID,"branchId":TEST_BRANCH_ID,
            "terminal_id":"33333333-3333-4333-8333-333333333333","terminalId":"33333333-3333-4333-8333-333333333333"});
    let id = enqueue_test_item(
        &conn,
        "restaurant_table_sessions",
        "INSERT",
        "local-open",
        payload,
    );
    conn.execute(
        "UPDATE parity_sync_queue SET module_type='table_service' WHERE id=?1",
        [&id],
    )
    .unwrap();
    let item = dequeue(&conn).unwrap().unwrap();
    let error = format!(
        "HTTP 409: TABLE_MUTATION_FIRST_DISPATCH_REFUSED {}",
        json!({"success":false,"error":TABLE_OPEN_PARENT_WAIT})
    );
    fail_table_mutation(&conn, &item, &error, true).unwrap();
    conn.execute("INSERT INTO orders(id,supabase_id,organization_id,branch_id,table_id,items,total_amount,status,payment_status,sync_status,created_at,updated_at)
            VALUES('local-parent','aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa','org-1',?1,'table-1','[]',7,'pending','pending','synced',datetime('now'),datetime('now'))",[TEST_BRANCH_ID]).unwrap();
    (conn, item)
}

#[test]
fn table_open_parent_wait_recovery_preserves_original_and_reschedules_once() {
    let (conn, item) = table_open_parent_wait_fixture();
    assert_eq!(resume_table_opens_waiting_for_parent(&conn).unwrap(), 1);
    assert_eq!(resume_table_opens_waiting_for_parent(&conn).unwrap(), 0);
    let row:(String,String,i64,i64,Option<String>)=conn.query_row("SELECT data,status,attempts,claim_generation,next_retry_at FROM parity_sync_queue WHERE id=?1",[&item.id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).unwrap();
    assert_eq!(row.0, item.data);
    assert_eq!(row.1, "pending");
    assert_eq!(row.2, 1);
    assert_eq!(row.3, 2);
    assert!(chrono::DateTime::parse_from_rfc3339(&row.4.unwrap()).unwrap() > Utc::now());
    assert!(!table_mutation_was_refused(&conn, &item).unwrap());
    assert!(table_mutation_is_unresolved(&conn, &item).unwrap());
    let count:i64=conn.query_row("SELECT count(*) FROM sync_retry_schedule_audit_v1 WHERE queue_id=?1 AND outcome='table_open_parent_wait_reclassified_v1'",[&item.id],|r|r.get(0)).unwrap();
    assert_eq!(count, 1);
    let audit: (String, String) = conn
        .query_row(
            "SELECT discarded_payload,resolution FROM conflict_audit_log WHERE entity_id=?1",
            [&item.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(audit.0, item.data);
    assert_eq!(audit.1, "TABLE_OPEN_PARENT_WAIT_RECLASSIFIED_V1");
    assert!(
        dequeue(&conn).unwrap().is_none(),
        "persisted cooldown is respected"
    );
}

#[test]
fn table_open_parent_wait_recovery_refuses_changed_scope_intent_parent_or_claim() {
    for change in [
            "UPDATE parity_sync_queue SET organization_id='other'",
            "UPDATE parity_sync_queue SET data=json_set(data,'$.branch_id','other')",
            "UPDATE parity_sync_queue SET data=json_set(data,'$.terminalId','other')",
            "UPDATE parity_sync_queue SET data=json_set(data,'$.action','close')",
            "UPDATE parity_sync_queue SET data=json_set(data,'$.client_event_id','changed')",
            "UPDATE parity_sync_queue SET data=json_set(data,'$.client_batch_id','batch')",
            "UPDATE parity_sync_queue SET error_message='HTTP 409: TABLE_MUTATION_FIRST_DISPATCH_REFUSED {\"success\":false,\"error\":\"version conflict\"}'",
            "UPDATE parity_sync_queue SET claim_generation=2",
            "UPDATE parity_sync_queue SET status='processing'",
            "UPDATE orders SET sync_status='pending'",
            "UPDATE orders SET status='cancelled'",
            "UPDATE orders SET payment_status='paid'",
            "UPDATE orders SET branch_id='other'",
            "UPDATE orders SET table_id='other'",
            "UPDATE conflict_audit_log SET discarded_payload='{}'",
            "UPDATE conflict_audit_log SET reviewed_by_operator=1",
        ] {
            let (conn,_) = table_open_parent_wait_fixture();conn.execute_batch(change).unwrap();
            assert_eq!(resume_table_opens_waiting_for_parent(&conn).unwrap(),0,"{change}");
        }
}

#[test]
fn table_open_resume_takes_no_write_lock_without_a_candidate() {
    let db = crate::tests::harness::TestDb::open();
    let conn = db.state.conn.lock().unwrap();
    for (key, value) in [
        ("organization_id", "org"),
        ("branch_id", "branch"),
        ("terminal_id", "11111111-1111-4111-8111-111111111111"),
    ] {
        crate::db::set_setting(&conn, "terminal", key, value).unwrap();
    }
    // Another connection is writing (the checkout): a pass without a
    // candidate must not queue behind it for busy_timeout.
    let other = Connection::open(&db.state.db_path).unwrap();
    other
            .execute_batch("CREATE TABLE IF NOT EXISTS lock_probe(x); BEGIN IMMEDIATE; INSERT INTO lock_probe VALUES(1);")
            .unwrap();
    let started = std::time::Instant::now();
    assert_eq!(resume_table_opens_waiting_for_parent(&conn).unwrap(), 0);
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    other.execute_batch("COMMIT").unwrap();
}

#[test]
fn table_open_parent_wait_recovery_rolls_back_schedule_and_guard_together() {
    let (conn, item) = table_open_parent_wait_fixture();
    conn.execute_batch("CREATE TRIGGER fail_wait_requeue BEFORE UPDATE OF status ON parity_sync_queue BEGIN SELECT RAISE(ABORT,'disk failure'); END").unwrap();
    assert!(resume_table_opens_waiting_for_parent(&conn).is_err());
    assert!(table_mutation_was_refused(&conn, &item).unwrap());
    let status: String = conn
        .query_row(
            "SELECT status FROM parity_sync_queue WHERE id=?1",
            [&item.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "failed");
    conn.execute_batch("DROP TRIGGER fail_wait_requeue")
        .unwrap();
    assert_eq!(resume_table_opens_waiting_for_parent(&conn).unwrap(), 1);
}

#[test]
fn table_open_parent_wait_recovery_is_not_starved_by_older_unrelated_refusals() {
    let (conn, item) = table_open_parent_wait_fixture();
    for n in 0..3 {
        conn.execute("INSERT INTO parity_sync_queue
                (id,table_name,record_id,operation,data,organization_id,created_at,attempts,error_message,module_type,status,claim_generation)
                SELECT ?1,table_name,record_id,operation,data,organization_id,'2000-01-01',attempts,
                'HTTP 409: TABLE_MUTATION_FIRST_DISPATCH_REFUSED {\"success\":false,\"error\":\"version conflict\"}',
                module_type,status,claim_generation FROM parity_sync_queue WHERE id=?2",
                params![format!("older-refusal-{n}"),item.id]).unwrap();
    }
    assert_eq!(resume_table_opens_waiting_for_parent(&conn).unwrap(), 1);
    let remaining: i64 = conn
        .query_row(
            "SELECT count(*) FROM parity_sync_queue WHERE status='failed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 3, "unrelated refusals remain untouched");
}

#[test]
fn table_open_parent_wait_classifier_does_not_weaken_other_refusals() {
    let (_, item) = table_open_parent_wait_fixture();
    let body = json!({"success":false,"error":TABLE_OPEN_PARENT_WAIT}).to_string();
    assert!(is_table_open_parent_wait(409, &body, &item));
    for status in [400, 401, 403, 422, 500] {
        assert!(!is_table_open_parent_wait(status, &body, &item));
    }
    assert!(!is_table_open_parent_wait(
        409,
        "parent_order_sync version conflict",
        &item
    ));
    assert!(!is_table_open_parent_wait(
        409,
        &json!({"success":false,"error":"version conflict","details":TABLE_OPEN_PARENT_WAIT})
            .to_string(),
        &item
    ));
    let mut other = item.clone();
    other.table_name = "restaurant_table_session_item_transfers".into();
    assert!(!is_table_open_parent_wait(409, &body, &other));
    let mut invalid_action = item.clone();
    let mut payload: Value = serde_json::from_str(&invalid_action.data).unwrap();
    payload["action"] = json!(42);
    invalid_action.data = payload.to_string();
    assert!(!is_table_open_parent_wait(409, &body, &invalid_action));
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_retries_legacy_order_update_without_items_after_generic_admin_500() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);

    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, items, total_amount, total_amount_cents, status, sync_status,
                 created_at, updated_at
             )
             VALUES (
                 'local-discounted-order', 'remote-discounted-order',
                 '[]', 29.4, 2940, 'pending', 'pending',
                 datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed discounted order");

    let queue_id = enqueue_test_item(
        &conn,
        "orders",
        "UPDATE",
        "local-discounted-order",
        json!({
            "orderId": "local-discounted-order",
            "status": "pending",
            "totalAmount": 29.4,
            "subtotal": 31.5,
            "discountAmount": 2.1,
            "paymentStatus": "paid",
            "items": [
                {
                    "menu_item_id": TEST_MENU_ITEM_ID,
                    "name": "Prosciutto Pizza",
                    "quantity": 1,
                    "unit_price": 18.9,
                    "original_unit_price": 21,
                    "is_price_overridden": true
                },
                {
                    "menu_item_id": "33333333-3333-4333-9333-333333333333",
                    "name": "Chocolate Fondant",
                    "quantity": 1,
                    "unit_price": 10.5,
                    "total_price": 10.5
                }
            ]
        }),
    );

    let conn = std::sync::Mutex::new(conn);
    let (base_url, mut requests, server) = spawn_mock_http_server(vec![
        MockResponse::json(500, r#"{"success":false,"error":"Failed to update order"}"#),
        MockResponse::json(
            200,
            r#"{"success":true,"data":{"id":"remote-discounted-order"}}"#,
        ),
    ])
    .await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");

    assert_eq!(result.processed, 1);
    assert_eq!(result.failed, 0);
    assert_eq!(result.conflicts, 0);

    let first_request = requests.recv().await.expect("captured first request");
    assert_eq!(first_request.request_line, "PATCH /api/pos/orders HTTP/1.1");
    let first_body: Value = serde_json::from_str(&first_request.body).expect("parse first body");
    assert!(
        first_body.get("items").is_some(),
        "first request should preserve item replacement payload"
    );

    let second_request = requests.recv().await.expect("captured fallback request");
    assert_eq!(
        second_request.request_line,
        "PATCH /api/pos/orders HTTP/1.1"
    );
    let second_body: Value =
        serde_json::from_str(&second_request.body).expect("parse fallback body");
    assert_eq!(second_body["id"], json!("remote-discounted-order"));
    assert_eq!(second_body["total_amount"], json!(29.4));
    assert_eq!(second_body["discount_amount"], json!(2.1));
    assert!(
        second_body.get("items").is_none(),
        "fallback request must omit item replacement for legacy admin"
    );

    let remaining: i64 = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT COUNT(*)
                 FROM parity_sync_queue
                 WHERE id = ?1",
            params![queue_id],
            |row| row.get(0),
        )
        .expect("read fallback row count");
    assert_eq!(remaining, 0);

    clear_terminal_identity();
    server.await.expect("mock server task");
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_retries_legacy_order_update_with_minimal_body_after_itemless_retry_fails() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);

    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, items, total_amount, total_amount_cents, status, sync_status,
                 created_at, updated_at
             )
             VALUES (
                 'local-discounted-order-minimal', 'remote-discounted-order-minimal',
                 '[]', 29.4, 2940, 'pending', 'pending',
                 datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed discounted order");
    conn.execute(
        "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, status,
                 sync_status, sync_state, created_at, updated_at
             ) VALUES ('pay-discounted-order-minimal', 'local-discounted-order-minimal',
                       'cash', 29.4, 2940, 'completed', 'synced', 'applied',
                       datetime('now'), datetime('now'))",
        [],
    )
    .expect("seed the payment behind the paid label");

    let queue_id = enqueue_test_item(
        &conn,
        "orders",
        "UPDATE",
        "local-discounted-order-minimal",
        json!({
            "orderId": "local-discounted-order-minimal",
            "status": "pending",
            "totalAmount": 29.4,
            "subtotal": 31.5,
            "discountAmount": 2.1,
            "paymentStatus": "paid",
            "items": [
                {
                    "menu_item_id": TEST_MENU_ITEM_ID,
                    "name": "Prosciutto Pizza",
                    "quantity": 1,
                    "unit_price": 18.9,
                    "original_unit_price": 21,
                    "is_price_overridden": true
                },
                {
                    "menu_item_id": "33333333-3333-4333-9333-333333333333",
                    "name": "Chocolate Fondant",
                    "quantity": 1,
                    "unit_price": 10.5,
                    "total_price": 10.5
                }
            ]
        }),
    );

    let conn = std::sync::Mutex::new(conn);
    let (base_url, mut requests, server) = spawn_mock_http_server(vec![
        MockResponse::json(500, r#"{"success":false,"error":"Failed to update order"}"#),
        MockResponse::json(500, r#"{"success":false,"error":"Failed to update order"}"#),
        MockResponse::json(
            200,
            r#"{"success":true,"data":{"id":"remote-discounted-order-minimal"}}"#,
        ),
    ])
    .await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");

    assert_eq!(result.processed, 1);
    assert_eq!(result.failed, 0);
    assert_eq!(result.conflicts, 0);

    let first_request = requests.recv().await.expect("captured first request");
    let first_body: Value = serde_json::from_str(&first_request.body).expect("parse first body");
    assert!(
        first_body.get("items").is_some(),
        "first request should preserve item replacement payload"
    );

    let second_request = requests.recv().await.expect("captured itemless request");
    let second_body: Value =
        serde_json::from_str(&second_request.body).expect("parse itemless body");
    assert!(second_body.get("items").is_none());
    assert_eq!(second_body["discount_amount"], json!(2.1));

    let third_request = requests.recv().await.expect("captured minimal request");
    assert_eq!(third_request.request_line, "PATCH /api/pos/orders HTTP/1.1");
    let third_body: Value = serde_json::from_str(&third_request.body).expect("parse minimal body");
    assert_eq!(third_body["id"], json!("remote-discounted-order-minimal"));
    assert_eq!(third_body["status"], json!("pending"));
    assert_eq!(third_body["payment_status"], json!("paid"));
    assert!(
        third_body.get("items").is_none(),
        "minimal fallback must omit item replacement"
    );
    assert!(
        third_body.get("total_amount").is_none(),
        "minimal fallback must omit financial fields rejected by legacy admin"
    );
    assert!(
        third_body.get("discount_amount").is_none(),
        "minimal fallback must omit discount fields rejected by legacy admin"
    );

    let remaining: i64 = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT COUNT(*)
                 FROM parity_sync_queue
                 WHERE id = ?1",
            params![queue_id],
            |row| row.get(0),
        )
        .expect("read minimal fallback row count");
    assert_eq!(remaining, 0);

    clear_terminal_identity();
    server.await.expect("mock server task");
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_defers_table_session_close_when_payment_totals_are_stale() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);

    let queue_id = enqueue_test_item(
        &conn,
        "restaurant_table_sessions",
        "UPDATE",
        "session-paid-local",
        json!({
            "action": "close",
            "status": "closed",
            "release_status": "cleaning",
            "client_event_id": "table-close-session-paid-local",
            "branch_id": TEST_BRANCH_ID
        }),
    );

    let conn = std::sync::Mutex::new(conn);
    let (base_url, mut requests, server) = spawn_mock_http_server(vec![MockResponse::json(
            409,
            r#"{"order_total":24.5,"outstanding_balance":24.5,"paid_total":0,"payment_status":"pending","tip_total":0}"#,
        )])
        .await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");

    assert_eq!(result.processed, 0);
    assert_eq!(result.failed, 0);
    assert_eq!(result.conflicts, 0);

    let request = requests
        .recv()
        .await
        .expect("captured table-session close request");
    assert_eq!(
        request.request_line,
        "PATCH /api/pos/table-sessions/session-paid-local HTTP/1.1"
    );

    let row: (String, i64, Option<String>, Option<String>) = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT status, attempts, error_message, next_retry_at
                 FROM parity_sync_queue
                 WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("read deferred table-session close row");
    assert_eq!(row.0, "pending");
    assert_eq!(row.1, 1);
    assert_eq!(row.2.as_deref(), Some("Waiting for table payment sync"));
    assert!(row.3.is_some(), "deferred row should have a retry time");

    clear_terminal_identity();
    server.await.expect("mock server task");
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_marks_non_409_version_conflicts_for_operator_review() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);

    let queue_id = enqueue_test_item(
        &conn,
        "orders",
        "INSERT",
        "order-version-conflict",
        json!({
            "branchId": TEST_BRANCH_ID,
            "orderType": "pickup",
            "paymentMethod": "cash",
            "totalAmount": 7.5,
            "items": [{
                "menuItemId": TEST_MENU_ITEM_ID,
                "quantity": 1,
                "price": 7.5,
                "name": "Americano",
                "customizations": {}
            }]
        }),
    );

    let conn = std::sync::Mutex::new(conn);
    let (base_url, mut requests, server) = spawn_mock_http_server(vec![
        MockResponse::json(
            412,
            r#"{"success":false,"error":"Version conflict","server_version":4}"#,
        ),
        MockResponse::json(200, r#"{"data":{"id":"remote-order","version":4}}"#),
    ])
    .await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");

    assert_eq!(result.processed, 0);
    assert_eq!(result.failed, 0);
    assert_eq!(result.conflicts, 1);
    assert_eq!(result.errors.len(), 1);
    assert_eq!(result.errors[0].http_status, Some(412));

    let replay_request = requests.recv().await.expect("captured replay request");
    assert_eq!(replay_request.request_line, "POST /api/pos/orders HTTP/1.1");

    let fetch_request = requests.recv().await.expect("captured fetch request");
    assert_eq!(
        fetch_request.request_line,
        "GET /api/pos/sync/orders/order-version-conflict HTTP/1.1"
    );

    let (status, attempts): (String, i64) = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT status, attempts
                 FROM parity_sync_queue
                 WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read conflicted queue row");
    assert_eq!(status, "conflict");
    assert_eq!(attempts, 0);

    let audit_count: i64 = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT COUNT(*)
                 FROM conflict_audit_log
                 WHERE entity_id = 'order-version-conflict'
                   AND entity_type = 'orders'
                   AND server_version = 4",
            [],
            |row| row.get(0),
        )
        .expect("read conflict audit row");
    assert_eq!(audit_count, 1);

    clear_terminal_identity();
    server.await.expect("mock server task");
}

#[test]
fn resolve_payment_total_conflict_parity_row_with_conn_marks_success_when_local_payment_row_is_missing(
) {
    let conn = test_connection();
    conn.execute(
            "INSERT INTO parity_sync_queue (
                id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, retry_delay_ms, priority, module_type,
                conflict_strategy, version, status, error_message
             ) VALUES (
                'queue-payment-missing-local', 'payments', 'pay-missing-local', 'INSERT',
                ?1, 'org-1', datetime('now'), 1, 1000, 0, 'financial', 'manual', 1, 'failed', ?2
             )",
            params![
                json!({
                    "amount": 0.55,
                    "method": "cash",
                    "orderId": "ord-paid-remote"
                })
                .to_string(),
                "HTTP 422: {\"success\":false,\"error\":\"Payment exceeds order total\",\"details\":\"Order total: 4.79, tip: 0, existing completed: 4.79, payment: 0.55\"}"
            ],
        )
        .expect("insert failed parity payment row");

    let resolved = resolve_payment_total_conflict_parity_row_with_conn(
            &conn,
            "queue-payment-missing-local",
            "pay-missing-local",
            &json!({
                "amount": 0.55,
                "method": "cash",
                "orderId": "ord-paid-remote"
            })
            .to_string(),
            "HTTP 422: {\"success\":false,\"error\":\"Payment exceeds order total\",\"details\":\"Order total: 4.79, tip: 0, existing completed: 4.79, payment: 0.55\"}",
            "2026-04-18T09:00:00Z",
        )
        .expect("resolve missing-local parity payment row");

    assert!(
        resolved,
        "server-confirmed stale parity payment should resolve"
    );

    let remaining: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE id = 'queue-payment-missing-local'",
            [],
            |row| row.get(0),
        )
        .expect("count parity rows");
    assert_eq!(
        remaining, 0,
        "resolved row should be deleted from parity queue"
    );
}

// ----------------------------------------------------------------------
// Wave 5 C17 — prepare_financial_request uses entity-stable idempotency
// ----------------------------------------------------------------------

#[test]
fn prepare_financial_request_uses_entity_idempotency_key_not_queue_row_id() {
    let conn = test_connection();

    // Parent order to satisfy the FK constraint on order_payments.order_id.
    // W4e Step 0: dual-populate (12.34 → 1234).
    conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
             VALUES ('ord-1', '[]', 12.34, 1234, 'completed', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("seed parent order");

    // Seed an order_payments row with a known idempotency_key (the
    // v49 trigger populates this on INSERT in production; we assert
    // the value directly so the test is self-contained).
    conn.execute(
            "INSERT INTO order_payments
                (id, order_id, method, amount, amount_cents, status, idempotency_key, sync_status, created_at, updated_at)
             VALUES
                ('pay-w5-c17', 'ord-1', 'cash', 12.34, 1234, 'completed',
                 'rnd-stable-key-abc123',
                 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("seed order_payments row");

    let item = queue_item(
        "order_payments",
        "INSERT",
        "pay-w5-c17",
        serde_json::json!({"amount": 12.34}),
    );

    let prep = prepare_financial_request(
        &conn,
        &item,
        &serde_json::json!({"amount": 12.34}),
        "terminal-test",
    )
    .expect("prepare_financial_request succeeds");

    let RequestPreparation::Ready(spec) = prep else {
        panic!("expected RequestPreparation::Ready");
    };
    let body: serde_json::Value = serde_json::from_str(
        spec.body
            .as_deref()
            .expect("financial request must have a body"),
    )
    .expect("body is JSON");
    let idem = body
        .pointer("/items/0/idempotency_key")
        .and_then(serde_json::Value::as_str)
        .expect("idempotency_key is a JSON string");
    assert_eq!(
        idem, "rnd-stable-key-abc123",
        "W5 C17: idempotency_key MUST come from the entity row's persisted column, \
             not from the transient queue-row id. Got: {idem}"
    );
}

#[test]
fn prepare_financial_request_falls_back_to_synthetic_when_entity_missing() {
    let conn = test_connection();

    // No order_payments row exists for `pay-w5-c17-missing`; the
    // fallback must produce the deterministic synthetic key so the
    // server still has SOME stable token rather than a rotating
    // queue-row UUID.
    let item = queue_item(
        "order_payments",
        "INSERT",
        "pay-w5-c17-missing",
        serde_json::json!({"amount": 5.00}),
    );

    let prep = prepare_financial_request(
        &conn,
        &item,
        &serde_json::json!({"amount": 5.00}),
        "terminal-test",
    )
    .expect("prepare_financial_request succeeds");

    let RequestPreparation::Ready(spec) = prep else {
        panic!("expected RequestPreparation::Ready");
    };
    let body: serde_json::Value = serde_json::from_str(spec.body.as_deref().unwrap()).unwrap();
    let idem = body
        .pointer("/items/0/idempotency_key")
        .and_then(serde_json::Value::as_str)
        .unwrap();
    assert_eq!(idem, "entity:order_payments:pay-w5-c17-missing");
}

// Tomikro, 07/10/2026: 14 driver earnings went up with the till's local
// order id, the server never found the order, and the 06/10 Z waited.
fn seed_earning_order(conn: &Connection, id: &str, supabase_id: Option<&str>) {
    conn.execute(
            "INSERT INTO orders (id, supabase_id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
             VALUES (?1, ?2, '[]', 11.05, 1105, 'delivered', 'synced', datetime('now'), datetime('now'))",
            params![id, supabase_id],
        )
        .expect("seed earning order");
}

fn earning_body_order(prep: RequestPreparation) -> Value {
    let RequestPreparation::Ready(spec) = prep else {
        panic!("expected a ready request, got {prep:?}");
    };
    let body: Value =
        serde_json::from_str(spec.body.as_deref().expect("body")).expect("body is JSON");
    body.pointer("/items/0/payload/order_id")
        .cloned()
        .expect("payload order_id")
}

#[test]
fn driver_earning_goes_up_with_its_orders_server_id() {
    let conn = test_connection();
    seed_earning_order(
        &conn,
        "local-order",
        Some("01bb38f1-4d47-4f1a-bdeb-bac2db8698aa"),
    );
    let payload = json!({"id": "earning-1", "order_id": "local-order", "driver_id": "driver-1"});
    let item = queue_item("driver_earnings", "INSERT", "earning-1", payload.clone());

    let prep = prepare_financial_request(&conn, &item, &payload, "terminal-test")
        .expect("prepare driver earning");

    assert_eq!(
        earning_body_order(prep),
        json!("01bb38f1-4d47-4f1a-bdeb-bac2db8698aa")
    );
}

#[test]
fn driver_earning_waits_for_an_order_not_on_the_server_yet() {
    let conn = test_connection();
    seed_earning_order(&conn, "local-order", None);
    let payload = json!({"id": "earning-1", "order_id": "local-order"});
    let item = queue_item("driver_earnings", "INSERT", "earning-1", payload.clone());

    // No write of the order is queued: a budgeted deferral.
    let prep = prepare_financial_request(&conn, &item, &payload, "terminal-test")
        .expect("prepare driver earning");
    assert!(
        matches!(prep, RequestPreparation::Deferred { .. }),
        "{prep:?}"
    );

    // The order's own insert is still queued: waiting spends nothing.
    conn.execute(
            "INSERT INTO parity_sync_queue (id, table_name, record_id, operation, data, organization_id, created_at, status)
             VALUES ('order-insert', 'orders', 'local-order', 'INSERT', '{}', 'org-1', datetime('now'), 'pending')",
            [],
        )
        .expect("queue the order insert");
    let prep = prepare_financial_request(&conn, &item, &payload, "terminal-test")
        .expect("prepare driver earning");
    assert!(
        matches!(prep, RequestPreparation::WaitingForParent { .. }),
        "{prep:?}"
    );
}

#[test]
fn driver_earning_keeps_its_recorded_order_when_the_till_no_longer_holds_it() {
    let conn = test_connection();
    let payload = json!({"id": "earning-1", "order_id": "87443555-be54-4b57-91fb-11f2f4a54fe8"});
    let item = queue_item("driver_earnings", "INSERT", "earning-1", payload.clone());

    let prep = prepare_financial_request(&conn, &item, &payload, "terminal-test")
        .expect("prepare driver earning");

    // The server resolves it through this till's payments.
    assert_eq!(
        earning_body_order(prep),
        json!("87443555-be54-4b57-91fb-11f2f4a54fe8")
    );
}

#[test]
fn other_financial_rows_and_earning_deletes_go_as_recorded() {
    let conn = test_connection();
    seed_earning_order(&conn, "local-order", Some("server-order"));
    for (table, operation) in [
        ("driver_earnings", "DELETE"),
        ("shift_expenses", "INSERT"),
        ("staff_payments", "INSERT"),
    ] {
        let payload = json!({"id": "row-1", "order_id": "local-order"});
        let item = queue_item(table, operation, "row-1", payload.clone());
        let prep = prepare_financial_request(&conn, &item, &payload, "terminal-test")
            .expect("prepare financial row");
        assert_eq!(
            earning_body_order(prep),
            json!("local-order"),
            "{table} {operation}"
        );
    }
}

/// Helper for the H8 tests: insert one parity_sync_queue row with
/// the supplied id and a defaulted (zero) claim_generation. Returns
/// the row id so callers can re-use it.
fn seed_h8_test_row(conn: &Connection, id: &str) {
    // The schema's CHECK constraint requires `operation IN ('INSERT',
    // 'UPDATE', 'DELETE')` and the `data` column is NOT NULL — supply
    // both. attempts defaults to 0; claim_generation defaults to 0.
    conn.execute(
        "INSERT INTO parity_sync_queue (
                id, table_name, record_id, operation, data, organization_id,
                created_at, status
             ) VALUES (
                ?1, 'orders', 'order-h8', 'INSERT', '{}', 'org-h8',
                datetime('now', '-10 minutes'), 'pending'
             )",
        params![id],
    )
    .expect("seed parity_sync_queue row");
}

/// Wave 10 H8 regression #1: a stale claim that gets recovered does
/// NOT consume an attempt slot. The deferred memo's spec lists this
/// as the first required test.
///
/// Sequence:
///   1. Seed a row, status='pending', attempts=0, claim_generation=0.
///   2. Manually mark it 'processing' with a stale `last_attempt`
///      (older than the lease).
///   3. Call `recover_stale_processing_items`.
///   4. Assert the row is back to 'pending' with attempts STILL 0
///      (the recovery does not bump retry slots) and
///      claim_generation incremented to 1.
#[test]
fn h8_recover_stale_does_not_burn_attempt_slot() {
    let conn = test_connection();
    seed_h8_test_row(&conn, "h8-recover");

    // Force the row into 'processing' with a last_attempt older
    // than the lease window. Use raw SQL so we don't depend on
    // dequeue's own generation bump for this fixture.
    conn.execute(
        "UPDATE parity_sync_queue
             SET status = 'processing',
                 last_attempt = datetime('now', '-1 hour')
             WHERE id = 'h8-recover'",
        [],
    )
    .unwrap();

    let recovered = recover_stale_processing_items(&conn).unwrap();
    assert_eq!(recovered, 1, "exactly one stale row should be recovered");

    let (status, attempts, generation): (String, i64, i64) = conn
        .query_row(
            "SELECT status, attempts, claim_generation
                 FROM parity_sync_queue WHERE id = 'h8-recover'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(status, "pending", "row must return to pending");
    assert_eq!(
        attempts, 0,
        "stale-reclaim must NOT bump attempts (a stale claim is not a worker failure)"
    );
    assert_eq!(
            generation, 1,
            "stale-reclaim must bump claim_generation so any late ack from the prior worker is rejected"
        );
}

#[test]
fn k2c_payment_ack_keeps_new_tender_and_fences_stale_claims() {
    for correction in [true, false] {
        let conn = test_connection();
        seed_terminal_context(&conn);
        conn.execute("INSERT INTO orders (id,supabase_id,items,total_amount,total_amount_cents,status,sync_status,created_at,updated_at)
                VALUES ('ack-order','remote-ack-order','[]',10,1000,'completed','synced',datetime('now'),datetime('now'))", []).unwrap();
        conn.execute("INSERT INTO order_payments (id,order_id,method,amount,amount_cents,status,payment_origin,sync_status,sync_state,created_at,updated_at)
                VALUES ('ack-payment','ack-order','cash',10,1000,'completed','manual','pending','pending',datetime('now'),datetime('now'))", []).unwrap();
        crate::payments::refresh_payment_sync_queue_entry(&conn, "ack-payment").unwrap();
        conn.execute("UPDATE parity_sync_queue SET status='processing',claim_generation=7 WHERE table_name='payments' AND record_id='ack-payment'", []).unwrap();
        let item = conn.query_row("SELECT id,table_name,record_id,operation,data,organization_id,created_at,attempts,last_attempt,error_message,next_retry_at,retry_delay_ms,priority,module_type,conflict_strategy,version,claim_generation,status FROM parity_sync_queue WHERE table_name='payments' AND record_id='ack-payment'", [], map_internal_queue_item).unwrap();
        if correction {
            conn.execute(
                "UPDATE order_payments SET method='card' WHERE id='ack-payment'",
                [],
            )
            .unwrap();
            crate::payments::refresh_payment_sync_queue_entry(&conn, "ack-payment").unwrap();
        } else {
            conn.execute(r#"UPDATE order_payments SET metadata='{"receipt":"new"}',updated_at='2026-11-11T00:59:00Z' WHERE id='ack-payment'"#, []).unwrap();
        }
        let ack = json!({"payment_id":"remote-ack-payment"});
        let mut stale = item.clone();
        stale.claim_generation = 6;
        assert!(with_live_generic_claim(&conn, &stale, |conn| {
            apply_success(conn, &stale, Some(&ack))?;
            mark_success(conn, &stale.id, stale.claim_generation)
        })
        .unwrap()
        .is_none());
        let before: String = conn
            .query_row(
                "SELECT sync_status FROM order_payments WHERE id='ack-payment'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(before, "pending");
        assert!(with_live_generic_claim(&conn, &item, |conn| {
            apply_success(conn, &item, Some(&ack))?;
            mark_success(conn, &item.id, item.claim_generation)
        })
        .unwrap()
        .is_some());
        let state: (String, String) = conn
            .query_row(
                "SELECT sync_status,sync_state FROM order_payments WHERE id='ack-payment'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            state,
            if correction {
                ("pending".into(), "pending".into())
            } else {
                ("synced".into(), "applied".into())
            }
        );
        let old_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue WHERE id=?1",
                [&item.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            old_count, 0,
            "only the acknowledged processing row is consumed"
        );
        let remaining: Vec<String> = conn.prepare("SELECT data FROM parity_sync_queue WHERE table_name='payments' AND record_id='ack-payment'").unwrap().query_map([], |row| row.get(0)).unwrap().map(Result::unwrap).collect();
        assert_eq!(remaining.len(), if correction { 1 } else { 0 });
        if correction {
            assert_eq!(
                serde_json::from_str::<Value>(&remaining[0]).unwrap()["method"],
                "card"
            );
            let body = apply_ack_for_test(&conn, "payments", "ack-payment", &ack).unwrap();
            assert_eq!(body["payment_method"], "card");
            let state: String = conn
                .query_row(
                    "SELECT sync_state FROM order_payments WHERE id='ack-payment'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(state, "applied");
        }
    }
}

/// Wave 10 H8 regression #2: a late `mark_success` from a worker
/// whose claim was reclaimed (generation bumped beneath them) is
/// silently dropped. The row is NOT deleted; the next dequeue can
/// still claim it.
///
/// Sequence:
///   1. Seed row, claim_generation=0.
///   2. Bump generation directly (simulating recover_stale).
///   3. Call `mark_success(conn, id, expected_generation=0)` —
///      passing the STALE generation the original worker had.
///   4. Assert mark_success returns Ok(()) (no-op, not error).
///   5. Assert the row STILL exists in parity_sync_queue.
#[test]
fn h8_mark_success_with_stale_generation_is_a_noop() {
    let conn = test_connection();
    seed_h8_test_row(&conn, "h8-stale-ack");

    // Simulate recover_stale's generation bump after the original
    // worker's lease expired.
    conn.execute(
        "UPDATE parity_sync_queue
             SET claim_generation = 7
             WHERE id = 'h8-stale-ack'",
        [],
    )
    .unwrap();

    // Original worker thinks it claimed at generation 0; calls
    // mark_success with that stale value.
    let result = mark_success(&conn, "h8-stale-ack", 0);
    assert!(
        result.is_ok(),
        "mark_success with a stale generation must return Ok(()) — silent no-op, not an error"
    );

    let still_present: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE id = 'h8-stale-ack'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        still_present, 1,
        "row must NOT be deleted by a stale-generation success ack"
    );
    let unchanged_generation: i64 = conn
        .query_row(
            "SELECT claim_generation FROM parity_sync_queue WHERE id = 'h8-stale-ack'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        unchanged_generation, 7,
        "claim_generation must remain at the post-recovery value"
    );

    // Sanity: the matching-generation success-mark DOES delete.
    let result_ok = mark_success(&conn, "h8-stale-ack", 7);
    assert!(result_ok.is_ok());
    let after_correct: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE id = 'h8-stale-ack'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        after_correct, 0,
        "matching-generation mark_success must delete the row as before"
    );
}

// -------------------------------------------------------------------
// W10 H8 sub-follow-up: mirror the mark_success guard regression
// tests for the four sibling terminal-state functions
// (mark_failure / mark_rate_limited / mark_deferred / mark_conflict).
//
// Each test seeds a row with claim_generation = 0, bumps the row's
// generation to 7 (simulating recover_stale running between the
// original worker's claim and its terminal-state ack), and then
// calls the mark_* function with the STALE expected_generation = 0.
// Assertions:
//   1. The function returns Ok (silent no-op — matches the
//      mark_success canonical pattern; no error variant exists).
//   2. The row's status is unchanged from its post-bump state.
//   3. attempts is unchanged (a stale claim must not consume a
//      retry slot — same invariant as recover_stale's
//      "no attempts bump" rule).
//   4. claim_generation is unchanged (no stale-side write).
// -------------------------------------------------------------------

/// Seed a parity_sync_queue row with the supplied id, status, and
/// attempts. Sets module_type to 'orders' (non-monetary, so
/// MonetaryDeadLetter side-effects are off the test path).
// -------------------------------------------------------------------
// Live incident, 2026-09-16: one customer INSERT sat in `conflict` on a
// shop's terminal for twelve hours. `mark_conflict` set the status and left
// `error_message` NULL, so the operator saw a permanently blocked sync with
// no reason, the exported bundle showed an empty `sync_errors.json`, and the
// offered "sync now" could not help because a conflict is not `pending`.
// These six cover the fix the founder asked for.
// -------------------------------------------------------------------

fn seed_customer_conflict(conn: &Connection, id: &str, payload: &str, reason: Option<&str>) {
    conn.execute(
        "INSERT INTO parity_sync_queue (
                id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, status, error_message, conflict_strategy,
                module_type
             ) VALUES (
                ?1, 'customers', 'cust-live', 'INSERT', ?2, 'org-live',
                datetime('now', '-12 hours'), 0, 'conflict', ?3, 'manual',
                'customers'
             )",
        params![id, payload, reason],
    )
    .expect("seed customer conflict row");
}

fn row_state(conn: &Connection, id: &str) -> (String, Option<String>) {
    conn.query_row(
        "SELECT status, error_message FROM parity_sync_queue WHERE id = ?1",
        params![id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .expect("read parity row")
}

/// 1. A Greek local number with the branch country known resolves to GR and
///    is sent, instead of being parked.
#[test]
fn local_phone_with_known_branch_country_resolves_instead_of_parking() {
    let conn = test_connection();
    crate::db::set_setting(&conn, "restaurant", "phone_country_code", "GR")
        .expect("cache branch country");

    let payload = serde_json::json!({ "name": "Πελάτης", "phone": "6948128474" });
    let object = payload.as_object().expect("object payload");

    match resolve_customer_phone_country(&conn, object) {
        CustomerPhoneContext::Resolved(Some(country)) => assert_eq!(country, "GR"),
        other => panic!("expected GR context, got {other:?}"),
    }
}

/// 2. The same number with no branch country stays blocked — and the block
///    names a reason. Never a guessed +30.
#[test]
fn local_phone_without_country_context_blocks_with_an_explicit_reason() {
    let conn = test_connection();
    // No `restaurant.phone_country_code` cached: the branch has no country
    // this platform recognises.
    let payload = serde_json::json!({ "name": "Πελάτης", "phone": "6948128474" });
    let object = payload.as_object().expect("object payload");

    match resolve_customer_phone_country(&conn, object) {
        CustomerPhoneContext::Blocked(reason) => {
            assert_eq!(reason, CUSTOMER_PHONE_COUNTRY_CONTEXT_REQUIRED);
            assert!(!reason.trim().is_empty(), "a block must name its reason");
        }
        other => panic!("expected a block, got {other:?}"),
    }
}

/// 3. `mark_conflict` cannot produce the blank that stranded the live shop,
///    even when the caller passes an empty reason.
#[test]
fn a_conflict_can_never_be_stored_without_a_reason() {
    let conn = test_connection();
    seed_h8_sibling_test_row(&conn, "no-reason", "processing", 0);

    mark_conflict(&conn, "no-reason", 0, "   ").expect("mark conflict");

    let (status, reason) = row_state(&conn, "no-reason");
    assert_eq!(status, "conflict");
    assert_eq!(reason.as_deref(), Some(CONFLICT_REASON_UNSPECIFIED));

    // And the server's own 409 body becomes the reason when there is one.
    seed_h8_sibling_test_row(&conn, "dup", "processing", 0);
    let body = r#"{"success":false,"error":"Customer already exists","code":"DUPLICATE"}"#;
    let derived = server_conflict_reason(body, "customers", "INSERT");
    mark_conflict(&conn, "dup", 0, &derived).expect("mark conflict");
    let (_, reason) = row_state(&conn, "dup");
    let reason = reason.expect("reason recorded");
    assert!(
        reason.contains("DUPLICATE"),
        "reason should name the code: {reason}"
    );
    assert!(
        reason.contains("Customer already exists"),
        "reason should keep the server sentence: {reason}"
    );
}

/// 4. The row parked before the branch country was known heals on upgrade:
///    conflict -> pending, and the ordinary replay takes it from there. A row
///    that still has no context keeps a conflict WITH a reason.
#[test]
fn an_existing_conflict_self_heals_once_the_context_exists() {
    let conn = test_connection();
    let payload = r#"{"name":"Πελάτης","phone":"6948128474"}"#;
    seed_customer_conflict(
        &conn,
        "heals",
        payload,
        Some(CUSTOMER_PHONE_COUNTRY_CONTEXT_REQUIRED),
    );
    // The blank the old `mark_conflict` left behind.
    seed_customer_conflict(&conn, "blank", payload, None);

    // Still no branch country: both stay blocked, and the blank gains a reason.
    let first = revalidate_parked_conflicts(&conn).expect("first pass");
    assert_eq!(
        first.reasons_backfilled, 1,
        "the blank row must gain a reason"
    );
    assert_eq!(first.customers_requeued, 0);
    assert_eq!(first.customers_still_blocked, 2);
    for id in ["heals", "blank"] {
        let (status, reason) = row_state(&conn, id);
        assert_eq!(status, "conflict", "{id} must stay parked without context");
        assert_eq!(
            reason.as_deref(),
            Some(CUSTOMER_PHONE_COUNTRY_CONTEXT_REQUIRED),
            "{id} must say why"
        );
    }

    // The terminal now knows its branch is in Greece.
    crate::db::set_setting(&conn, "restaurant", "phone_country_code", "GR")
        .expect("cache branch country");
    let second = revalidate_parked_conflicts(&conn).expect("second pass");
    assert_eq!(
        second.customers_requeued, 2,
        "both rows must return to the queue"
    );
    assert_eq!(second.customers_still_blocked, 0);
    for id in ["heals", "blank"] {
        let (status, reason) = row_state(&conn, id);
        assert_eq!(status, "pending", "{id} must be replayable again");
        assert!(
            reason.is_none(),
            "{id} must start its retry with a clean slate"
        );
    }

    // Idempotent: a third pass has nothing left to do.
    let third = revalidate_parked_conflicts(&conn).expect("third pass");
    assert_eq!(third, ConflictRevalidation::default());
}

/// 5. The queue counters and the exported evidence agree. The live bundle had
///    `syncErrors: 1` beside an empty `sync_errors.json`, because the counter
///    read the parity queue and the export read the legacy one.
#[test]
fn diagnostics_report_the_manual_conflict_they_count() {
    let conn = test_connection();
    seed_customer_conflict(
        &conn,
        "reported",
        r#"{"name":"Πελάτης","phone":"6948128474"}"#,
        Some("SERVER_CONFLICT_DUPLICATE: Customer already exists"),
    );

    let status = get_status(&conn).expect("queue status");
    assert_eq!(status.conflicts, 1, "the conflict must be counted");
    assert_eq!(
        status.pending, 0,
        "a conflict is not pending — 'sync now' cannot clear it"
    );

    let actionable = renderer_list_actionable_items(
        &conn,
        &QueueListQuery {
            limit: Some(10),
            module_type: None,
        },
    )
    .expect("actionable items");
    let item = actionable
        .iter()
        .find(|entry| entry.id == "reported")
        .expect("the conflict must be listed as actionable");
    assert_eq!(item.status, "conflict");
    assert!(
        item.error_message
            .as_deref()
            .is_some_and(|reason| reason.contains("DUPLICATE")),
        "the operator-facing list must carry the reason, not a blank"
    );
}

/// 6. Revalidation is confined to the parity customer rows. It must not read,
///    move or clear anything financial.
#[test]
fn revalidation_leaves_financial_work_untouched() {
    let conn = test_connection();
    // A parity row that is NOT a customer, parked with its own reason.
    conn.execute(
        "INSERT INTO parity_sync_queue (
                id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, status, error_message, conflict_strategy
             ) VALUES (
                'money', 'order_payments', 'pay-1', 'INSERT', '{}', 'org-live',
                datetime('now'), 0, 'conflict', 'PAYMENT_VERSION_CONFLICT', 'manual'
             )",
        [],
    )
    .expect("seed payment conflict");
    crate::db::set_setting(&conn, "restaurant", "phone_country_code", "GR")
        .expect("cache branch country");

    let before = row_state(&conn, "money");
    let outcome = revalidate_parked_conflicts(&conn).expect("revalidate");
    let after = row_state(&conn, "money");

    assert_eq!(outcome.customers_requeued, 0);
    assert_eq!(
        before, after,
        "a payment conflict must be left exactly as it was"
    );
    assert_eq!(after.0, "conflict");
    assert_eq!(after.1.as_deref(), Some("PAYMENT_VERSION_CONFLICT"));
}

// -----------------------------------------------------------------------
// 17/09/2026: the duplicate-customer conflict that retry cannot move.
//
// A shop on 1.4.114 sat with `conflicts: 1`, `attempts: 0` and
// `nextRetryAt: null` for twenty hours, the sync card red, because the
// office's answer to that INSERT — "a customer with this phone or email
// already exists; select it explicitly" — is one no replay can satisfy.
// -----------------------------------------------------------------------

fn seed_duplicate_customer_conflict(conn: &Connection, id: &str, record_id: &str) {
    conn.execute(
            "INSERT INTO parity_sync_queue (
                id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, status, error_message, conflict_strategy,
                module_type
             ) VALUES (
                ?1, 'customers', ?2, 'INSERT',
                '{\"name\":\"Πελάτης\",\"phone\":\"6948128474\"}', 'org-live',
                datetime('now', '-20 hours'), 0, 'conflict',
                'SERVER_CONFLICT_DUPLICATE: A customer with this phone or email already exists; select it explicitly',
                'manual', 'customers'
             )",
            params![id, record_id],
        )
        .expect("seed duplicate customer conflict");
}

#[test]
fn a_duplicate_customer_conflict_is_recognised_with_the_phone_to_look_up() {
    let conn = test_connection();
    seed_duplicate_customer_conflict(&conn, "dup-1", "cust-local-1");

    let conflict = find_duplicate_customer_conflict(&conn, "dup-1")
        .expect("lookup")
        .expect("the row is a duplicate-customer conflict");

    assert_eq!(conflict.record_id, "cust-local-1");
    assert_eq!(conflict.phone.as_deref(), Some("6948128474"));
    assert_eq!(conflict.email, None);
}

/// Only the office's own duplicate answer qualifies. A conflict parked for
/// any other reason keeps whatever recovery its own family provides — this
/// action must never be offered as a catch-all for "blocked customer row".
#[test]
fn another_customer_conflict_is_not_treated_as_a_duplicate() {
    let conn = test_connection();
    seed_customer_conflict(
        &conn,
        "other",
        r#"{"name":"Πελάτης","phone":"6948128474"}"#,
        Some("CUSTOMER_PHONE_COUNTRY_UNRESOLVED"),
    );

    assert_eq!(
        find_duplicate_customer_conflict(&conn, "other").expect("lookup"),
        None,
    );
}

/// A pending row is not a conflict, whatever its error text says.
#[test]
fn a_replayable_row_is_never_offered_the_duplicate_resolution() {
    let conn = test_connection();
    seed_duplicate_customer_conflict(&conn, "dup-2", "cust-local-2");
    conn.execute(
        "UPDATE parity_sync_queue SET status = 'pending' WHERE id = 'dup-2'",
        [],
    )
    .expect("make the row replayable");

    assert_eq!(
        find_duplicate_customer_conflict(&conn, "dup-2").expect("lookup"),
        None,
    );
}

#[test]
fn adopting_the_office_customer_clears_the_row_and_relinks_the_local_ones() {
    let conn = test_connection();
    seed_duplicate_customer_conflict(&conn, "dup-3", "cust-local-3");
    // A queued address that names the local customer, and an order already
    // linked to it. Both would keep pointing at an id the office has never
    // seen.
    conn.execute(
        "INSERT INTO parity_sync_queue (
                id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, status, conflict_strategy, module_type
             ) VALUES (
                'addr-3', 'customer_addresses', 'local-addr-3', 'INSERT',
                '{\"customer_id\":\"cust-local-3\",\"street_address\":\"Οδός 1\"}',
                'org-live', datetime('now'), 0, 'pending', 'server-wins', 'customers'
             )",
        [],
    )
    .expect("seed queued address");
    conn.execute(
        "INSERT INTO orders (id, customer_id, status, created_at)
             VALUES ('ord-3', 'cust-local-3', 'completed', datetime('now'))",
        [],
    )
    .expect("seed order");
    crate::db::set_setting(
        &conn,
        "local",
        "customer_cache_v1",
        r#"[{"id":"cust-local-3","name":"Πελάτης","phone":"6948128474"}]"#,
    )
    .expect("seed customer cache");

    let conflict = find_duplicate_customer_conflict(&conn, "dup-3")
        .expect("lookup")
        .expect("duplicate conflict");
    let remote = serde_json::json!({
        "id": "6f1a0f5c-0b8e-4d2c-9a1e-1f2b3c4d5e6f",
        "name": "Πελάτης",
        "phone": "6948128474",
    });

    let adoption = adopt_remote_customer_for_conflict(&conn, &conflict, &remote).expect("adopt");

    assert_eq!(
        adoption.remote_customer_id,
        "6f1a0f5c-0b8e-4d2c-9a1e-1f2b3c4d5e6f"
    );
    assert_eq!(adoption.relinked_orders, 1);
    assert_eq!(adoption.relinked_queue_rows, 1);

    // The dead INSERT is gone — this is what turns the sync card green.
    let remaining: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE id = 'dup-3'",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(remaining, 0, "the INSERT that can never succeed must leave");

    let status = get_status(&conn).expect("queue status");
    assert_eq!(
        status.conflicts, 0,
        "no conflict is left to hold the card red"
    );

    // The address still queued now names the office's customer.
    let address_payload: String = conn
        .query_row(
            "SELECT data FROM parity_sync_queue WHERE id = 'addr-3'",
            [],
            |row| row.get(0),
        )
        .expect("address payload");
    assert!(
        address_payload.contains("6f1a0f5c-0b8e-4d2c-9a1e-1f2b3c4d5e6f"),
        "the queued address must follow the customer: {address_payload}"
    );
    assert!(!address_payload.contains("cust-local-3"));

    let order_customer: String = conn
        .query_row(
            "SELECT customer_id FROM orders WHERE id = 'ord-3'",
            [],
            |row| row.get(0),
        )
        .expect("order customer");
    assert_eq!(order_customer, "6f1a0f5c-0b8e-4d2c-9a1e-1f2b3c4d5e6f");

    let cache = read_local_json_array_setting(&conn, "customer_cache_v1");
    assert_eq!(
        cache.len(),
        1,
        "the local duplicate must not survive beside it"
    );
    assert_eq!(
        string_field(&cache[0], &["id"]).as_deref(),
        Some("6f1a0f5c-0b8e-4d2c-9a1e-1f2b3c4d5e6f"),
    );
}

/// An office answer without an id cannot be adopted, and must leave the
/// queue exactly as it was rather than dropping the row on a guess.
#[test]
fn an_office_answer_without_an_id_changes_nothing() {
    let conn = test_connection();
    seed_duplicate_customer_conflict(&conn, "dup-4", "cust-local-4");
    let conflict = find_duplicate_customer_conflict(&conn, "dup-4")
        .expect("lookup")
        .expect("duplicate conflict");

    let error = adopt_remote_customer_for_conflict(
        &conn,
        &conflict,
        &serde_json::json!({ "name": "Πελάτης" }),
    )
    .expect_err("an id-less answer must be refused");
    assert!(error.contains("REMOTE_CUSTOMER_HAS_NO_ID"), "{error}");

    let (status, _) = row_state(&conn, "dup-4");
    assert_eq!(status, "conflict", "the row must still be there for review");
}

#[allow(clippy::too_many_arguments)]
fn seed_customer_directory_row(
    conn: &Connection,
    id: &str,
    table_name: &str,
    record_id: &str,
    operation: &str,
    status: &str,
    error_message: Option<&str>,
    data: Value,
) {
    conn.execute(
        "INSERT INTO parity_sync_queue (
                id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, status, error_message, conflict_strategy, module_type
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'org-live', datetime('now'), ?6, ?7, ?8,
                'manual', 'customers')",
        params![
            id,
            table_name,
            record_id,
            operation,
            data.to_string(),
            if status == "pending" { 0 } else { 1 },
            status,
            error_message
        ],
    )
    .expect("seed customer-directory row");
}

fn directory_row(conn: &Connection, id: &str) -> (String, String, i64, Option<String>, Value) {
    conn.query_row(
        "SELECT record_id, status, attempts, error_message, data
               FROM parity_sync_queue WHERE id = ?1",
        params![id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<String>>(3)?,
                serde_json::from_str::<Value>(&row.get::<_, String>(4)?).unwrap_or(Value::Null),
            ))
        },
    )
    .expect("read customer-directory row")
}

const OFFICE_CUSTOMER_ID: &str = "7d2c1b0a-9e8f-4a6b-8c5d-3e2f1a0b9c8d";

#[test]
fn a_synced_local_customer_is_replaced_by_the_office_record_everywhere() {
    // Review 2026-09-29: the local `cust-` id was never replaced after its
    // INSERT synced, so an edit PATCHed /api/pos/customers/cust-… (404) and
    // addresses added in the meantime replayed to 404 forever.
    let conn = test_connection();
    let local = "cust-local-9";
    assert_eq!(LOCAL_CUSTOMER_ALIAS_FIELD, "local_customer_id");
    crate::db::set_setting(
        &conn,
        "local",
        "customer_cache_v1",
        &json!([{
            "id": local,
            "name": "Synthetic",
            "phone": "6948128474",
            "version": 2,
            "addresses": [{ "id": "addr-local-9", "street_address": "Synthetic Street 9" }]
        }])
        .to_string(),
    )
    .expect("seed customer cache");
    conn.execute(
        "INSERT INTO orders (id, customer_id, status, created_at)
             VALUES ('ord-9', ?1, 'completed', datetime('now'))",
        params![local],
    )
    .expect("seed order");
    seed_customer_directory_row(
        &conn,
        "addr-failed",
        "customer_addresses",
        "addr-local-10",
        "INSERT",
        "failed",
        Some("HTTP_404_CLIENT_ERROR:NOT_FOUND"),
        json!({ "customer_id": local, "street_address": "Second Street 10" }),
    );
    seed_customer_directory_row(
        &conn,
        "addr-pending",
        "customer_addresses",
        "addr-local-11",
        "INSERT",
        "pending",
        None,
        json!({ "customer_id": local, "street_address": "Third Street 11" }),
    );
    seed_customer_directory_row(
        &conn,
        "addr-invalid",
        "customer_addresses",
        "addr-local-12",
        "INSERT",
        "failed",
        Some("HTTP_400_CLIENT_ERROR:INVALID_COORDINATES"),
        json!({ "customer_id": local, "street_address": "Fourth Street 12" }),
    );
    seed_customer_directory_row(
        &conn,
        "legacy-update",
        "customers",
        local,
        "UPDATE",
        "failed",
        Some("HTTP_404_CLIENT_ERROR"),
        json!({ "name": "Renamed", "expected_version": 1 }),
    );

    let item = queue_item(
        "customers",
        "INSERT",
        local,
        json!({ "name": "Synthetic", "phone": "6948128474" }),
    );
    apply_success(
        &conn,
        &item,
        Some(&json!({
            "success": true,
            "data": {
                "id": OFFICE_CUSTOMER_ID,
                "name": "Synthetic",
                "phone": "6948128474",
                "version": 1,
                "addresses": []
            }
        })),
    )
    .expect("apply customer insert success");

    let cache = read_local_json_array_setting(&conn, "customer_cache_v1");
    assert_eq!(cache.len(), 1, "the local placeholder must not survive");
    assert_eq!(cache[0]["id"], OFFICE_CUSTOMER_ID);
    assert_eq!(cache[0][LOCAL_CUSTOMER_ALIAS_FIELD], local);
    assert_eq!(cache[0]["version"], 1);
    assert_eq!(
        cache[0]["addresses"][0]["street_address"], "Synthetic Street 9",
        "an empty office address list keeps the cached addresses"
    );

    let order_customer: String = conn
        .query_row(
            "SELECT customer_id FROM orders WHERE id = 'ord-9'",
            [],
            |row| row.get(0),
        )
        .expect("order customer");
    assert_eq!(order_customer, OFFICE_CUSTOMER_ID);

    // Failed only because the office did not know the local id: back to pending.
    let (_, status, attempts, error, data) = directory_row(&conn, "addr-failed");
    assert_eq!((status.as_str(), attempts, error), ("pending", 0, None));
    assert_eq!(data["customer_id"], OFFICE_CUSTOMER_ID);
    let (_, status, _, _, data) = directory_row(&conn, "addr-pending");
    assert_eq!(status, "pending");
    assert_eq!(data["customer_id"], OFFICE_CUSTOMER_ID);
    // Any other failure is relinked but keeps its status for review.
    let (_, status, _, error, data) = directory_row(&conn, "addr-invalid");
    assert_eq!(status, "failed");
    assert_eq!(
        error.as_deref(),
        Some("HTTP_400_CLIENT_ERROR:INVALID_COORDINATES")
    );
    assert_eq!(data["customer_id"], OFFICE_CUSTOMER_ID);
    // A legacy UPDATE of the local id now targets the office record.
    let (record_id, status, _, _, _) = directory_row(&conn, "legacy-update");
    assert_eq!(record_id, OFFICE_CUSTOMER_ID);
    assert_eq!(status, "pending");
}

#[test]
fn a_customer_insert_answer_without_a_new_id_changes_nothing() {
    let conn = test_connection();
    let cache = json!([{ "id": OFFICE_CUSTOMER_ID, "name": "Synthetic", "version": 3 }]);
    crate::db::set_setting(&conn, "local", "customer_cache_v1", &cache.to_string())
        .expect("seed customer cache");
    let item = queue_item("customers", "INSERT", OFFICE_CUSTOMER_ID, json!({}));
    for response in [
        json!({ "success": true, "data": { "id": OFFICE_CUSTOMER_ID, "version": 4 } }),
        json!({ "success": true }),
        json!({ "success": true, "data": { "name": "No id" } }),
    ] {
        apply_success(&conn, &item, Some(&response)).expect("apply");
        assert_eq!(
            Value::Array(read_local_json_array_setting(&conn, "customer_cache_v1")),
            cache,
            "{response}"
        );
    }
}

#[test]
fn queued_rows_for_a_synced_local_customer_replay_against_the_office_record() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    crate::db::set_setting(
        &conn,
        "local",
        "customer_cache_v1",
        &json!([{
            "id": OFFICE_CUSTOMER_ID,
            "local_customer_id": "cust-late-1",
            "name": "Synthetic",
            "addresses": []
        }])
        .to_string(),
    )
    .expect("seed customer cache");

    // Queued after the relink ran (or missed by it).
    let address = queue_item(
        "customer_addresses",
        "INSERT",
        "addr-late-1",
        json!({ "customer_id": "cust-late-1", "street_address": "Late Street 1" }),
    );
    let request = match prepare_request(&conn, &address).expect("prepare address") {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };
    assert_eq!(
        request.endpoint,
        format!("/api/pos/customers/{OFFICE_CUSTOMER_ID}/addresses")
    );
    let body =
        serde_json::from_str::<Value>(request.body.as_deref().expect("body")).expect("parse body");
    assert_eq!(body["customer_id"], OFFICE_CUSTOMER_ID);

    let update = queue_item(
        "customers",
        "UPDATE",
        "cust-late-1",
        json!({ "name": "Renamed", "expected_version": 1 }),
    );
    let request = match prepare_request(&conn, &update).expect("prepare update") {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };
    assert_eq!(
        request.endpoint,
        format!("/api/pos/customers/{OFFICE_CUSTOMER_ID}")
    );

    // Without an alias the row keeps its own id, as before.
    let unknown = queue_item(
        "customers",
        "UPDATE",
        "cust-unknown-1",
        json!({ "name": "Renamed", "expected_version": 1 }),
    );
    let request = match prepare_request(&conn, &unknown).expect("prepare unknown") {
        RequestPreparation::Ready(spec) => spec,
        other => panic!("expected ready request, got {other:?}"),
    };
    assert_eq!(request.endpoint, "/api/pos/customers/cust-unknown-1");
}

#[test]
fn an_edit_folds_into_a_parked_customer_insert_and_requeues_it() {
    let conn = test_connection();
    seed_customer_directory_row(
        &conn,
        "ins-1",
        "customers",
        "cust-edit-1",
        "INSERT",
        "conflict",
        Some("SERVER_CONFLICT_DUPLICATE"),
        json!({ "name": "Synthetic", "phone": "6948128474", "email": "old@example.test" }),
    );
    let mut changes = Map::new();
    changes.insert("phone".to_string(), json!("6948128475"));
    changes.insert("email".to_string(), Value::Null);
    // A create cannot lose its name or phone; a version is meaningless here.
    changes.insert("name".to_string(), Value::Null);
    changes.insert("expected_version".to_string(), json!(3));

    let merged =
        merge_into_queued_customer_directory_insert(&conn, "customers", "cust-edit-1", &changes)
            .expect("merge");
    assert_eq!(
        merged,
        QueuedInsertMerge::Merged {
            queue_id: "ins-1".to_string(),
            requeued: true
        }
    );
    let (_, status, attempts, error, data) = directory_row(&conn, "ins-1");
    assert_eq!((status.as_str(), attempts, error), ("pending", 0, None));
    assert_eq!(data, json!({ "name": "Synthetic", "phone": "6948128475" }));

    // A pending row keeps its schedule; only its payload changes.
    let mut rename = Map::new();
    rename.insert("name".to_string(), json!("Renamed"));
    assert_eq!(
        merge_into_queued_customer_directory_insert(&conn, "customers", "cust-edit-1", &rename)
            .expect("merge pending"),
        QueuedInsertMerge::Merged {
            queue_id: "ins-1".to_string(),
            requeued: false
        }
    );

    // An INSERT being sent is never touched.
    conn.execute(
        "UPDATE parity_sync_queue SET status = 'processing' WHERE id = 'ins-1'",
        [],
    )
    .expect("claim");
    let before = directory_row(&conn, "ins-1");
    assert_eq!(
        merge_into_queued_customer_directory_insert(&conn, "customers", "cust-edit-1", &changes)
            .expect("merge in flight"),
        QueuedInsertMerge::InFlight
    );
    assert_eq!(directory_row(&conn, "ins-1"), before);

    assert_eq!(
        merge_into_queued_customer_directory_insert(&conn, "customers", "cust-none", &changes)
            .expect("merge absent"),
        QueuedInsertMerge::NotQueued
    );
    assert_eq!(
        merge_into_queued_customer_directory_insert(&conn, "orders", "cust-edit-1", &changes)
            .expect("other tables"),
        QueuedInsertMerge::NotQueued
    );
}

#[test]
fn a_deleted_unsent_address_is_withdrawn_unless_in_flight() {
    let conn = test_connection();
    seed_customer_directory_row(
        &conn,
        "addr-w-1",
        "customer_addresses",
        "addr-unsent-1",
        "INSERT",
        "failed",
        Some("HTTP_404_CLIENT_ERROR:NOT_FOUND"),
        json!({ "customer_id": "cust-w-1", "street_address": "Unsent Street 1" }),
    );
    assert_eq!(
        withdraw_queued_customer_address_insert(&conn, "addr-unsent-1").expect("withdraw"),
        QueuedInsertWithdrawal::Withdrawn {
            queue_id: "addr-w-1".to_string()
        }
    );
    let remaining: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE id = 'addr-w-1'",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(remaining, 0);

    seed_customer_directory_row(
        &conn,
        "addr-w-2",
        "customer_addresses",
        "addr-unsent-2",
        "INSERT",
        "processing",
        None,
        json!({ "customer_id": "cust-w-1", "street_address": "Unsent Street 2" }),
    );
    assert_eq!(
        withdraw_queued_customer_address_insert(&conn, "addr-unsent-2").expect("in flight"),
        QueuedInsertWithdrawal::InFlight
    );
    assert_eq!(directory_row(&conn, "addr-w-2").1, "processing");
    assert_eq!(
        withdraw_queued_customer_address_insert(&conn, "addr-none").expect("absent"),
        QueuedInsertWithdrawal::NotQueued
    );
}

fn seed_h8_sibling_test_row(conn: &Connection, id: &str, status: &str, attempts: i64) {
    conn.execute(
        "INSERT INTO parity_sync_queue (
                id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, status
             ) VALUES (
                ?1, 'orders', 'order-h8-sib', 'INSERT', '{}', 'org-h8',
                datetime('now', '-10 minutes'), ?2, ?3
             )",
        params![id, attempts, status],
    )
    .expect("seed parity_sync_queue row");
}

/// Set the row's claim_generation directly. Simulates
/// recover_stale_processing_items bumping the generation between
/// the original worker's claim and its terminal-state ack.
fn bump_h8_generation(conn: &Connection, id: &str, generation: i64) {
    conn.execute(
        "UPDATE parity_sync_queue
             SET claim_generation = ?1
             WHERE id = ?2",
        params![generation, id],
    )
    .expect("bump claim_generation");
}

/// Read the post-call state for assertions.
fn read_h8_state(conn: &Connection, id: &str) -> (String, i64, i64) {
    conn.query_row(
        "SELECT status, attempts, claim_generation
             FROM parity_sync_queue WHERE id = ?1",
        params![id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .expect("read row state")
}

#[test]
fn h8_mark_failure_with_stale_generation_is_a_noop() {
    let conn = test_connection();
    seed_h8_sibling_test_row(&conn, "h8-mf", "processing", 0);
    bump_h8_generation(&conn, "h8-mf", 7);

    // Stale claimer (generation 0) calls mark_failure after the
    // row was reclaimed (generation 7).
    let result = mark_failure(&conn, "h8-mf", "stale fail", 0);
    assert!(
            result.is_ok(),
            "mark_failure with stale generation must be a silent no-op (matches mark_success pattern); got {result:?}"
        );
    let outcome = result.unwrap();
    assert!(!outcome.applied);
    assert!(!outcome.transitioned_to_dead_letter);
    assert!(outcome.monetary_notice.is_none());

    let (status, attempts, generation) = read_h8_state(&conn, "h8-mf");
    assert_eq!(
            status, "processing",
            "row status must remain 'processing' (stale fail must not flip it to 'failed' or 'pending')"
        );
    assert_eq!(
        attempts, 0,
        "attempts must NOT bump on a stale-generation failure ack"
    );
    assert_eq!(
        generation, 7,
        "claim_generation must remain at the post-recovery value"
    );
}

#[test]
fn h8_mark_rate_limited_with_stale_generation_is_a_noop() {
    let conn = test_connection();
    seed_h8_sibling_test_row(&conn, "h8-mrl", "processing", 0);
    bump_h8_generation(&conn, "h8-mrl", 7);

    let result = mark_rate_limited(&conn, "h8-mrl", "stale 429", 30, 0);
    assert!(result.is_ok(), "mark_rate_limited stale must be Ok no-op");

    let (status, attempts, generation) = read_h8_state(&conn, "h8-mrl");
    assert_eq!(
        status, "processing",
        "row status must remain 'processing' (stale rate-limit must not flip to 'pending')"
    );
    assert_eq!(attempts, 0, "attempts must NOT bump");
    assert_eq!(generation, 7, "claim_generation must remain at 7");
}

#[test]
fn h8_mark_deferred_with_stale_generation_is_a_noop() {
    let conn = test_connection();
    seed_h8_sibling_test_row(&conn, "h8-md", "processing", 0);
    bump_h8_generation(&conn, "h8-md", 7);

    let result = mark_deferred(&conn, "h8-md", "waiting on parent", 0);
    assert!(result.is_ok(), "mark_deferred stale must be Ok no-op");

    let (status, attempts, generation) = read_h8_state(&conn, "h8-md");
    assert_eq!(
            status, "processing",
            "row status must remain 'processing' (stale defer must not flip to 'pending' or 'conflict')"
        );
    assert_eq!(attempts, 0, "attempts must NOT bump");
    assert_eq!(generation, 7, "claim_generation must remain at 7");
}

#[test]
fn h8_mark_conflict_with_stale_generation_is_a_noop() {
    let conn = test_connection();
    seed_h8_sibling_test_row(&conn, "h8-mc", "processing", 0);
    bump_h8_generation(&conn, "h8-mc", 7);

    let result = mark_conflict(&conn, "h8-mc", 0, "SERVER_CONFLICT_TEST");
    assert!(result.is_ok(), "mark_conflict stale must be Ok no-op");

    let (status, attempts, generation) = read_h8_state(&conn, "h8-mc");
    assert_eq!(
        status, "processing",
        "row status must remain 'processing' (stale 409 must not flip to 'conflict')"
    );
    assert_eq!(attempts, 0, "attempts must NOT bump");
    assert_eq!(generation, 7, "claim_generation must remain at 7");
}

// -------------------------------------------------------------------
// THE-306 gating sweep item 3: MODULE_REQUIRED retry hygiene.
// The admin API's module-acquisition denial must park the row pending
// (queue retained) without consuming attempts, instead of falling into
// the generic 4xx arm and dead-lettering it.
// -------------------------------------------------------------------

#[test]
fn parse_module_required_response_matches_only_the_uniform_contract() {
    assert_eq!(
        parse_module_required_response(
            403,
            r#"{"success":false,"error":"MODULE_REQUIRED","missingModules":["coupons","delivery"]}"#,
        ),
        Some("coupons, delivery".to_string()),
        "uniform denial must match and surface the missing modules"
    );
    assert_eq!(
        parse_module_required_response(403, r#"{"error":"MODULE_REQUIRED"}"#),
        Some(String::new()),
        "denial without a module list still matches"
    );
    assert_eq!(
        parse_module_required_response(403, r#"{"error":"Forbidden"}"#),
        None,
        "other 403 bodies must not match"
    );
    assert_eq!(
        parse_module_required_response(
            400,
            r#"{"error":"MODULE_REQUIRED","missingModules":["coupons"]}"#,
        ),
        None,
        "the error code only counts on a 403"
    );
    assert_eq!(
        parse_module_required_response(403, "MODULE_REQUIRED but not json"),
        None,
        "non-JSON bodies must not match"
    );
}

#[test]
fn mark_module_required_parks_pending_without_burning_attempts() {
    let conn = test_connection();
    seed_h8_sibling_test_row(&conn, "mr-park", "processing", 7);

    let result = mark_module_required(
        &conn,
        "mr-park",
        "MODULE_REQUIRED: organization is missing module(s): coupons",
        0,
    );
    assert!(
        result.is_ok(),
        "mark_module_required must succeed: {result:?}"
    );

    let (status, attempts, generation) = read_h8_state(&conn, "mr-park");
    assert_eq!(status, "pending", "row must return to the pending pool");
    assert_eq!(
        attempts, 7,
        "attempts must NOT change — module denial is not a failed replay"
    );
    assert_eq!(generation, 0, "claim_generation untouched");

    let (error_message, next_retry_at): (String, String) = conn
        .query_row(
            "SELECT error_message, next_retry_at FROM parity_sync_queue WHERE id = 'mr-park'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read parked row");
    assert!(
        error_message.contains("MODULE_REQUIRED"),
        "reason must be visible to the Recovery Center: {error_message}"
    );
    let next_retry = chrono::DateTime::parse_from_rfc3339(&next_retry_at)
        .expect("next_retry_at must be RFC3339")
        .with_timezone(&Utc);
    let seconds_out = (next_retry - Utc::now()).num_seconds();
    assert!(
            (MODULE_REQUIRED_RETRY_SECS - 60..=MODULE_REQUIRED_RETRY_SECS + 60)
                .contains(&seconds_out),
            "probe must be on the slow module cadence (~{MODULE_REQUIRED_RETRY_SECS}s), got {seconds_out}s"
        );
}

#[test]
fn mark_module_required_with_stale_generation_is_a_noop() {
    let conn = test_connection();
    seed_h8_sibling_test_row(&conn, "mr-stale", "processing", 0);
    bump_h8_generation(&conn, "mr-stale", 7);

    let result = mark_module_required(&conn, "mr-stale", "MODULE_REQUIRED: coupons", 0);
    assert!(
        result.is_ok(),
        "stale mark_module_required must be Ok no-op"
    );

    let (status, attempts, generation) = read_h8_state(&conn, "mr-stale");
    assert_eq!(
        status, "processing",
        "row status must remain 'processing' (stale module denial must not flip to 'pending')"
    );
    assert_eq!(attempts, 0, "attempts must NOT bump");
    assert_eq!(generation, 7, "claim_generation must remain at 7");
}

// -------------------------------------------------------------------
// hotel-rooms-full-pass task 10.2: `room_checkins` replay mapping.
// Rows are captured offline by `offline_room_checkin` (record_id =
// client_request_id replay key, snake_case payload) and must replay as
// `POST /api/pos/rooms/{room_id}/checkin` with the server's camelCase
// contract. 2xx (incl. 200 idempotentReplay) completes the item, 403
// MODULE_REQUIRED parks it, and a genuine 409 surfaces for staff review.
// -------------------------------------------------------------------

const ROOM_CHECKIN_REPLAY_KEY: &str = "5e0e7c6a-9f1d-4d5c-8a3b-2f4f6f8d9a1b";

/// The exact queue payload shape `capture_room_checkin` persists —
/// optional capture fields present as explicit nulls.
fn room_checkin_capture_payload() -> Value {
    json!({
        "room_id": "room-1",
        "guest_name": "Maria Papadopoulou",
        "guest_phone": Value::Null,
        "guest_email": Value::Null,
        "check_in_date": "2026-06-12",
        "check_out_date": "2026-06-14",
        "party_size": Value::Null,
        "notes": Value::Null,
        "client_request_id": ROOM_CHECKIN_REPLAY_KEY,
        "organization_id": "org-room-checkin",
        "branch_id": TEST_BRANCH_ID,
    })
}

/// Enqueue with the same arguments `offline_mutations::enqueue_parity_item`
/// uses in production for this entity (priority 0, module `hospitality`,
/// conflict strategy `manual`, version 1).
fn enqueue_room_checkin_test_item(conn: &Connection) -> String {
    enqueue_payload_item(
        conn,
        "room_checkins",
        ROOM_CHECKIN_REPLAY_KEY,
        "INSERT",
        &room_checkin_capture_payload(),
        Some(0),
        Some("hospitality"),
        Some("manual"),
        Some(1),
    )
    .expect("enqueue room check-in item")
}

#[test]
fn prepare_room_checkin_request_maps_capture_payload_to_server_contract() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    let mut item = queue_item(
        "room_checkins",
        "INSERT",
        ROOM_CHECKIN_REPLAY_KEY,
        json!({
            "room_id": "room-1",
            "guest_name": "Maria Papadopoulou",
            "guest_phone": "+30 694 000 0000",
            "guest_email": "maria@example.com",
            "check_in_date": "2026-06-12",
            "check_out_date": "2026-06-14",
            "party_size": 3,
            "notes": "Late arrival",
            "client_request_id": ROOM_CHECKIN_REPLAY_KEY,
            "organization_id": "org-room-checkin",
            "branch_id": TEST_BRANCH_ID,
        }),
    );
    item.module_type = "hospitality".to_string();

    let prepared = prepare_request(&conn, &item).expect("prepare room check-in request");
    let RequestPreparation::Ready(spec) = prepared else {
        panic!("room check-in request should be ready");
    };
    assert_eq!(spec.endpoint, "/api/pos/rooms/room-1/checkin");
    assert_eq!(spec.method, Method::POST);
    assert_eq!(spec.terminal_id, TEST_TERMINAL_ID);

    let body: Value = serde_json::from_str(spec.body.as_deref().expect("body")).expect("json body");
    assert_eq!(body["guestName"], "Maria Papadopoulou");
    assert_eq!(body["checkInDate"], "2026-06-12");
    assert_eq!(body["checkOutDate"], "2026-06-14");
    assert_eq!(body["clientRequestId"], ROOM_CHECKIN_REPLAY_KEY);
    assert_eq!(body["guestEmail"], "maria@example.com");
    assert_eq!(body["guestPhone"], "+30 694 000 0000");
    assert_eq!(body["partySize"], 3);
    assert_eq!(body["notes"], "Late arrival");
    // Snake_case capture keys must not leak into the server body.
    assert!(body.get("room_id").is_none());
    assert!(body.get("guest_name").is_none());
    assert!(body.get("client_request_id").is_none());
}

#[test]
fn prepare_room_checkin_request_preserves_expected_reservation_identity() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    for alias in ["expected_reservation_id", "expectedReservationId"] {
        for identity in [Value::Null, json!("4112057f-4000-4000-8000-000000000001")] {
            let mut payload = room_checkin_capture_payload();
            payload[alias] = identity.clone();
            let item = queue_item("room_checkins", "INSERT", ROOM_CHECKIN_REPLAY_KEY, payload);
            let RequestPreparation::Ready(spec) = prepare_request(&conn, &item).unwrap() else {
                panic!("valid booking capture must be ready");
            };
            let body: Value = serde_json::from_str(spec.body.as_deref().unwrap()).unwrap();
            assert_eq!(body.get("expectedReservationId"), Some(&identity));
            assert_eq!(body["clientRequestId"], ROOM_CHECKIN_REPLAY_KEY);
            assert!(body.get("expected_reservation_id").is_none());
        }
        for invalid in [json!(""), json!("not-a-booking-id"), json!(42)] {
            let mut payload = room_checkin_capture_payload();
            payload[alias] = invalid;
            let item = queue_item("room_checkins", "INSERT", ROOM_CHECKIN_REPLAY_KEY, payload);
            assert!(matches!(
                prepare_request(&conn, &item).unwrap(),
                RequestPreparation::Failed { .. }
            ));
        }
    }
}

#[test]
fn prepare_room_checkin_request_omits_null_optionals_and_preflights_room_id() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    let mut item = queue_item(
        "room_checkins",
        "INSERT",
        ROOM_CHECKIN_REPLAY_KEY,
        room_checkin_capture_payload(),
    );
    item.module_type = "hospitality".to_string();

    let prepared = prepare_request(&conn, &item).expect("prepare room check-in request");
    let RequestPreparation::Ready(spec) = prepared else {
        panic!("room check-in request should be ready");
    };
    let body: Value = serde_json::from_str(spec.body.as_deref().expect("body")).expect("json body");
    // Null capture optionals are omitted, not forwarded as nulls.
    assert!(body.get("guestEmail").is_none());
    assert!(body.get("guestPhone").is_none());
    assert!(body.get("partySize").is_none());
    assert!(body.get("notes").is_none());

    // A corrupted row without a target room dead-letters locally with a
    // clear reason instead of producing a malformed endpoint.
    let mut broken_payload = room_checkin_capture_payload();
    broken_payload
        .as_object_mut()
        .expect("payload object")
        .remove("room_id");
    let mut broken = queue_item(
        "room_checkins",
        "INSERT",
        ROOM_CHECKIN_REPLAY_KEY,
        broken_payload,
    );
    broken.module_type = "hospitality".to_string();
    match prepare_request(&conn, &broken).expect("prepare broken room check-in") {
        RequestPreparation::Failed { reason } => assert!(
            reason.contains("room_id"),
            "failure reason must name the missing field: {reason}"
        ),
        other => panic!("expected failed preparation, got {other:?}"),
    }
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_parks_room_checkin_pending_when_module_is_required() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);

    let queue_id = enqueue_room_checkin_test_item(&conn);

    let conn = std::sync::Mutex::new(conn);
    let (base_url, mut requests, server) = spawn_mock_http_server(vec![MockResponse::json(
        403,
        r#"{"success":false,"error":"MODULE_REQUIRED","missingModules":["rooms","guest_billing"]}"#,
    )])
    .await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");

    assert_eq!(result.processed, 0);
    assert_eq!(result.failed, 0);
    assert_eq!(result.conflicts, 0);

    let request = requests.recv().await.expect("captured check-in request");
    assert_eq!(
        request.request_line,
        "POST /api/pos/rooms/room-1/checkin HTTP/1.1"
    );

    let (status, attempts, error_message, next_retry_at): (String, i64, String, String) = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT status, attempts, error_message, next_retry_at
                 FROM parity_sync_queue
                 WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("read parked row");
    assert_eq!(
        status, "pending",
        "module denial parks the row — queue retained for re-acquisition"
    );
    assert_eq!(attempts, 0, "module denial must NOT burn attempts");
    assert!(
        error_message.contains("MODULE_REQUIRED"),
        "reason must be visible to the Recovery Center: {error_message}"
    );
    assert!(
        error_message.contains("rooms, guest_billing"),
        "reason must surface the missing modules: {error_message}"
    );
    let next_retry = chrono::DateTime::parse_from_rfc3339(&next_retry_at)
        .expect("next_retry_at must be RFC3339")
        .with_timezone(&Utc);
    let seconds_out = (next_retry - Utc::now()).num_seconds();
    assert!(
            (MODULE_REQUIRED_RETRY_SECS - 60..=MODULE_REQUIRED_RETRY_SECS + 60)
                .contains(&seconds_out),
            "probe must be on the slow module cadence (~{MODULE_REQUIRED_RETRY_SECS}s), got {seconds_out}s"
        );

    clear_terminal_identity();
    server.await.expect("mock server task");
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_completes_room_checkin_on_idempotent_replay_response() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);

    let queue_id = enqueue_room_checkin_test_item(&conn);
    let expected_reservation = "4112057f-4000-4000-8000-000000000001";
    conn.execute("UPDATE parity_sync_queue SET data = json_set(data, '$.expected_reservation_id', ?1) WHERE id = ?2", params![expected_reservation, queue_id]).unwrap();

    let conn = std::sync::Mutex::new(conn);
    // 200 idempotentReplay is what the server answers when this
    // clientRequestId was already consumed by an earlier lost-ack
    // attempt — like a fresh 201, it must complete the queue item.
    let (base_url, mut requests, server) = spawn_mock_http_server(vec![MockResponse::json(
            200,
            r#"{"success":true,"folio":{"id":"folio-1"},"room":{"id":"room-1","status":"occupied"},"idempotentReplay":true}"#,
        )])
        .await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");

    assert_eq!(result.processed, 1);
    assert_eq!(result.failed, 0);
    assert_eq!(result.conflicts, 0);

    let request = requests.recv().await.expect("captured check-in request");
    assert_eq!(
        request.request_line,
        "POST /api/pos/rooms/room-1/checkin HTTP/1.1"
    );
    let body: Value = serde_json::from_str(&request.body).expect("request body json");
    assert_eq!(body["guestName"], "Maria Papadopoulou");
    assert_eq!(body["checkInDate"], "2026-06-12");
    assert_eq!(body["checkOutDate"], "2026-06-14");
    assert_eq!(body["clientRequestId"], ROOM_CHECKIN_REPLAY_KEY);
    assert_eq!(body["expectedReservationId"], expected_reservation);

    let remaining: i64 = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE id = ?1",
            params![queue_id],
            |row| row.get(0),
        )
        .expect("read queue state");
    assert_eq!(
        remaining, 0,
        "2xx (incl. 200 idempotentReplay) must complete and remove the item"
    );

    clear_terminal_identity();
    server.await.expect("mock server task");
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_marks_room_checkin_active_folio_409_for_staff_review() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);

    let queue_id = enqueue_room_checkin_test_item(&conn);

    let conn = std::sync::Mutex::new(conn);
    // First response: a genuine conflict — another guest's folio is
    // active, NOT an idempotent replay of this clientRequestId. Second
    // response serves the conflict arm's fetch_server_record GET probe
    // (no GET /api/pos/sync/room_checkins/{id} route exists → 404).
    let (base_url, mut requests, server) = spawn_mock_http_server(vec![
            MockResponse::json(
                409,
                r#"{"success":false,"error":"Room already has an active guest folio","code":"ROOM_HAS_ACTIVE_FOLIO"}"#,
            ),
            MockResponse::json(404, r#"{"success":false,"error":"Not found"}"#),
        ])
        .await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");

    assert_eq!(result.processed, 0);
    assert_eq!(result.failed, 0);
    assert_eq!(
        result.conflicts, 1,
        "a genuine 409 must surface as a staff-review item"
    );
    assert_eq!(result.errors.len(), 1);
    assert_eq!(result.errors[0].http_status, Some(409));
    assert!(
        result.errors[0].error.contains("requiring review"),
        "error must carry the review reason: {}",
        result.errors[0].error
    );

    let replay_request = requests.recv().await.expect("captured check-in request");
    assert_eq!(
        replay_request.request_line,
        "POST /api/pos/rooms/room-1/checkin HTTP/1.1"
    );
    let fetch_request = requests.recv().await.expect("captured fetch probe");
    assert_eq!(
        fetch_request.request_line,
        format!("GET /api/pos/sync/room_checkins/{ROOM_CHECKIN_REPLAY_KEY} HTTP/1.1")
    );

    // Manual conflict strategy: the row leaves the retry pool for
    // operator review instead of replaying forever, with the discarded
    // payload preserved in the audit log for staff.
    let (status, attempts): (String, i64) = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT status, attempts FROM parity_sync_queue WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read conflicted row");
    assert_eq!(status, "conflict");
    assert_eq!(attempts, 0);

    let audit_count: i64 = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT COUNT(*)
                 FROM conflict_audit_log
                 WHERE entity_id = ?1 AND entity_type = 'room_checkins'",
            params![ROOM_CHECKIN_REPLAY_KEY],
            |row| row.get(0),
        )
        .expect("read conflict audit row");
    assert_eq!(audit_count, 1);

    clear_terminal_identity();
    server.await.expect("mock server task");
}

// -------------------------------------------------------------------
// procurement-loop Task 10.3/10.4: `po_receipts` replay mapping.
// Rows are captured offline by `offline_po_receipt` (record_id = the
// capture-time idempotency key, snake_case envelope with camelCase
// ReceiptCommitRequest lines) and must replay as
// `POST /api/pos/purchase-orders/{id}/receipts` carrying the STORED
// key as the `Idempotency-Key` header. 2xx (incl. 200 wasReplay)
// completes the item, 403 MODULE_REQUIRED parks it retained, and a
// 409 PO_STATE_CONFLICT surfaces for staff review — never dropped.
// -------------------------------------------------------------------

const PO_RECEIPT_REPLAY_KEY: &str = "7a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";
const PO_RECEIPT_PO_ID: &str = "33333333-3333-4333-8333-333333333333";

/// The exact queue payload shape `capture_po_receipt` persists.
fn po_receipt_capture_payload() -> Value {
    json!({
        "purchase_order_id": PO_RECEIPT_PO_ID,
        "idempotency_key": PO_RECEIPT_REPLAY_KEY,
        "recorded_at": "2026-08-05T10:15:00+00:00",
        "staff_id": "44444444-4444-4444-8444-444444444444",
        "source": "pos_desktop",
        "kind": "delivery",
        "notes": "Back-door delivery",
        "lines": [
            {
                "purchaseOrderItemId": "55555555-5555-4555-8555-555555555555",
                "quantityReceived": 6,
                "unitCost": 2.4,
                "confirmOverReceipt": false,
                "confirmUnplanned": false,
            }
        ],
        "organization_id": "org-po-receipt",
        "branch_id": TEST_BRANCH_ID,
    })
}

/// Enqueue with the same arguments `offline_mutations::enqueue_parity_item`
/// uses in production for this entity (priority 0, module `suppliers`,
/// conflict strategy `manual`, version 1).
fn enqueue_po_receipt_test_item(conn: &Connection) -> String {
    enqueue_payload_item(
        conn,
        "po_receipts",
        PO_RECEIPT_REPLAY_KEY,
        "INSERT",
        &po_receipt_capture_payload(),
        Some(0),
        Some("suppliers"),
        Some("manual"),
        Some(1),
    )
    .expect("enqueue po receipt item")
}

#[test]
fn prepare_po_receipt_request_maps_capture_payload_to_server_contract() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    let mut item = queue_item(
        "po_receipts",
        "INSERT",
        PO_RECEIPT_REPLAY_KEY,
        po_receipt_capture_payload(),
    );
    item.module_type = "suppliers".to_string();

    let prepared = prepare_request(&conn, &item).expect("prepare po receipt request");
    let RequestPreparation::Ready(spec) = prepared else {
        panic!("po receipt request should be ready");
    };
    assert_eq!(
        spec.endpoint,
        format!("/api/pos/purchase-orders/{PO_RECEIPT_PO_ID}/receipts")
    );
    assert_eq!(spec.method, Method::POST);
    assert_eq!(spec.terminal_id, TEST_TERMINAL_ID);

    let body: Value = serde_json::from_str(spec.body.as_deref().expect("body")).expect("json body");
    // The STORED capture-time key — never a fresh one — keeps replays
    // exactly-once server-side [R11.4].
    assert_eq!(body["idempotencyKey"], PO_RECEIPT_REPLAY_KEY);
    assert_eq!(body["staffId"], "44444444-4444-4444-8444-444444444444");
    assert_eq!(body["source"], "pos_desktop");
    // Original capture time preserved on replay [R11.3].
    assert_eq!(body["recordedAt"], "2026-08-05T10:15:00+00:00");
    assert_eq!(body["kind"], "delivery");
    assert_eq!(body["notes"], "Back-door delivery");
    assert_eq!(
        body["lines"][0]["purchaseOrderItemId"],
        "55555555-5555-4555-8555-555555555555"
    );
    assert_eq!(body["lines"][0]["quantityReceived"], 6);
    assert_eq!(body["lines"][0]["unitCost"], 2.4);
    // Snake_case envelope keys must not leak into the server body.
    assert!(body.get("purchase_order_id").is_none());
    assert!(body.get("idempotency_key").is_none());
    assert!(body.get("staff_id").is_none());

    // The replay header carries the same stored key.
    let (header_name, header_value) =
        replay_idempotency_header(&item).expect("po receipt replay header");
    assert_eq!(header_name, "Idempotency-Key");
    assert_eq!(header_value, PO_RECEIPT_REPLAY_KEY);
}

#[test]
fn prepare_po_receipt_request_dead_letters_corrupted_rows_with_clear_reasons() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    let cases: [(&str, &str); 3] = [
        ("purchase_order_id", "purchase_order_id"),
        ("staff_id", "staff_id"),
        ("recorded_at", "recorded_at"),
    ];
    for (field, expected_fragment) in cases {
        let mut payload = po_receipt_capture_payload();
        payload
            .as_object_mut()
            .expect("payload object")
            .remove(field);
        let mut item = queue_item("po_receipts", "INSERT", PO_RECEIPT_REPLAY_KEY, payload);
        item.module_type = "suppliers".to_string();
        match prepare_request(&conn, &item).expect("prepare broken po receipt") {
            RequestPreparation::Failed { reason } => assert!(
                reason.contains(expected_fragment),
                "failure reason must name the missing field {expected_fragment}: {reason}"
            ),
            other => panic!("expected failed preparation for missing {field}, got {other:?}"),
        }
    }

    // Empty line sets and non-UUID PO ids also dead-letter locally
    // instead of producing a malformed or dangerous request.
    let mut empty_lines = po_receipt_capture_payload();
    empty_lines["lines"] = json!([]);
    let mut item = queue_item("po_receipts", "INSERT", PO_RECEIPT_REPLAY_KEY, empty_lines);
    item.module_type = "suppliers".to_string();
    match prepare_request(&conn, &item).expect("prepare empty-lines po receipt") {
        RequestPreparation::Failed { reason } => assert!(
            reason.contains("lines"),
            "failure reason must name the empty line set: {reason}"
        ),
        other => panic!("expected failed preparation, got {other:?}"),
    }

    let mut bad_po = po_receipt_capture_payload();
    bad_po["purchase_order_id"] = json!("../escape");
    let mut item = queue_item("po_receipts", "INSERT", PO_RECEIPT_REPLAY_KEY, bad_po);
    item.module_type = "suppliers".to_string();
    match prepare_request(&conn, &item).expect("prepare bad-po-id po receipt") {
        RequestPreparation::Failed { reason } => assert!(
            reason.contains("non-UUID"),
            "failure reason must flag the malformed PO id: {reason}"
        ),
        other => panic!("expected failed preparation, got {other:?}"),
    }
}

#[test]
fn po_receipt_replay_key_falls_back_to_record_id_for_legacy_rows() {
    // A row whose payload lost the key copy still replays exactly-once
    // via the record_id mirror — same rule as room_checkins.
    let mut payload = po_receipt_capture_payload();
    payload
        .as_object_mut()
        .expect("payload object")
        .remove("idempotency_key");
    let mut item = queue_item("po_receipts", "INSERT", PO_RECEIPT_REPLAY_KEY, payload);
    item.module_type = "suppliers".to_string();

    let (_, header_value) = replay_idempotency_header(&item).expect("fallback replay header");
    assert_eq!(header_value, PO_RECEIPT_REPLAY_KEY);

    // Other entities get no replay header — their requests stay
    // byte-identical to before this feature.
    let other = queue_item("orders", "INSERT", "order-1", json!({}));
    assert!(replay_idempotency_header(&other).is_none());
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_sends_po_receipt_with_stored_idempotency_key_header() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);

    let queue_id = enqueue_po_receipt_test_item(&conn);

    let conn = std::sync::Mutex::new(conn);
    // 200 wasReplay is what the server answers when this key was
    // already consumed by an earlier lost-ack attempt — like a fresh
    // 201, it must complete the queue item [R11.4].
    let (base_url, mut requests, server) = spawn_mock_http_server(vec![MockResponse::json(
            200,
            r#"{"success":true,"receiptId":"receipt-1","wasReplay":true,"purchaseOrderStatus":"partially_received","lineResults":[]}"#,
        )])
        .await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");

    assert_eq!(result.processed, 1);
    assert_eq!(result.failed, 0);
    assert_eq!(result.conflicts, 0);

    let request = requests.recv().await.expect("captured receipt request");
    assert_eq!(
        request.request_line,
        format!("POST /api/pos/purchase-orders/{PO_RECEIPT_PO_ID}/receipts HTTP/1.1")
    );
    // The stored capture-time key travels as the Idempotency-Key
    // header — the known offline idempotency-key gap is closed for
    // this mutation type (Task 10.3).
    assert_eq!(
        request.headers.get("idempotency-key").map(String::as_str),
        Some(PO_RECEIPT_REPLAY_KEY)
    );
    let body: Value = serde_json::from_str(&request.body).expect("request body json");
    assert_eq!(body["idempotencyKey"], PO_RECEIPT_REPLAY_KEY);
    assert_eq!(body["recordedAt"], "2026-08-05T10:15:00+00:00");

    let remaining: i64 = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE id = ?1",
            params![queue_id],
            |row| row.get(0),
        )
        .expect("read queue state");
    assert_eq!(
        remaining, 0,
        "2xx (incl. 200 wasReplay) must complete and remove the item"
    );

    clear_terminal_identity();
    server.await.expect("mock server task");
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_parks_po_receipt_pending_when_module_is_required() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);

    let queue_id = enqueue_po_receipt_test_item(&conn);

    let conn = std::sync::Mutex::new(conn);
    let (base_url, mut requests, server) = spawn_mock_http_server(vec![MockResponse::json(
        403,
        r#"{"success":false,"error":"MODULE_REQUIRED","missingModules":["suppliers"]}"#,
    )])
    .await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");

    assert_eq!(result.processed, 0);
    assert_eq!(result.failed, 0);
    assert_eq!(result.conflicts, 0);

    let request = requests.recv().await.expect("captured receipt request");
    assert_eq!(
        request.request_line,
        format!("POST /api/pos/purchase-orders/{PO_RECEIPT_PO_ID}/receipts HTTP/1.1")
    );

    let (status, attempts, error_message): (String, i64, String) = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT status, attempts, error_message
                 FROM parity_sync_queue
                 WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("read parked row");
    assert_eq!(
        status, "pending",
        "module denial parks the row — receipt retained until the module returns [R11.6]"
    );
    assert_eq!(attempts, 0, "module denial must NOT burn attempts");
    assert!(
        error_message.contains("MODULE_REQUIRED"),
        "park reason must be visible to the procurement UI: {error_message}"
    );
    assert!(
        error_message.contains("suppliers"),
        "park reason must surface the missing module: {error_message}"
    );

    clear_terminal_identity();
    server.await.expect("mock server task");
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_marks_po_receipt_state_conflict_for_staff_review() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);

    let queue_id = enqueue_po_receipt_test_item(&conn);

    let conn = std::sync::Mutex::new(conn);
    // First response: the PO was cancelled while this terminal was
    // offline — a genuine 409 PO_STATE_CONFLICT, not a replay. Second
    // response serves the conflict arm's fetch_server_record GET probe
    // (no GET /api/pos/sync/po_receipts/{id} route exists → 404).
    let (base_url, mut requests, server) = spawn_mock_http_server(vec![
        MockResponse::json(
            409,
            r#"{"success":false,"error":"PO_STATE_CONFLICT","poStatus":"cancelled"}"#,
        ),
        MockResponse::json(404, r#"{"success":false,"error":"Not found"}"#),
    ])
    .await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");

    assert_eq!(result.processed, 0);
    assert_eq!(result.failed, 0);
    assert_eq!(
        result.conflicts, 1,
        "a PO state conflict must surface as a staff-review item [R11.7]"
    );
    assert_eq!(result.errors.len(), 1);
    assert_eq!(result.errors[0].http_status, Some(409));

    let replay_request = requests.recv().await.expect("captured receipt request");
    assert_eq!(
        replay_request.request_line,
        format!("POST /api/pos/purchase-orders/{PO_RECEIPT_PO_ID}/receipts HTTP/1.1")
    );

    // Manual conflict strategy: the row leaves the retry pool for
    // staff review with the recorded quantities preserved in the
    // queue payload — never silently dropped [R11.7].
    let (status, data): (String, String) = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT status, data FROM parity_sync_queue WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read conflicted row");
    assert_eq!(status, "conflict");
    let preserved: Value = serde_json::from_str(&data).expect("preserved payload parses");
    assert_eq!(preserved["lines"][0]["quantityReceived"], 6);

    let audit_count: i64 = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT COUNT(*)
                 FROM conflict_audit_log
                 WHERE entity_id = ?1 AND entity_type = 'po_receipts'",
            params![PO_RECEIPT_REPLAY_KEY],
            |row| row.get(0),
        )
        .expect("read conflict audit row");
    assert_eq!(audit_count, 1);

    clear_terminal_identity();
    server.await.expect("mock server task");
}

// -------------------------------------------------------------------
// invoice-scan-capture Task 11.3/11.4: `supplier_import_commits`
// replay mapping. Rows are captured offline by
// `offline_supplier_import_commit` (record_id = the capture id, which
// IS the capture-time replay key) and must replay as
// `POST /api/pos/suppliers/import/commit` carrying that capture id as
// the `Idempotency-Key` header. 2xx (incl. `200 alreadyCommitted`)
// completes the item, 403 MODULE_REQUIRED parks it retained, and a
// corrupted row dead-letters with a reason a person can act on.
// -------------------------------------------------------------------

const CAPTURE_ID: &str = "8b2c1d4e-5f60-4a7b-9c8d-0e1f2a3b4c5d";
const CAPTURE_PO_ID: &str = "66666666-6666-4666-8666-666666666666";
const CAPTURE_STAFF_ID: &str = "77777777-7777-4777-8777-777777777777";

/// The exact queue payload shape `capture_supplier_import_commit`
/// persists: snake_case envelope, camelCase server blocks.
fn supplier_import_commit_payload() -> Value {
    json!({
        "capture_id": CAPTURE_ID,
        "idempotency_key": CAPTURE_ID,
        "recorded_at": "2026-08-05T18:20:00+00:00",
        "staff_id": CAPTURE_STAFF_ID,
        "source": "pos_desktop",
        "draft": {
            "supplierName": "Fresh Produce Ltd",
            "invoiceNumber": "INV-2026-118",
            "rows": [
                { "rowNumber": 1, "name": "Tomatoes", "quantity": 6, "unitCost": 1.25 }
            ],
        },
        "capture": {
            "captureId": CAPTURE_ID,
            "sourceKind": "watched_folder",
            "sourceName": "Back office scans",
            "capturedAt": "2026-08-05T18:02:00+00:00",
            "capturedByStaffId": CAPTURE_STAFF_ID,
            "storageKeys": [
                "org-capture/11111111-1111-1111-1111-111111111111/captures/8b2c1d4e-5f60-4a7b-9c8d-0e1f2a3b4c5d/page-000.png"
            ],
        },
        "po_linkage": {
            "purchaseOrderId": CAPTURE_PO_ID,
            "mode": "confirm_existing",
        },
        "organization_id": "org-capture",
        "branch_id": TEST_BRANCH_ID,
    })
}

/// Enqueue with the same arguments `offline_mutations::enqueue_parity_item`
/// uses in production for this entity (priority 0, module `suppliers`,
/// conflict strategy `manual`, version 1).
fn enqueue_supplier_import_commit_test_item(conn: &Connection) -> String {
    enqueue_payload_item(
        conn,
        "supplier_import_commits",
        CAPTURE_ID,
        "INSERT",
        &supplier_import_commit_payload(),
        Some(0),
        Some("suppliers"),
        Some("manual"),
        Some(1),
    )
    .expect("enqueue supplier import commit item")
}

#[test]
fn prepare_supplier_import_commit_request_maps_capture_payload_to_server_contract() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    let mut item = queue_item(
        "supplier_import_commits",
        "INSERT",
        CAPTURE_ID,
        supplier_import_commit_payload(),
    );
    item.module_type = "suppliers".to_string();

    let prepared = prepare_request(&conn, &item).expect("prepare supplier import commit");
    let RequestPreparation::Ready(spec) = prepared else {
        panic!("supplier import commit request should be ready");
    };
    assert_eq!(spec.endpoint, "/api/pos/suppliers/import/commit");
    assert_eq!(spec.method, Method::POST);
    assert_eq!(spec.terminal_id, TEST_TERMINAL_ID);

    let body: Value = serde_json::from_str(spec.body.as_deref().expect("body")).expect("json body");
    // The three blocks the route reads, in their camelCase wire shape.
    assert_eq!(body["draft"]["invoiceNumber"], "INV-2026-118");
    assert_eq!(body["draft"]["rows"][0]["name"], "Tomatoes");
    assert_eq!(body["capture"]["captureId"], CAPTURE_ID);
    assert_eq!(body["capture"]["sourceKind"], "watched_folder");
    // Original capture time preserved on replay [R13.1].
    assert_eq!(body["capture"]["capturedAt"], "2026-08-05T18:02:00+00:00");
    // The saver is recorded even though the renderer only sent the
    // scanner [R13.2].
    assert_eq!(body["capture"]["committedByStaffId"], CAPTURE_STAFF_ID);
    assert_eq!(body["poLinkage"]["purchaseOrderId"], CAPTURE_PO_ID);
    assert_eq!(body["poLinkage"]["mode"], "confirm_existing");
    // Snake_case envelope keys must not leak into the server body.
    assert!(body.get("capture_id").is_none());
    assert!(body.get("po_linkage").is_none());
    assert!(body.get("staff_id").is_none());
    assert!(body.get("organization_id").is_none());

    // Header and body agree about which capture is being committed —
    // the route 400s when they do not.
    let (header_name, header_value) =
        replay_idempotency_header(&item).expect("supplier import replay header");
    assert_eq!(header_name, "Idempotency-Key");
    assert_eq!(header_value, CAPTURE_ID);
    assert_eq!(body["capture"]["captureId"], header_value.as_str());
}

#[test]
fn prepare_supplier_import_commit_request_forces_the_body_key_to_match_the_header() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    // A row whose stored capture block disagrees with its replay key
    // (hand-edited database, a partially-migrated row) must NOT be sent
    // as-is: the route rejects the mismatch and a good invoice would
    // dead-letter for a reason nobody could act on.
    let mut payload = supplier_import_commit_payload();
    payload["capture"]["captureId"] = json!("some-other-capture");
    let mut item = queue_item("supplier_import_commits", "INSERT", CAPTURE_ID, payload);
    item.module_type = "suppliers".to_string();

    let RequestPreparation::Ready(spec) =
        prepare_request(&conn, &item).expect("prepare mismatched row")
    else {
        panic!("request should be ready");
    };
    let body: Value = serde_json::from_str(spec.body.as_deref().expect("body")).expect("json body");
    let (_, header_value) = replay_idempotency_header(&item).expect("replay header");
    assert_eq!(body["capture"]["captureId"], CAPTURE_ID);
    assert_eq!(header_value, CAPTURE_ID);
}

#[test]
fn prepare_supplier_import_commit_request_dead_letters_corrupted_rows_with_clear_reasons() {
    let conn = test_connection();
    seed_terminal_context(&conn);

    let prepare = |payload: Value| {
        let mut item = queue_item("supplier_import_commits", "INSERT", CAPTURE_ID, payload);
        item.module_type = "suppliers".to_string();
        prepare_request(&conn, &item).expect("prepare broken commit")
    };
    let expect_failure = |prepared: RequestPreparation, fragment: &str| match prepared {
        RequestPreparation::Failed { reason } => assert!(
            reason.contains(fragment),
            "failure reason must name {fragment}: {reason}"
        ),
        other => panic!("expected failed preparation, got {other:?}"),
    };

    // The invoice itself is gone.
    let mut without_draft = supplier_import_commit_payload();
    without_draft
        .as_object_mut()
        .expect("payload object")
        .remove("draft");
    expect_failure(prepare(without_draft), "draft");

    // The provenance block is gone.
    let mut without_capture = supplier_import_commit_payload();
    without_capture
        .as_object_mut()
        .expect("payload object")
        .remove("capture");
    expect_failure(prepare(without_capture), "capture");

    // Capture time is gone from both the block and the envelope.
    let mut without_captured_at = supplier_import_commit_payload();
    without_captured_at["capture"]
        .as_object_mut()
        .expect("capture object")
        .remove("capturedAt");
    without_captured_at
        .as_object_mut()
        .expect("payload object")
        .remove("recorded_at");
    expect_failure(prepare(without_captured_at), "captured_at");

    // A source kind the route's enum does not accept.
    let mut bad_source = supplier_import_commit_payload();
    bad_source["capture"]["sourceKind"] = json!("fax");
    expect_failure(prepare(bad_source), "source_kind");

    // A PO id that would be interpolated into a procurement RPC.
    let mut bad_po = supplier_import_commit_payload();
    bad_po["po_linkage"]["purchaseOrderId"] = json!("../escape");
    expect_failure(prepare(bad_po), "non-UUID");

    // A linkage mode the route's enum does not accept.
    let mut bad_mode = supplier_import_commit_payload();
    bad_mode["po_linkage"]["mode"] = json!("just_link_it");
    expect_failure(prepare(bad_mode), "mode");
}

#[test]
fn supplier_import_commit_replay_key_falls_back_to_record_id_for_legacy_rows() {
    // A row whose payload lost both key copies still replays
    // exactly-once via the record_id mirror — same rule as po_receipts.
    let mut payload = supplier_import_commit_payload();
    let object = payload.as_object_mut().expect("payload object");
    object.remove("capture_id");
    object.remove("idempotency_key");
    object
        .get_mut("capture")
        .and_then(Value::as_object_mut)
        .expect("capture object")
        .remove("captureId");

    let mut item = queue_item("supplier_import_commits", "INSERT", CAPTURE_ID, payload);
    item.module_type = "suppliers".to_string();

    let (_, header_value) = replay_idempotency_header(&item).expect("fallback replay header");
    assert_eq!(header_value, CAPTURE_ID);

    let conn = test_connection();
    seed_terminal_context(&conn);
    let RequestPreparation::Ready(spec) =
        prepare_request(&conn, &item).expect("prepare legacy row")
    else {
        panic!("request should be ready");
    };
    let body: Value = serde_json::from_str(spec.body.as_deref().expect("body")).expect("json body");
    assert_eq!(body["capture"]["captureId"], CAPTURE_ID);

    // Other entities get no replay header — their requests stay
    // byte-identical to before this feature.
    let other = queue_item("orders", "INSERT", "order-1", json!({}));
    assert!(replay_idempotency_header(&other).is_none());
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_sends_supplier_import_commit_with_the_capture_id_as_idempotency_key() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);

    let queue_id = enqueue_supplier_import_commit_test_item(&conn);

    let conn = std::sync::Mutex::new(conn);
    // `200 alreadyCommitted` is what the server replays when this
    // capture id was already committed by an earlier lost-ack attempt —
    // like a fresh 200, it must complete the queue item [R9.5].
    let (base_url, mut requests, server) = spawn_mock_http_server(vec![MockResponse::json(
            200,
            r#"{"success":true,"alreadyCommitted":true,"result":{"success":true,"supplierInvoiceId":"invoice-1","alreadyCommitted":true}}"#,
        )])
        .await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");

    assert_eq!(result.processed, 1);
    assert_eq!(result.failed, 0);
    assert_eq!(result.conflicts, 0);

    let request = requests.recv().await.expect("captured commit request");
    assert_eq!(
        request.request_line,
        "POST /api/pos/suppliers/import/commit HTTP/1.1"
    );
    assert_eq!(
        request.headers.get("idempotency-key").map(String::as_str),
        Some(CAPTURE_ID),
    );
    let body: Value = serde_json::from_str(&request.body).expect("request body json");
    assert_eq!(body["capture"]["captureId"], CAPTURE_ID);
    assert_eq!(body["draft"]["invoiceNumber"], "INV-2026-118");

    let remaining: i64 = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT COUNT(*) FROM parity_sync_queue WHERE id = ?1",
            params![queue_id],
            |row| row.get(0),
        )
        .expect("read queue state");
    assert_eq!(
        remaining, 0,
        "2xx (incl. 200 alreadyCommitted) must complete and remove the item"
    );

    clear_terminal_identity();
    server.await.expect("mock server task");
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_collapses_supplier_import_crash_retries_to_one_server_effect() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);

    enqueue_supplier_import_commit_test_item(&conn);

    let conn = std::sync::Mutex::new(conn);
    // First attempt: the server wrote the invoice but the terminal lost
    // the acknowledgement (500 on the way back). Second attempt: the
    // claim replays the stored result verbatim.
    let (base_url, mut requests, server) = spawn_mock_http_server(vec![
            MockResponse::json(500, r#"{"success":false,"error":"Upstream timeout"}"#),
            MockResponse::json(
                200,
                r#"{"success":true,"alreadyCommitted":true,"result":{"success":true,"supplierInvoiceId":"invoice-1","alreadyCommitted":true}}"#,
            ),
        ])
        .await;

    process_queue(&conn, &base_url, "api-key")
        .await
        .expect("first drain");
    // Clear the backoff the 500 scheduled so the retry runs in-test.
    conn.lock()
        .expect("lock db")
        .execute(
            "UPDATE parity_sync_queue SET next_retry_at = NULL, status = 'pending'",
            [],
        )
        .expect("release backoff");
    let second = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("second drain");

    let first_request = requests.recv().await.expect("first commit request");
    let second_request = requests.recv().await.expect("retry commit request");

    // The SAME capture-time key on both attempts is what makes the
    // duplicate collapse server-side into one invoice [R9.5].
    assert_eq!(
        first_request.headers.get("idempotency-key"),
        second_request.headers.get("idempotency-key"),
    );
    assert_eq!(
        first_request
            .headers
            .get("idempotency-key")
            .map(String::as_str),
        Some(CAPTURE_ID),
    );
    let first_body: Value = serde_json::from_str(&first_request.body).expect("first body json");
    let second_body: Value = serde_json::from_str(&second_request.body).expect("second body json");
    assert_eq!(
        first_body["capture"]["captureId"], second_body["capture"]["captureId"],
        "a retry must never mint a fresh capture id",
    );

    assert_eq!(second.processed, 1);
    let remaining: i64 = conn
        .lock()
        .expect("lock db")
        .query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |row| {
            row.get(0)
        })
        .expect("read queue state");
    assert_eq!(remaining, 0, "the replayed result completes the item");

    clear_terminal_identity();
    server.await.expect("mock server task");
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_parks_supplier_import_commit_pending_when_module_is_required() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);

    let queue_id = enqueue_supplier_import_commit_test_item(&conn);

    let conn = std::sync::Mutex::new(conn);
    let (base_url, mut requests, server) = spawn_mock_http_server(vec![MockResponse::json(
        403,
        r#"{"success":false,"error":"MODULE_REQUIRED","missingModules":["suppliers"]}"#,
    )])
    .await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");

    assert_eq!(result.processed, 0);
    assert_eq!(result.failed, 0);
    assert_eq!(result.conflicts, 0);

    let request = requests.recv().await.expect("captured commit request");
    assert_eq!(
        request.request_line,
        "POST /api/pos/suppliers/import/commit HTTP/1.1"
    );

    let (status, attempts, error_message, data): (String, i64, String, String) = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT status, attempts, error_message, data
                 FROM parity_sync_queue
                 WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("read parked row");
    assert_eq!(
        status, "pending",
        "module denial parks the row — the invoice is retained until the module returns [R11.7]"
    );
    assert_eq!(attempts, 0, "module denial must NOT burn attempts");
    assert!(
        error_message.contains("MODULE_REQUIRED") && error_message.contains("suppliers"),
        "park reason must name the missing module: {error_message}"
    );
    // The reviewed invoice — every edit the user made — is still on the row.
    let preserved: Value = serde_json::from_str(&data).expect("preserved payload parses");
    assert_eq!(preserved["draft"]["rows"][0]["name"], "Tomatoes");
    assert_eq!(preserved["capture"]["captureId"], CAPTURE_ID);

    clear_terminal_identity();
    server.await.expect("mock server task");
}

#[tokio::test]
#[serial_test::serial]
async fn claim_time_quarantine_is_counted_and_cannot_report_batch_success() {
    let _keyring = crate::tests::fake_keyring::install_empty();
    let (fixture, setup) = FileBackedTestDb::new("claim-time-quarantine-count");
    let process_db = std::sync::Mutex::new(setup);
    let database_path = fixture.path.clone();
    let mut gate_calls = 0_usize;

    let result = process_queue_with_claim_gate(
        &process_db,
        "http://127.0.0.1:9",
        "unused-api-key",
        move || {
            gate_calls += 1;
            if gate_calls == 2 {
                let writer = Connection::open(&database_path).expect("open claim-gap writer");
                writer
                    .execute(
                        "INSERT INTO parity_sync_queue (
                                 id, table_name, record_id, operation, data, organization_id,
                                 created_at, attempts, retry_delay_ms, priority, module_type,
                                 conflict_strategy, version, claim_generation, status
                             ) VALUES (
                                 'claim-time-poison', '\u{2003}repairs\u{2003}',
                                 'claim-time-private-record', 'UPDATE',
                                 'claim-time-private-payload', 'claim-time-org',
                                 '2026-08-26T07:00:00Z', 0, 1000, 100,
                                 '\u{2003}orders\u{2003}', 'manual', 1, 0, 'pending'
                             )",
                        [],
                    )
                    .expect("insert poison after prepass and before atomic claim");
            }
            Ok(())
        },
    )
    .await
    .expect("process claim-time poison");

    assert!(!result.success);
    assert_eq!(result.quarantined, 1);
    assert_eq!(result.processed, 0);
    assert_eq!(result.failed, 0);
    assert_eq!(result.dead_lettered, 0);
    let db = process_db.lock().expect("lock claim-time db");
    assert_eq!(
        db.query_row(
            "SELECT status, error_message, data FROM parity_sync_queue
                 WHERE id = 'claim-time-poison'",
            [],
            |row| Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?
            )),
        )
        .expect("read claim-time quarantine"),
        (
            "failed".to_string(),
            REPAIR_RESERVED_OWNER_QUARANTINED.to_string(),
            "claim-time-private-payload".to_string(),
        )
    );
}

#[tokio::test]
#[serial_test::serial]
async fn blocked_prepass_gate_preserves_actionable_rows_byte_for_byte() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, claim_generation, status
             ) VALUES (
                 'blocked-prepass-poison', '\u{00a0}repair_attachments\u{00a0}',
                 'blocked-prepass-private-record', 'UPDATE',
                 'blocked-prepass-private-payload', 'blocked-prepass-org',
                 '2000-01-01T00:00:00Z', 3, 1000, 100,
                 '\u{00a0}repairs\u{00a0}', 'manual', 1, 4, 'processing'
             )",
        [],
    )
    .expect("seed prepass-actionable semantic poison");
    let before = full_queue_row_fingerprint(&conn, "blocked-prepass-poison");
    let process_db = std::sync::Mutex::new(conn);

    let result =
        process_queue_with_claim_gate(&process_db, "http://127.0.0.1:9", "unused-api-key", || {
            Err::<(), _>(ParityClaimGateBlock::ResetPending)
        })
        .await
        .expect("return bounded prepass block");

    assert!(!result.success);
    assert_eq!(result.batch_block, Some(ParityClaimGateBlock::ResetPending));
    assert_eq!(result.quarantined, 0);
    assert_eq!(result.processed, 0);
    assert_eq!(result.failed, 0);
    assert_eq!(result.conflicts, 0);
    assert_eq!(
        full_queue_row_fingerprint(
            &process_db.lock().expect("lock blocked prepass db"),
            "blocked-prepass-poison",
        ),
        before,
        "a denied lifecycle gate must precede quarantine/recovery/requeue mutations"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn renderer_claim_gate_blocks_before_generic_recovery_prepass() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, last_attempt, retry_delay_ms, priority,
                 module_type, conflict_strategy, version, claim_generation, status
             ) VALUES (
                 'renderer-blocked-prepass', 'customers',
                 'renderer-blocked-private-record', 'UPDATE',
                 'renderer-blocked-private-payload', 'renderer-blocked-org',
                 '2000-01-01T00:00:00Z', 2, '2000-01-01T00:00:00Z', 1000, 100,
                 'customers', 'manual', 1, 8, 'processing'
             )",
        [],
    )
    .expect("seed renderer stale-processing row");
    let before = full_queue_row_fingerprint(&conn, "renderer-blocked-prepass");
    let process_db = std::sync::Mutex::new(conn);

    let result = process_queue_renderer_safe_with_claim_gate(
        &process_db,
        "http://127.0.0.1:9",
        "unused-api-key",
        || Err::<(), _>(ParityClaimGateBlock::RebindPending),
    )
    .await
    .expect("return bounded renderer prepass block");

    assert_eq!(
        result.batch_block,
        Some(ParityClaimGateBlock::RebindPending)
    );
    assert!(!result.success);
    assert_eq!(
        full_queue_row_fingerprint(
            &process_db.lock().expect("lock renderer blocked db"),
            "renderer-blocked-prepass",
        ),
        before,
        "renderer lifecycle block must precede stale-processing recovery"
    );
}

#[test]
fn renderer_semantic_owner_boundary_excludes_unicode_financial_and_audit_variants() {
    let conn = test_connection();
    let variants = [
        ("exact", "repair_settlement", "orders"),
        ("uppercase", "REPAIR_SETTLEMENT", "ORDERS"),
        ("ascii-space", " repair_settlement ", " orders "),
        ("tab", "\trepair_settlement\t", "\torders\t"),
        (
            "nbsp",
            "\u{00a0}repair_settlement\u{00a0}",
            "\u{00a0}orders\u{00a0}",
        ),
        (
            "em-space",
            "\u{2003}repair_settlement\u{2003}",
            "\u{2003}orders\u{2003}",
        ),
    ];

    for (index, (label, order_context, queue_table)) in variants.into_iter().enumerate() {
        let order_id = format!("semantic-owner-order-{index}");
        let remote_id = format!("semantic-owner-remote-{index}");
        conn.execute(
            "INSERT INTO orders (
                     id, supabase_id, items, total_amount, status, sync_status,
                     order_context, created_at, updated_at
                 ) VALUES (?1, ?2, '[]', 9.50, 'ready', 'synced', ?3,
                           datetime('now'), datetime('now'))",
            params![order_id, remote_id, order_context],
        )
        .expect("seed semantic repair settlement order");

        conn.execute(
            "INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, retry_delay_ms, priority, module_type,
                     conflict_strategy, version, claim_generation, status
                 ) VALUES (?1, ?2, ?3, 'UPDATE', ?4, 'semantic-owner-org',
                           '2026-08-26T07:00:00Z', 0, 1000, 100, 'orders',
                           'manual', 1, 0, 'pending')",
            params![
                format!("semantic-owner-queue-{index}"),
                queue_table,
                remote_id,
                format!("private-queue-payload-{label}")
            ],
        )
        .expect("seed semantic repair settlement queue row");

        log_conflict(
            &conn,
            "UPDATE",
            &format!("semantic-owner-remote-{index}"),
            queue_table,
            1,
            2,
            &format!("private-audit-payload-{label}"),
            "manual",
            true,
            false,
        )
        .expect("seed semantic repair settlement audit row");
    }

    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, claim_generation, status
             ) VALUES (
                 'semantic-owner-generic-control', '\u{2003}customers\u{2003}',
                 'generic-control', 'UPDATE', '{\"safe\":true}',
                 'semantic-owner-org', '2026-08-26T07:00:01Z', 0, 1000, 1,
                 'customers', 'manual', 1, 0, 'pending'
             )",
        [],
    )
    .expect("seed unrelated generic control");
    log_conflict(
        &conn,
        "UPDATE",
        "generic-control",
        "\u{2003}customers\u{2003}",
        1,
        2,
        "safe generic audit payload",
        "manual",
        false,
        false,
    )
    .expect("seed unrelated generic audit control");

    assert_eq!(
        renderer_get_length(&conn).expect("renderer-safe length"),
        1,
        "only the unrelated generic control may count on the renderer surface"
    );
    assert_eq!(
        renderer_peek(&conn)
            .expect("renderer-safe peek")
            .map(|item| item.id),
        Some("semantic-owner-generic-control".to_string())
    );
    let listed = renderer_list_actionable_items(
        &conn,
        &QueueListQuery {
            module_type: None,
            limit: Some(50),
        },
    )
    .expect("renderer-safe list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, "semantic-owner-generic-control");

    let audit =
        renderer_list_conflict_audit_entries(&conn, 50).expect("renderer-safe conflict audit");
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].entity_id, "generic-control");
    assert_eq!(audit[0].discarded_payload, "safe generic audit payload");
    assert!(
        !format!("{audit:?}").contains("private-audit-payload"),
        "renderer audit surface exposed a repair-settlement payload"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn renderer_owner_matrix_fences_every_unicode_axis_and_financial_family() {
    let conn = test_connection();
    let families = [
        "orders",
        "payments",
        "order_payments",
        "payment_adjustments",
    ];
    let mut protected_queue_ids = Vec::new();
    let mut direct_queue_ids = Vec::new();
    let mut financial_queue_ids = Vec::new();

    for family in families {
        for (index, (label, context_variant)) in semantic_matrix_variants("repair_settlement")
            .into_iter()
            .enumerate()
        {
            let prefix = format!("semantic-matrix-context-{family}-{label}-{index}");
            let graph = seed_semantic_matrix_graph(&conn, &prefix, &context_variant);
            let record_id = semantic_matrix_record_id(family, &graph);
            let queue_id = format!("{prefix}-queue");
            seed_semantic_matrix_queue_row(&conn, &queue_id, family, record_id);
            log_conflict(
                &conn,
                "INSERT",
                record_id,
                family,
                1,
                2,
                &format!("semantic-matrix-private-audit-context-{family}-{label}"),
                "manual",
                true,
                false,
            )
            .expect("seed context-axis audit row");
            protected_queue_ids.push(queue_id.clone());
            financial_queue_ids.push(queue_id);
        }

        for (index, (label, family_variant)) in
            semantic_matrix_variants(family).into_iter().enumerate()
        {
            let prefix = format!("semantic-matrix-shape-{family}-{label}-{index}");
            let graph = seed_semantic_matrix_graph(&conn, &prefix, "repair_settlement");
            let record_id = semantic_matrix_record_id(family, &graph);
            let queue_id = format!("{prefix}-queue");
            seed_semantic_matrix_queue_row(&conn, &queue_id, &family_variant, record_id);
            log_conflict(
                &conn,
                "INSERT",
                record_id,
                &family_variant,
                1,
                2,
                &format!("semantic-matrix-private-audit-shape-{family}-{label}"),
                "manual",
                true,
                false,
            )
            .expect("seed entity-type-axis audit row");
            protected_queue_ids.push(queue_id.clone());
            financial_queue_ids.push(queue_id);
        }
    }

    for direct_family in ["repairs", "repair_attachments"] {
        for (index, (label, table_variant)) in semantic_matrix_variants(direct_family)
            .into_iter()
            .enumerate()
        {
            let queue_id = format!("semantic-matrix-direct-{direct_family}-{label}-{index}-queue");
            let record_id =
                format!("semantic-matrix-direct-{direct_family}-{label}-{index}-record");
            seed_semantic_matrix_queue_row(&conn, &queue_id, &table_variant, &record_id);
            log_conflict(
                &conn,
                "INSERT",
                &record_id,
                &table_variant,
                1,
                2,
                &format!("semantic-matrix-private-audit-direct-{direct_family}-{label}"),
                "manual",
                false,
                false,
            )
            .expect("seed direct semantic audit row");
            protected_queue_ids.push(queue_id.clone());
            direct_queue_ids.push(queue_id);
        }
    }

    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, claim_generation, status
             ) VALUES (
                 'semantic-matrix-generic-control', '\u{2003}customers\u{2003}',
                 'semantic-matrix-generic-control-record', 'UPDATE',
                 '{\"safe\":true}', 'semantic-matrix-org',
                 '2026-08-26T07:00:01Z', 0, 1000, 1, 'customers',
                 'manual', 1, 0, 'pending'
             )",
        [],
    )
    .expect("seed semantic matrix generic control");
    log_conflict(
        &conn,
        "UPDATE",
        "semantic-matrix-generic-control-record",
        "\u{2003}customers\u{2003}",
        1,
        2,
        "safe semantic matrix generic audit",
        "manual",
        false,
        false,
    )
    .expect("seed semantic matrix generic audit control");

    let queue_fingerprints = |connection: &Connection| {
        protected_queue_ids
            .iter()
            .map(|item_id| full_queue_row_fingerprint(connection, item_id))
            .collect::<Vec<_>>()
    };
    let local_before = (
        full_table_rows_fingerprint(&conn, "orders", "semantic-matrix-"),
        full_table_rows_fingerprint(&conn, "order_payments", "semantic-matrix-"),
        full_table_rows_fingerprint(&conn, "payment_adjustments", "semantic-matrix-"),
    );
    let audit_before = full_table_rows_fingerprint(&conn, "conflict_audit_log", "");

    for item_id in &protected_queue_ids {
        conn.execute(
            "UPDATE parity_sync_queue
                    SET status = 'processing',
                        last_attempt = '2000-01-01T00:00:00Z'
                  WHERE id = ?1",
            [item_id],
        )
        .expect("make semantic matrix row recovery-actionable");
    }
    let recovery_before = queue_fingerprints(&conn);
    assert_eq!(
        recover_stale_processing_items_renderer_safe(&conn)
            .expect("run renderer-safe recovery matrix"),
        0
    );
    assert_eq!(queue_fingerprints(&conn), recovery_before);

    for item_id in &protected_queue_ids {
        conn.execute(
            "UPDATE parity_sync_queue
                    SET status = 'pending', last_attempt = NULL,
                        next_retry_at = NULL
                  WHERE id = ?1",
            [item_id],
        )
        .expect("make semantic matrix row renderer-actionable");
    }
    let read_before = queue_fingerprints(&conn);
    assert_eq!(renderer_get_length(&conn).expect("matrix length"), 1);
    let status = renderer_get_status(&conn).expect("matrix status");
    assert_eq!(
        (
            status.total,
            status.pending,
            status.in_progress,
            status.failed,
            status.conflicts,
        ),
        (1, 1, 0, 0, 0)
    );
    assert_eq!(
        renderer_peek(&conn)
            .expect("matrix peek")
            .map(|item| item.id),
        Some("semantic-matrix-generic-control".to_string())
    );
    let actionable = renderer_list_actionable_items(
        &conn,
        &QueueListQuery {
            module_type: None,
            limit: Some(500),
        },
    )
    .expect("matrix actionable list");
    assert_eq!(actionable.len(), 1);
    assert_eq!(actionable[0].id, "semantic-matrix-generic-control");
    let renderer_audit =
        renderer_list_conflict_audit_entries(&conn, 500).expect("matrix audit list");
    assert_eq!(renderer_audit.len(), 1);
    assert_eq!(
        renderer_audit[0].entity_id,
        "semantic-matrix-generic-control-record"
    );
    assert_eq!(
        renderer_audit[0].discarded_payload,
        "safe semantic matrix generic audit"
    );
    assert!(!format!("{renderer_audit:?}").contains("semantic-matrix-private-audit"));
    let claimed_control = renderer_dequeue(&conn)
        .expect("matrix dequeue")
        .expect("generic control must remain claimable");
    assert_eq!(claimed_control.id, "semantic-matrix-generic-control");
    mark_success(&conn, &claimed_control.id, claimed_control.claim_generation)
        .expect("remove claimed generic control");
    assert_eq!(queue_fingerprints(&conn), read_before);

    for item_id in &protected_queue_ids {
        conn.execute(
            "UPDATE parity_sync_queue
                    SET status = 'failed', attempts = 3,
                        error_message = 'semantic matrix private error',
                        last_attempt = '2000-01-01T00:00:00Z'
                  WHERE id = ?1",
            [item_id],
        )
        .expect("make semantic matrix row retry-actionable");
    }
    let mutation_before = queue_fingerprints(&conn);
    for item_id in &direct_queue_ids {
        assert_eq!(
            renderer_retry_item(&conn, item_id).expect_err("direct owner retry must route"),
            "REPAIR_TYPED_CONFLICT_REQUIRED"
        );
    }
    for item_id in &financial_queue_ids {
        assert_eq!(
            renderer_retry_item(&conn, item_id).expect_err("repair financial retry must route"),
            "REPAIR_SETTLEMENT_ROUTE_REQUIRED"
        );
    }
    assert_eq!(
        renderer_retry_items_by_module(&conn, "semantic-matrix")
            .expect("matrix module retry")
            .retried,
        0
    );
    renderer_clear(&conn).expect("matrix renderer clear");
    assert_eq!(queue_fingerprints(&conn), mutation_before);

    let process_db = std::sync::Mutex::new(conn);
    let result = process_queue_renderer_safe(&process_db, "http://127.0.0.1:9", "unused-api-key")
        .await
        .expect("matrix renderer-safe no-HTTP pass");
    assert!(result.success);
    assert_eq!(result.processed, 0);
    assert_eq!(result.failed, 0);
    assert_eq!(result.conflicts, 0);
    assert_eq!(result.quarantined, 0);
    let conn = process_db.lock().expect("lock semantic matrix db");
    assert_eq!(queue_fingerprints(&conn), mutation_before);
    assert_eq!(
        (
            full_table_rows_fingerprint(&conn, "orders", "semantic-matrix-"),
            full_table_rows_fingerprint(&conn, "order_payments", "semantic-matrix-"),
            full_table_rows_fingerprint(&conn, "payment_adjustments", "semantic-matrix-"),
        ),
        local_before,
        "renderer operations mutated a linked repair financial row"
    );
    assert_eq!(
        full_table_rows_fingerprint(&conn, "conflict_audit_log", ""),
        audit_before,
        "renderer operations mutated semantic repair audit history"
    );
}

fn seed_timestamp_format_backoff_rows(conn: &Connection, prefix: &str) -> String {
    seed_terminal_context(conn);
    seed_shared_scope(conn);
    crate::db::set_setting(conn, "terminal", "group_organization_id", "backoff-org").unwrap();
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, next_retry_at, retry_delay_ms, priority,
                 module_type, conflict_strategy, version, claim_generation, status
             ) VALUES (
                 ?1, 'customers', ?2, 'UPDATE', '{\"due\":true}', 'backoff-org',
                 '2026-08-26T07:00:01Z', 1, datetime('now', '-1 minute'), 1000,
                 1, 'customers', 'manual', 1, 0, 'pending'
             ), (
                 ?3, 'customers', ?4, 'UPDATE', '{\"privateFuture\":true}',
                 'backoff-org', '2026-08-26T07:00:00Z', 1,
                 strftime('%Y-%m-%d 24:00:00-14:00', 'now'), 1000,
                 100, 'customers', 'manual', 1, 0, 'pending'
             )",
        params![
            format!("{prefix}-due"),
            format!("{prefix}-due-record"),
            format!("{prefix}-future"),
            format!("{prefix}-future-record")
        ],
    )
    .expect("seed timestamp-format backoff rows");
    for id in [format!("{prefix}-due"), format!("{prefix}-future")] {
        crate::group_scope::record_queue_scope(conn, &id, "customers", "backoff-org").unwrap();
    }
    assert!(
        conn.query_row(
            "SELECT julianday(next_retry_at) > julianday('now')
                 FROM parity_sync_queue WHERE id = ?1",
            [format!("{prefix}-future")],
            |row| row.get::<_, bool>(0),
        )
        .expect("prove SQLite-format row is in the future"),
        "test fixture must be chronologically future even though it sorts before RFC3339 now"
    );
    format!("{prefix}-future")
}

#[tokio::test]
#[serial_test::serial]
async fn queue_backoff_uses_timestamp_value_not_lexical_format_on_every_path() {
    let internal_peek = test_connection();
    let future_id = seed_timestamp_format_backoff_rows(&internal_peek, "internal-peek");
    let future_before = full_queue_row_fingerprint(&internal_peek, &future_id);
    assert_eq!(
        peek(&internal_peek)
            .expect("internal peek")
            .expect("due internal item")
            .id,
        "internal-peek-due"
    );
    assert_eq!(
        full_queue_row_fingerprint(&internal_peek, &future_id),
        future_before
    );

    let renderer_peek_conn = test_connection();
    let future_id = seed_timestamp_format_backoff_rows(&renderer_peek_conn, "renderer-peek");
    let future_before = full_queue_row_fingerprint(&renderer_peek_conn, &future_id);
    assert_eq!(
        renderer_peek(&renderer_peek_conn)
            .expect("renderer peek")
            .expect("due renderer item")
            .id,
        "renderer-peek-due"
    );
    assert_eq!(
        full_queue_row_fingerprint(&renderer_peek_conn, &future_id),
        future_before
    );

    let internal_dequeue = test_connection();
    let future_id = seed_timestamp_format_backoff_rows(&internal_dequeue, "internal-dequeue");
    let future_before = full_queue_row_fingerprint(&internal_dequeue, &future_id);
    assert_eq!(
        dequeue(&internal_dequeue)
            .expect("internal dequeue")
            .expect("due internal claim")
            .id,
        "internal-dequeue-due"
    );
    assert_eq!(
        full_queue_row_fingerprint(&internal_dequeue, &future_id),
        future_before
    );

    let renderer_dequeue_conn = test_connection();
    let future_id = seed_timestamp_format_backoff_rows(&renderer_dequeue_conn, "renderer-dequeue");
    let future_before = full_queue_row_fingerprint(&renderer_dequeue_conn, &future_id);
    assert_eq!(
        renderer_dequeue(&renderer_dequeue_conn)
            .expect("renderer dequeue")
            .expect("due renderer claim")
            .id,
        "renderer-dequeue-due"
    );
    assert_eq!(
        full_queue_row_fingerprint(&renderer_dequeue_conn, &future_id),
        future_before
    );

    let process_conn = test_connection();
    let future_id = seed_timestamp_format_backoff_rows(&process_conn, "process");
    let future_before = full_queue_row_fingerprint(&process_conn, &future_id);
    let process_conn = std::sync::Arc::new(std::sync::Mutex::new(process_conn));
    let (base_url, observed, release, server) = spawn_blocked_first_response_server(
        MockResponse::json(200, r#"{"success":true,"data":{}}"#),
    )
    .await;
    let process_task = {
        let process_conn = process_conn.clone();
        tokio::spawn(async move { process_queue(&process_conn, &base_url, "api-key").await })
    };
    observed.await.expect("observe first due request");
    release.send(()).expect("release due response");
    let result = process_task
        .await
        .expect("join backoff processor")
        .expect("process due row");
    let requests = server.await.expect("join backoff server");
    assert_eq!(
        requests.len(),
        1,
        "future row must not be sent in this batch"
    );
    assert!(requests[0].request_line.contains("process-due-record"));
    assert_eq!(result.processed, 1);
    assert_eq!(result.failed, 0);
    assert_eq!(result.conflicts, 0);
    assert_eq!(
        full_queue_row_fingerprint(
            &process_conn.lock().expect("lock backoff process db"),
            &future_id
        ),
        future_before,
        "chronologically future row must stay byte-for-byte unchanged"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn stale_409_response_cannot_follow_up_a_semantically_reowned_claim() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let queue_id = enqueue_test_item(
        &conn,
        "customers",
        "UPDATE",
        "stale-409-customer",
        json!({
            "name": "private-stale-409-payload",
            "version": 1
        }),
    );
    let conn = std::sync::Arc::new(std::sync::Mutex::new(conn));
    let (base_url, observed, release, server) =
        spawn_blocked_first_response_server(MockResponse::json(
            409,
            r#"{"success":false,"error":"version conflict","private":"response-409-sentinel"}"#,
        ))
        .await;
    let process_task = {
        let conn = conn.clone();
        tokio::spawn(async move { process_queue(&conn, &base_url, "api-key").await })
    };

    observed.await.expect("observe blocked 409 request");
    let quarantined_fingerprint = {
        let db = conn.lock().expect("lock blocked 409 db");
        db.execute(
            "UPDATE parity_sync_queue
                 SET module_type = ?2
                 WHERE id = ?1 AND status = 'processing'",
            params![queue_id.as_str(), "\u{2003}repairs\u{2003}"],
        )
        .expect("semantically re-own blocked 409 row");
        assert_eq!(
            quarantine_reserved_repair_lookalikes(&db).expect("quarantine blocked 409 owner"),
            1
        );
        full_queue_row_fingerprint(&db, &queue_id).expect("fingerprint quarantined 409 row")
    };
    release.send(()).expect("release blocked 409 response");
    let result = process_task
        .await
        .expect("join blocked 409 processor")
        .expect("process blocked 409 response");
    let requests = server.await.expect("join blocked 409 server");

    assert_eq!(requests.len(), 1, "stale claim must not issue conflict GET");
    assert_eq!(
        (result.processed, result.failed, result.conflicts),
        (0, 0, 0)
    );
    assert!(
        result.errors.is_empty(),
        "stale claim produced a public error"
    );
    let db = conn.lock().expect("lock final 409 db");
    assert_eq!(
        full_queue_row_fingerprint(&db, &queue_id),
        Some(quarantined_fingerprint),
        "stale response changed the quarantined row"
    );
    assert_eq!(
        db.query_row(
            "SELECT COUNT(*) FROM conflict_audit_log
                 WHERE entity_id = 'stale-409-customer'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .expect("count stale 409 audit rows"),
        0,
        "stale claimant copied private payload into conflict audit"
    );
    let exposed = format!("{result:?}");
    assert!(!exposed.contains("private-stale-409-payload"));
    assert!(!exposed.contains("response-409-sentinel"));
}

#[tokio::test]
#[serial_test::serial]
async fn stale_payment_422_cannot_adopt_quarantine_generation_or_mutate_payment() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    conn.execute_batch(
        "INSERT INTO orders (
                 id, supabase_id, items, total_amount, total_amount_cents, status, payment_status,
                 payment_transaction_id, sync_status, created_at, updated_at
             ) VALUES (
                 'stale-422-order', 'remote-stale-422-order', '[]', 4.79, 479, 'completed', 'paid',
                 'stale-422-valid', 'synced', datetime('now'), datetime('now')
             );
             INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, currency, status,
                 remote_payment_id, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 'stale-422-valid', 'stale-422-order', 'cash', 4.79, 479, 'EUR',
                 'completed', 'remote-stale-422-valid', 'synced', 'applied',
                 datetime('now'), datetime('now')
             ), (
                 'stale-422-payment', 'stale-422-order', 'cash', 0.55, 55, 'EUR',
                 'completed', NULL, 'pending', 'pending', datetime('now'), datetime('now')
             );",
    )
    .expect("seed stale payment conflict graph");
    let queue_id = enqueue(
        &conn,
        &EnqueueInput {
            table_name: "payments".to_string(),
            record_id: "stale-422-payment".to_string(),
            operation: "INSERT".to_string(),
            data: json!({
                "paymentId": "stale-422-payment",
                "orderId": "stale-422-order",
                "amount": 0.55,
                "private": "payment-422-payload-sentinel"
            })
            .to_string(),
            organization_id: "stale-422-org".to_string(),
            priority: Some(100),
            module_type: Some("payment".to_string()),
            conflict_strategy: Some("server-wins".to_string()),
            version: Some(1),
        },
    )
    .expect("enqueue stale payment conflict");
    let conn = std::sync::Arc::new(std::sync::Mutex::new(conn));
    let (base_url, observed, release, server) = spawn_blocked_first_response_server(
            MockResponse::json(
                422,
                r#"{"success":false,"error":"Payment exceeds order total","details":"Order total: 4.79, tip: 0, existing completed: 4.79, payment: 0.55","private":"response-422-sentinel"}"#,
            ),
        )
        .await;
    let process_task = {
        let conn = conn.clone();
        tokio::spawn(async move { process_queue(&conn, &base_url, "api-key").await })
    };

    match tokio::time::timeout(Duration::from_secs(5), observed).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) => panic!("blocked payment server closed before observing request"),
        Err(_) if process_task.is_finished() => {
            let outcome = process_task.await;
            panic!("payment processor finished before reaching HTTP: {outcome:?}");
        }
        Err(_) => {
            process_task.abort();
            panic!("payment processor did not reach HTTP within five seconds");
        }
    }
    let (queue_fingerprint, payment_fingerprint) = {
        let db = conn.lock().expect("lock blocked payment db");
        db.execute(
            "UPDATE parity_sync_queue SET module_type = ?2
                 WHERE id = ?1 AND status = 'processing'",
            params![queue_id.as_str(), "\u{2003}repairs\u{2003}"],
        )
        .expect("semantically re-own blocked payment row");
        assert_eq!(
            quarantine_reserved_repair_lookalikes(&db).expect("quarantine blocked payment owner"),
            1
        );
        (
            full_queue_row_fingerprint(&db, &queue_id)
                .expect("fingerprint quarantined payment row"),
            full_order_payment_row_fingerprint(&db, "stale-422-payment")
                .expect("fingerprint payment at response boundary"),
        )
    };
    release.send(()).expect("release blocked payment response");
    let result = process_task
        .await
        .expect("join blocked payment processor")
        .expect("process blocked payment response");
    let requests = server.await.expect("join blocked payment server");

    assert_eq!(requests.len(), 1);
    assert_eq!(
        (result.processed, result.failed, result.conflicts),
        (0, 0, 0)
    );
    assert!(result.errors.is_empty());
    let db = conn.lock().expect("lock final payment db");
    assert_eq!(
        full_queue_row_fingerprint(&db, &queue_id),
        Some(queue_fingerprint),
        "stale payment response adopted the quarantine generation"
    );
    assert_eq!(
        full_order_payment_row_fingerprint(&db, "stale-422-payment"),
        Some(payment_fingerprint),
        "stale payment response mutated the canonical local payment"
    );
    let exposed = format!("{result:?}");
    assert!(!exposed.contains("payment-422-payload-sentinel"));
    assert!(!exposed.contains("response-422-sentinel"));
}

#[tokio::test]
#[serial_test::serial]
async fn stale_order_500_cannot_issue_legacy_fallback_after_semantic_reownership() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    conn.execute(
        "INSERT INTO orders (
                 id, supabase_id, items, total_amount, total_amount_cents, status,
                 payment_status, sync_status, created_at, updated_at
             ) VALUES (
                 'stale-500-order', 'stale-500-order-remote', '[]', 29.4, 2940,
                 'pending', 'paid', 'pending', datetime('now'), datetime('now')
             )",
        [],
    )
    .expect("seed stale fallback order");
    let queue_id = enqueue(
        &conn,
        &EnqueueInput {
            table_name: "orders".to_string(),
            record_id: "stale-500-order".to_string(),
            operation: "UPDATE".to_string(),
            data: json!({
                "orderId": "stale-500-order",
                "status": "pending",
                "paymentStatus": "paid",
                "totalAmount": 29.4,
                "items": [{
                    "menu_item_id": TEST_MENU_ITEM_ID,
                    "name": "private-fallback-item-sentinel",
                    "quantity": 1,
                    "unit_price": 29.4
                }]
            })
            .to_string(),
            organization_id: "stale-500-org".to_string(),
            priority: Some(100),
            module_type: Some("orders".to_string()),
            conflict_strategy: Some("server-wins".to_string()),
            version: Some(1),
        },
    )
    .expect("enqueue stale fallback order");
    let conn = std::sync::Arc::new(std::sync::Mutex::new(conn));
    let (base_url, observed, release, server) = spawn_blocked_first_response_server(
            MockResponse::json(
                500,
                r#"{"success":false,"error":"Failed to update order","private":"response-500-sentinel"}"#,
            ),
        )
        .await;
    let process_task = {
        let conn = conn.clone();
        tokio::spawn(async move { process_queue(&conn, &base_url, "api-key").await })
    };

    observed
        .await
        .expect("observe blocked legacy order request");
    let quarantined_fingerprint = {
        let db = conn.lock().expect("lock blocked legacy order db");
        db.execute(
            "UPDATE parity_sync_queue SET module_type = ?2
                 WHERE id = ?1 AND status = 'processing'",
            params![queue_id.as_str(), "\u{2003}repairs\u{2003}"],
        )
        .expect("semantically re-own blocked legacy order row");
        assert_eq!(
            quarantine_reserved_repair_lookalikes(&db)
                .expect("quarantine blocked legacy order owner"),
            1
        );
        full_queue_row_fingerprint(&db, &queue_id)
            .expect("fingerprint quarantined legacy order row")
    };
    release
        .send(())
        .expect("release blocked legacy order response");
    let result = process_task
        .await
        .expect("join blocked legacy order processor")
        .expect("process blocked legacy order response");
    let requests = server.await.expect("join blocked legacy order server");

    assert_eq!(
        requests.len(),
        1,
        "stale claim issued a legacy fallback HTTP request"
    );
    assert_eq!(
        (result.processed, result.failed, result.conflicts),
        (0, 0, 0)
    );
    assert!(result.errors.is_empty());
    let db = conn.lock().expect("lock final legacy order db");
    assert_eq!(
        full_queue_row_fingerprint(&db, &queue_id),
        Some(quarantined_fingerprint)
    );
    let exposed = format!("{result:?}");
    assert!(!exposed.contains("private-fallback-item-sentinel"));
    assert!(!exposed.contains("response-500-sentinel"));
}

#[test]
fn legacy_prepasses_never_select_semantic_or_linked_repair_financial_rows() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    seed_customer_cache(
        &conn,
        "prepass-customer",
        json!({
            "id": "local-prepass-address",
            "street_address": "Private Prepass Street",
            "city": "Athens"
        }),
    );
    let seed_failed = |id: &str,
                       table_name: &str,
                       record_id: &str,
                       operation: &str,
                       module_type: &str,
                       data: &str,
                       error_message: &str| {
        conn.execute(
            "INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, last_attempt, error_message, retry_delay_ms,
                     priority, module_type, conflict_strategy, version, claim_generation, status
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 'prepass-org',
                           '2026-08-26T07:00:00Z', 10, '2026-08-26T07:01:00Z',
                           ?7, 64000, 100, ?6, 'manual', 1, 4, 'failed')",
            params![
                id,
                table_name,
                record_id,
                operation,
                data,
                module_type,
                error_message
            ],
        )
        .expect("seed protected prepass row");
    };

    let semantic_module = "\u{2003}repairs\u{2003}";
    seed_failed(
        "prepass-terminal",
        "customers",
        "prepass-terminal-record",
        "UPDATE",
        semantic_module,
        r#"{"private":"terminal-prepass-sentinel"}"#,
        "Parity sync request is missing terminal_id context",
    );
    seed_failed(
        "prepass-rate-limit",
        "customers",
        "prepass-rate-record",
        "UPDATE",
        semantic_module,
        r#"{"private":"rate-prepass-sentinel"}"#,
        "HTTP 429: rate limit exceeded",
    );
    seed_failed(
        "prepass-fiscal",
        "\u{00a0}repair_attachments\u{00a0}",
        "prepass-fiscal-record",
        "INSERT",
        "fiscal",
        r#"{"issuedAt":"2026-06-19 11:35:00","private":"fiscal-prepass-sentinel"}"#,
        r#"HTTP 400: {"error":"InvalidFiscalReceiptInput","issues":[{"path":["issuedAt"],"message":"Invalid datetime"}]}"#,
    );
    seed_failed(
        "prepass-order",
        "orders",
        "prepass-order-record",
        "UPDATE",
        semantic_module,
        r#"{"status":"pending","private":"order-prepass-sentinel"}"#,
        r#"HTTP 400: {"error":"Validation failed","details":[{"field":"payment_method","message":"Required"}]}"#,
    );
    seed_failed(
        "prepass-address",
        "customer_addresses",
        "local-prepass-address",
        "UPDATE",
        semantic_module,
        r#"{"customer_id":"prepass-customer","private":"address-prepass-sentinel"}"#,
        r#"HTTP 404: {"error":"Address not found"}"#,
    );
    seed_failed(
        "prepass-session",
        "restaurant_table_sessions",
        "local-table-session:prepass-order",
        "UPDATE",
        semantic_module,
        r#"{"private":"session-prepass-sentinel"}"#,
        r#"HTTP 500: {"error":"invalid input syntax for type uuid: \"local-table-session:prepass-order\""}"#,
    );

    conn.execute_batch(
        "INSERT INTO orders (
                 id, items, total_amount, total_amount_cents, status, payment_status,
                 payment_transaction_id, sync_status, order_context, created_at, updated_at
             ) VALUES (
                 'prepass-repair-order', '[]', 4.79, 479, 'completed', 'paid',
                 'prepass-valid-payment', 'synced',
                 '\u{2003}repair_settlement\u{2003}', datetime('now'), datetime('now')
             );
             INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, currency, status,
                 remote_payment_id, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 'prepass-valid-payment', 'prepass-repair-order', 'cash', 4.79, 479,
                 'EUR', 'completed', 'remote-prepass-valid', 'synced', 'applied',
                 datetime('now'), datetime('now')
             ), (
                 'prepass-repair-payment', 'prepass-repair-order', 'cash', 0.55, 55,
                 'EUR', 'completed', NULL, 'failed', 'failed', datetime('now'), datetime('now')
             );",
    )
    .expect("seed linked repair financial graph");
    seed_failed(
        "prepass-linked-payment",
        "payments",
        "prepass-repair-payment",
        "INSERT",
        "payment",
        r#"{"orderId":"prepass-repair-order","amount":0.55,"private":"linked-payment-prepass-sentinel"}"#,
        r#"HTTP 422: {"error":"Payment exceeds order total","details":"Order total: 4.79, tip: 0, existing completed: 4.79, payment: 0.55"}"#,
    );

    let protected_ids = [
        "prepass-terminal",
        "prepass-rate-limit",
        "prepass-fiscal",
        "prepass-order",
        "prepass-address",
        "prepass-session",
        "prepass-linked-payment",
    ];
    let before = protected_ids
        .iter()
        .map(|id| full_queue_row_fingerprint(&conn, id))
        .collect::<Vec<_>>();
    let payment_before = full_order_payment_row_fingerprint(&conn, "prepass-repair-payment");

    let _ = retry_failed_terminal_context_items_limited(&conn, 10)
        .expect("run terminal-context prepass");
    let _ = retry_failed_rate_limited_items_limited(&conn, 10).expect("run rate-limit prepass");
    let _ =
        retry_failed_invalid_fiscal_issued_at_items_limited(&conn, 10).expect("run fiscal prepass");
    let _ = retry_failed_legacy_order_insert_items_limited(&conn, 10)
        .expect("run legacy-order prepass");
    let _ = resolve_failed_payment_total_conflict_items_limited(&conn, 10)
        .expect("run payment-conflict prepass");
    let _ = retry_failed_customer_address_not_found_items_limited(&conn, 10)
        .expect("run customer-address prepass");
    let _ = retry_failed_table_session_local_placeholder_items_limited(&conn, 10)
        .expect("run table-session prepass");

    let after = protected_ids
        .iter()
        .map(|id| full_queue_row_fingerprint(&conn, id))
        .collect::<Vec<_>>();
    assert_eq!(
        after, before,
        "legacy prepasses selected or mutated a semantically protected row"
    );
    assert_eq!(
        full_order_payment_row_fingerprint(&conn, "prepass-repair-payment"),
        payment_before,
        "linked repair-settlement payment was mutated by generic recovery"
    );
}

#[test]
#[serial_test::serial]
fn real_database_restart_quarantines_unicode_poison_once_without_payload_logging() {
    let directory = crate::tests::harness::TempDir::new();
    let initial = crate::db::init(directory.path()).expect("initialize startup quarantine db");
    {
        let conn = initial
            .conn
            .lock()
            .expect("lock startup quarantine seed db");
        for (index, (status, generation)) in [
            ("pending", 0_i64),
            ("processing", 7_i64),
            ("failed", 3_i64),
            ("conflict", 4_i64),
        ]
        .into_iter()
        .enumerate()
        {
            conn.execute(
                "INSERT INTO parity_sync_queue (
                         id, table_name, record_id, operation, data, organization_id,
                         created_at, attempts, last_attempt, error_message, next_retry_at,
                         retry_delay_ms, priority, module_type, conflict_strategy, version,
                         claim_generation, status
                     ) VALUES (?1, ?2, ?3, 'UPDATE', ?4, 'startup-poison-org',
                               '2026-08-26T07:00:00Z', 5, '2026-08-26T07:01:00Z',
                               'old startup error', '2099-01-01 00:00:00', 64000, 100,
                               ?5, 'manual', 1, ?6, ?7)",
                params![
                    format!("startup-poison-{status}"),
                    if index % 2 == 0 {
                        "\u{2003}repairs\u{2003}"
                    } else {
                        "\u{00a0}repair_attachments\u{00a0}"
                    },
                    format!("startup-poison-record-{status}"),
                    format!("private-startup-payload-{status}"),
                    "\trepairs\t",
                    generation,
                    status
                ],
            )
            .expect("seed startup Unicode poison");
        }
    }
    drop(initial);

    let logs = CapturedLogWriter::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(logs.clone())
        .finish();
    let reopened =
        tracing::subscriber::with_default(subscriber, || crate::db::init(directory.path()))
            .expect("reopen through real database init");
    let first_fingerprints = {
        let conn = reopened.conn.lock().expect("lock first reopened db");
        for (status, expected_generation) in [
            ("pending", 0_i64),
            ("processing", 8_i64),
            ("failed", 3_i64),
            ("conflict", 4_i64),
        ] {
            let row = conn
                .query_row(
                    "SELECT status, claim_generation, error_message, next_retry_at, data
                         FROM parity_sync_queue WHERE id = ?1",
                    [format!("startup-poison-{status}")],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, String>(4)?,
                        ))
                    },
                )
                .expect("read startup-quarantined row");
            assert_eq!(row.0, "failed");
            assert_eq!(row.1, expected_generation);
            assert_eq!(row.2, REPAIR_RESERVED_OWNER_QUARANTINED);
            assert_eq!(row.3, None);
            assert_eq!(row.4, format!("private-startup-payload-{status}"));
        }
        let usage = capacity_usage(&conn).expect("startup capacity after quarantine");
        assert_eq!((usage.replayable, usage.conflicts), (0, 0));
        ["pending", "processing", "failed", "conflict"]
            .into_iter()
            .map(|status| full_queue_row_fingerprint(&conn, &format!("startup-poison-{status}")))
            .collect::<Vec<_>>()
    };
    let captured_logs = logs.contents();
    for status in ["pending", "processing", "failed", "conflict"] {
        assert!(
            !captured_logs.contains(&format!("private-startup-payload-{status}")),
            "startup quarantine copied a private payload into logs"
        );
    }
    drop(reopened);

    let reopened_again =
        crate::db::init(directory.path()).expect("reopen startup quarantine db again");
    let second_fingerprints = {
        let conn = reopened_again.conn.lock().expect("lock second reopened db");
        ["pending", "processing", "failed", "conflict"]
            .into_iter()
            .map(|status| full_queue_row_fingerprint(&conn, &format!("startup-poison-{status}")))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        second_fingerprints, first_fingerprints,
        "second startup must be byte-for-byte idempotent"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn batch_dead_letter_count_uses_the_live_transition_not_dequeued_attempts() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let item_id = enqueue_test_item(
        &conn,
        "customers",
        "UPDATE",
        "authoritative-dead-letter-record",
        json!({ "safe": true }),
    );
    let conn = std::sync::Arc::new(std::sync::Mutex::new(conn));
    let (base_url, observed, release, server) =
        spawn_blocked_first_response_server(MockResponse::json(500, r#"{"error":"temporary"}"#))
            .await;
    let process_task = {
        let conn = conn.clone();
        tokio::spawn(async move { process_queue(&conn, &base_url, "api-key").await })
    };
    observed.await.expect("observe dead-letter request");
    conn.lock()
        .expect("lock live attempts row")
        .execute(
            "UPDATE parity_sync_queue SET attempts = ?1 WHERE id = ?2",
            params![MAX_RETRY_ATTEMPTS - 1, item_id.as_str()],
        )
        .expect("advance live attempts after dequeue snapshot");
    release.send(()).expect("release dead-letter response");

    let result = process_task
        .await
        .expect("join authoritative dead-letter processor")
        .expect("process authoritative dead-letter row");
    assert_eq!(server.await.expect("join dead-letter server").len(), 1);
    assert_eq!(result.failed, 1);
    assert_eq!(result.dead_lettered, 1);
    assert!(result.monetary_dead_letters.is_empty());
    assert!(!result.success);
    assert_eq!(
        conn.lock()
            .expect("lock terminal dead-letter row")
            .query_row(
                "SELECT status, attempts FROM parity_sync_queue WHERE id = ?1",
                [item_id.as_str()],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .expect("read terminal dead-letter row"),
        ("failed".to_string(), MAX_RETRY_ATTEMPTS)
    );
}

#[test]
fn monetary_dead_letter_notice_is_bounded_and_emitted_only_on_transition() {
    let conn = test_connection();
    conn.execute(
        "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, claim_generation, status
             ) VALUES (
                 'bounded-dead-letter', 'payments', 'private-payment-record-id',
                 'INSERT', '{\"phone\":\"+301234567890\",\"private\":true}',
                 'bounded-dead-letter-org', '2026-08-26T07:00:00Z', ?1, 1000,
                 100, 'payment', 'server-wins', 1, 7, 'processing'
             )",
        [MAX_RETRY_ATTEMPTS - 1],
    )
    .expect("seed bounded dead-letter row");

    let first = mark_failure(
        &conn,
        "bounded-dead-letter",
        "HTTP 500: private-provider-response +301234567890",
        7,
    )
    .expect("transition monetary dead-letter");
    assert!(first.applied);
    assert!(first.transitioned_to_dead_letter);
    let serialized = serde_json::to_value(
        first
            .monetary_notice
            .expect("new monetary terminal transition emits one notice"),
    )
    .expect("serialize bounded notice");
    assert_eq!(serialized, json!({ "category": "payment" }));
    let exposed = serialized.to_string();
    assert!(!exposed.contains("private-payment-record-id"));
    assert!(!exposed.contains("private-provider-response"));
    assert!(!exposed.contains("+301234567890"));

    let repeated = mark_failure(
        &conn,
        "bounded-dead-letter",
        "HTTP 500: second private response",
        7,
    )
    .expect("repeat dead-letter acknowledgement");
    assert!(!repeated.applied);
    assert!(!repeated.transitioned_to_dead_letter);
    assert!(repeated.monetary_notice.is_none());
}

#[test]
fn telemetry_module_category_never_echoes_queue_controlled_text() {
    let mut item = queue_item(
        "customers",
        "UPDATE",
        "telemetry-private-record",
        json!({ "safe": true }),
    );
    item.module_type = "private-module-sentinel/+301234567890".to_string();
    let mut telemetry = SyncTelemetryBuilder::new(Utc::now().to_rfc3339(), 1);
    telemetry.record_success(&item);

    let categories = telemetry
        .outcomes
        .keys()
        .map(|(module, _, _)| module.as_str())
        .collect::<Vec<_>>();
    assert_eq!(categories, vec!["other"]);
    assert!(!format!("{:?}", telemetry.outcomes).contains("private-module-sentinel"));
    assert!(!format!("{:?}", telemetry.outcomes).contains("+301234567890"));
}

#[tokio::test]
#[serial_test::serial]
async fn terminal_auth_result_is_bounded_and_stops_before_the_second_generic_row() {
    let conn = test_connection();
    seed_terminal_context(&conn);
    let first_id = enqueue_test_item(
        &conn,
        "customers",
        "UPDATE",
        "terminal-auth-first",
        json!({ "private": "terminal-auth-request-sentinel" }),
    );
    let second_id = enqueue_test_item(
        &conn,
        "customers",
        "UPDATE",
        "terminal-auth-second",
        json!({ "safe": true }),
    );
    conn.execute(
        "UPDATE parity_sync_queue SET priority = 100 WHERE id = ?1",
        [first_id.as_str()],
    )
    .expect("prioritize first terminal-auth row");
    let second_before = full_queue_row_fingerprint(&conn, &second_id);
    let conn = std::sync::Arc::new(std::sync::Mutex::new(conn));
    let (base_url, observed, release, server) = spawn_blocked_first_response_server(
            MockResponse::json(
                401,
                r#"{"success":false,"code":"terminal_inactive","terminalActive":false,"private":"terminal-auth-response-sentinel"}"#,
            ),
        )
        .await;
    let process_task = {
        let conn = conn.clone();
        tokio::spawn(async move { process_queue(&conn, &base_url, "api-key").await })
    };
    observed.await.expect("observe terminal auth request");
    release.send(()).expect("release terminal auth response");
    let result = process_task
        .await
        .expect("join terminal auth processor")
        .expect("return bounded terminal auth result");
    let requests = server.await.expect("join terminal auth server");
    assert_eq!(requests.len(), 1, "terminal auth must stop the batch");
    assert_eq!(
        full_queue_row_fingerprint(&conn.lock().expect("lock terminal auth db"), &second_id),
        second_before,
        "second row changed after terminal-auth stop"
    );

    let serialized = serde_json::to_value(&result).expect("serialize terminal auth result");
    assert_eq!(
        serialized.pointer("/authOutcome/kind"),
        Some(&json!("hard_terminal_auth"))
    );
    assert_eq!(
        serialized.pointer("/authOutcome/code"),
        Some(&json!("terminal_inactive"))
    );
    assert_eq!(
        serialized.pointer("/authOutcome/terminalActive"),
        Some(&json!(false))
    );
    assert_eq!(serialized.get("batchBlock"), Some(&Value::Null));
    let exposed = serialized.to_string();
    assert!(!exposed.contains("terminal-auth-request-sentinel"));
    assert!(!exposed.contains("terminal-auth-response-sentinel"));
}

#[test]
fn aggregate_queue_status_exposes_only_safe_complete_counts() {
    let conn = test_connection();
    for (id, status, attempts, error) in [
        ("status-pending", "pending", 0_i64, None),
        ("status-processing", "processing", 1_i64, None),
        (
            "status-failed",
            "failed",
            2_i64,
            Some("private ordinary failure"),
        ),
        (
            "status-quarantined",
            "failed",
            0_i64,
            Some(REPAIR_RESERVED_OWNER_QUARANTINED),
        ),
        (
            "status-dead-letter",
            "failed",
            MAX_RETRY_ATTEMPTS,
            Some("private terminal provider body"),
        ),
        (
            "status-conflict",
            "conflict",
            1_i64,
            Some("private conflict body"),
        ),
    ] {
        conn.execute(
            "INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, error_message, retry_delay_ms, priority,
                     module_type, conflict_strategy, version, claim_generation, status
                 ) VALUES (?1, 'customers', ?1, 'UPDATE', '{\"safe\":true}', 'safe-status-org',
                           '2026-08-26T07:00:00Z', ?3, ?4, 1000, 1,
                           'customers', 'manual', 1, 0, ?2)",
            params![id, status, attempts, error],
        )
        .expect("seed aggregate queue status row");
    }

    let serialized = serde_json::to_value(get_status(&conn).expect("read safe queue status"))
        .expect("serialize safe queue status");
    assert_eq!(serialized.get("total"), Some(&json!(6)));
    assert_eq!(serialized.get("pending"), Some(&json!(1)));
    assert_eq!(serialized.get("inProgress"), Some(&json!(1)));
    assert_eq!(serialized.get("failed"), Some(&json!(3)));
    assert_eq!(serialized.get("conflicts"), Some(&json!(1)));
    assert_eq!(serialized.get("quarantined"), Some(&json!(1)));
    assert_eq!(serialized.get("deadLettered"), Some(&json!(1)));
    let exposed = serialized.to_string();
    assert!(!exposed.contains("private"));
    assert!(!exposed.contains("status-dead-letter"));
}

#[test]
fn queue_status_oldest_age_accepts_rfc3339_and_sqlite_datetime_formats() {
    let age_source = Utc::now() - ChronoDuration::minutes(2);
    for (label, created_at) in [
        ("rfc3339", age_source.to_rfc3339()),
        ("sqlite", age_source.format("%Y-%m-%d %H:%M:%S").to_string()),
    ] {
        let conn = test_connection();
        conn.execute(
            "INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, retry_delay_ms, priority, module_type,
                     conflict_strategy, version, claim_generation, status
                 ) VALUES (?1, 'customers', ?2, 'UPDATE', '{\"safe\":true}',
                           'status-age-org', ?3, 0, 1000, 1, 'customers',
                           'manual', 1, 0, 'pending')",
            params![
                format!("status-age-{label}"),
                format!("status-age-record-{label}"),
                created_at
            ],
        )
        .expect("seed oldest-age format row");

        for (surface, age) in [
            (
                "internal",
                get_status(&conn)
                    .expect("internal age status")
                    .oldest_item_age,
            ),
            (
                "renderer",
                renderer_get_status(&conn)
                    .expect("renderer age status")
                    .oldest_item_age,
            ),
        ] {
            let age = age
                .unwrap_or_else(|| panic!("{surface} status dropped the {label} timestamp format"));
            assert!(
                (90_000..=180_000).contains(&age),
                "unexpected {surface}/{label} age: {age}ms"
            );
        }
    }
}

#[test]
#[serial_test::serial]
fn startup_redacts_identifiable_legacy_repair_audit_payloads_without_guessing_generic_rows() {
    const REDACTED: &str = "REPAIR_AUDIT_PAYLOAD_REDACTED";
    let directory = crate::tests::harness::TempDir::new();
    let initial = crate::db::init(directory.path()).expect("initialize audit-redaction db");
    {
        let conn = initial.conn.lock().expect("lock audit-redaction seed db");
        conn.execute(
            "INSERT INTO orders (
                     id, supabase_id, items, total_amount, status, sync_status,
                     order_context, created_at, updated_at
                 ) VALUES (
                     'audit-redaction-order', 'audit-redaction-order-remote', '[]',
                     9.50, 'ready', 'synced', ?1, datetime('now'), datetime('now')
                 )",
            ["\u{2003}repair_settlement\u{2003}"],
        )
        .expect("seed audit-redaction repair order");
        log_conflict(
            &conn,
            "UPDATE",
            "audit-direct-repair",
            "\u{00a0}repairs\u{00a0}",
            1,
            2,
            "private-direct-audit-payload",
            "manual",
            false,
            false,
        )
        .expect("seed direct repair audit payload");
        log_conflict(
            &conn,
            "UPDATE",
            "audit-redaction-order-remote",
            "\torders\t",
            1,
            2,
            "private-financial-audit-payload",
            "manual",
            true,
            false,
        )
        .expect("seed linked financial audit payload");
        log_conflict(
            &conn,
            "UPDATE",
            "audit-generic-control",
            "\u{2003}customers\u{2003}",
            1,
            2,
            "safe-generic-audit-payload",
            "manual",
            false,
            false,
        )
        .expect("seed generic audit payload");
    }
    drop(initial);

    let reopened = crate::db::init(directory.path()).expect("reopen audit-redaction db");
    let first_state = {
        let conn = reopened.conn.lock().expect("lock audit-redaction db");
        let mut stmt = conn
            .prepare(
                "SELECT entity_id, discarded_payload, operation_type, local_version,
                            server_version, resolution, is_monetary
                     FROM conflict_audit_log
                     ORDER BY entity_id",
            )
            .expect("prepare redacted audit read");
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                ))
            })
            .expect("query redacted audit rows")
            .map(|row| row.expect("read redacted audit row"))
            .collect::<Vec<_>>();
        assert_eq!(rows[0].0, "audit-direct-repair");
        assert_eq!(rows[0].1, REDACTED);
        assert_eq!(rows[1].0, "audit-generic-control");
        assert_eq!(rows[1].1, "safe-generic-audit-payload");
        assert_eq!(rows[2].0, "audit-redaction-order-remote");
        assert_eq!(rows[2].1, REDACTED);

        let renderer = renderer_list_conflict_audit_entries(&conn, 50)
            .expect("read renderer audit after redaction");
        assert_eq!(renderer.len(), 1);
        assert_eq!(renderer[0].entity_id, "audit-generic-control");
        assert_eq!(renderer[0].discarded_payload, "safe-generic-audit-payload");
        rows
    };
    drop(reopened);

    let reopened_again =
        crate::db::init(directory.path()).expect("reopen audit-redaction db twice");
    let second_state = {
        let conn = reopened_again
            .conn
            .lock()
            .expect("lock audit-redaction db twice");
        let mut stmt = conn
            .prepare(
                "SELECT entity_id, discarded_payload, operation_type, local_version,
                            server_version, resolution, is_monetary
                     FROM conflict_audit_log
                     ORDER BY entity_id",
            )
            .expect("prepare second redacted audit read");
        stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })
        .expect("query second redacted audit rows")
        .map(|row| row.expect("read second redacted audit row"))
        .collect::<Vec<_>>()
    };
    assert_eq!(
        second_state, first_state,
        "audit redaction must be idempotent"
    );
}

// -----------------------------------------------------------------------
// Closeout exemption for customer-directory rows + stored 4xx codes
// (incident 2026-09-28: a rejected customer INSERT blocked the Z)
// -----------------------------------------------------------------------

fn seed_parity_row(
    conn: &Connection,
    id: &str,
    table_name: &str,
    module_type: &str,
    status: &str,
    error_message: Option<&str>,
) {
    conn.execute(
        "INSERT INTO parity_sync_queue (
                id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, status, error_message, module_type, conflict_strategy
             ) VALUES (?1, ?2, ?3, 'INSERT', '{}', 'org-1',
                datetime('now'), 1, ?4, ?5, ?6, 'manual')",
        params![
            id,
            table_name,
            format!("record-{id}"),
            status,
            error_message,
            module_type
        ],
    )
    .expect("seed parity row");
}

#[test]
fn closeout_exempt_rows_are_exactly_the_customer_directory() {
    assert!(is_closeout_exempt_row("customers", "customers"));
    assert!(is_closeout_exempt_row("customer_addresses", "customers"));
    for (table, module) in [
        ("customers", "orders"),
        ("orders", "customers"),
        ("payments", "payment"),
        ("payment_adjustments", "payment_adjustment"),
        ("z_reports", "z_report"),
        ("staff_shifts", "shifts"),
        ("cash_drawer_sessions", "shifts"),
        ("shift_expenses", "shifts"),
        ("staff_payments", "shifts"),
        ("driver_earnings", "driver_earning"),
        ("fiscal_submissions", "fiscal"),
        ("loyalty_transactions", "loyalty"),
        ("mystery_table", "mystery"),
        ("Customers", "customers"),
    ] {
        assert!(
            !is_closeout_exempt_row(table, module),
            "{table}/{module} must stay fail-closed for the Z"
        );
    }
}

#[test]
fn closeout_blocking_status_leaves_out_only_customer_directory_rows() {
    let conn = test_connection();
    seed_parity_row(
        &conn,
        "c-failed",
        "customers",
        "customers",
        "failed",
        Some("HTTP_400_CLIENT_ERROR:INVALID_PHONE"),
    );
    seed_parity_row(
        &conn,
        "c-conflict",
        "customers",
        "customers",
        "conflict",
        Some("SERVER_CONFLICT_DUPLICATE: Customer already exists"),
    );
    seed_parity_row(
        &conn,
        "a-failed",
        "customer_addresses",
        "customers",
        "failed",
        Some("HTTP_404_CLIENT_ERROR:NOT_FOUND"),
    );
    seed_parity_row(
        &conn,
        "c-pending",
        "customers",
        "customers",
        "pending",
        None,
    );

    let everything = get_status(&conn).expect("queue-wide status");
    assert_eq!(
        (everything.total, everything.failed, everything.conflicts),
        (4, 2, 1)
    );
    let closeout = get_closeout_blocking_status(&conn).expect("closeout status");
    assert_eq!(
        (
            closeout.total,
            closeout.pending,
            closeout.failed,
            closeout.conflicts
        ),
        (0, 0, 0, 0),
        "customer-directory rows never block the Z"
    );

    seed_parity_row(
        &conn,
        "p-failed",
        "payments",
        "payment",
        "failed",
        Some("HTTP_422_CLIENT_ERROR"),
    );
    seed_parity_row(
        &conn,
        "o-conflict",
        "orders",
        "orders",
        "conflict",
        Some("Conflict"),
    );
    seed_parity_row(
        &conn,
        "mislabelled",
        "customers",
        "orders",
        "failed",
        Some("HTTP_400_CLIENT_ERROR"),
    );
    seed_parity_row(
        &conn,
        "unknown",
        "mystery_table",
        "mystery",
        "failed",
        Some("HTTP_400_CLIENT_ERROR"),
    );
    seed_parity_row(&conn, "z-pending", "z_reports", "z_report", "pending", None);

    let closeout = get_closeout_blocking_status(&conn).expect("closeout status");
    assert_eq!(closeout.total, 5);
    assert_eq!(closeout.pending, 1);
    assert_eq!(
        closeout.failed, 3,
        "payments, mislabelled customers and unknown stay blocking"
    );
    assert_eq!(closeout.conflicts, 1, "order conflicts stay blocking");
    let everything = get_status(&conn).expect("queue-wide status");
    assert_eq!(everything.total, 9, "Sync health still sees every row");
    assert_eq!(everything.failed, 5);
    assert_eq!(everything.conflicts, 2);
}

/// 29/09/2026 (Le Petit Paris): a store without a fiscal plugin could not
/// close its day over queued fiscal rows. Once the server says the branch
/// is fiscally inactive, its fiscal rows leave the closeout drain's
/// failure accounting; an unknown or active verdict keeps them blocking,
/// other branches' rows are untouched, and Sync health still sees them.
#[test]
#[serial_test::serial]
fn fiscal_rows_of_an_inactive_branch_never_block_the_closeout_drain() {
    crate::fiscal::active_cache::reset_for_tests();
    let conn = test_connection();
    let seed_fiscal = |id: &str, branch_id: &str, status: &str| {
        conn.execute(
            "INSERT INTO parity_sync_queue (
                    id, table_name, record_id, operation, data, organization_id,
                    created_at, attempts, status, error_message, module_type, conflict_strategy
                 ) VALUES (?1, 'fiscal_submission', ?2, 'INSERT', ?3, 'org-1',
                    datetime('now'), 16, ?4, 'HTTP_400_CLIENT_ERROR', 'fiscal', 'last-write-wins')",
            params![
                id,
                format!("order-{id}"),
                json!({ "branchId": branch_id, "orderId": format!("order-{id}") }).to_string(),
                status
            ],
        )
        .expect("seed fiscal row");
    };
    seed_fiscal("fiscal-lpp-1", "branch-lpp", "failed");
    seed_fiscal("fiscal-lpp-2", "branch-lpp", "pending");
    seed_fiscal("fiscal-other", "branch-other", "failed");
    conn.execute(
        "INSERT INTO parity_sync_queue (
                id, table_name, record_id, operation, data, organization_id,
                created_at, attempts, status, module_type, conflict_strategy
             ) VALUES ('fiscal-garbled', 'fiscal_submission', 'order-garbled', 'INSERT',
                'not json', 'org-1', datetime('now'), 1, 'failed', 'fiscal', 'last-write-wins')",
        [],
    )
    .expect("seed garbled fiscal row");

    // Unknown verdict: fail closed, every fiscal row blocks.
    let unknown = get_closeout_blocking_status(&conn).expect("closeout status");
    assert_eq!((unknown.total, unknown.failed), (4, 3));
    assert!(!fiscal_row_is_closeout_exempt(
        "fiscal",
        r#"{"branchId":"branch-lpp"}"#
    ));

    crate::fiscal::active_cache::update("branch-lpp", false);
    let inactive = get_closeout_blocking_status(&conn).expect("closeout status");
    assert_eq!(
        (inactive.total, inactive.pending, inactive.failed),
        (2, 0, 2),
        "only the inactive branch's fiscal rows leave the Z accounting"
    );
    assert!(fiscal_row_is_closeout_exempt(
        "fiscal",
        r#"{"branchId":"branch-lpp"}"#
    ));
    assert!(!fiscal_row_is_closeout_exempt(
        "orders",
        r#"{"branchId":"branch-lpp"}"#
    ));
    assert!(!fiscal_row_is_closeout_exempt("fiscal", "not json"));
    let (exempt_total, exempt_items) =
        list_closeout_exempt_queue_items(&conn, 10).expect("list exempt rows");
    assert_eq!(
        exempt_total, 2,
        "the exempt rows are still listed for support"
    );
    assert!(exempt_items
        .iter()
        .all(|item| item.table_name == "fiscal_submission"));
    assert_eq!(
        get_status(&conn).expect("queue-wide status").total,
        4,
        "nothing is deleted client-side"
    );

    crate::fiscal::active_cache::update("branch-lpp", true);
    let active = get_closeout_blocking_status(&conn).expect("closeout status");
    assert_eq!((active.total, active.failed), (4, 3));
    crate::fiscal::active_cache::reset_for_tests();
}

#[test]
fn closeout_exempt_listing_carries_bounded_codes_only() {
    let conn = test_connection();
    seed_parity_row(
        &conn,
        "c-failed",
        "customers",
        "customers",
        "failed",
        Some("HTTP_400_CLIENT_ERROR:INVALID_PHONE"),
    );
    seed_parity_row(
        &conn,
        "c-conflict",
        "customers",
        "customers",
        "conflict",
        Some("SERVER_CONFLICT_DUPLICATE: A customer with phone 6948128474 already exists"),
    );
    seed_parity_row(
        &conn,
        "p-failed",
        "payments",
        "payment",
        "failed",
        Some("HTTP_422_CLIENT_ERROR"),
    );

    let (total, items) = list_closeout_exempt_queue_items(&conn, 10).expect("list exempt rows");
    assert_eq!(total, 2);
    let codes = items
        .iter()
        .map(|item| (item.id.as_str(), item.error_code.as_deref()))
        .collect::<Vec<_>>();
    assert!(codes.contains(&("c-failed", Some("HTTP_400_CLIENT_ERROR:INVALID_PHONE"))));
    assert!(codes.contains(&("c-conflict", Some("SERVER_CONFLICT_DUPLICATE"))));
    assert!(
        items.iter().all(|item| !item
            .error_code
            .as_deref()
            .is_some_and(|code| code.contains("6948128474"))),
        "server sentences (which may echo a phone) never reach the log"
    );

    let (total, limited) = list_closeout_exempt_queue_items(&conn, 1).expect("limited list");
    assert_eq!((total, limited.len()), (2, 1));
}

#[test]
fn client_error_code_keeps_the_server_code_only_for_customer_rows() {
    let invalid_phone =
        r#"{"success":false,"error":"The phone number is invalid","code":"INVALID_PHONE"}"#;
    assert_eq!(
        parity_client_error_code("customers", 400, invalid_phone),
        "HTTP_400_CLIENT_ERROR:INVALID_PHONE"
    );
    assert_eq!(
        parity_client_error_code(
            "customer_addresses",
            404,
            r#"{"success":false,"error":"Address not found","code":"not_found"}"#
        ),
        "HTTP_404_CLIENT_ERROR:NOT_FOUND"
    );
    // No code, an unsafe code, or a non-JSON platform page: the bare code.
    assert_eq!(
        parity_client_error_code(
            "customers",
            400,
            r#"{"success":false,"error":"Missing phone or name"}"#
        ),
        "HTTP_400_CLIENT_ERROR"
    );
    assert_eq!(
        parity_client_error_code(
            "customers",
            400,
            r#"{"success":false,"code":"INVALID PHONE 6948128474!"}"#
        ),
        "HTTP_400_CLIENT_ERROR"
    );
    assert_eq!(
        parity_client_error_code("customers", 404, "DEPLOYMENT_NOT_FOUND"),
        "HTTP_404_CLIENT_ERROR"
    );
    // Every other table keeps the exact code payment recovery pins.
    assert_eq!(
        parity_client_error_code(
            "payments",
            422,
            r#"{"success":false,"error":"Invalid","code":"PAYMENT_TOTAL_MISMATCH"}"#
        ),
        "HTTP_422_CLIENT_ERROR"
    );
    assert_eq!(
        parity_client_error_code("orders", 400, invalid_phone),
        "HTTP_400_CLIENT_ERROR"
    );
}

/// Release-safety check for the store-currency fix: a receipt the tax
/// plugin refuses (a Greek plugin accepts EUR only) keeps the adapter's
/// code, so the Z blocker and the diagnostics bundle say why it is stuck.
#[test]
fn a_refused_fiscal_submission_keeps_the_adapters_code() {
    let refused = r#"{"status":"failed","outboxRowId":"row-1","pluginId":"fiscalization_gr",
            "error":{"code":"currency_unsupported","message":"unsupported currency: CHF"}}"#;
    assert_eq!(
        parity_client_error_code("fiscal_submission", 422, refused),
        "HTTP_422_CLIENT_ERROR:CURRENCY_UNSUPPORTED"
    );
    assert_eq!(
        parity_client_error_code(
            "fiscal_submission",
            400,
            r#"{"success":false,"error":"Invalid FiscalReceiptInput"}"#
        ),
        "HTTP_400_CLIENT_ERROR",
        "no code, no suffix; display text is never kept"
    );
    assert_eq!(
        parity_client_error_code(
            "fiscal_submission",
            422,
            r#"{"status":"failed","error":{"code":"unsupported currency: CHF!"}}"#
        ),
        "HTTP_422_CLIENT_ERROR"
    );
}

#[tokio::test]
async fn rejected_customer_replay_stores_the_server_code_and_counts_as_closeout_exempt() {
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);
    let queue_id = enqueue_test_item(
        &conn,
        "customers",
        "INSERT",
        "cust-8a1b2c3d-0000-4000-8000-000000000001",
        json!({
            "name": "Synthetic Customer",
            "phone": "69481284741",
            "phone_country_code": "GR"
        }),
    );
    let conn = std::sync::Mutex::new(conn);
    let (base_url, mut requests, server) = spawn_mock_http_server(vec![MockResponse::json(
        400,
        r#"{"success":false,"error":"The phone number is invalid","code":"INVALID_PHONE"}"#,
    )])
    .await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");
    server.await.expect("mock server finished");
    let request = requests.recv().await.expect("captured replay request");
    assert_eq!(request.request_line, "POST /api/pos/customers HTTP/1.1");

    assert_eq!(result.failed, 1);
    assert!(
        !result.success,
        "the queue-wide result still reports the failure"
    );
    assert_eq!(
        result.closeout_exempt,
        CloseoutExemptCounts {
            failed: 1,
            conflicts: 0,
            dead_lettered: 0
        }
    );
    let (status, error_message, next_retry_at): (String, Option<String>, Option<String>) = conn
        .lock()
        .expect("lock db")
        .query_row(
            "SELECT status, error_message, next_retry_at FROM parity_sync_queue WHERE id = ?1",
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("read failed customer row");
    assert_eq!(status, "failed");
    assert_eq!(
        error_message.as_deref(),
        Some("HTTP_400_CLIENT_ERROR:INVALID_PHONE")
    );
    assert!(next_retry_at.is_none());
    let serialized = serde_json::to_value(&result).expect("serialize sync result");
    assert!(
        serialized.get("closeoutExempt").is_none(),
        "the renderer SyncResult contract is unchanged"
    );
}

#[tokio::test]
async fn rate_limited_customer_row_is_not_closeout_exempt() {
    // A 429 stops the whole batch; rows after it were never attempted, so
    // the Z must not treat that pass as clean.
    clear_terminal_identity();
    let conn = test_connection();
    seed_terminal_context(&conn);
    enqueue_test_item(
        &conn,
        "customers",
        "INSERT",
        "cust-8a1b2c3d-0000-4000-8000-000000000002",
        json!({
            "name": "Synthetic Customer",
            "phone": "6948128474",
            "phone_country_code": "GR"
        }),
    );
    let conn = std::sync::Mutex::new(conn);
    let (base_url, _requests, server) = spawn_mock_http_server(vec![MockResponse::json(
        429,
        r#"{"success":false,"error":"Too many requests"}"#,
    )])
    .await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");
    server.await.expect("mock server finished");

    assert_eq!(result.failed, 1);
    assert_eq!(result.closeout_exempt, CloseoutExemptCounts::default());
}

/// Protected native dispatch of a gift-card financial close original,
/// through the real claim, adoption and consumption SQLite boundaries
/// with a controlled reply in place of the hosted send.
mod gift_close_dispatch {
    use super::*;
    use crate::api::{AdminFetchError, AdminJsonReply};
    use crate::gift_financial_closing::{
        self as closing, CanonicalClosing, CanonicalDrawer, ClosingCapture,
    };
    use crate::gift_financial_opening::{self as opening, DrawerState};
    use chrono::Utc;
    use rusqlite::params;
    use serde_json::{json, Value};
    use std::cell::RefCell;
    use std::sync::Mutex;

    const ORG: &str = "6da1cebf-7a5f-4b62-9e4f-5a6b7c8d9eaf";
    const BRANCH: &str = "7eb2dfc0-8b6a-4c73-8f5a-6b7c8d9eafb0";
    const TERMINAL: &str = "terminal-main-01";
    const STAFF: &str = "5c90bdae-6f4e-4a51-8d3e-4f5a6b7c8d9e";
    const OTHER_STAFF: &str = "8e0c1d2f-3a4b-4c5d-9e6f-7a8b9c0d1e2f";
    const OWNER_DB: &str = "a1b2c3d4-e5f6-4789-8abc-def012345678";
    const SOURCE_DB: &str = "b2c3d4e5-f6a7-4890-9bcd-ef0123456789";
    const OPENING_KEY: &str = "1f2e3d4c-5b6a-4789-8abc-0123456789ab";
    const OPENING_QUEUE_ID: &str = "0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";
    const SHIFT: &str = "2a3b4c5d-6e7f-4a8b-9c0d-1e2f3a4b5c6d";
    const ORDINARY_SHIFT: &str = "9a8b7c6d-5e4f-4a3b-8c2d-1e0f9a8b7c6d";
    const DRAWER: &str = "3b4c5d6e-7f8a-4b9c-8d0e-2f3a4b5c6d7e";
    const ACK: &str = "4c5d6e7f-8a9b-4c0d-9e1f-3a4b5c6d7e8f";
    const CLOSING_KEY: &str = "5d6e7f8a-9b0c-4d1e-8f2a-4b5c6d7e8f9a";
    const QUEUE_ID: &str = "6e7f8a9b-0c1d-4e2f-9a3b-5c6d7e8f9a0b";
    const OTHER_QUEUE_ID: &str = "7f8a9b0c-1d2e-4f3a-8b4c-6d7e8f9a0b1d";
    const OPENED_AT: &str = "2026-09-29T08:00:00.000Z";
    const CLOSED_AT: &str = "2026-09-29T18:00:00.000Z";
    const CAPTURED_AT: &str = "2026-09-29T18:00:01.000Z";
    /// The original count; the local preview expected 12000 (10000 + 2000).
    const COUNTED: i64 = 14_000;
    /// The hosted ordinary term; the canonical expected is 14345.
    const CANONICAL_ORDINARY: i64 = 12_345;

    type Reply = Result<AdminJsonReply, AdminFetchError>;
    /// status, attempts, error_message, data, claim_generation
    type Row = (String, i64, Option<String>, String, i64);

    fn hosted_drawer() -> DrawerState {
        DrawerState {
            version: 3,
            acknowledgement_id: Some(ACK.to_string()),
            gift_cash_cents: 2_000,
            ordinary_expected_cents: 10_000,
            expected_cents: 12_000,
        }
    }

    /// The raw `staff_shifts` UPDATE the capture freezes and queues.
    fn frozen_payload() -> Value {
        json!({
            "id": SHIFT,
            "staffId": STAFF,
            "branchId": BRANCH,
            "status": "closed",
            "checkOutTime": CLOSED_AT,
            "closingCashAmount": 140,
            "closingCashAmountCents": COUNTED,
            "idempotencyKey": CLOSING_KEY,
            "efoodDayStartEligible": false
        })
    }

    fn capture() -> ClosingCapture {
        ClosingCapture {
            closing_key: CLOSING_KEY.to_string(),
            opening_key: OPENING_KEY.to_string(),
            queue_item_id: QUEUE_ID.to_string(),
            organization_id: ORG.to_string(),
            branch_id: BRANCH.to_string(),
            terminal_id: TERMINAL.to_string(),
            staff_id: STAFF.to_string(),
            shift_id: SHIFT.to_string(),
            drawer_id: DRAWER.to_string(),
            owner_terminal_db_id: OWNER_DB.to_string(),
            source_terminal_db_id: SOURCE_DB.to_string(),
            currency: "EUR".to_string(),
            counted_cents: COUNTED,
            closed_at: CLOSED_AT.to_string(),
            confirmed_drawer: hosted_drawer(),
            drawer: hosted_drawer(),
            request_body: frozen_payload(),
        }
    }

    fn instant(value: &str) -> chrono::DateTime<Utc> {
        chrono::DateTime::parse_from_rfc3339(value)
            .expect("fixture instant")
            .with_timezone(&Utc)
    }

    /// Trusted scope and the confirmed gift opening with its open mirror.
    fn opened_connection() -> Connection {
        let conn = test_connection();
        for (key, value) in [
            ("organization_id", ORG),
            ("branch_id", BRANCH),
            ("terminal_id", TERMINAL),
        ] {
            crate::db::set_setting(&conn, "terminal", key, value).expect("store the trusted scope");
        }
        let drawer = hosted_drawer();
        conn.execute(
                "INSERT INTO gift_financial_openings (
                    opening_key, organization_id, branch_id, terminal_id, staff_id, staff_name,
                    shift_id, drawer_id, opening_cents, currency, checked_in_at, business_date,
                    period_start_at, is_day_start, calculation_version, queue_item_id, state,
                    owner_terminal_db_id, source_terminal_db_id, server_usable, drawer_version,
                    drawer_acknowledgement_id, drawer_gift_cash_cents, drawer_ordinary_expected_cents,
                    drawer_expected_cents, confirmation_json, confirmed_at, created_at, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, 'Maria', ?6, ?7, 10000, 'EUR', ?8, '2026-09-29', ?8, 1, 2,
                          ?9, 'confirmed_usable', ?10, ?11, 1, ?12, ?13, ?14, ?15, ?16, ?17, ?8, ?8, ?8)",
                params![
                    OPENING_KEY,
                    ORG,
                    BRANCH,
                    TERMINAL,
                    STAFF,
                    SHIFT,
                    DRAWER,
                    OPENED_AT,
                    OPENING_QUEUE_ID,
                    OWNER_DB,
                    SOURCE_DB,
                    drawer.version,
                    drawer.acknowledgement_id,
                    drawer.gift_cash_cents,
                    drawer.ordinary_expected_cents,
                    drawer.expected_cents,
                    r#"{"fixture":"stored opening proof"}"#,
                ],
            )
            .expect("seed the confirmed opening");
        conn.execute(
            "INSERT INTO staff_shifts (
                    id, staff_id, staff_name, branch_id, terminal_id, role_type,
                    check_in_time, report_date, period_start_at,
                    opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version, transferred_to_cashier_shift_id,
                    sync_status, created_at, updated_at, is_day_start
                ) VALUES (?1, ?2, 'Maria', ?3, ?4, 'cashier', ?5, '2026-09-29', ?5, 100, 10000,
                          'active', 2, NULL, 'pending', ?5, ?5, 1)",
            params![SHIFT, STAFF, BRANCH, TERMINAL, OPENED_AT],
        )
        .expect("seed the original shift");
        conn.execute(
            "INSERT INTO cash_drawer_sessions (
                    id, staff_shift_id, cashier_id, branch_id, terminal_id,
                    opening_amount, opening_amount_cents, opened_at, created_at, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, 100, 10000, ?6, ?6, ?6)",
            params![DRAWER, SHIFT, STAFF, BRANCH, TERMINAL, OPENED_AT],
        )
        .expect("seed the original drawer");
        conn
    }

    fn queue_shift_row(conn: &Connection, id: &str, record_id: &str, payload: &Value) {
        conn.execute(
            "INSERT INTO parity_sync_queue
                    (id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, retry_delay_ms, priority, module_type,
                     conflict_strategy, version, status)
                 VALUES (?1, 'staff_shifts', ?2, 'UPDATE', ?3, ?4, ?5, 0, 1000, 0,
                         'shifts', 'server-wins', 1, 'pending')",
            params![id, record_id, payload.to_string(), ORG, CLOSED_AT],
        )
        .expect("queue a shift row");
    }

    /// [`opened_connection`] plus the frozen close queued and captured in
    /// one transaction with the local close of both mirrors at the count.
    fn captured_connection() -> Connection {
        let conn = opened_connection();
        let tx = conn
            .unchecked_transaction()
            .expect("begin the capture transaction");
        queue_shift_row(&tx, QUEUE_ID, SHIFT, &frozen_payload());
        closing::capture_original(&tx, &capture(), instant(CAPTURED_AT))
            .unwrap_or_else(|error| panic!("capture the original: {error}"));
        let expected = hosted_drawer().expected_cents;
        let variance = COUNTED - expected;
        tx.execute(
            "UPDATE cash_drawer_sessions SET
                    closing_amount = ?1, closing_amount_cents = ?2,
                    expected_amount = ?3, expected_amount_cents = ?4,
                    variance_amount = ?5, variance_amount_cents = ?6,
                    reconciled = 1, closed_at = ?7, reconciled_at = ?7, updated_at = ?7
                 WHERE id = ?8",
            params![
                COUNTED as f64 / 100.0,
                COUNTED,
                expected as f64 / 100.0,
                expected,
                variance as f64 / 100.0,
                variance,
                CLOSED_AT,
                DRAWER
            ],
        )
        .expect("close the drawer locally");
        tx.execute(
            "UPDATE staff_shifts SET
                    closing_cash_amount = ?1, closing_cash_amount_cents = ?2,
                    expected_cash_amount = ?3, expected_cash_amount_cents = ?4,
                    cash_variance = ?5, cash_variance_cents = ?6,
                    check_out_time = ?7, status = 'closed', sync_status = 'pending', updated_at = ?7
                 WHERE id = ?8",
            params![
                COUNTED as f64 / 100.0,
                COUNTED,
                expected as f64 / 100.0,
                expected,
                variance as f64 / 100.0,
                variance,
                CLOSED_AT,
                SHIFT
            ],
        )
        .expect("close the shift locally");
        tx.commit().expect("commit the capture");
        conn
    }

    /// Installs the original cashier's live session; returns its header.
    fn install_session(conn: &Connection) -> String {
        let intent = opening::load_intent(conn, OPENING_KEY)
            .expect("read the opening")
            .expect("the opening");
        opening::install_hosted_cashier_for_test(&intent, 3_600);
        opening::closing_hosted_cashier(conn, CLOSING_KEY, QUEUE_ID, Utc::now())
            .map(|cashier| cashier.staff_session_header().to_string())
            .unwrap_or_else(|error| panic!("closing session: {}", error.code()))
    }

    fn proof(counted: i64) -> Value {
        let expected = CANONICAL_ORDINARY + 2_000;
        CanonicalClosing {
            organization_id: ORG.to_string(),
            branch_id: BRANCH.to_string(),
            terminal_id: TERMINAL.to_string(),
            source_terminal_id: SOURCE_DB.to_string(),
            owner_terminal_id: OWNER_DB.to_string(),
            shift_id: SHIFT.to_string(),
            drawer_id: DRAWER.to_string(),
            staff_id: STAFF.to_string(),
            currency: "EUR".to_string(),
            counted_cents: counted,
            variance_cents: counted - expected,
            closed_at: CLOSED_AT.to_string(),
            drawer: CanonicalDrawer {
                drawer_id: DRAWER.to_string(),
                shift_id: SHIFT.to_string(),
                owner_terminal_id: OWNER_DB.to_string(),
                gift_cash_cents: 2_000,
                ordinary_expected_cents: CANONICAL_ORDINARY,
                expected_cents: expected,
                version: 3,
                acknowledgement_id: Some(ACK.to_string()),
            },
        }
        .to_value()
    }

    fn reply_with(results: Value) -> Value {
        json!({ "success": true, "results": results })
    }

    fn proven() -> Value {
        reply_with(
            json!([{ "shift_id": SHIFT, "status": "ok", "financial_closing": proof(COUNTED) }]),
        )
    }

    fn ok(body: Value) -> Reply {
        Ok(AdminJsonReply {
            status: 200,
            body: Some(body),
            code: None,
        })
    }

    fn claim(db: &Mutex<Connection>) -> SyncQueueItem {
        dequeue(&db.lock().unwrap())
            .expect("claim")
            .expect("a claimable row")
    }

    fn make_due(db: &Mutex<Connection>) {
        db.lock()
            .unwrap()
            .execute("UPDATE parity_sync_queue SET next_retry_at = NULL", [])
            .expect("make the retained row due");
    }

    fn row(db: &Mutex<Connection>, id: &str) -> Option<Row> {
        db.lock()
            .unwrap()
            .query_row(
                "SELECT status, attempts, error_message, data, claim_generation
                       FROM parity_sync_queue WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .expect("read the queue row")
    }

    fn text(db: &Mutex<Connection>, sql: &str) -> String {
        db.lock()
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .expect(sql)
    }

    fn journal_state(db: &Mutex<Connection>) -> String {
        text(db, "SELECT state FROM gift_financial_closings")
    }

    fn opening_state(db: &Mutex<Connection>) -> String {
        text(db, "SELECT state FROM gift_financial_openings")
    }

    /// Shift expected/variance and drawer expected/variance cents.
    fn mirrors(db: &Mutex<Connection>) -> (i64, i64, i64, i64) {
        db.lock()
            .unwrap()
            .query_row(
                "SELECT s.expected_cash_amount_cents, s.cash_variance_cents,
                            d.expected_amount_cents, d.variance_amount_cents
                       FROM staff_shifts s JOIN cash_drawer_sessions d ON d.staff_shift_id = s.id
                      WHERE s.id = ?1",
                params![SHIFT],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .expect("read the mirrors")
    }

    /// One dispatch whose send records its request and returns `reply`.
    async fn dispatch(
        db: &Mutex<Connection>,
        item: &SyncQueueItem,
        reply: Reply,
    ) -> (GiftCloseDispatchOutcome, Option<GiftCloseRequest>) {
        let sent = RefCell::new(None);
        let outcome = process_gift_close_item_with(db, item, |request| {
            *sent.borrow_mut() = Some(request);
            async move { reply }
        })
        .await
        .expect("dispatch");
        (outcome, sent.into_inner())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn exact_proof_adopts_the_canonical_close_and_consumes_exactly_the_claimed_row() {
        let _auth = opening::hosted_auth_test_serial();
        opening::clear_authorizations();
        let conn = captured_connection();
        let session = install_session(&conn);
        let db = Mutex::new(conn);
        let item = claim(&db);
        assert_eq!(item.id, QUEUE_ID);
        assert!(is_gift_close_bound_item(&db.lock().unwrap(), QUEUE_ID).unwrap());
        let unrelated = enqueue_test_item(
            &db.lock().unwrap(),
            "customers",
            "UPDATE",
            "customer-1",
            json!({ "name": "Kept" }),
        );
        assert_eq!(mirrors(&db), (12_000, 2_000, 12_000, 2_000));

        let (outcome, sent) = dispatch(&db, &item, ok(proven())).await;

        assert!(outcome.consumed && outcome.code.is_none());
        let request = sent.expect("one hosted send");
        assert_eq!(request.staff_session_id, session);
        assert_eq!(
            request.body,
            json!({
                "terminal_id": TERMINAL,
                "branch_id": BRANCH,
                "events": [{
                    "event_type": "shift_close",
                    "shift_id": SHIFT,
                    "idempotency_key": CLOSING_KEY,
                    "data": frozen_payload()
                }]
            }),
            "the frozen payload is wrapped once, without a rebuild or new key"
        );
        assert!(
            !request.body.to_string().contains(&session),
            "the session never rides in the body"
        );
        assert!(row(&db, QUEUE_ID).is_none(), "the claimed row is consumed");
        assert!(
            row(&db, &unrelated).is_some(),
            "only the claimed row is consumed"
        );
        assert_eq!(journal_state(&db), "confirmed");
        assert_eq!(opening_state(&db), "confirmed_unusable");
        assert_eq!(
            mirrors(&db),
            (14_345, -345, 14_345, -345),
            "canonical cents on both mirrors"
        );
        let leaked: i64 = db
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM gift_financial_closings
                      WHERE instr(request_body_json || COALESCE(confirmation_json, ''), ?1) > 0",
                params![session],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(leaked, 0, "no session in the journal");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_non_2xx_reply_carrying_the_exact_proof_is_adopted() {
        let _auth = opening::hosted_auth_test_serial();
        opening::clear_authorizations();
        let conn = captured_connection();
        install_session(&conn);
        let db = Mutex::new(conn);
        let item = claim(&db);
        let reply = Ok(AdminJsonReply {
            status: 409,
            body: Some(proven()),
            code: Some("SHIFT_ALREADY_CLOSED".to_string()),
        });

        let (outcome, _) = dispatch(&db, &item, reply).await;

        assert!(outcome.consumed);
        assert_eq!(journal_state(&db), "confirmed");
        assert!(row(&db, QUEUE_ID).is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_consumption_rolls_back_the_adoption_and_retains_the_row() {
        let _auth = opening::hosted_auth_test_serial();
        opening::clear_authorizations();
        let conn = captured_connection();
        install_session(&conn);
        conn.execute_batch(
            "CREATE TEMP TRIGGER gift_close_consume_fault BEFORE DELETE ON parity_sync_queue
                 BEGIN SELECT RAISE(ABORT, 'injected consume failure'); END;",
        )
        .expect("inject a consume failure");
        let db = Mutex::new(conn);
        let item = claim(&db);

        let (outcome, sent) = dispatch(&db, &item, ok(proven())).await;

        assert!(sent.is_some());
        assert!(!outcome.consumed);
        assert_eq!(outcome.code.as_deref(), Some("GIFT_CLOSING_CONSUME_FAILED"));
        let (status, attempts, code, data, _) = row(&db, QUEUE_ID).expect("the row is retained");
        assert_eq!(
            (status.as_str(), attempts, code.as_deref()),
            ("pending", 0, Some("GIFT_CLOSING_CONSUME_FAILED"))
        );
        assert_eq!(data, frozen_payload().to_string());
        assert_eq!(journal_state(&db), "pending", "the adoption is rolled back");
        assert_eq!(opening_state(&db), "confirmed_usable");
        assert_eq!(mirrors(&db), (12_000, 2_000, 12_000, 2_000));

        db.lock()
            .unwrap()
            .execute_batch("DROP TRIGGER gift_close_consume_fault")
            .expect("remove the fault");
        make_due(&db);
        let item = claim(&db);
        let (outcome, sent) = dispatch(&db, &item, ok(proven())).await;
        assert!(outcome.consumed && sent.is_some());
        assert_eq!(journal_state(&db), "confirmed");
        assert!(row(&db, QUEUE_ID).is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_late_reply_after_lease_recovery_imports_nothing_and_the_new_claim_resends_the_original(
    ) {
        let _auth = opening::hosted_auth_test_serial();
        opening::clear_authorizations();
        let conn = captured_connection();
        install_session(&conn);
        let db = Mutex::new(conn);
        let stale = claim(&db);
        let first = RefCell::new(None);

        let outcome = process_gift_close_item_with(&db, &stale, |request| {
                *first.borrow_mut() = Some(request.body.clone());
                let guard = db.lock().unwrap();
                guard
                    .execute(
                        "UPDATE parity_sync_queue SET last_attempt = '2000-01-01T00:00:00Z' WHERE id = ?1",
                        params![QUEUE_ID],
                    )
                    .unwrap();
                recover_stale_processing_items(&guard).expect("recover the lease");
                drop(guard);
                async { ok(proven()) }
            })
            .await
            .expect("late dispatch");

        assert!(
            !outcome.consumed && outcome.code.is_none(),
            "the reclaimed lease makes the reply stale"
        );
        assert_eq!(journal_state(&db), "pending");
        assert_eq!(opening_state(&db), "confirmed_usable");
        assert_eq!(mirrors(&db), (12_000, 2_000, 12_000, 2_000));
        let (status, _, _, data, generation) = row(&db, QUEUE_ID).expect("the row is kept");
        assert_eq!(status, "pending");
        assert_eq!(data, frozen_payload().to_string());
        assert!(generation > stale.claim_generation);

        let fresh = claim(&db);
        let (outcome, sent) = dispatch(&db, &fresh, ok(proven())).await;
        assert!(outcome.consumed);
        assert_eq!(
            Some(sent.expect("resent").body),
            first.into_inner(),
            "the new claimant resends the same frozen body and key"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn mismatched_body_queue_org_actor_or_terminal_is_refused_before_any_send() {
        let _auth = opening::hosted_auth_test_serial();
        let cases: [(&str, fn(&Connection), &[&str]); 5] = [
            (
                "changed body",
                |conn: &Connection| {
                    let mut payload = frozen_payload();
                    payload["closingCashAmountCents"] = json!(13_000);
                    conn.execute(
                        "UPDATE parity_sync_queue SET data = ?1 WHERE id = ?2",
                        params![payload.to_string(), QUEUE_ID],
                    )
                    .unwrap();
                },
                &["GIFT_CLOSING_PAYLOAD_MISMATCH"],
            ),
            (
                "other queue row",
                |conn: &Connection| {
                    conn.execute(
                        "DELETE FROM parity_sync_queue WHERE id = ?1",
                        params![QUEUE_ID],
                    )
                    .unwrap();
                    queue_shift_row(conn, OTHER_QUEUE_ID, SHIFT, &frozen_payload());
                },
                &["GIFT_CLOSING_QUEUE_MISMATCH"],
            ),
            (
                "other organization",
                |conn: &Connection| {
                    conn.execute(
                            "UPDATE parity_sync_queue SET organization_id = 'org-foreign' WHERE id = ?1",
                            params![QUEUE_ID],
                        )
                        .unwrap();
                },
                &["GIFT_CLOSING_QUEUE_MISMATCH"],
            ),
            (
                "other actor",
                |conn: &Connection| {
                    conn.execute(
                        "UPDATE staff_shifts SET staff_id = ?1 WHERE id = ?2",
                        params![OTHER_STAFF, SHIFT],
                    )
                    .unwrap();
                },
                &["CLOSING_MIRROR_MISMATCH", "CLOSING_OPENING_MISMATCH"],
            ),
            (
                "other terminal",
                |conn: &Connection| {
                    crate::db::set_setting(conn, "terminal", "terminal_id", "terminal-foreign")
                        .unwrap();
                },
                &["CLOSING_SCOPE_CHANGED"],
            ),
        ];
        for (label, mutate, expected) in cases {
            opening::clear_authorizations();
            let conn = captured_connection();
            install_session(&conn);
            mutate(&conn);
            let db = Mutex::new(conn);
            let item = claim(&db);

            let (outcome, sent) = dispatch(&db, &item, ok(proven())).await;

            assert!(sent.is_none(), "{label}: refused before any send");
            assert!(!outcome.consumed, "{label}");
            let code = outcome.code.unwrap_or_default();
            assert!(
                expected.contains(&code.as_str()),
                "{label}: unexpected code {code}"
            );
            let (status, attempts, stored, _, _) = row(&db, &item.id).expect("the row is kept");
            assert_eq!(
                (status.as_str(), attempts, stored.as_deref()),
                ("pending", 0, Some(code.as_str())),
                "{label}"
            );
            assert_eq!(journal_state(&db), "pending", "{label}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn unproven_replies_keep_the_same_row_pending_without_using_an_attempt() {
        let _auth = opening::hosted_auth_test_serial();
        opening::clear_authorizations();
        let conn = captured_connection();
        install_session(&conn);
        let db = Mutex::new(conn);
        let bare_ok = reply_with(json!([{ "shift_id": SHIFT, "status": "ok" }]));
        let replies: Vec<(&str, Reply)> = vec![
            ("no results", ok(json!({ "success": true }))),
            ("bare ok", ok(bare_ok.clone())),
            (
                "207 ok",
                Ok(AdminJsonReply {
                    status: 207,
                    body: Some(bare_ok),
                    code: None,
                }),
            ),
            (
                "skipped",
                ok(reply_with(
                    json!([{ "shift_id": SHIFT, "status": "skipped" }]),
                )),
            ),
            (
                "two results",
                ok(reply_with(json!([
                    { "shift_id": SHIFT, "status": "ok", "financial_closing": proof(COUNTED) },
                    { "shift_id": SHIFT, "status": "ok", "financial_closing": proof(COUNTED) }
                ]))),
            ),
            (
                "other count",
                ok(reply_with(
                    json!([{ "shift_id": SHIFT, "status": "ok", "financial_closing": proof(13_000) }]),
                )),
            ),
            (
                "500 without json",
                Ok(AdminJsonReply {
                    status: 500,
                    body: None,
                    code: None,
                }),
            ),
            (
                "transport",
                Err(AdminFetchError::from("connection reset".to_string())),
            ),
        ];
        for (label, reply) in replies {
            make_due(&db);
            let item = claim(&db);

            let (outcome, sent) = dispatch(&db, &item, reply).await;

            assert!(sent.is_some(), "{label}: sent once");
            assert!(!outcome.consumed, "{label}");
            let (status, attempts, code, data, _) = row(&db, QUEUE_ID).expect("the row is kept");
            assert_eq!((status.as_str(), attempts), ("pending", 0), "{label}");
            assert!(code.is_some() && code == outcome.code, "{label}: {code:?}");
            assert_eq!(data, frozen_payload().to_string(), "{label}");
            assert_eq!(journal_state(&db), "pending", "{label}");
            assert_eq!(opening_state(&db), "confirmed_usable", "{label}");
            assert_eq!(mirrors(&db), (12_000, 2_000, 12_000, 2_000), "{label}");
        }
        assert_eq!(
            row(&db, QUEUE_ID).and_then(|row| row.2).as_deref(),
            Some("TRANSPORT_UNCONFIRMED")
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn reauthorization_resends_the_same_original_and_expiry_after_send_still_adopts() {
        let _auth = opening::hosted_auth_test_serial();
        opening::clear_authorizations();
        let db = Mutex::new(captured_connection());
        let item = claim(&db);

        let (outcome, sent) = dispatch(&db, &item, ok(proven())).await;

        assert!(
            sent.is_none(),
            "no send without the original cashier's session"
        );
        assert_eq!(outcome.code.as_deref(), Some("HOSTED_REAUTH_REQUIRED"));
        assert_eq!(
            row(&db, QUEUE_ID).map(|row| (row.0, row.1)),
            Some(("pending".to_string(), 0))
        );

        let session = install_session(&db.lock().unwrap());
        make_due(&db);
        let item = claim(&db);
        let sent = RefCell::new(None);
        let outcome = process_gift_close_item_with(&db, &item, |request| {
            *sent.borrow_mut() = Some(request);
            // The authorization ends while the request is in flight.
            opening::clear_authorizations();
            async { ok(proven()) }
        })
        .await
        .expect("dispatch");

        assert!(
            outcome.consumed,
            "a returned proof stays authoritative after the session ends"
        );
        let request = sent.into_inner().expect("sent");
        assert_eq!(request.staff_session_id, session);
        assert_eq!(request.body["events"][0]["idempotency_key"], CLOSING_KEY);
        assert_eq!(request.body["events"][0]["data"], frozen_payload());
        assert_eq!(journal_state(&db), "confirmed");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_adopted_original_consumes_its_leftover_row_without_resending() {
        let _auth = opening::hosted_auth_test_serial();
        opening::clear_authorizations();
        let conn = captured_connection();
        {
            let tx = conn.unchecked_transaction().expect("begin");
            let adoption = closing::adopt_closing_response(
                &tx,
                CLOSING_KEY,
                Some(&proven()),
                None,
                Utc::now(),
            )
            .unwrap_or_else(|error| panic!("adopt: {error}"));
            assert!(matches!(adoption, closing::ClosingAdoption::Adopted { .. }));
            tx.commit().expect("commit the adoption");
        }
        let db = Mutex::new(conn);
        let item = claim(&db);

        let (outcome, sent) = dispatch(&db, &item, ok(json!({}))).await;

        assert!(sent.is_none(), "no resend of an adopted original");
        assert!(outcome.consumed);
        assert!(row(&db, QUEUE_ID).is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_gift_shift_close_without_its_original_never_reaches_the_generic_path() {
        let _auth = opening::hosted_auth_test_serial();
        opening::clear_authorizations();
        let conn = opened_connection();
        queue_shift_row(&conn, QUEUE_ID, SHIFT, &frozen_payload());
        let (base_url, mut requests, server) = spawn_mock_http_server(Vec::new()).await;
        let db = Mutex::new(conn);

        let result = process_queue(&db, &base_url, "api-key")
            .await
            .expect("process the queue");

        assert_eq!(result.processed, 0);
        let (status, attempts, code, data, _) = row(&db, QUEUE_ID).expect("the row is kept");
        assert_eq!(
            (status.as_str(), attempts, code.as_deref()),
            ("pending", 0, Some("GIFT_CLOSING_ORIGINAL_MISSING"))
        );
        assert_eq!(data, frozen_payload().to_string());
        server.await.expect("mock server");
        assert!(
            requests.try_recv().is_err(),
            "no request reached any endpoint"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_ordinary_shift_close_still_takes_the_generic_sync() {
        let conn = opened_connection();
        queue_shift_row(
            &conn,
            "ordinary-close",
            ORDINARY_SHIFT,
            &json!({ "id": ORDINARY_SHIFT, "staffId": OTHER_STAFF, "branchId": BRANCH, "status": "closed" }),
        );
        assert!(!is_gift_close_bound_item(&conn, "ordinary-close").unwrap());
        let (base_url, mut requests, server) = spawn_mock_http_server(vec![MockResponse::json(
            200,
            json!({ "success": true, "results": [{ "shift_id": ORDINARY_SHIFT, "status": "ok" }] })
                .to_string(),
        )])
        .await;
        let db = Mutex::new(conn);

        let _ = process_queue(&db, &base_url, "api-key").await;

        let captured = tokio::time::timeout(Duration::from_secs(10), requests.recv())
            .await
            .expect("the generic send arrives")
            .expect("a captured request");
        server.abort();
        assert!(
            captured
                .request_line
                .starts_with("POST /api/pos/shifts/sync"),
            "{}",
            captured.request_line
        );
        assert!(!captured.headers.contains_key("x-staff-session-id"));
        let body: Value = serde_json::from_str(&captured.body).expect("a JSON body");
        assert_eq!(body["events"][0]["event_type"], "shift_close");
        assert_eq!(body["events"][0]["shift_id"], ORDINARY_SHIFT);
    }

    #[test]
    #[serial_test::serial]
    fn renderer_and_cleanup_paths_cannot_touch_a_protected_close_row() {
        let conn = captured_connection();
        let snapshot =
            |conn: &Connection| -> (String, i64, Option<String>, Option<String>, i64, String) {
                conn.query_row(
                    "SELECT status, attempts, error_message, next_retry_at, claim_generation, data
                       FROM parity_sync_queue WHERE id = ?1",
                    params![QUEUE_ID],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                        ))
                    },
                )
                .expect("the protected row")
            };
        let pending = snapshot(&conn);
        assert!(renderer_peek(&conn).unwrap().is_none());
        assert!(renderer_dequeue(&conn).unwrap().is_none());
        let _ = renderer_retry_and_dequeue_exact(&conn, QUEUE_ID);
        renderer_clear(&conn).unwrap();
        assert_eq!(
            clear_unsynced_items(&conn, "staff_shifts", SHIFT).unwrap(),
            0
        );
        assert_eq!(snapshot(&conn), pending);

        conn.execute(
                "UPDATE parity_sync_queue SET status = 'failed', error_message = 'HTTP_500' WHERE id = ?1",
                params![QUEUE_ID],
            )
            .unwrap();
        let failed = snapshot(&conn);
        let _ = renderer_retry_item(&conn, QUEUE_ID);
        let _ = renderer_retry_items_by_module(&conn, "shifts");
        assert!(renderer_retryable_item_ids_by_module(&conn, "shifts", 10)
            .unwrap()
            .is_empty());
        let _ = renderer_retry_and_dequeue_exact(&conn, QUEUE_ID);
        renderer_clear(&conn).unwrap();
        assert_eq!(
            clear_unsynced_items(&conn, "staff_shifts", SHIFT).unwrap(),
            0
        );
        assert_eq!(snapshot(&conn), failed);

        // Ordinary shift rows, and a gift shift's INSERT or transfer rows,
        // stay renderer-visible and generic.
        queue_shift_row(
            &conn,
            "ordinary-close",
            ORDINARY_SHIFT,
            &json!({ "id": ORDINARY_SHIFT, "status": "closed" }),
        );
        queue_shift_row(
            &conn,
            "gift-transfer",
            SHIFT,
            &json!({ "id": SHIFT, "transferredToCashierShiftId": ORDINARY_SHIFT }),
        );
        queue_shift_row(
            &conn,
            "gift-open",
            SHIFT,
            &json!({ "id": SHIFT, "status": "active" }),
        );
        conn.execute(
            "UPDATE parity_sync_queue SET operation = 'INSERT' WHERE id = 'gift-open'",
            [],
        )
        .unwrap();
        for id in ["ordinary-close", "gift-transfer", "gift-open"] {
            assert!(
                !is_gift_close_bound_item(&conn, id).unwrap(),
                "{id} stays generic"
            );
        }
        assert_eq!(
            clear_unsynced_items(&conn, "staff_shifts", ORDINARY_SHIFT).unwrap(),
            1
        );
        renderer_clear(&conn).unwrap();
        let ids: Vec<String> = conn
            .prepare("SELECT id FROM parity_sync_queue ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            ids,
            vec![QUEUE_ID.to_string()],
            "only the protected close survives the renderer clear"
        );
    }
}

/// Release 1.4.124 (06/10/2026): money rows are acknowledged only by
/// their own result, wait for their parents without spending their
/// budget, never fail forever when their parent payment is gone, and the
/// server's typed refusals land where a manager can act on them.
mod money_sync_regressions {
    use super::*;

    fn queue_money_row(
        conn: &Connection,
        table_name: &str,
        record_id: &str,
        operation: &str,
        module_type: &str,
        conflict_strategy: &str,
        data: Value,
    ) -> String {
        enqueue(
            conn,
            &EnqueueInput {
                table_name: table_name.to_string(),
                record_id: record_id.to_string(),
                operation: operation.to_string(),
                data: data.to_string(),
                organization_id: "org-1".to_string(),
                priority: Some(1),
                module_type: Some(module_type.to_string()),
                conflict_strategy: Some(conflict_strategy.to_string()),
                version: Some(1),
            },
        )
        .expect("enqueue money row")
    }

    /// `(status, attempts, error_message)`, or `None` once the row left.
    fn row_state(conn: &Connection, id: &str) -> Option<(String, i64, Option<String>)> {
        conn.query_row(
            "SELECT status, attempts, error_message FROM parity_sync_queue WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .expect("read queue row")
    }

    fn queue_expense(conn: &Connection, id: &str) -> String {
        queue_money_row(
            conn,
            "shift_expenses",
            id,
            "INSERT",
            "financial",
            "manual",
            json!({
                "id": id,
                "staffShiftId": "shift-cashier-1",
                "branchId": TEST_BRANCH_ID,
                "amount": 12.5,
                "expenseType": "supplies",
                "description": "Milk"
            }),
        )
    }

    fn queue_shift_close(conn: &Connection, shift_id: &str, strategy: &str) -> String {
        queue_money_row(
            conn,
            "staff_shifts",
            shift_id,
            "UPDATE",
            "shifts",
            strategy,
            json!({
                "shiftId": shift_id,
                "branchId": TEST_BRANCH_ID,
                "staffId": "staff-1",
                "status": "closed",
                "closingCash": 120.0
            }),
        )
    }

    async fn run_once(
        conn: Connection,
        responses: Vec<MockResponse>,
    ) -> (Connection, SyncResult, Vec<CapturedRequest>) {
        let expected = responses.len();
        let conn = std::sync::Mutex::new(conn);
        let (base_url, mut requests, server) = spawn_mock_http_server(responses).await;
        let result = process_queue(&conn, &base_url, "api-key")
            .await
            .expect("process queue");
        let mut captured = Vec::new();
        for _ in 0..expected {
            if let Ok(Some(request)) =
                tokio::time::timeout(Duration::from_secs(5), requests.recv()).await
            {
                captured.push(request);
            }
        }
        server.abort();
        (conn.into_inner().expect("db"), result, captured)
    }

    /// A `207` whose only item failed for good used to be acknowledged as
    /// any 2xx: the expense row was deleted as synced and never reached
    /// the server. It now stops as `failed` with the server's sentence.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_207_with_a_refused_financial_item_is_never_acknowledged() {
        clear_terminal_identity();
        let conn = test_connection();
        seed_terminal_context(&conn);
        let queue_id = queue_expense(&conn, "exp-refused");
        let (conn, result, requests) = run_once(
                conn,
                vec![MockResponse::json(
                    207,
                    r#"{"success":false,"results":[{"entity_type":"shift_expense","entity_id":"exp-refused","operation":"create","success":false,"status":"error","retryable":false,"message":"Shift expense does not belong to the authenticated branch"}],"synced_count":0,"failed_count":1}"#,
                )],
            )
            .await;

        assert_eq!(requests.len(), 1);
        assert!(requests[0]
            .request_line
            .starts_with("POST /api/pos/financial/sync"));
        assert_eq!((result.processed, result.failed), (0, 1));
        let (status, _, error) = row_state(&conn, &queue_id).expect("the row stays queued");
        assert_eq!(status, "failed");
        let error = error.expect("a reason");
        assert!(
            error.starts_with("PARITY_ITEM_REJECTED: Shift expense does not belong"),
            "{error}"
        );
    }

    /// A `207` whose item failed for now (`retryable: true`) takes the
    /// transport path: rescheduled, never a dead letter, even with the
    /// attempt counter past the ordinary budget.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_207_with_a_retryable_financial_item_stays_pending_without_a_dead_letter() {
        clear_terminal_identity();
        let conn = test_connection();
        seed_terminal_context(&conn);
        let queue_id = queue_money_row(
            &conn,
            "staff_payments",
            "staff-pay-1",
            "INSERT",
            "financial",
            "manual",
            json!({ "id": "staff-pay-1", "cashierShiftId": "shift-cashier-1", "amount": 30.0 }),
        );
        conn.execute(
            "UPDATE parity_sync_queue SET attempts = ?1 WHERE id = ?2",
            params![MAX_RETRY_ATTEMPTS - 1, queue_id],
        )
        .unwrap();
        let (conn, result, _) = run_once(
                conn,
                vec![MockResponse::json(
                    207,
                    r#"{"success":false,"results":[{"entity_type":"staff_payment","entity_id":"staff-pay-1","operation":"create","success":false,"status":"error","retryable":true,"message":"Referenced order 'o-1' was not found in the authenticated organization/branch"}]}"#,
                )],
            )
            .await;

        assert_eq!(
            (result.processed, result.failed, result.dead_lettered),
            (0, 1, 0)
        );
        let (status, attempts, error) = row_state(&conn, &queue_id).expect("still queued");
        assert_eq!(status, "pending");
        assert_eq!(attempts, MAX_RETRY_ATTEMPTS);
        assert_eq!(error.as_deref(), Some(PARITY_ITEM_RETRYABLE));
    }

    /// The remote-handover lock code is retried whatever the flag says.
    #[test]
    fn the_remote_handover_lock_is_always_retryable_and_a_frozen_snapshot_never_is() {
        assert_eq!(
            classify_item_failure(
                Some(false),
                Some("REMOTE_HANDOVER_RETRY".into()),
                Some("The shift is being updated; retry later with the original identities".into())
            ),
            ItemAcknowledgement::Retryable {
                code: "PARITY_ITEM_RETRYABLE:REMOTE_HANDOVER_RETRY".into()
            }
        );
        // A shift result carries no flag: its sentence decides.
        assert!(matches!(
                classify_item_failure(
                    None,
                    None,
                    Some("Update drawer closing_amount failed: could not serialize access due to concurrent update".into())
                ),
                ItemAcknowledgement::Retryable { .. }
            ));
        assert!(matches!(
            classify_item_failure(
                None,
                None,
                Some("Transfer target cashier shift not found on backend yet".into())
            ),
            ItemAcknowledgement::Retryable { .. }
        ));
        let frozen = classify_item_failure(
            Some(true),
            None,
            Some("Update drawer closing_amount failed: REMOTE_HANDOVER_SNAPSHOT_FROZEN".into()),
        );
        assert!(
            matches!(&frozen, ItemAcknowledgement::Rejected { frozen: true, reason }
                    if reason.starts_with("SERVER_CONFLICT_REMOTE_HANDOVER_SNAPSHOT_FROZEN")),
            "{frozen:?}"
        );
        assert!(matches!(
            classify_item_failure(None, None, Some("Shift currency does not match".into())),
            ItemAcknowledgement::Rejected { frozen: false, .. }
        ));
        assert!(is_safe_transient_retry(
            "PARITY_ITEM_RETRYABLE",
            "financial"
        ));
        assert!(is_safe_transient_retry(
            "PARITY_ITEM_RETRYABLE:REMOTE_HANDOVER_RETRY",
            "shifts"
        ));
        assert!(!is_safe_transient_retry(
            "PARITY_ITEM_RETRYABLE_X",
            "shifts"
        ));
        assert!(!is_safe_transient_retry(
            "PARITY_ITEM_REJECTED",
            "financial"
        ));
    }

    /// A financial item refused because a remote close froze its shift
    /// parks as a conflict that names it, instead of being deleted.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_frozen_financial_item_parks_as_a_conflict() {
        clear_terminal_identity();
        let conn = test_connection();
        seed_terminal_context(&conn);
        let queue_id = queue_expense(&conn, "exp-frozen");
        let (conn, result, _) = run_once(
                conn,
                vec![MockResponse::json(
                    207,
                    r#"{"success":false,"results":[{"entity_type":"shift_expense","entity_id":"exp-frozen","success":false,"status":"error","retryable":false,"code":"REMOTE_HANDOVER_SNAPSHOT_FROZEN","message":"The shift was closed remotely"}]}"#,
                )],
            )
            .await;

        assert_eq!((result.processed, result.conflicts), (0, 1));
        let (status, attempts, error) = row_state(&conn, &queue_id).expect("still queued");
        assert_eq!(status, "conflict");
        assert_eq!(attempts, 0, "a conflict spends no attempt");
        assert_eq!(
            error.as_deref(),
            Some("SERVER_CONFLICT_REMOTE_HANDOVER_SNAPSHOT_FROZEN: The shift was closed remotely")
        );
    }

    /// The success of a financial item is still acknowledged.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_confirmed_financial_item_is_acknowledged() {
        clear_terminal_identity();
        let conn = test_connection();
        seed_terminal_context(&conn);
        let queue_id = queue_expense(&conn, "exp-ok");
        let (conn, result, _) = run_once(
                conn,
                vec![MockResponse::json(
                    200,
                    r#"{"success":true,"results":[{"entity_type":"shift_expense","entity_id":"exp-ok","success":true,"status":"ok","server_id":"exp-ok"}],"synced_count":1,"failed_count":0}"#,
                )],
            )
            .await;

        assert_eq!((result.processed, result.failed), (1, 0));
        assert!(row_state(&conn, &queue_id).is_none());
    }

    /// `/api/pos/shifts/sync` answers 207 with `status: 'error'` for a
    /// refused close; the parity path had no shift branch and marked the
    /// close synced. A refusal now keeps the row; a lock waits.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_207_shift_error_is_never_acknowledged() {
        clear_terminal_identity();
        let conn = test_connection();
        seed_terminal_context(&conn);
        let refused = queue_shift_close(&conn, "shift-refused", "manual");
        let (conn, result, requests) = run_once(
                conn,
                vec![MockResponse::json(
                    207,
                    r#"{"success":false,"results":[{"shift_id":"shift-refused","status":"error","message":"Shift currency does not match the recorded currency"}],"synced_count":0,"skipped_count":0}"#,
                )],
            )
            .await;
        assert!(requests[0]
            .request_line
            .starts_with("POST /api/pos/shifts/sync"));
        assert_eq!((result.processed, result.failed), (0, 1));
        let (status, _, error) = row_state(&conn, &refused).expect("the close stays");
        assert_eq!(status, "failed");
        assert!(
            error
                .as_deref()
                .is_some_and(|error| error.starts_with("PARITY_ITEM_REJECTED: Shift currency")),
            "{error:?}"
        );

        let waiting = queue_shift_close(&conn, "shift-locked", "manual");
        let (conn, result, _) = run_once(
                conn,
                vec![MockResponse::json(
                    207,
                    r#"{"success":false,"results":[{"shift_id":"shift-locked","status":"error","message":"Update drawer closing_amount failed: REMOTE_HANDOVER_RETRY"}]}"#,
                )],
            )
            .await;
        assert_eq!(
            (result.processed, result.failed, result.dead_lettered),
            (0, 1, 0)
        );
        let (status, _, error) = row_state(&conn, &waiting).expect("the close waits");
        assert_eq!(status, "pending");
        assert_eq!(
            error.as_deref(),
            Some("PARITY_ITEM_RETRYABLE"),
            "a lock is retried with backoff"
        );
    }

    /// A check-in this till made without a connection travels with its
    /// `offline_check_in` marker. When the server refuses it on replay
    /// (`OFFLINE_CHECK_IN_CONFLICT`, `offline-check-in.ts`) the open
    /// stops as `failed` for review, is never sent again on its own, and
    /// is noticed for `recovery:shift-conflict` with the server's reason.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_refused_offline_check_in_parks_failed_and_is_noticed() {
        clear_terminal_identity();
        let conn = test_connection();
        seed_terminal_context(&conn);
        let queue_id = queue_money_row(
            &conn,
            "staff_shifts",
            "shift-offline",
            "INSERT",
            "shifts",
            "manual",
            json!({
                "shiftId": "shift-offline",
                "branchId": TEST_BRANCH_ID,
                "staffId": "staff-1",
                "roleType": "cashier",
                "openingCash": 50.0,
                "checkInTime": "2026-10-14T07:00:00Z",
                "offline_check_in": true
            }),
        );
        let (conn, result, requests) = run_once(
                conn,
                vec![MockResponse::json(
                    207,
                    r#"{"success":false,"results":[{"shift_id":"shift-offline","status":"error","code":"OFFLINE_CHECK_IN_CONFLICT","reason":"active_shift_elsewhere","retryable":false,"message":"Staff already has another active shift. Close or repair it before opening a new shift."}]}"#,
                )],
            )
            .await;
        let body: Value = serde_json::from_str(&requests[0].body).expect("shift sync body");
        assert_eq!(body["events"][0]["event_type"], "shift_open");
        assert_eq!(body["events"][0]["data"]["offline_check_in"], true);

        assert_eq!((result.processed, result.failed), (0, 1));
        let (status, attempts, error) = row_state(&conn, &queue_id).expect("kept for review");
        assert_eq!(status, "failed");
        assert!(
            error.as_deref().is_some_and(
                |error| error.starts_with("PARITY_ITEM_REJECTED:OFFLINE_CHECK_IN_CONFLICT")
            ),
            "{error:?}"
        );
        assert_eq!(
            result.shift_conflicts,
            vec![ShiftConflictNotice {
                shift_id: "shift-offline".to_string(),
                code: OFFLINE_CHECK_IN_CONFLICT.to_string(),
                reason: Some("active_shift_elsewhere".to_string()),
            }]
        );

        let (conn, again, _) = run_once(conn, Vec::new()).await;
        assert_eq!((again.processed, again.failed), (0, 0));
        assert!(again.shift_conflicts.is_empty());
        assert_eq!(
            row_state(&conn, &queue_id).map(|(status, tries, _)| (status, tries)),
            Some(("failed".to_string(), attempts)),
            "never sent again on its own"
        );
    }

    /// A 2xx without this shift's own result is no acknowledgement; a
    /// result of `ok` or `skipped` is.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_shift_close_needs_its_own_ok_or_skipped_result() {
        clear_terminal_identity();
        let conn = test_connection();
        seed_terminal_context(&conn);
        let unanswered = queue_shift_close(&conn, "shift-unanswered", "manual");
        let (conn, result, _) = run_once(
            conn,
            vec![MockResponse::json(
                200,
                r#"{"success":true,"results":[{"shift_id":"another-shift","status":"ok"}]}"#,
            )],
        )
        .await;
        assert_eq!(result.processed, 0);
        let (status, _, error) = row_state(&conn, &unanswered).expect("kept");
        assert_eq!(status, "pending");
        assert_eq!(
            error.as_deref(),
            Some("PARITY_ITEM_RETRYABLE:ITEM_RESULT_MISSING")
        );
        conn.execute(
            "UPDATE parity_sync_queue SET next_retry_at = NULL WHERE id = ?1",
            params![unanswered],
        )
        .unwrap();

        let (conn, result, _) = run_once(
                conn,
                vec![MockResponse::json(
                    200,
                    r#"{"success":true,"results":[{"shift_id":"shift-unanswered","status":"skipped","message":"Shift already closed"}]}"#,
                )],
            )
            .await;
        assert_eq!(result.processed, 1);
        assert!(row_state(&conn, &unanswered).is_none());
    }

    /// A typed `REMOTE_HANDOVER_SNAPSHOT_FROZEN` refusal is a conflict
    /// that names it, sent once (no server lookup), and never resolved
    /// automatically, even for a row whose strategy would otherwise let
    /// the server win silently.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_frozen_refusal_is_never_auto_resolved_or_retried() {
        clear_terminal_identity();
        let conn = test_connection();
        seed_terminal_context(&conn);
        let queue_id = queue_shift_close(&conn, "shift-frozen", "server-wins");
        let (conn, result, requests) = run_once(
                conn,
                vec![
                    MockResponse::json(
                        409,
                        r#"{"success":false,"code":"REMOTE_HANDOVER_SNAPSHOT_FROZEN","error":"The shift was closed on another device"}"#,
                    ),
                    MockResponse::json(200, r#"{"success":true,"data":{"id":"shift-frozen"}}"#),
                ],
            )
            .await;

        assert_eq!(requests.len(), 1, "no follow-up lookup: {requests:?}");
        assert_eq!((result.processed, result.conflicts), (0, 1));
        let (status, attempts, error) = row_state(&conn, &queue_id).expect("kept");
        assert_eq!(status, "conflict");
        assert_eq!(attempts, 0);
        assert_eq!(
                error.as_deref(),
                Some("SERVER_CONFLICT_REMOTE_HANDOVER_SNAPSHOT_FROZEN: The shift was closed on another device")
            );
    }

    fn seed_order(conn: &Connection, id: &str, supabase_id: Option<&str>) {
        conn.execute(
            "INSERT INTO orders (
                     id, supabase_id, items, total_amount, total_amount_cents, status,
                     payment_status, sync_status, created_at, updated_at
                 ) VALUES (?1, ?2, '[]', 13.0, 1300, 'completed', 'paid', 'pending',
                           datetime('now'), datetime('now'))",
            params![id, supabase_id],
        )
        .expect("seed order");
    }

    fn seed_payment(conn: &Connection, id: &str, order_id: &str) {
        conn.execute(
            "INSERT INTO order_payments (
                     id, order_id, method, amount, amount_cents, currency, status,
                     sync_status, sync_state, created_at, updated_at
                 ) VALUES (?1, ?2, 'cash', 13.0, 1300, 'EUR', 'completed',
                           'pending', 'pending', datetime('now'), datetime('now'))",
            params![id, order_id],
        )
        .expect("seed payment");
    }

    fn queue_payment(conn: &Connection, id: &str, order_id: &str) -> String {
        queue_money_row(
            conn,
            "payments",
            id,
            "INSERT",
            "payment",
            "manual",
            json!({ "paymentId": id, "orderId": order_id, "method": "cash", "amount": 13.0 }),
        )
    }

    /// A payment of an order created offline waited with one attempt per
    /// 5 s deferral and turned into a conflict after 50 (about 13 minutes
    /// offline). While the order's own write is queued it now waits
    /// without spending its budget.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_payment_waiting_for_its_offline_order_never_spends_its_budget() {
        clear_terminal_identity();
        let conn = test_connection();
        seed_terminal_context(&conn);
        seed_order(&conn, "order-offline", None);
        seed_payment(&conn, "pay-offline", "order-offline");
        // The order's own insert is still queued (failed for now, so this
        // pass does not send it): it stays the visible row.
        let order_row = queue_money_row(
            &conn,
            "orders",
            "order-offline",
            "INSERT",
            "orders",
            "server-wins",
            json!({ "orderId": "order-offline", "totalAmount": 13.0 }),
        );
        conn.execute(
                "UPDATE parity_sync_queue SET status = 'failed', error_message = 'NETWORK_ERROR' WHERE id = ?1",
                params![order_row],
            )
            .unwrap();
        let payment_row = queue_payment(&conn, "pay-offline", "order-offline");
        conn.execute(
            "UPDATE parity_sync_queue SET attempts = ?1 WHERE id = ?2",
            params![MAX_DEFERRAL_CYCLES - 1, payment_row],
        )
        .unwrap();

        let conn = std::sync::Mutex::new(conn);
        let result = process_queue(&conn, "http://127.0.0.1:9", "api-key")
            .await
            .expect("process queue");
        let conn = conn.into_inner().unwrap();
        assert_eq!((result.processed, result.conflicts), (0, 0));
        let (status, attempts, error) = row_state(&conn, &payment_row).expect("queued");
        assert_eq!(status, "pending", "never escalated to a conflict");
        assert_eq!(attempts, MAX_DEFERRAL_CYCLES - 1, "no attempt spent");
        assert_eq!(error.as_deref(), Some("Waiting for parent order sync"));
        let sync_state: String = conn
            .query_row(
                "SELECT sync_state FROM order_payments WHERE id = 'pay-offline'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sync_state, "waiting_parent");
    }

    /// Without a write of its order in flight, the deferral stays
    /// budgeted: a parent that never syncs still ends visibly.
    #[test]
    fn a_payment_whose_order_has_nothing_queued_keeps_the_budgeted_deferral() {
        let conn = test_connection();
        seed_terminal_context(&conn);
        seed_order(&conn, "order-stuck", None);
        seed_payment(&conn, "pay-stuck", "order-stuck");
        let payload = json!({ "paymentId": "pay-stuck", "orderId": "order-stuck", "amount": 13.0 });
        let item = queue_item("payments", "INSERT", "pay-stuck", payload.clone());
        match prepare_payment_request(&conn, &item, &payload, TEST_TERMINAL_ID).unwrap() {
            RequestPreparation::Deferred { reason } => {
                assert_eq!(reason, "Waiting for parent order sync")
            }
            other => panic!("expected the budgeted deferral, got {other:?}"),
        }
    }

    fn seed_refund_without_parent(conn: &Connection, payload: Value) -> String {
        queue_money_row(
            conn,
            "payment_adjustments",
            "adj-orphan",
            "INSERT",
            "financial",
            "manual",
            payload,
        )
    }

    /// Incident 06/10/2026: the Z deleted a refund's parent payment while
    /// the refund was unsent, and the row failed forever with "Adjustment
    /// parent payment was not found locally". Without the server payment
    /// in its record it now parks as a conflict a manager sees, and the
    /// orphan clear action still applies.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_orphan_refund_without_a_server_payment_parks_as_a_conflict() {
        clear_terminal_identity();
        let conn = test_connection();
        seed_terminal_context(&conn);
        let queue_id = seed_refund_without_parent(
            &conn,
            json!({
                "adjustmentId": "adj-orphan",
                "paymentId": "pay-gone",
                "orderId": "33333333-3333-4333-8333-333333333333",
                "clientOrderId": "order-gone",
                "adjustmentType": "refund",
                "amount": 6.5,
                "reason": "Customer cancelled",
                "refundMethod": "card",
                "idempotencyKey": "manual-cancel:k:pay-gone"
            }),
        );
        let conn = std::sync::Mutex::new(conn);
        let result = process_queue(&conn, "http://127.0.0.1:9", "api-key")
            .await
            .expect("process queue");
        let conn = conn.into_inner().unwrap();
        assert_eq!((result.conflicts, result.failed), (1, 0));
        let (status, attempts, error) = row_state(&conn, &queue_id).expect("kept");
        assert_eq!(status, "conflict");
        assert_eq!(attempts, 0);
        assert!(
            error
                .as_deref()
                .is_some_and(|error| error.starts_with(ADJUSTMENT_PARENT_PAYMENT_MISSING)
                    && error.contains("order-gone")),
            "{error:?}"
        );

        let db = crate::db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        };
        assert_eq!(
            crate::sync::count_legacy_financial_parity_orphan_rows(
                &db,
                "payment_adjustment",
                "adj-orphan"
            )
            .unwrap(),
            1
        );
        let cleared = crate::sync::clear_legacy_financial_parity_orphan(
            &db,
            "payment_adjustment",
            "adj-orphan",
        )
        .unwrap();
        assert_eq!(cleared.cleared, 1);
    }

    /// An orphan refund whose record names the server payment is sent
    /// from that record, exactly as it would have been.
    #[test]
    fn an_orphan_refund_naming_the_server_payment_is_sent_from_its_record() {
        let conn = test_connection();
        seed_terminal_context(&conn);
        let payload = json!({
            "adjustmentId": "adj-orphan",
            "paymentId": "pay-gone",
            "canonicalPaymentId": "44444444-4444-4444-8444-444444444444",
            "orderId": "33333333-3333-4333-8333-333333333333",
            "clientOrderId": "order-gone",
            "adjustmentType": "refund",
            "amount": 6.5,
            "reason": "Customer cancelled",
            "refundMethod": "card",
            "cashHandler": "cashier_drawer"
        });
        let item = queue_item(
            "payment_adjustments",
            "INSERT",
            "adj-orphan",
            payload.clone(),
        );
        let RequestPreparation::Ready(spec) =
            prepare_adjustment_request(&conn, &item, &payload, TEST_TERMINAL_ID).unwrap()
        else {
            panic!("an orphan naming its server payment is sent");
        };
        assert_eq!(spec.endpoint, "/api/pos/payments/adjustments/sync");
        let body: Value = serde_json::from_str(spec.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["payment_id"], "pay-gone");
        assert_eq!(
            body["canonical_payment_id"],
            "44444444-4444-4444-8444-444444444444"
        );
        assert_eq!(
            body["remote_payment_id"],
            "44444444-4444-4444-8444-444444444444"
        );
        assert_eq!(body["order_id"], "33333333-3333-4333-8333-333333333333");
        assert_eq!(body["client_order_id"], "order-gone");
        assert_eq!(body["refund_method"], "card");
        assert_eq!(body["cash_handler"], "cashier_drawer");
        assert_eq!(body["idempotency_key"], "adjustment:adj-orphan");
    }

    const ADMISSION_CONFLICT: &str = r#"{"success":false,"code":"PAYMENT_ADMISSION_CONFLICT","error":"The canonical order changed; reconcile the original payment attempt","reconciliation_required":true,"retry_same_identity":true}"#;

    /// An offline cash receipt for an order another till cancelled: the
    /// server answers `409 PAYMENT_ADMISSION_CONFLICT` with
    /// `reconciliation_required`. The money moved here, so it is set
    /// aside for a manager (`payments_need_review`, its own sentence),
    /// never parked as a conflict that holds every Z.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_reconciliation_refusal_sets_the_payment_aside_for_review() {
        for (code, payment_id) in [
            ("PAYMENT_ADMISSION_CONFLICT", "pay-admission"),
            ("PAYMENT_REPLAY_CONFLICT", "pay-replay"),
        ] {
            clear_terminal_identity();
            let conn = test_connection();
            seed_terminal_context(&conn);
            let queue_id = seed_queued_platform_payment(&conn, payment_id);
            let body = ADMISSION_CONFLICT.replace("PAYMENT_ADMISSION_CONFLICT", code);
            let (conn, result, requests) =
                run_once(conn, vec![MockResponse::json(409, body)]).await;
            assert_eq!(requests.len(), 1);
            assert_eq!(
                (result.processed, result.failed, result.conflicts),
                (1, 0, 0),
                "{code}"
            );
            let (status, reason): (String, Option<String>) = conn
                .query_row(
                    "SELECT status, json_extract(metadata, '$.duplicate_review.reason')
                         FROM order_payments WHERE id = ?1",
                    params![payment_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(status, "duplicate_review");
            assert_eq!(reason.as_deref(), Some("reconciliation_required"));
            assert!(
                row_state(&conn, &queue_id).is_none(),
                "its queue row closed"
            );
            let blockers =
                crate::payment_integrity::load_payments_need_review_blockers(&conn, "", None)
                    .unwrap();
            assert_eq!(blockers.len(), 1);
            assert_eq!(blockers[0].reason_code, "payments_need_review");
            assert_eq!(
                blockers[0].reason_variant.as_deref(),
                Some("reconciliation_required")
            );
            assert!(blockers[0]
                .reason_text
                .contains("order changed on the server"));
        }
    }

    /// The same 409 without `reconciliation_required` keeps today's
    /// conflict handling: only the typed reconciliation sets money aside.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_admission_conflict_without_reconciliation_keeps_the_conflict_path() {
        clear_terminal_identity();
        let conn = test_connection();
        seed_terminal_context(&conn);
        seed_queued_platform_payment(&conn, "pay-plain-409");
        let body = ADMISSION_CONFLICT.replace(
            r#""reconciliation_required":true"#,
            r#""reconciliation_required":false"#,
        );
        let (conn, result, _) = run_once(
            conn,
            vec![
                MockResponse::json(409, body),
                MockResponse::json(404, r#"{"success":false}"#),
            ],
        )
        .await;
        assert_eq!(result.conflicts, 1);
        let status: String = conn
            .query_row(
                "SELECT status FROM order_payments WHERE id = 'pay-plain-409'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "completed");
    }
}

// ── Catch-up after reconnection (13/10/2026) ───────────────────────────
//
// Every desktop write leaves through this queue. Before, none carried
// `x-pos-replay`, so a backlog shared the 20 per minute live entry needs,
// and a 429 parked one row while the next pass sent the next row into the
// same closed window. Four days of Tomikro took about 3 h.

#[test]
fn a_queued_row_is_a_replay_once_it_waited_or_was_tried() {
    let now = Utc::now();
    let mut item = queue_item("orders", "INSERT", "order-1", json!({}));

    item.created_at = (now - ChronoDuration::seconds(5)).to_rfc3339();
    assert!(!is_replay_send(&item, now), "a fresh sale stays live");

    item.created_at = (now - ChronoDuration::seconds(REPLAY_AGE_SECS)).to_rfc3339();
    assert!(is_replay_send(&item, now), "a row that waited is a replay");

    // SQLite `datetime('now')` rows (UTC, no zone) count the same way.
    item.created_at = (now - ChronoDuration::minutes(30))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    assert!(is_replay_send(&item, now));

    item.created_at = now.to_rfc3339();
    item.attempts = 1;
    assert!(is_replay_send(&item, now), "a retry is a replay");

    item.attempts = 0;
    item.created_at = "not a time".to_string();
    assert!(!is_replay_send(&item, now), "an unreadable time stays live");
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_sends_waiting_rows_as_replays_and_fresh_rows_live() {
    clear_terminal_identity();
    let conn = test_connection();
    for (key, value) in [
        ("group_organization_id", "org-1"),
        ("group_branch_id", ""),
        ("group_terminal_id", "terminal-test"),
    ] {
        crate::db::set_setting(&conn, "terminal", key, value).unwrap();
    }
    crate::db::set_setting(&conn, "terminal", "terminal_id", "terminal-test")
        .expect("store terminal id");
    let waited = enqueue_test_item(
        &conn,
        "customers",
        "INSERT",
        "cust-waited",
        json!({ "name": "Taken offline" }),
    );
    enqueue_test_item(
        &conn,
        "customers",
        "INSERT",
        "cust-fresh",
        json!({ "name": "Taken now" }),
    );
    conn.execute(
        "UPDATE parity_sync_queue SET created_at = ?1 WHERE id = ?2",
        params![
            (Utc::now() - ChronoDuration::hours(26)).to_rfc3339(),
            waited
        ],
    )
    .expect("age the offline row");
    let conn = std::sync::Mutex::new(conn);
    let (base_url, mut requests, server) = spawn_mock_http_server(vec![
        MockResponse::json(200, r#"{"success":true}"#),
        MockResponse::json(200, r#"{"success":true}"#),
    ])
    .await;

    let result = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("process queue");
    assert_eq!(result.processed, 2);

    let first = requests.recv().await.expect("offline row");
    assert!(first.body.contains("Taken offline"));
    assert_eq!(
        first.headers.get(POS_REPLAY_HEADER).map(String::as_str),
        Some("1")
    );
    let second = requests.recv().await.expect("fresh row");
    assert!(second.body.contains("Taken now"));
    assert_eq!(second.headers.get(POS_REPLAY_HEADER), None);

    clear_terminal_identity();
    server.await.expect("mock server task");
}

#[tokio::test]
#[serial_test::serial]
async fn process_queue_holds_every_row_for_retry_after_after_a_429() {
    clear_terminal_identity();
    let conn = test_connection();
    for (key, value) in [
        ("group_organization_id", "org-1"),
        ("group_branch_id", ""),
        ("group_terminal_id", "terminal-test"),
    ] {
        crate::db::set_setting(&conn, "terminal", key, value).unwrap();
    }
    crate::db::set_setting(&conn, "terminal", "terminal_id", "terminal-test")
        .expect("store terminal id");
    for index in 0..2 {
        enqueue_test_item(
            &conn,
            "customers",
            "INSERT",
            &format!("cust-{index}"),
            json!({ "name": format!("Customer {index}") }),
        );
    }
    let conn = std::sync::Mutex::new(conn);
    let (base_url, mut requests, server) = spawn_mock_http_server(vec![
        MockResponse::rate_limited(2),
        MockResponse::json(200, r#"{"success":true}"#),
        MockResponse::json(200, r#"{"success":true}"#),
    ])
    .await;

    let refused = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("first pass");
    assert_eq!(refused.failed, 1);
    requests.recv().await.expect("refused request");
    assert!(rate_limit_pause_remaining(&base_url).is_some());

    // The next pass (15 s background or 30 s renderer) inside the window
    // sends nothing: the other row used to go straight into the 429.
    let held = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("pass inside the window");
    assert_eq!(held.processed, 0);
    assert_eq!(held.failed, 0);
    assert!(
        requests.try_recv().is_err(),
        "no request may reach the server before Retry-After"
    );

    tokio::time::sleep(Duration::from_millis(2_100)).await;
    let resumed = process_queue(&conn, &base_url, "api-key")
        .await
        .expect("pass after the window");
    assert_eq!(resumed.processed, 2);
    assert_eq!(rate_limit_pause_remaining(&base_url), None);

    clear_terminal_identity();
    server.await.expect("mock server task");
}

/// Admin API buckets a desktop catch-up meets (requests per minute).
#[derive(Debug, Clone, Copy)]
struct SimServerLimits {
    /// `POS_ORDERS`: live order, payment, cash-return and table writes.
    pos_orders: u64,
    /// `POS_REPLAY`: the same writes sent with `x-pos-replay`.
    pos_replay: u64,
    /// `POS_WRITE`: a fiscal receipt per terminal.
    pos_write: u64,
    /// Fiscal submit's pre-auth limit per IP.
    fiscal_ip: u64,
    /// Whether a replayed receipt counts in `POS_REPLAY` (else `POS_WRITE`).
    fiscal_replay_in_replay_bucket: bool,
}

/// The server before 13/10/2026 (66a23cf58).
const SIM_SERVER_BEFORE: SimServerLimits = SimServerLimits {
    pos_orders: 20,
    pos_replay: 120,
    pos_write: 50,
    fiscal_ip: 30,
    fiscal_replay_in_replay_bucket: false,
};

/// The server now: `admin-dashboard/src/lib/rate-limit.ts` (`POS_ORDERS`,
/// `POS_REPLAY`, `POS_WRITE`) and `app/api/plugins/fiscal/submit/route.ts`
/// (`FISCAL_SUBMIT_IP_LIMIT_PER_MINUTE`). Mirrored here, not read: this
/// suite's CI gate does not cover admin files; change both together.
const SIM_SERVER_NOW: SimServerLimits = SimServerLimits {
    pos_orders: 20,
    pos_replay: 300,
    pos_write: 50,
    fiscal_ip: 600,
    fiscal_replay_in_replay_bucket: true,
};

/// A simulated admin API on a virtual clock: fixed one-minute windows per
/// bucket (the window starts at its first request, as Redis' TTL does),
/// `latency_ms` per request, Retry-After to the end of the window.
struct SimServer {
    limits: SimServerLimits,
    latency_ms: u64,
    now_ms: u64,
    windows: HashMap<&'static str, (u64, u64)>,
    requests: u64,
    replays: u64,
    refusals: u64,
    last_refusal_until_ms: u64,
}

impl SimServer {
    fn admit(&mut self, bucket: &'static str, limit: u64) -> Option<u64> {
        let now = self.now_ms;
        let window = self.windows.entry(bucket).or_insert((now, 0));
        if now >= window.0 + 60_000 {
            *window = (now, 0);
        }
        window.1 += 1;
        if window.1 <= limit {
            return None;
        }
        let retry_after_secs = (window.0 + 60_000 - now).div_ceil(1_000).max(1);
        Some(retry_after_secs)
    }

    fn answer(&mut self, kind: &str, replay: bool) -> MockResponse {
        self.now_ms += self.latency_ms;
        self.requests += 1;
        if replay {
            self.replays += 1;
        }
        let limits = self.limits;
        let checks: Vec<(&'static str, u64)> = match kind {
            "orders" if replay => vec![("pos_replay", limits.pos_replay)],
            "orders" => vec![("pos_orders", limits.pos_orders)],
            "fiscal" if replay && limits.fiscal_replay_in_replay_bucket => vec![
                ("fiscal_ip", limits.fiscal_ip),
                ("pos_replay", limits.pos_replay),
            ],
            "fiscal" => vec![
                ("fiscal_ip", limits.fiscal_ip),
                ("pos_write", limits.pos_write),
            ],
            _ => Vec::new(),
        };
        for (bucket, limit) in checks {
            if let Some(retry_after_secs) = self.admit(bucket, limit) {
                self.refusals += 1;
                self.last_refusal_until_ms = self.now_ms + retry_after_secs * 1_000;
                return MockResponse::rate_limited(retry_after_secs);
            }
        }
        MockResponse::json(200, r#"{"success":true}"#)
    }
}

#[derive(Debug)]
struct CatchUpReport {
    rows: u64,
    minutes: f64,
    requests: u64,
    replays: u64,
    refusals: u64,
    passes: u64,
}

/// Replays `days` of a Tomikro-like main till (300 orders a day, 70 %
/// delivery) through the real queue pass, against [`SimServer`]:
/// per order a fiscal receipt (priority 100), the order and its payment
/// (priority 1), a driver earning for deliveries (priority 1, unlimited
/// endpoint) and a status or driver update (priority 0). Rows are tagged
/// with the endpoint they stand for; the payloads themselves are inert.
/// The background loop's 15 s between passes is virtual time; the
/// renderer's extra 30 s pass is left out (both runs alike).
async fn run_catch_up_harness(
    days: u64,
    limits: SimServerLimits,
    latency_ms: u64,
) -> CatchUpReport {
    clear_terminal_identity();
    let conn = test_connection();
    crate::db::set_setting(&conn, "terminal", "terminal_id", "terminal-test")
        .expect("store terminal id");
    // `CATCH_UP_ORDERS_PER_DAY` sizes another store (offline week, 21/10/2026:
    // Tomikro now takes about 110 a day).
    let per_day: u64 = std::env::var("CATCH_UP_ORDERS_PER_DAY")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(300);
    let orders = per_day * days;
    let started = Utc::now() - ChronoDuration::days(i64::try_from(days).unwrap_or(1));
    conn.execute_batch("BEGIN").expect("begin seed");
    let mut rows = 0_u64;
    for order in 0..orders {
        let created_at = started + ChronoDuration::seconds(i64::try_from(order * 280).unwrap_or(0));
        let mut kinds = vec![
            ("fiscal", 100_i64),
            ("orders", 1),
            ("orders", 1),
            ("orders", 0),
        ];
        if order % 10 < 7 {
            kinds.push(("financial", 1));
        }
        for (index, (kind, priority)) in kinds.into_iter().enumerate() {
            conn.execute(
                "INSERT INTO parity_sync_queue
                        (id, table_name, record_id, operation, data, organization_id,
                         created_at, attempts, retry_delay_ms, priority, module_type,
                         conflict_strategy, version, status)
                     VALUES (?1, 'customers', ?2, 'INSERT', ?3, 'org-1', ?4, 0, ?5, ?6,
                             'customers', 'manual', 1, 'pending')",
                params![
                    format!("sim-{order}-{index}"),
                    format!("sim-cust-{order}-{index}"),
                    json!({ "name": format!("Sim {order}"), "sim_endpoint": kind }).to_string(),
                    (created_at + ChronoDuration::seconds(index as i64)).to_rfc3339(),
                    DEFAULT_INITIAL_RETRY_DELAY_MS,
                    priority,
                ],
            )
            .expect("seed backlog row");
            crate::group_scope::record_queue_scope(
                &conn,
                &format!("sim-{order}-{index}"),
                "customers",
                "org-1",
            )
            .unwrap();
            rows += 1;
        }
    }
    conn.execute_batch("COMMIT").expect("commit seed");
    let conn = std::sync::Mutex::new(conn);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind sim server");
    let base_url = format!("http://{}", listener.local_addr().expect("sim address"));
    let server = std::sync::Arc::new(std::sync::Mutex::new(SimServer {
        limits,
        latency_ms,
        now_ms: 0,
        windows: HashMap::new(),
        requests: 0,
        replays: 0,
        refusals: 0,
        last_refusal_until_ms: 0,
    }));
    let server_task = {
        let server = std::sync::Arc::clone(&server);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let request = read_http_request(&mut stream).await;
                let kind = serde_json::from_str::<Value>(&request.body)
                    .ok()
                    .and_then(|body| {
                        body.get("sim_endpoint")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_default();
                let replay =
                    request.headers.get(POS_REPLAY_HEADER).map(String::as_str) == Some("1");
                let response = server.lock().expect("sim lock").answer(&kind, replay);
                let _ = write_http_response(&mut stream, &response).await;
            }
        })
    };

    // Virtual due time of each refused row (the real queue parks it by the
    // wall clock; the harness releases it when the virtual window ends).
    let mut parked: HashMap<String, u64> = HashMap::new();
    let mut passes = 0_u64;
    loop {
        let now_ms = server.lock().expect("sim lock").now_ms;
        let released: Vec<String> = parked
            .iter()
            .filter(|(_, due)| **due <= now_ms)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &released {
            parked.remove(id);
            conn.lock()
                .expect("lock db")
                .execute(
                    "UPDATE parity_sync_queue SET next_retry_at = ?1 WHERE id = ?2",
                    params![(Utc::now() - ChronoDuration::seconds(1)).to_rfc3339(), id],
                )
                .expect("release parked row");
        }
        if parked.is_empty() {
            set_rate_limit_pause_for_test(&base_url, None);
        }

        let refusals_before = server.lock().expect("sim lock").refusals;
        process_queue(&conn, &base_url, "api-key")
            .await
            .expect("catch-up pass");
        passes += 1;

        let (refusals_after, refusal_until_ms) = {
            let server = server.lock().expect("sim lock");
            (server.refusals, server.last_refusal_until_ms)
        };
        if refusals_after > refusals_before {
            let newly_parked: Vec<String> = {
                let db = conn.lock().expect("lock db");
                let mut statement = db
                    .prepare(
                        "SELECT id FROM parity_sync_queue
                             WHERE status = 'pending' AND error_message = 'HTTP_429_RATE_LIMITED'",
                    )
                    .expect("prepare parked rows");
                let ids = statement
                    .query_map([], |row| row.get::<_, String>(0))
                    .expect("query parked rows")
                    .collect::<Result<Vec<_>, _>>()
                    .expect("read parked rows");
                ids
            };
            for id in newly_parked {
                parked.entry(id).or_insert(refusal_until_ms);
            }
            // The pause is the client's; keep it closed on the wall clock
            // until the virtual window reopens.
            if rate_limit_pause_remaining(&base_url).is_some() {
                set_rate_limit_pause_for_test(
                    &base_url,
                    Some(std::time::Instant::now() + Duration::from_secs(3_600)),
                );
            }
        }

        let remaining: i64 = conn
            .lock()
            .expect("lock db")
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue WHERE status IN ('pending', 'processing')",
                [],
                |row| row.get(0),
            )
            .expect("count backlog");
        if remaining == 0 {
            break;
        }
        assert!(passes < rows + 100, "catch-up harness did not converge");
        assert!(refusals_after > refusals_before || !parked.is_empty(),
                "catch-up pass made no progress with {remaining} retained rows; check queue scope and claim eligibility");
        // The background loop sleeps 15 s between passes.
        server.lock().expect("sim lock").now_ms += 15_000;
    }

    server_task.abort();
    set_rate_limit_pause_for_test(&base_url, None);
    clear_terminal_identity();
    let server = server.lock().expect("sim lock");
    CatchUpReport {
        rows,
        minutes: server.now_ms as f64 / 60_000.0,
        requests: server.requests,
        replays: server.replays,
        refusals: server.refusals,
        passes,
    }
}

/// A Tomikro day (1,410 rows) uploads at the round trip, never held by a
/// bucket: under 7 virtual minutes at 250 ms. Before 13/10/2026 it took
/// about 55 (the live 20 per minute, receipts at 30 per minute per IP, a
/// probe into every closed window). Four days: `catch_up_harness_report`.
#[tokio::test]
#[serial_test::serial]
async fn catch_up_harness_a_tomikro_day_uploads_at_the_round_trip() {
    let report = run_catch_up_harness(1, SIM_SERVER_NOW, 250).await;
    eprintln!("desktop catch-up, 1 day, 250 ms: {report:?}");
    assert_eq!(report.rows, 1_410);
    assert!(
        report.minutes < 7.0,
        "one day took {:.1} virtual minutes",
        report.minutes
    );
    assert_eq!(
        report.replays, report.requests,
        "every backlog row is a replay"
    );
    assert_eq!(report.refusals, 0, "no bucket holds a one-lane replay");
    assert_eq!(report.passes, 1, "one pass drains what is due");
}

/// Numbers for the report (about 80 s per run in a debug build):
/// `cargo test --lib catch_up_harness_report -- --ignored --nocapture`.
/// `CATCH_UP_DAYS` and `CATCH_UP_ORDERS_PER_DAY` size the backlog
/// (default 4 days of 300); a Tomikro week is `CATCH_UP_DAYS=7
/// CATCH_UP_ORDERS_PER_DAY=110` (15 min at 250 ms, measured 21/10/2026).
#[tokio::test]
#[serial_test::serial]
#[ignore = "measurement, run on demand"]
async fn catch_up_harness_report() {
    for (latency_ms, label, limits) in [
        (150, "server now", SIM_SERVER_NOW),
        (250, "server now", SIM_SERVER_NOW),
        (400, "server now", SIM_SERVER_NOW),
        (250, "server before", SIM_SERVER_BEFORE),
    ] {
        let days: u64 = std::env::var("CATCH_UP_DAYS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(4);
        let report = run_catch_up_harness(days, limits, latency_ms).await;
        eprintln!("desktop catch-up, {days} days, {latency_ms} ms, {label}: {report:?}");
    }
}

/// Offline-week audit (07/10/2026), items 2 and 8, and #14; founder
/// go-ahead 13/10/2026: the queue holds four busy days, refuses typed at
/// its ceilings, a fiscal receipt never goes out before its order nor is
/// deleted unsent, and a row waiting for its order's create never burns
/// its budget.
mod offline_week_replay_regressions {
    use super::*;

    const FISCAL_NOT_FOUND_409: &str = r#"{"status":"failed","error":{"code":"fiscal_order_not_found","message":"The order must be synchronized to this branch before fiscal submission"}}"#;

    fn seed_local_order(conn: &Connection, id: &str, supabase_id: Option<&str>) {
        conn.execute(
            "INSERT INTO orders (
                     id, supabase_id, client_request_id, items, total_amount,
                     total_amount_cents, status, payment_status, sync_status,
                     branch_id, created_at, updated_at
                 ) VALUES (
                     ?1, ?2, ?3, '[]', 10.0, 1000, 'pending', 'paid', 'pending',
                     ?4, datetime('now'), datetime('now')
                 )",
            params![id, supabase_id, format!("client-{id}"), TEST_BRANCH_ID],
        )
        .expect("seed local order");
    }

    /// The order's own create, still queued here and in its backoff:
    /// the till is offline.
    fn queue_create_in_backoff(conn: &Connection, order_id: &str) -> String {
        let id = format!("create-{order_id}");
        conn.execute(
            "INSERT INTO parity_sync_queue (
                     id, table_name, record_id, operation, data, organization_id,
                     created_at, attempts, error_message, next_retry_at,
                     retry_delay_ms, priority, module_type, conflict_strategy,
                     version, status
                 ) VALUES (
                     ?1, 'orders', ?2, 'INSERT', '{}', 'org-1', datetime('now'), 3,
                     'NETWORK_ERROR', '2099-01-01T00:00:00Z', 8000, 1, 'orders',
                     'server-wins', 1, 'pending'
                 )",
            params![id, order_id],
        )
        .expect("queue the order's create");
        id
    }

    /// A receipt as `fiscal::dispatcher::enqueue_fiscal_row` queues it,
    /// with the body a till before this fix built: the local order id.
    fn queue_fiscal_receipt(conn: &Connection, order_id: &str) -> Result<String, String> {
        enqueue_payload_item(
            conn,
            "fiscal_submission",
            order_id,
            "INSERT",
            &json!({
                "organizationId": "org-1",
                "branchId": TEST_BRANCH_ID,
                "orderId": order_id,
                "receiptNumber": "R-1",
                "issuedAt": "2026-10-13T10:00:00Z",
                "totals": {"netCents": 806, "vatCents": 194, "grossCents": 1000, "currency": "EUR"},
                "vatBreakdown": [],
                "lines": [],
                "payments": [],
                "metadata": {"kind": "receipt"}
            }),
            Some(100),
            Some("fiscal"),
            Some("last-write-wins"),
            Some(1),
        )
    }

    fn queue_order_update(conn: &Connection, order_id: &str) -> String {
        enqueue(
            conn,
            &EnqueueInput {
                table_name: "orders".to_string(),
                record_id: order_id.to_string(),
                operation: "UPDATE".to_string(),
                data: json!({"orderId": order_id, "status": "ready"}).to_string(),
                organization_id: "org-1".to_string(),
                priority: Some(0),
                module_type: Some("orders".to_string()),
                conflict_strategy: Some("server-wins".to_string()),
                version: Some(1),
            },
        )
        .expect("queue the order update")
    }

    /// `(status, attempts, error_message)`, or `None` once the row left.
    fn row_state(conn: &Connection, id: &str) -> Option<(String, i64, Option<String>)> {
        conn.query_row(
            "SELECT status, attempts, error_message FROM parity_sync_queue WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .expect("read queue row")
    }

    /// One queue pass against a server that answers `responses` in
    /// order; returns the requests it actually received.
    async fn run_once(
        conn: Connection,
        responses: Vec<MockResponse>,
    ) -> (Connection, SyncResult, Vec<CapturedRequest>) {
        let expected = responses.len();
        let conn = std::sync::Mutex::new(conn);
        let (base_url, mut requests, server) = spawn_mock_http_server(responses).await;
        let result = process_queue(&conn, &base_url, "api-key")
            .await
            .expect("process queue");
        let mut captured = Vec::new();
        for _ in 0..expected {
            match tokio::time::timeout(Duration::from_millis(300), requests.recv()).await {
                Ok(Some(request)) => captured.push(request),
                _ => break,
            }
        }
        server.abort();
        (conn.into_inner().expect("db"), result, captured)
    }

    /// Blocker #3: rows/order x orders/day x days for a busy store, as
    /// sized at `MAX_QUEUE_SIZE`. The former 5,000 refused this on the
    /// second day.
    #[test]
    fn offline_week_queue_holds_four_busy_days() {
        const ROWS_PER_ORDER: i64 = 6;
        const ORDERS_PER_DAY: i64 = 800;
        const DAYS: i64 = 4;
        let rows = ROWS_PER_ORDER * ORDERS_PER_DAY * DAYS;
        let conn = test_connection();
        insert_raw_queue_rows(&conn, rows - ROWS_PER_ORDER, "pending");

        // The last order of day four still checks out: its create,
        // payment, receipt, assignment, earning and one status tap.
        for (table, operation, module) in [
            ("orders", "INSERT", "orders"),
            ("payments", "INSERT", "payment"),
            ("fiscal_submission", "INSERT", "fiscal"),
            ("orders", "UPDATE", "orders"),
            ("driver_earnings", "INSERT", "driver_earning"),
            ("orders", "UPDATE", "orders"),
        ] {
            enqueue(
                &conn,
                &EnqueueInput {
                    table_name: table.to_string(),
                    record_id: "last-order-of-day-four".to_string(),
                    operation: operation.to_string(),
                    data: "{}".to_string(),
                    organization_id: "org-1".to_string(),
                    priority: None,
                    module_type: Some(module.to_string()),
                    conflict_strategy: Some("server-wins".to_string()),
                    version: Some(1),
                },
            )
            .unwrap_or_else(|error| panic!("{table} {operation} refused: {error}"));
        }
        assert_eq!(capacity_usage(&conn).unwrap().replayable, rows);
        assert!(rows <= MAX_QUEUE_SIZE);
        // The 80% warning has fired by then (day four), long before
        // checkout stops.
        assert!(capacity_warning(&conn).unwrap().is_some());
    }

    /// At either ceiling the refusal leads with its machine code, so the
    /// renderer can say it in the store's language, and nothing already
    /// queued is dropped to make room.
    #[test]
    fn a_full_queue_refusal_is_typed() {
        let conn = test_connection();
        insert_raw_queue_rows(&conn, MAX_QUEUE_SIZE, "pending");
        let error =
            enqueue(&conn, &capacity_enqueue_input("over-cap")).expect_err("a full queue refuses");
        assert!(
            error.starts_with(&format!("{SYNC_QUEUE_FULL}: ")),
            "typed: {error}"
        );
        assert!(error.contains(&format!("({MAX_QUEUE_SIZE}/{MAX_QUEUE_SIZE})")));
        assert_eq!(capacity_usage(&conn).unwrap().replayable, MAX_QUEUE_SIZE);

        let conn = test_connection();
        insert_raw_queue_rows(&conn, MAX_CONFLICT_ROWS, "conflict");
        let error = enqueue(&conn, &capacity_enqueue_input("conflict-wall"))
            .expect_err("a full conflict backlog refuses");
        assert!(
            error.starts_with(&format!("{SYNC_QUEUE_CONFLICTS_FULL}: ")),
            "typed: {error}"
        );
        assert_eq!(capacity_usage(&conn).unwrap().conflicts, MAX_CONFLICT_ROWS);
    }

    /// A change that queues several rows asks for all of them before it
    /// touches local state; conflicts keep their own ceiling.
    #[test]
    fn ensure_enqueue_capacity_counts_the_rows_a_change_needs() {
        let conn = test_connection();
        insert_raw_queue_rows(&conn, MAX_QUEUE_SIZE - 2, "pending");
        ensure_enqueue_capacity(&conn, 2).expect("two rows fit");
        let error = ensure_enqueue_capacity(&conn, 3).expect_err("three do not");
        assert!(error.starts_with(SYNC_QUEUE_FULL), "{error}");

        insert_raw_queue_rows(&conn, MAX_CONFLICT_ROWS, "conflict");
        let error = ensure_enqueue_capacity(&conn, 1).expect_err("conflict ceiling");
        assert!(error.starts_with(SYNC_QUEUE_CONFLICTS_FULL), "{error}");
    }

    /// A receipt follows an order the till already saved: refusing it at
    /// the cap lost it for good (the dispatcher only logs). It may use a
    /// bounded reserve; past that, it is refused typed too.
    #[test]
    fn a_fiscal_receipt_of_a_saved_order_is_queued_at_the_cap() {
        let conn = test_connection();
        insert_raw_queue_rows(&conn, MAX_QUEUE_SIZE, "pending");
        assert!(
            enqueue(&conn, &capacity_enqueue_input("new-sale")).is_err(),
            "new sales stop at the cap"
        );
        queue_fiscal_receipt(&conn, "order-saved-at-cap")
            .expect("the receipt of a saved order is queued");

        insert_raw_queue_rows(&conn, FISCAL_RECEIPT_RESERVE - 1, "pending");
        let error =
            queue_fiscal_receipt(&conn, "order-past-reserve").expect_err("the reserve is bounded");
        assert!(error.starts_with(SYNC_QUEUE_FULL), "{error}");
    }

    /// "Keep the partial-index-exact COUNT": the capacity COUNT that runs
    /// on every enqueue reads the active partial index, never the table.
    #[test]
    fn capacity_count_rides_the_active_partial_index() {
        let conn = test_connection();
        let mut statement = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {CAPACITY_USAGE_SQL}"))
            .unwrap();
        let plan = statement
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join(" | ");
        assert!(
            plan.contains("idx_parity_sync_queue_active"),
            "capacity COUNT plan: {plan}"
        );
        assert!(!plan.contains("SCAN parity_sync_queue "), "{plan}");
    }

    /// A record's own queued rows are a key lookup, never a scan of the
    /// whole queue: a payment's latest row (its mirror, on every pass and
    /// after every marked row) and an order's queued create. Without the
    /// v98 index one mirror reconcile took ~200 s at 20,000 rows and
    /// 4,000 local payments (measured 13/10/2026).
    #[test]
    fn a_records_own_queue_rows_are_a_key_lookup() {
        let conn = test_connection();
        for sql in [
            "SELECT latest.id FROM parity_sync_queue latest
                  WHERE latest.table_name = 'payments' AND latest.record_id = ?1
                  ORDER BY latest.created_at DESC LIMIT 1",
            "SELECT EXISTS(SELECT 1 FROM parity_sync_queue
                  WHERE table_name = 'orders' AND record_id = ?1 AND operation = 'INSERT'
                    AND status IN ('pending', 'processing', 'failed', 'conflict'))",
        ] {
            let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let plan = statement
                .query_map(params!["record-1"], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join(" | ");
            assert!(plan.contains("idx_parity_sq_table_record"), "{sql}\n{plan}");
            assert!(!plan.contains("TEMP B-TREE"), "{sql}\n{plan}");
        }
    }

    /// The repair-settlement money predicate before 13/10/2026, verbatim:
    /// one scan of every local order per queue row.
    fn repair_money_owner_predicate_before(alias: &str) -> String {
        let order_context = semantic_sql_value("repair_owner.order_context");
        let table = semantic_sql_value(&format!("{alias}.table_name"));
        format!(
            "EXISTS (
                     SELECT 1
                     FROM orders repair_owner
                     WHERE {order_context} = 'repair_settlement'
                       AND (
                            ({table} = 'orders'
                             AND (repair_owner.id = {alias}.record_id
                                  OR repair_owner.supabase_id = {alias}.record_id))
                            OR ({table} IN ('payments', 'order_payments')
                                AND EXISTS (
                                    SELECT 1 FROM order_payments repair_payment
                                    WHERE repair_payment.id = {alias}.record_id
                                      AND repair_payment.order_id = repair_owner.id
                                ))
                            OR ({table} = 'payment_adjustments'
                                AND EXISTS (
                                    SELECT 1
                                    FROM payment_adjustments repair_adjustment
                                    LEFT JOIN order_payments repair_adjustment_payment
                                      ON repair_adjustment_payment.id = repair_adjustment.payment_id
                                    WHERE repair_adjustment.id = {alias}.record_id
                                      AND COALESCE(
                                            NULLIF(repair_adjustment.order_id, ''),
                                            repair_adjustment_payment.order_id
                                          ) = repair_owner.id
                                ))
                       )
                 )"
        )
    }

    /// The key-driven repair-settlement money predicate selects exactly
    /// the rows the scanning one did, over every branch, the semantic
    /// (case and whitespace) spellings, and non-repair controls.
    #[test]
    fn the_repair_money_owner_predicate_keeps_its_meaning() {
        let conn = test_connection();
        // Legacy adjustments may carry an empty order id (the predicate
        // then follows their payment); the foreign key would refuse one.
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute_batch(
                "INSERT INTO orders (id, supabase_id, items, total_amount, status, order_context,
                                     created_at, updated_at)
                 VALUES ('repair-order', 'repair-remote', '[]', 10, 'completed', 'repair_settlement', 'now', 'now'),
                        ('repair-spaced', NULL, '[]', 10, 'completed', '  Repair_Settlement ', 'now', 'now'),
                        ('plain-order', 'plain-remote', '[]', 10, 'completed', NULL, 'now', 'now');
                 INSERT INTO order_payments (id, order_id, method, amount, status, created_at, updated_at)
                 VALUES ('repair-pay', 'repair-order', 'cash', 10, 'completed', 'now', 'now'),
                        ('spaced-pay', 'repair-spaced', 'cash', 10, 'completed', 'now', 'now'),
                        ('plain-pay', 'plain-order', 'cash', 10, 'completed', 'now', 'now');
                 INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, reason,
                                                  created_at, updated_at)
                 VALUES ('repair-adj-direct', 'plain-pay', 'repair-order', 'refund', 1, 'r', 'now', 'now'),
                        ('repair-adj-via-payment', 'repair-pay', '', 'refund', 1, 'r', 'now', 'now'),
                        ('repair-adj-spaced', 'spaced-pay', '', 'void', 1, 'r', 'now', 'now'),
                        ('plain-adj', 'plain-pay', '', 'refund', 1, 'r', 'now', 'now'),
                        ('plain-adj-direct', 'repair-pay', 'plain-order', 'refund', 1, 'r', 'now', 'now');",
            )
            .expect("seed orders, payments and adjustments");
        let rows = [
            ("orders", "repair-order"),
            ("orders", "repair-remote"),
            (" ORDERS ", "repair-spaced"),
            ("orders", "plain-order"),
            ("orders", "plain-remote"),
            ("orders", "missing"),
            ("payments", "repair-pay"),
            ("Order_Payments", "spaced-pay"),
            ("payments", "plain-pay"),
            ("payments", "repair-order"),
            ("payment_adjustments", "repair-adj-direct"),
            ("payment_adjustments", "repair-adj-via-payment"),
            ("payment_adjustments", "repair-adj-spaced"),
            ("payment_adjustments", "plain-adj"),
            ("payment_adjustments", "plain-adj-direct"),
            ("driver_earnings", "repair-order"),
            ("fiscal_submission", "repair-order"),
        ];
        for (index, (table, record)) in rows.iter().enumerate() {
            conn.execute(
                "INSERT INTO parity_sync_queue (id, table_name, record_id, operation, data,
                         organization_id, created_at, attempts, retry_delay_ms, priority,
                         module_type, conflict_strategy, version, status)
                     VALUES (?1, ?2, ?3, 'INSERT', '{}', 'org-1', datetime('now'), 0, 1000, 0,
                             'orders', 'server-wins', 1, 'pending')",
                params![format!("row-{index:02}"), table, record],
            )
            .unwrap();
        }
        let select = |predicate: String| -> Vec<String> {
            let mut statement = conn
                .prepare(&format!(
                    "SELECT q.id FROM parity_sync_queue q WHERE {predicate} ORDER BY q.id"
                ))
                .unwrap();
            let ids = statement
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            ids
        };
        let before = select(repair_money_owner_predicate_before("q"));
        let after = select(semantic_repair_financial_queue_owner_predicate("q"));
        assert_eq!(after, before);
        // The fixture really exercises both sides.
        assert_eq!(
            before,
            ["row-00", "row-01", "row-02", "row-06", "row-07", "row-10", "row-11", "row-12"]
        );

        // And it no longer scans the local orders for each row.
        let mut statement = conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN SELECT q.id FROM parity_sync_queue q WHERE {}",
                semantic_repair_financial_queue_owner_predicate("q")
            ))
            .unwrap();
        let plan = statement
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join(" | ");
        assert!(!plan.contains("SCAN repair_owner"), "{plan}");
    }

    /// #8: a receipt queued before its order reached the server went out
    /// first (priority 100), got 409 `fiscal_order_not_found`, and was
    /// resolved "server wins": deleted unsent. While the order's create
    /// is still queued it now waits, sending nothing and spending no
    /// attempt.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_fiscal_receipt_waits_for_its_order_create_without_spending_attempts() {
        clear_terminal_identity();
        let conn = test_connection();
        seed_terminal_context(&conn);
        seed_local_order(&conn, "order-offline", None);
        queue_create_in_backoff(&conn, "order-offline");
        let receipt = queue_fiscal_receipt(&conn, "order-offline").unwrap();

        let (conn, _, requests) = run_once(
            conn,
            vec![
                MockResponse::json(409, FISCAL_NOT_FOUND_409),
                MockResponse::json(404, r#"{"success":false}"#),
            ],
        )
        .await;

        let (status, attempts, error) =
            row_state(&conn, &receipt).expect("a receipt is never deleted unsent");
        assert_eq!(status, "pending");
        assert_eq!(attempts, 0, "waiting for the order spends no attempt");
        assert_eq!(error.as_deref(), Some(FISCAL_ORDER_WAIT_REASON));
        assert!(
            requests.is_empty(),
            "nothing is sent before the order: {:?}",
            requests.iter().map(|r| &r.request_line).collect::<Vec<_>>()
        );
    }

    /// #8: once the order synced, a receipt queued with the local id
    /// (every desktop receipt before this fix) goes out with the
    /// server's id, which the fiscal route resolves.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_receipt_of_a_synced_order_goes_out_with_the_server_id() {
        clear_terminal_identity();
        let conn = test_connection();
        seed_terminal_context(&conn);
        seed_local_order(&conn, "order-synced", Some("srv-order-synced"));
        let receipt = queue_fiscal_receipt(&conn, "order-synced").unwrap();

        let (conn, result, requests) = run_once(
                conn,
                vec![MockResponse::json(
                    200,
                    r#"{"status":"skipped","outboxRowId":null,"pluginId":null,"reason":"no_active_plugin"}"#,
                )],
            )
            .await;

        assert_eq!(requests.len(), 1);
        assert!(requests[0]
            .request_line
            .starts_with("POST /api/plugins/fiscal/submit"));
        let body: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["orderId"], "srv-order-synced");
        assert_eq!(result.processed, 1);
        assert!(
            row_state(&conn, &receipt).is_none(),
            "delivered, then cleared"
        );
    }

    /// #8: a fiscal 409 is never "server wins". With no create of the
    /// order queued here the wait is budgeted, and a spent budget leaves
    /// a visible conflict, never a deleted receipt.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_fiscal_409_is_never_resolved_server_wins() {
        clear_terminal_identity();
        let conn = test_connection();
        seed_terminal_context(&conn);
        seed_local_order(&conn, "order-unknown", Some("srv-order-unknown"));
        let receipt = queue_fiscal_receipt(&conn, "order-unknown").unwrap();

        let (conn, result, _) = run_once(
            conn,
            vec![
                MockResponse::json(409, FISCAL_NOT_FOUND_409),
                MockResponse::json(404, r#"{"success":false}"#),
            ],
        )
        .await;
        assert_eq!(result.processed, 0, "never acknowledged");
        let (status, attempts, error) =
            row_state(&conn, &receipt).expect("a receipt is never deleted unsent");
        assert_eq!((status.as_str(), attempts), ("pending", 1));
        assert_eq!(error.as_deref(), Some(FISCAL_ORDER_WAIT_REASON));

        conn.execute(
            "UPDATE parity_sync_queue SET attempts = ?1, next_retry_at = NULL WHERE id = ?2",
            params![MAX_DEFERRAL_CYCLES - 1, receipt],
        )
        .unwrap();
        let (conn, _, _) =
            run_once(conn, vec![MockResponse::json(409, FISCAL_NOT_FOUND_409)]).await;
        let (status, _, _) = row_state(&conn, &receipt).expect("still never deleted");
        assert_eq!(status, "conflict", "a visible conflict for a manager");
    }

    /// #8: any other fiscal 409 parks the receipt as a conflict.
    #[tokio::test]
    #[serial_test::serial]
    async fn any_other_fiscal_409_parks_the_receipt_as_a_conflict() {
        clear_terminal_identity();
        let conn = test_connection();
        seed_terminal_context(&conn);
        seed_local_order(&conn, "order-refused", Some("srv-order-refused"));
        let receipt = queue_fiscal_receipt(&conn, "order-refused").unwrap();

        let (conn, result, _) = run_once(
                conn,
                vec![
                    MockResponse::json(
                        409,
                        r#"{"status":"failed","error":{"code":"REPAIR_FISCAL_ROUTE_REQUIRED","message":"Use the protected repair fiscalization endpoint"}}"#,
                    ),
                    MockResponse::json(404, r#"{"success":false}"#),
                ],
            )
            .await;
        assert_eq!((result.processed, result.conflicts), (0, 1));
        let (status, _, _) = row_state(&conn, &receipt).expect("kept");
        assert_eq!(status, "conflict");
    }

    /// #14: an order update waiting for its order's create spent an
    /// attempt per wait, became a conflict after 50 (about four minutes
    /// offline), and 1,000 such conflicts stop every write. It now waits
    /// for free while the create is queued.
    #[tokio::test]
    #[serial_test::serial]
    async fn order_update_waiting_for_create_spends_no_attempt() {
        clear_terminal_identity();
        let conn = test_connection();
        seed_terminal_context(&conn);
        seed_local_order(&conn, "order-waits", None);
        queue_create_in_backoff(&conn, "order-waits");
        let update = queue_order_update(&conn, "order-waits");

        let db = std::sync::Mutex::new(conn);
        for _ in 0..(MAX_DEFERRAL_CYCLES + 10) {
            db.lock()
                .unwrap()
                .execute(
                    "UPDATE parity_sync_queue SET next_retry_at = NULL WHERE id = ?1",
                    params![update],
                )
                .unwrap();
            // The create is in its backoff and the update waits locally:
            // nothing reaches this (closed) address.
            process_queue(&db, "http://127.0.0.1:9", "api-key")
                .await
                .expect("process queue");
        }
        let conn = db.into_inner().unwrap();
        let (status, attempts, error) = row_state(&conn, &update).expect("kept");
        assert_eq!(status, "pending", "never a conflict while its create waits");
        assert_eq!(attempts, 0);
        assert_eq!(error.as_deref(), Some("Waiting for parent order sync"));
    }

    /// #14, the other side: with no create of its order queued here the
    /// wait keeps its budget, so an order that can never sync still
    /// surfaces as a conflict.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_order_update_with_no_create_queued_keeps_its_budget() {
        clear_terminal_identity();
        let conn = test_connection();
        seed_terminal_context(&conn);
        seed_local_order(&conn, "order-orphan", None);
        let update = queue_order_update(&conn, "order-orphan");

        let db = std::sync::Mutex::new(conn);
        process_queue(&db, "http://127.0.0.1:9", "api-key")
            .await
            .expect("process queue");
        let conn = db.into_inner().unwrap();
        let (status, attempts, _) = row_state(&conn, &update).expect("kept");
        assert_eq!((status.as_str(), attempts), ("pending", 1));
    }

    /// A pass claims only the rows due when it started, so each row at
    /// most once. Measured 13/10/2026 at 20,000 rows: a pass slower than
    /// the 15 s parent-wait recheck re-claimed its own waiting rows (77
    /// times each for 100 waiting receipts) and never returned. Here the
    /// second receipt falls due while the first one's request is in
    /// flight: it waits for the next pass instead of being sent now.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_queue_pass_claims_only_rows_due_when_it_started() {
        clear_terminal_identity();
        let conn = test_connection();
        seed_terminal_context(&conn);
        seed_local_order(&conn, "order-first", Some("srv-order-first"));
        seed_local_order(&conn, "order-later", Some("srv-order-later"));
        let first = queue_fiscal_receipt(&conn, "order-first").unwrap();
        let later = queue_fiscal_receipt(&conn, "order-later").unwrap();
        let due_soon = (Utc::now() + ChronoDuration::milliseconds(400)).to_rfc3339();
        conn.execute(
            "UPDATE parity_sync_queue SET next_retry_at = ?1 WHERE id = ?2",
            params![due_soon, later],
        )
        .unwrap();

        let conn = std::sync::Mutex::new(conn);
        let (base_url, observed, release, server) =
                spawn_blocked_first_response_server(MockResponse::json(
                    200,
                    r#"{"status":"skipped","outboxRowId":null,"pluginId":null,"reason":"no_active_plugin"}"#,
                ))
                .await;
        let processor = process_queue(&conn, &base_url, "api-key");
        tokio::pin!(processor);
        tokio::select! {
            _ = observed => {
                // The second receipt falls due meanwhile.
                tokio::time::sleep(Duration::from_millis(800)).await;
                release.send(()).expect("release the first answer");
            }
            _ = &mut processor => panic!("the pass ended before its first request"),
        }
        let result = processor.await.expect("process queue");
        let requests = server.await.expect("join mock server");

        assert_eq!(
            requests.len(),
            1,
            "a row due after the pass started waits for the next pass"
        );
        assert_eq!(result.processed, 1);
        let conn = conn.lock().unwrap();
        assert!(row_state(&conn, &first).is_none());
        let (status, attempts, _) = row_state(&conn, &later).expect("still queued");
        assert_eq!((status.as_str(), attempts), ("pending", 0));
    }

    /// Offline the create backs off to a minute; the rows waiting for it
    /// look again when it does, not every 15 s (each look is a claim).
    #[tokio::test]
    #[serial_test::serial]
    async fn a_waiting_row_looks_again_when_its_order_create_does() {
        clear_terminal_identity();
        let conn = test_connection();
        seed_terminal_context(&conn);
        seed_local_order(&conn, "order-backoff", None);
        let create = queue_create_in_backoff(&conn, "order-backoff");
        let create_next = Utc::now() + ChronoDuration::seconds(50);
        conn.execute(
            "UPDATE parity_sync_queue SET next_retry_at = ?1 WHERE id = ?2",
            params![create_next.to_rfc3339(), create],
        )
        .unwrap();
        let update = queue_order_update(&conn, "order-backoff");
        let receipt = queue_fiscal_receipt(&conn, "order-backoff").unwrap();

        let db = std::sync::Mutex::new(conn);
        process_queue(&db, "http://127.0.0.1:9", "api-key")
            .await
            .expect("process queue");
        let conn = db.into_inner().unwrap();
        for id in [&update, &receipt] {
            let next: String = conn
                .query_row(
                    "SELECT next_retry_at FROM parity_sync_queue WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .unwrap();
            let next = chrono::DateTime::parse_from_rfc3339(&next)
                .unwrap()
                .with_timezone(&Utc);
            assert_eq!(next, create_next, "{id} looks again with its create");
            assert_eq!(row_state(&conn, id).unwrap().1, 0, "no attempt spent");
        }
    }

    /// When the create lands, its waiting update and receipt are due at
    /// once (a Z drain does not wait for their recheck), and the receipt
    /// goes out with the server's id.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_order_create_wakes_the_rows_waiting_for_it() {
        clear_terminal_identity();
        let conn = test_connection();
        seed_terminal_context(&conn);
        seed_local_order(&conn, "order-lands", None);
        let create = queue_create_in_backoff(&conn, "order-lands");
        let update = queue_order_update(&conn, "order-lands");
        let receipt = queue_fiscal_receipt(&conn, "order-lands").unwrap();
        let db = std::sync::Mutex::new(conn);
        process_queue(&db, "http://127.0.0.1:9", "api-key")
            .await
            .expect("process queue");
        let conn = db.into_inner().unwrap();
        for id in [&update, &receipt] {
            let next: Option<String> = conn
                .query_row(
                    "SELECT next_retry_at FROM parity_sync_queue WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(next.is_some(), "{id} waits");
        }

        let create_item = conn
            .query_row(
                "SELECT id,table_name,record_id,operation,data,organization_id,created_at,
                            attempts,last_attempt,error_message,next_retry_at,retry_delay_ms,
                            priority,module_type,conflict_strategy,version,claim_generation,status
                     FROM parity_sync_queue WHERE id = ?1",
                params![create],
                map_internal_queue_item,
            )
            .unwrap();
        apply_success(
            &conn,
            &create_item,
            Some(&json!({"success": true, "data": {"id": "srv-order-lands"}})),
        )
        .expect("the create lands");

        for id in [&update, &receipt] {
            let next: Option<String> = conn
                .query_row(
                    "SELECT next_retry_at FROM parity_sync_queue WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(next, None, "{id} is due at once");
        }
        let receipt_item = conn
            .query_row(
                "SELECT id,table_name,record_id,operation,data,organization_id,created_at,
                            attempts,last_attempt,error_message,next_retry_at,retry_delay_ms,
                            priority,module_type,conflict_strategy,version,claim_generation,status
                     FROM parity_sync_queue WHERE id = ?1",
                params![receipt],
                map_internal_queue_item,
            )
            .unwrap();
        match prepare_request(&conn, &receipt_item).unwrap() {
            RequestPreparation::Ready(spec) => {
                let body: Value = serde_json::from_str(spec.body.as_deref().unwrap()).unwrap();
                assert_eq!(body["orderId"], "srv-order-lands");
            }
            other => panic!("the receipt is ready once its order landed: {other:?}"),
        }
    }

    /// The renderer's claim takes the same cutoff.
    #[test]
    fn the_renderer_claim_takes_the_pass_cutoff_too() {
        let conn = test_connection();
        let update = queue_order_update(&conn, "order-renderer");
        let due = Utc::now() - ChronoDuration::minutes(1);
        conn.execute(
            "UPDATE parity_sync_queue SET next_retry_at = ?1 WHERE id = ?2",
            params![due.to_rfc3339(), update],
        )
        .unwrap();
        let before_due = (due - ChronoDuration::seconds(1)).to_rfc3339();
        assert!(renderer_dequeue_due_by(&conn, Some(&before_due))
            .unwrap()
            .is_none());
        assert!(
            dequeue_due_by_with_quarantine_count(&conn, Some(&before_due))
                .unwrap()
                .0
                .is_none()
        );
        let claimed = renderer_dequeue(&conn).unwrap().expect("due by now");
        assert_eq!(claimed.id, update);
    }

    fn mean_micros(runs: u32, mut work: impl FnMut()) -> f64 {
        let start = std::time::Instant::now();
        for _ in 0..runs {
            work();
        }
        start.elapsed().as_secs_f64() * 1_000_000.0 / f64::from(runs)
    }

    /// The cost of the queue at its 20,000-row ceiling (13/10/2026):
    /// file size, the capacity COUNT, enqueue, the claim, the parent
    /// lookups and one offline pass of waiting receipts. A measurement,
    /// not a gate (timings depend on the machine and the build):
    /// `cargo test --lib queue_capacity_cost_at_the_cap -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn queue_capacity_cost_at_the_cap() {
        let (_fixture, conn) = FileBackedTestDb::new("capacity-cost");
        conn.execute_batch("PRAGMA synchronous = FULL;").unwrap();
        // `QUEUE_BENCH_CACHE_KIB` tries a larger SQLite page cache than the
        // till's default (2,000 KiB); the measured scans are I/O-bound.
        if let Some(kib) = std::env::var("QUEUE_BENCH_CACHE_KIB")
            .ok()
            .and_then(|kib| kib.parse::<i64>().ok())
        {
            conn.execute_batch(&format!("PRAGMA cache_size = -{kib};"))
                .unwrap();
        }
        crate::db::set_setting(&conn, "terminal", "__ignore_keyring", "1").unwrap();
        seed_terminal_context(&conn);
        let page_bytes = |conn: &Connection| -> i64 {
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
            conn.query_row(
                "SELECT (SELECT page_count FROM pragma_page_count())
                          * (SELECT page_size FROM pragma_page_size())",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        let empty_bytes = page_bytes(&conn);

        // Payloads of the real producers' size: a 3-item delivery create,
        // its payment, its receipt, the assignment update, the earning.
        let items: Vec<Value> = (0..3)
            .map(|line| {
                json!({"id": Uuid::new_v4().to_string(), "menu_item_id": Uuid::new_v4().to_string(),
                        "name": format!("Crepe {line} with chocolate and banana"), "quantity": 1,
                        "unit_price": 6.5, "total_price": 6.5, "notes": "",
                        "customizations": [{"name": "Extra banana", "price": 0.5}]})
            })
            .collect();
        let create = json!({"clientOrderId": Uuid::new_v4().to_string(), "orderType": "delivery",
                "items": items, "totalAmount": 21.0, "subtotal": 19.5, "deliveryFee": 1.5,
                "customerName": "Maria Papadopoulou", "customerPhone": "6900000000",
                "deliveryAddress": "Odos Ermou 12, 3rd floor", "deliveryCity": "Thessaloniki",
                "deliveryPostalCode": "54624", "deliveryNotes": "Ring twice",
                "branchId": TEST_BRANCH_ID, "terminal_id": TEST_TERMINAL_ID,
                "staffShiftId": Uuid::new_v4().to_string(), "paymentMethod": "cash",
                "paymentStatus": "paid", "taxAmount": 2.52})
        .to_string();
        let payment = json!({"id": Uuid::new_v4().to_string(), "orderId": "x", "amount": 21.0,
                "method": "cash", "currency": "EUR", "idempotencyKey": Uuid::new_v4().to_string(),
                "staffShiftId": Uuid::new_v4().to_string(), "cashReceived": 25.0, "changeGiven": 4.0})
            .to_string();
        let receipt = json!({"organizationId": "org-1", "branchId": TEST_BRANCH_ID,
                "orderId": "x", "receiptNumber": "R-00042", "issuedAt": "2026-10-13T10:00:00.000Z",
                "totals": {"netCents": 1694, "vatCents": 406, "grossCents": 2100, "currency": "EUR"},
                "vatBreakdown": [{"rateBasisPoints": 2400, "netCents": 1694, "vatCents": 406}],
                "lines": items, "payments": [{"method": "cash", "amountCents": 2100}],
                "metadata": {"operatorOib": "", "sequenceNumber": 42, "paymentMethodCode": "G", "kind": "receipt"}})
            .to_string();
        let assignment = json!({"orderId": "x", "orderType": "delivery", "status": "delivered",
                "driverId": Uuid::new_v4().to_string(), "driverName": "Nikos", "deliveryNotes": null})
            .to_string();
        let earning = json!({"id": Uuid::new_v4().to_string(), "order_id": "x",
                "driver_id": Uuid::new_v4().to_string(), "staff_shift_id": Uuid::new_v4().to_string(),
                "delivery_fee": 1.5, "tip_amount": 0.0, "cash_collected": 21.0, "payment_method": "cash",
                "branch_id": TEST_BRANCH_ID, "created_at": "2026-10-13T10:00:00Z"})
            .to_string();

        // 4,000 offline delivery orders x 5 rows = the cap. Every row is
        // in its backoff (the till is offline), the creates first.
        // `QUEUE_BENCH_ROWS` compares another depth (the former cap: 5000).
        let orders = std::env::var("QUEUE_BENCH_ROWS")
            .ok()
            .and_then(|rows| rows.parse::<i64>().ok())
            .unwrap_or(MAX_QUEUE_SIZE)
            / 5;
        let fill_started = std::time::Instant::now();
        conn.execute_batch("BEGIN").unwrap();
        {
            let mut order = conn
                .prepare(
                    "INSERT INTO orders (id, client_request_id, items, total_amount,
                             total_amount_cents, status, payment_status, sync_status, branch_id,
                             order_type, created_at, updated_at)
                         VALUES (?1, ?1, '[]', 21.0, 2100, 'delivered', 'paid', 'pending', ?2,
                             'delivery', datetime('now'), datetime('now'))",
                )
                .unwrap();
            let mut row = conn
                .prepare(
                    "INSERT INTO parity_sync_queue (id, table_name, record_id, operation,
                             data, organization_id, created_at, attempts, error_message,
                             next_retry_at, retry_delay_ms, priority, module_type,
                             conflict_strategy, version, status)
                         VALUES (?1, ?2, ?3, ?4, ?5, 'org-1', ?6, 3, 'NETWORK_ERROR',
                             '2099-01-01T00:00:00Z', 8000, ?7, ?8, 'server-wins', 1, 'pending')",
                )
                .unwrap();
            let mut cash = conn
                .prepare(
                    "INSERT INTO order_payments (id, order_id, method, amount, amount_cents,
                             currency, status, sync_status, sync_state, created_at, updated_at)
                         VALUES (?1, ?2, 'cash', 21.0, 2100, 'EUR', 'completed', 'pending',
                             'pending', datetime('now'), datetime('now'))",
                )
                .unwrap();
            for index in 0..orders {
                let order_id = format!("bench-order-{index:05}");
                let payment_id = format!("bench-pay-{index:05}");
                order.execute(params![order_id, TEST_BRANCH_ID]).unwrap();
                cash.execute(params![payment_id, order_id]).unwrap();
                let created = (Utc::now() + ChronoDuration::milliseconds(index)).to_rfc3339();
                for (table, record, operation, data, priority, module) in [
                    ("orders", &order_id, "INSERT", &create, 1, "orders"),
                    ("payments", &payment_id, "INSERT", &payment, 1, "payment"),
                    (
                        "fiscal_submission",
                        &order_id,
                        "INSERT",
                        &receipt,
                        100,
                        "fiscal",
                    ),
                    ("orders", &order_id, "UPDATE", &assignment, 0, "orders"),
                    (
                        "driver_earnings",
                        &order_id,
                        "INSERT",
                        &earning,
                        1,
                        "financial",
                    ),
                ] {
                    row.execute(params![
                        Uuid::new_v4().to_string(),
                        table,
                        record,
                        operation,
                        data,
                        created,
                        priority,
                        module
                    ])
                    .unwrap();
                }
            }
        }
        conn.execute_batch("COMMIT").unwrap();
        let depth = capacity_usage(&conn).unwrap().replayable;
        let full_bytes = page_bytes(&conn);
        eprintln!(
            "[{depth} rows] fill {} ms; file {:.1} MB (empty schema {:.1} MB, +{:.0} bytes/row)",
            fill_started.elapsed().as_millis(),
            full_bytes as f64 / 1_048_576.0,
            empty_bytes as f64 / 1_048_576.0,
            (full_bytes - empty_bytes) as f64 / depth as f64,
        );

        let step = |label: &str, runs: u32, work: &mut dyn FnMut()| {
            let us = mean_micros(runs, work);
            eprintln!("[{depth} rows] {label}: {us:.0} us (mean of {runs})");
        };
        step("capacity COUNT", 200, &mut || {
            capacity_usage(&conn).unwrap();
        });
        step("get_length", 50, &mut || {
            get_length(&conn).unwrap();
        });
        step("get_status", 5, &mut || {
            get_status(&conn).unwrap();
        });
        step("order_create_in_flight", 100, &mut || {
            order_create_in_flight(&conn, "bench-order-02000");
        });
        step("has_outstanding_local_order_queue", 100, &mut || {
            sync::has_outstanding_local_order_queue(&conn, "bench-order-02000");
        });
        // Nothing is due: the claim's whole candidate scan, plus the
        // quarantine prepasses every claim runs.
        step("dequeue, nothing due", 5, &mut || {
            assert!(dequeue(&conn).unwrap().is_none());
        });
        step("quarantine_reserved_repair_lookalikes", 5, &mut || {
            quarantine_reserved_repair_lookalikes(&conn).unwrap();
        });
        step("quarantine_existing_refused_table_batches", 5, &mut || {
            quarantine_existing_refused_table_batches(&conn).unwrap();
        });

        // Enqueue at depth: the prepasses, the COUNT and the insert.
        conn.execute(
                "DELETE FROM parity_sync_queue WHERE id IN (
                     SELECT id FROM parity_sync_queue WHERE table_name = 'driver_earnings' LIMIT 20)",
                [],
            )
            .unwrap();
        let mut extra = 0;
        step("enqueue", 20, &mut || {
            extra += 1;
            enqueue(
                &conn,
                &capacity_enqueue_input(&format!("bench-extra-{extra}")),
            )
            .unwrap();
        });

        // The per-pass maintenance, step by step.
        step("pass: redact repair audit payloads", 1, &mut || {
            redact_identifiable_legacy_repair_audit_payloads(&conn).unwrap();
        });
        step("pass: check_age_warnings", 1, &mut || {
            check_age_warnings(&conn).unwrap();
        });
        step("pass: recover_stale_processing_items", 1, &mut || {
            recover_stale_processing_items(&conn).unwrap();
        });
        step("pass: reconcile_payment_queue_mirrors", 1, &mut || {
            reconcile_payment_queue_mirrors(&conn, None).unwrap();
        });
        step("pass: resume_exhausted_transport_items", 1, &mut || {
            resume_exhausted_transport_items(&conn).unwrap();
        });
        step(
            "pass: resume_table_opens_waiting_for_parent",
            1,
            &mut || {
                resume_table_opens_waiting_for_parent(&conn).unwrap();
            },
        );
        step(
            "pass: cleanup_superseded_synced_order_status_updates",
            1,
            &mut || {
                cleanup_superseded_synced_order_status_updates(&conn).unwrap();
            },
        );
        step("pass: legacy edit recovery", 1, &mut || {
            let _ = crate::edit_settlement_recovery::requeue_legacy_edits(&conn);
            let _ = crate::edit_settlement_recovery::mark_legacy_edits_for_review(&conn);
        });
        step("pass: bounded failed-row retries", 1, &mut || {
            retry_failed_terminal_context_items_limited(&conn, 3).unwrap();
            retry_failed_rate_limited_items_limited(&conn, 3).unwrap();
            retry_failed_invalid_fiscal_issued_at_items_limited(&conn, 3).unwrap();
            retry_failed_legacy_order_insert_items_limited(&conn, 3).unwrap();
            resolve_failed_payment_total_conflict_items_limited(&conn, 3).unwrap();
            retry_failed_customer_address_not_found_items_limited(&conn, 3).unwrap();
            retry_failed_customer_address_default_conflict_items_limited(&conn, 3).unwrap();
            retry_failed_table_session_local_placeholder_items_limited(&conn, 3).unwrap();
        });

        // A pass with nothing due: the per-pass maintenance alone.
        let conn = {
            let db = std::sync::Mutex::new(conn);
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            for round in ["first", "second"] {
                let started = std::time::Instant::now();
                runtime
                    .block_on(process_queue(&db, "http://127.0.0.1:9", "api-key"))
                    .unwrap();
                eprintln!(
                    "[{depth} rows] a pass with nothing due ({round}): {:.0} ms",
                    started.elapsed().as_secs_f64() * 1000.0
                );
            }
            db.into_inner().unwrap()
        };

        // A sampled pass with the till offline: 100 receipts are due,
        // their creates are not; each receipt waits for its create.
        const SAMPLE: i64 = 100;
        conn.execute(
            "UPDATE parity_sync_queue SET next_retry_at = NULL
                 WHERE id IN (SELECT id FROM parity_sync_queue
                              WHERE module_type = 'fiscal' ORDER BY created_at LIMIT ?1)",
            params![SAMPLE],
        )
        .unwrap();
        let db = std::sync::Mutex::new(conn);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let pass_started = std::time::Instant::now();
        runtime
            .block_on(process_queue(&db, "http://127.0.0.1:9", "api-key"))
            .unwrap();
        let pass_ms = pass_started.elapsed().as_secs_f64() * 1000.0;
        let conn = db.into_inner().unwrap();
        let waiting: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue
                     WHERE module_type = 'fiscal' AND attempts = 3 AND error_message = ?1",
                params![FISCAL_ORDER_WAIT_REASON],
                |row| row.get(0),
            )
            .unwrap();
        eprintln!(
            "[{depth} rows] offline pass of {SAMPLE} waiting receipts: {pass_ms:.0} ms \
                 ({:.1} ms per waiting row)",
            pass_ms / SAMPLE as f64,
        );
        assert_eq!(waiting, SAMPLE, "each waited without spending an attempt");
    }
}

// ── Offline week, wave 2 (22/10/2026): Ω1, Ω2, Ω3/Ω4 queue parts, Ω9, Ω13 ──

mod offline_week_wave2 {
    use super::*;

    const SHIFT_OK: &str = r#"{"success":true,"results":[{"shift_id":"SHIFT","status":"ok"}]}"#;

    fn shift_ok(shift_id: &str) -> MockResponse {
        MockResponse::json(207, SHIFT_OK.replace("SHIFT", shift_id))
    }

    fn queue_row(
        conn: &Connection,
        table_name: &str,
        record_id: &str,
        operation: &str,
        module_type: &str,
        data: Value,
    ) -> String {
        enqueue(
            conn,
            &EnqueueInput {
                table_name: table_name.to_string(),
                record_id: record_id.to_string(),
                operation: operation.to_string(),
                data: data.to_string(),
                organization_id: "org-1".to_string(),
                priority: Some(1),
                module_type: Some(module_type.to_string()),
                conflict_strategy: Some("manual".to_string()),
                version: Some(1),
            },
        )
        .expect("enqueue wave 2 row")
    }

    /// `(status, attempts, error_message, next_retry_at, claim_generation)`.
    fn state(
        conn: &Connection,
        id: &str,
    ) -> Option<(String, i64, Option<String>, Option<String>, i64)> {
        conn.query_row(
            "SELECT status, attempts, error_message, next_retry_at, claim_generation
                 FROM parity_sync_queue WHERE id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .expect("read wave 2 row")
    }

    fn set_created_at(conn: &Connection, id: &str, created_at: &str) {
        conn.execute(
            "UPDATE parity_sync_queue SET created_at = ?1 WHERE id = ?2",
            params![created_at, id],
        )
        .expect("set created_at");
    }

    fn make_due(conn: &Connection, id: &str) {
        conn.execute(
            "UPDATE parity_sync_queue SET next_retry_at = NULL WHERE id = ?1",
            params![id],
        )
        .expect("make due");
    }

    fn shift_open(conn: &Connection, shift_id: &str, staff_id: &str) -> String {
        queue_row(
            conn,
            "staff_shifts",
            shift_id,
            "INSERT",
            "shifts",
            json!({
                "shiftId": shift_id,
                "staffId": staff_id,
                "branchId": TEST_BRANCH_ID,
                "terminalId": TEST_TERMINAL_ID,
                "roleType": "cashier",
                "openingCash": 50.0,
                "checkInTime": "2026-10-21T08:00:00Z",
                "offline_check_in": true
            }),
        )
    }

    fn shift_close(conn: &Connection, shift_id: &str, staff_id: &str) -> String {
        queue_row(
            conn,
            "staff_shifts",
            shift_id,
            "UPDATE",
            "shifts",
            json!({
                "shiftId": shift_id,
                "staffId": staff_id,
                "branchId": TEST_BRANCH_ID,
                "terminalId": TEST_TERMINAL_ID,
                "checkOutTime": "2026-10-20T22:00:00Z",
                "closingCash": 120.0
            }),
        )
    }

    fn queue_z(conn: &Connection, z_report_id: &str, period_end: &str) -> String {
        queue_row(
            conn,
            "z_reports",
            z_report_id,
            "INSERT",
            "z_report",
            json!({
                "terminal_id": TEST_TERMINAL_ID,
                "branch_id": TEST_BRANCH_ID,
                "report_date": &period_end[..10],
                "report_data": { "periodEnd": period_end }
            }),
        )
    }

    fn claimed(conn: &Connection, id: &str) -> SyncQueueItem {
        conn.execute(
            "UPDATE parity_sync_queue
                 SET status = 'processing', claim_generation = claim_generation + 1
                 WHERE id = ?1",
            params![id],
        )
        .expect("claim");
        load_queue_row(conn, id).expect("load").expect("row")
    }

    async fn run_pass(
        conn: Connection,
        responses: Vec<MockResponse>,
    ) -> (Connection, SyncResult, Vec<CapturedRequest>) {
        let expected = responses.len();
        let conn = std::sync::Mutex::new(conn);
        let (base_url, mut requests, server) = spawn_mock_http_server(responses).await;
        let result = process_queue(&conn, &base_url, "api-key")
            .await
            .expect("process queue");
        let mut captured = Vec::new();
        for _ in 0..expected {
            if let Ok(Some(request)) =
                tokio::time::timeout(Duration::from_millis(500), requests.recv()).await
            {
                captured.push(request);
            }
        }
        server.abort();
        (conn.into_inner().expect("db"), result, captured)
    }

    /// A pass against a closed local port: every request fails on the
    /// network, as a till behind a router whose line is down.
    async fn run_offline_pass(conn: Connection) -> (Connection, SyncResult) {
        let conn = std::sync::Mutex::new(conn);
        let result = process_queue(&conn, "http://127.0.0.1:9", "api-key")
            .await
            .expect("process queue offline");
        (conn.into_inner().expect("db"), result)
    }

    // ── Ω2: no offline hammering ────────────────────────────────────────

    /// Measured before the fix (`desktop-offline-pass-probe`): 530 rows
    /// and an unreachable server took 18 minutes of DB lock per pass,
    /// every row claimed, sent and audited. One pass now makes one
    /// request and leaves the other rows exactly as they were.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_offline_pass_makes_one_request_and_leaves_the_rest_untouched() {
        clear_terminal_identity();
        let _keyring =
            crate::tests::fake_keyring::install_seeded([("terminal_id", TEST_TERMINAL_ID)]);
        let conn = test_connection();
        seed_terminal_context(&conn);
        conn.execute_batch("BEGIN").unwrap();
        for index in 0..500 {
            conn.execute(
                "INSERT INTO parity_sync_queue (
                         id, table_name, record_id, operation, data, organization_id,
                         created_at, attempts, retry_delay_ms, priority, module_type,
                         conflict_strategy, version, claim_generation, status
                     ) VALUES (?1, 'coupons', ?2, 'UPDATE', ?3, 'org-1', ?4, 0, 1000, 0,
                               'coupons', 'manual', 1, 0, 'pending')",
                params![
                    format!("offline-row-{index:03}"),
                    format!("coupon-{index:03}"),
                    json!({ "code": format!("WEEK{index:03}") }).to_string(),
                    format!("2026-10-20T08:{:02}:{:02}Z", index / 60, index % 60),
                ],
            )
            .unwrap();
            crate::group_scope::record_queue_scope(
                &conn,
                &format!("offline-row-{index:03}"),
                "coupons",
                "org-1",
            )
            .unwrap();
        }
        conn.execute_batch("COMMIT").unwrap();

        let (conn, result) = run_offline_pass(conn).await;

        assert!(result.stopped_on_transport_failure);
        assert_eq!(
            result.telemetry.replay_attempts, 1,
            "exactly one row was claimed"
        );
        assert_eq!(result.failed, 1);
        let (status, attempts, error, next, _) =
            state(&conn, "offline-row-000").expect("first row kept");
        assert_eq!((status.as_str(), attempts), ("pending", 1));
        assert_eq!(error.as_deref(), Some("NETWORK_ERROR"));
        assert!(next.is_some(), "it waits out its backoff");
        let untouched: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue
                     WHERE id <> 'offline-row-000'
                       AND status = 'pending' AND attempts = 0 AND claim_generation = 0
                       AND error_message IS NULL AND next_retry_at IS NULL
                       AND last_attempt IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            untouched, 499,
            "no other row was claimed, sent or rescheduled"
        );
        let audited: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_retry_schedule_audit_v1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(audited, 1, "one audit entry, for the one failed row");
    }

    /// A `503` is the transport failing too: the pass ends, like a 429,
    /// without pausing the origin. A `500` is the server's answer for
    /// that row and the pass goes on.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_503_ends_the_pass_and_a_500_does_not() {
        clear_terminal_identity();
        let _keyring =
            crate::tests::fake_keyring::install_seeded([("terminal_id", TEST_TERMINAL_ID)]);
        let conn = test_connection();
        seed_terminal_context(&conn);
        let first = queue_row(
            &conn,
            "coupons",
            "coupon-a",
            "UPDATE",
            "coupons",
            json!({"code":"A"}),
        );
        let second = queue_row(
            &conn,
            "coupons",
            "coupon-b",
            "UPDATE",
            "coupons",
            json!({"code":"B"}),
        );
        set_created_at(&conn, &first, "2026-10-20T08:00:00Z");
        set_created_at(&conn, &second, "2026-10-20T08:00:01Z");

        let (conn, result, requests) = run_pass(
            conn,
            vec![MockResponse::json(503, r#"{"error":"unavailable"}"#)],
        )
        .await;
        assert_eq!(requests.len(), 1);
        assert!(result.stopped_on_transport_failure);
        let (status, attempts, error, _, _) = state(&conn, &first).unwrap();
        assert_eq!((status.as_str(), attempts), ("pending", 1));
        assert_eq!(error.as_deref(), Some("HTTP_503_SERVER_ERROR"));
        let (_, attempts, _, _, generation) = state(&conn, &second).unwrap();
        assert_eq!(
            (attempts, generation),
            (0, 0),
            "the next row was never claimed"
        );

        make_due(&conn, &first);
        conn.execute(
            "UPDATE parity_sync_queue SET retry_delay_ms = 1000 WHERE id = ?1",
            params![first],
        )
        .unwrap();
        let (conn, result, requests) = run_pass(
            conn,
            vec![
                MockResponse::json(500, r#"{"error":"bug"}"#),
                MockResponse::json(200, r#"{"success":true}"#),
            ],
        )
        .await;
        assert_eq!(requests.len(), 2, "a 500 does not end the pass");
        assert!(!result.stopped_on_transport_failure);
        assert_eq!(result.processed, 1);
        assert!(state(&conn, &second).is_none());
    }

    /// The retry-schedule audit keeps at most 32 entries per queue row,
    /// trims on its `queue_id` index (migration v104), and leaves with
    /// its row.
    #[test]
    fn the_retry_schedule_audit_is_bounded_indexed_and_leaves_with_its_row() {
        let conn = test_connection();
        let id = queue_row(
            &conn,
            "coupons",
            "coupon-audit",
            "UPDATE",
            "coupons",
            json!({"code":"A"}),
        );
        for _ in 0..40 {
            audit_transient_schedule(&conn, &id, "transport_retry_scheduled").unwrap();
        }
        let count = |conn: &Connection, queue_id: &str| -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM sync_retry_schedule_audit_v1 WHERE queue_id = ?1",
                params![queue_id],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(count(&conn, &id), RETRY_SCHEDULE_AUDIT_ROWS_PER_QUEUE_ROW);

        let mut statement = conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {RETRY_SCHEDULE_AUDIT_TRIM_SQL}"
            ))
            .unwrap();
        let plan = statement
            .query_map(
                params![id, RETRY_SCHEDULE_AUDIT_ROWS_PER_QUEUE_ROW],
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join(" | ");
        drop(statement);
        assert!(
            plan.contains("idx_sync_retry_schedule_audit_queue"),
            "{plan}"
        );
        assert!(
            !plan.contains("SCAN sync_retry_schedule_audit_v1"),
            "{plan}"
        );

        conn.execute(
                "UPDATE parity_sync_queue SET status = 'processing', claim_generation = 3 WHERE id = ?1",
                params![id],
            )
            .unwrap();
        mark_success(&conn, &id, 3).unwrap();
        assert_eq!(count(&conn, &id), 0, "a synced row takes its audit with it");

        conn.execute(
                "INSERT INTO sync_retry_schedule_audit_v1
                    (queue_id, organization_id, before_json, outcome, created_at)
                 VALUES ('row-gone', 'org-1', '{}', 'transport_retry_scheduled', '2026-10-20T08:00:00Z')",
                [],
            )
            .unwrap();
        assert_eq!(prune_orphan_retry_schedule_audit(&conn).unwrap(), 1);
        assert_eq!(count(&conn, "row-gone"), 0);
    }

    // ── Ω1: the shift chain replays in order ────────────────────────────

    /// Day N's check-out fails once on the network. Day N+1's check-in of
    /// the same person is not sent before it (the server refused that
    /// order for good, `unresolved_shift`), spends no attempt waiting,
    /// and both land in order once the line is back.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_next_check_in_waits_for_the_previous_check_out_and_both_land() {
        clear_terminal_identity();
        let _keyring =
            crate::tests::fake_keyring::install_seeded([("terminal_id", TEST_TERMINAL_ID)]);
        let conn = test_connection();
        seed_terminal_context(&conn);
        let close = shift_close(&conn, "shift-day-1", "staff-1");
        let open = shift_open(&conn, "shift-day-2", "staff-1");
        set_created_at(&conn, &close, "2026-10-20T22:00:00Z");
        set_created_at(&conn, &open, "2026-10-21T08:00:00Z");

        // Offline: the check-out goes first, fails, and ends the pass.
        let (mut conn, first) = run_offline_pass(conn).await;
        assert!(first.stopped_on_transport_failure);
        let (status, attempts, error, _, _) = state(&conn, &close).unwrap();
        assert_eq!((status.as_str(), attempts), ("pending", 1));
        assert_eq!(error.as_deref(), Some("NETWORK_ERROR"));
        assert_eq!(state(&conn, &open).unwrap().1, 0);
        conn.execute(
            "UPDATE parity_sync_queue SET next_retry_at = ?1 WHERE id = ?2",
            params![
                (Utc::now() + ChronoDuration::seconds(60)).to_rfc3339(),
                close
            ],
        )
        .unwrap();

        // Still offline, the check-out in its backoff: the check-in is due
        // but waits for it. Nothing is sent (a send would have failed and
        // spent an attempt), so the pass does not stop on the network.
        for _ in 0..3 {
            make_due(&conn, &open);
            let (next_conn, waiting) = run_offline_pass(conn).await;
            conn = next_conn;
            assert!(!waiting.stopped_on_transport_failure);
        }
        let (status, attempts, error, next, _) = state(&conn, &open).unwrap();
        assert_eq!(
            (status.as_str(), attempts),
            ("pending", 0),
            "no attempt spent"
        );
        assert_eq!(error.as_deref(), Some(WAITING_FOR_EARLIER_SHIFT_REASON));
        assert!(next.is_some());

        // Back online: the check-out lands, wakes the check-in, and the
        // check-in lands in the same pass.
        make_due(&conn, &close);
        let (conn, online, requests) =
            run_pass(conn, vec![shift_ok("shift-day-1"), shift_ok("shift-day-2")]).await;
        assert_eq!(requests.len(), 2);
        let sent: Vec<Value> = requests
            .iter()
            .map(|request| serde_json::from_str::<Value>(&request.body).unwrap())
            .collect();
        assert_eq!(sent[0]["events"][0]["event_type"], "shift_close");
        assert_eq!(sent[0]["events"][0]["shift_id"], "shift-day-1");
        assert_eq!(sent[1]["events"][0]["event_type"], "shift_open");
        assert_eq!(sent[1]["events"][0]["shift_id"], "shift-day-2");
        assert_eq!(online.processed, 2);
        assert!(state(&conn, &close).is_none());
        assert!(state(&conn, &open).is_none());
    }

    /// Another person's earlier row, a failed earlier row of the same
    /// person, or a set-aside one does not hold a check-in.
    #[test]
    fn a_check_in_waits_only_for_the_same_persons_pending_earlier_rows() {
        let conn = test_connection();
        seed_terminal_context(&conn);
        let other = shift_close(&conn, "shift-other", "staff-2");
        set_created_at(&conn, &other, "2026-10-20T22:00:00Z");
        let open = shift_open(&conn, "shift-mine", "staff-1");
        set_created_at(&conn, &open, "2026-10-21T08:00:00Z");
        let item = load_queue_row(&conn, &open).unwrap().unwrap();
        assert!(matches!(
            prepare_request(&conn, &item).unwrap(),
            RequestPreparation::Ready(_)
        ));

        let mine = shift_close(&conn, "shift-earlier", "staff-1");
        set_created_at(&conn, &mine, "2026-10-20T23:00:00Z");
        assert!(matches!(
            prepare_request(&conn, &item).unwrap(),
            RequestPreparation::WaitingForEarlierShift { .. }
        ));

        conn.execute(
                "UPDATE parity_sync_queue SET status = 'failed', error_message = 'HTTP_422_CLIENT_ERROR' WHERE id = ?1",
                params![mine],
            )
            .unwrap();
        assert!(matches!(
            prepare_request(&conn, &item).unwrap(),
            RequestPreparation::Ready(_)
        ));

        // Pending again but set aside: it no longer holds the check-in.
        conn.execute(
            "INSERT INTO parity_sync_set_aside (
                     queue_id, table_name, record_id, reason_code, set_aside_by_staff_id,
                     set_aside_at, organization_id
                 ) VALUES (?1, 'staff_shifts', 'shift-earlier', 'manager_reviewed', 'manager-1',
                           '2026-10-21T09:00:00Z', 'org-1')",
            params![mine],
        )
        .unwrap();
        conn.execute(
            "UPDATE parity_sync_queue SET status = 'pending' WHERE id = ?1",
            params![mine],
        )
        .unwrap();
        assert!(matches!(
            prepare_request(&conn, &item).unwrap(),
            RequestPreparation::Ready(_)
        ));
    }

    /// A driver earning of a shift whose check-in is still queued waits
    /// for it, any number of passes, without spending an attempt, and
    /// looks again with the check-in's own next attempt.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_earning_of_a_queued_shift_waits_for_free() {
        clear_terminal_identity();
        let _keyring =
            crate::tests::fake_keyring::install_seeded([("terminal_id", TEST_TERMINAL_ID)]);
        let conn = test_connection();
        seed_terminal_context(&conn);
        let open = shift_open(&conn, "shift-driver", "driver-1");
        let open_next = Utc::now() + ChronoDuration::seconds(50);
        conn.execute(
                "UPDATE parity_sync_queue SET attempts = 1, error_message = 'NETWORK_ERROR', next_retry_at = ?1 WHERE id = ?2",
                params![open_next.to_rfc3339(), open],
            )
            .unwrap();
        let earning = queue_row(
            &conn,
            "driver_earnings",
            "earning-1",
            "INSERT",
            "financial",
            json!({
                "id": "earning-1",
                "driver_id": "driver-1",
                "staff_shift_id": "shift-driver",
                "total_earning": 3.5,
                "total_earning_cents": 350
            }),
        );

        let db = std::sync::Mutex::new(conn);
        for _ in 0..(MAX_DEFERRAL_CYCLES + 5) {
            make_due(&db.lock().unwrap(), &earning);
            process_queue(&db, "http://127.0.0.1:9", "api-key")
                .await
                .expect("process queue");
        }
        let conn = db.into_inner().unwrap();
        let (status, attempts, error, next, _) = state(&conn, &earning).unwrap();
        assert_eq!(
            (status.as_str(), attempts),
            ("pending", 0),
            "never a conflict, no attempt"
        );
        assert_eq!(error, Some(waiting_for_shift_open_reason("shift-driver")));
        let next = parse_queue_timestamp(&next.expect("rescheduled")).unwrap();
        assert_eq!(next, open_next, "it looks again with its check-in");
        assert_eq!(
            state(&conn, &open).unwrap().1,
            1,
            "the check-in kept its backoff"
        );
    }

    /// The rows that need their shift on the server: an order create, a
    /// driver earning, an expense, a staff payment (the paying cashier's
    /// shift) and a staff cash return (both shifts). A payment does not:
    /// it waits for its order.
    #[test]
    fn the_rows_of_a_shift_name_it() {
        let mut item = queue_item("orders", "INSERT", "order-1", json!({}));
        let names = |item: &SyncQueueItem, payload: Value| shift_ids_named_by(item, &payload);
        assert_eq!(names(&item, json!({"staffShiftId": "s-1"})), vec!["s-1"]);
        item.operation = "UPDATE".to_string();
        assert!(names(&item, json!({"staffShiftId": "s-1"})).is_empty());
        item.table_name = "shift_expenses".to_string();
        item.operation = "INSERT".to_string();
        assert_eq!(names(&item, json!({"shiftId": "s-2"})), vec!["s-2"]);
        item.table_name = "staff_payments".to_string();
        assert_eq!(
            names(
                &item,
                json!({"cashierShiftId": "s-3", "paidByCashierShiftId": "s-3"})
            ),
            vec!["s-3"]
        );
        item.table_name = "staff_order_cash_returns".to_string();
        assert_eq!(
            names(
                &item,
                json!({"source_staff_shift_id": "s-4", "receiving_cashier_shift_id": "s-5"})
            ),
            vec!["s-4", "s-5"]
        );
        item.table_name = "payments".to_string();
        assert!(names(&item, json!({"staffShiftId": "s-6"})).is_empty());
    }

    /// W7's per-item answers arrive inside the 207 with `retryable: true`
    /// (`SHIFT_NOT_SYNCED` per financial item, `SHIFT_PREDECESSOR_PENDING`
    /// per shift event). Each is a wait that spends no attempt: never a
    /// conflict, never failed for good, never "server wins", even when an
    /// answer forgets the flag.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_servers_shift_answers_are_waits_that_spend_no_attempt() {
        clear_terminal_identity();
        let _keyring =
            crate::tests::fake_keyring::install_seeded([("terminal_id", TEST_TERMINAL_ID)]);
        let conn = test_connection();
        seed_terminal_context(&conn);
        let earning = queue_row(
            &conn,
            "driver_earnings",
            "earning-elsewhere",
            "INSERT",
            "financial",
            json!({"id": "earning-elsewhere", "driver_id": "driver-9", "staff_shift_id": "shift-not-here"}),
        );
        let open = shift_open(&conn, "shift-after", "staff-7");
        set_created_at(&conn, &earning, "2026-10-21T08:00:00Z");
        set_created_at(&conn, &open, "2026-10-21T08:00:01Z");
        let (conn, result, requests) = run_pass(
                conn,
                vec![
                    MockResponse::json(
                        207,
                        r#"{"success":false,"results":[{"entity_type":"driver_earning","entity_id":"earning-elsewhere","success":false,"status":"error","code":"SHIFT_NOT_SYNCED","retryable":true,"message":"Driver staff shift was not found on the backend"}]}"#,
                    ),
                    MockResponse::json(
                        207,
                        r#"{"success":false,"results":[{"shift_id":"shift-after","status":"error","code":"SHIFT_PREDECESSOR_PENDING","retryable":false,"message":"An earlier shift of this person on this till is not closed yet"}]}"#,
                    ),
                ],
            )
            .await;
        assert_eq!(requests.len(), 2, "one request each, no follow-up lookup");
        assert_eq!(
            (result.conflicts, result.failed, result.processed),
            (0, 0, 0)
        );
        assert!(result.shift_conflicts.is_empty());
        for (id, code) in [
            (&earning, SHIFT_NOT_SYNCED),
            (&open, SHIFT_PREDECESSOR_PENDING),
        ] {
            let (status, attempts, error, next, _) = state(&conn, id).expect("kept");
            assert_eq!((status.as_str(), attempts), ("pending", 0), "{code}");
            assert_eq!(error, Some(waiting_on_server_shift_reason(code)));
            assert!(next.is_some(), "{code} waits with its own backoff");
        }
        let delay: i64 = conn
            .query_row(
                "SELECT retry_delay_ms FROM parity_sync_queue WHERE id = ?1",
                params![earning],
                |row| row.get(0),
            )
            .unwrap();
        assert!(delay >= 2_000, "the backoff grows: {delay}");

        // It may wait forever (the shift never reaches the server): a
        // manager may set it aside.
        set_aside_queue_row(&conn, &earning, "manager-1", "shift_never_synced").unwrap();
    }

    /// When the check-in the server waits for is still queued here, the
    /// row waits for that row, woken when it lands.
    #[test]
    fn a_predecessor_answer_waits_for_the_queued_earlier_shift() {
        let conn = test_connection();
        seed_terminal_context(&conn);
        let earlier = shift_close(&conn, "shift-n", "staff-1");
        set_created_at(&conn, &earlier, "2026-10-20T22:00:00Z");
        let open = shift_open(&conn, "shift-n1", "staff-1");
        set_created_at(&conn, &open, "2026-10-21T08:00:00Z");
        let item = claimed(&conn, &open);
        apply_shift_wait_answer(&conn, &item, SHIFT_PREDECESSOR_PENDING).unwrap();
        let (status, attempts, error, _, _) = state(&conn, &open).unwrap();
        assert_eq!((status.as_str(), attempts), ("pending", 0));
        assert_eq!(error.as_deref(), Some(WAITING_FOR_EARLIER_SHIFT_REASON));

        // The earlier row lands: the check-in is due at once.
        let landed = claimed(&conn, &earlier);
        mark_success(&conn, &earlier, landed.claim_generation).unwrap();
        wake_rows_after_success(&conn, &landed).unwrap();
        assert_eq!(state(&conn, &open).unwrap().3, None);
    }

    /// The top-level sibling of the parent-order wait still recognises a
    /// shift code in a 409 body; any other 409 is left to its own arms.
    #[test]
    fn a_409_naming_a_shift_wait_code_is_a_shift_wait() {
        assert_eq!(
            shift_parent_wait_response_code(409, r#"{"code":"SHIFT_NOT_SYNCED","retryable":true}"#),
            Some(SHIFT_NOT_SYNCED.to_string())
        );
        assert_eq!(
            shift_parent_wait_response_code(409, r#"{"error":{"code":"order_shift_not_synced"}}"#),
            Some(ORDER_SHIFT_NOT_SYNCED.to_string())
        );
        assert!(shift_parent_wait_response_code(409, r#"{"code":"DUPLICATE"}"#).is_none());
        assert!(shift_parent_wait_response_code(500, r#"{"code":"SHIFT_NOT_SYNCED"}"#).is_none());
    }

    /// W8's 7-day test: after a week of offline retries the day-1 opening
    /// sat in a long backoff and its own close went out first. The server
    /// then recorded the shift closed and answered the opening `skipped`,
    /// so its `offline_check_in` re-check never ran. A close now waits
    /// for its shift's opening, for free, and follows it in the same pass.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_shifts_close_never_overtakes_its_own_opening() {
        clear_terminal_identity();
        let _keyring =
            crate::tests::fake_keyring::install_seeded([("terminal_id", TEST_TERMINAL_ID)]);
        let conn = test_connection();
        seed_terminal_context(&conn);
        let open = shift_open(&conn, "shift-week", "staff-1");
        let close = shift_close(&conn, "shift-week", "staff-1");
        set_created_at(&conn, &open, "2026-10-14T08:00:00Z");
        set_created_at(&conn, &close, "2026-10-14T22:00:00Z");
        // A week of offline retries: the opening is deep in its backoff.
        let open_next = Utc::now() + ChronoDuration::seconds(600);
        conn.execute(
            "UPDATE parity_sync_queue SET attempts = 15, error_message = 'NETWORK_ERROR',
                        retry_delay_ms = 60000, next_retry_at = ?1
                 WHERE id = ?2",
            params![open_next.to_rfc3339(), open],
        )
        .unwrap();

        // The close is due, the opening is not: the close waits, sending
        // nothing (a send would have failed on the closed port).
        let (conn, waiting) = run_offline_pass(conn).await;
        assert!(!waiting.stopped_on_transport_failure, "nothing was sent");
        let (status, attempts, error, next, _) = state(&conn, &close).unwrap();
        assert_eq!(
            (status.as_str(), attempts),
            ("pending", 0),
            "no attempt spent"
        );
        assert_eq!(error, Some(waiting_for_shift_open_reason("shift-week")));
        let next = parse_queue_timestamp(&next.expect("rescheduled")).unwrap();
        assert_eq!(next, open_next, "it looks again with its opening");
        assert_eq!(
            state(&conn, &open).unwrap().1,
            15,
            "the opening kept its backoff"
        );

        // The line is back and the opening is due: the opening goes first,
        // wakes its close, and the close follows in the same pass.
        make_due(&conn, &open);
        let (conn, online, requests) =
            run_pass(conn, vec![shift_ok("shift-week"), shift_ok("shift-week")]).await;
        assert_eq!(requests.len(), 2);
        let sent: Vec<Value> = requests
            .iter()
            .map(|request| serde_json::from_str::<Value>(&request.body).unwrap())
            .collect();
        assert_eq!(sent[0]["events"][0]["event_type"], "shift_open");
        assert_eq!(sent[0]["events"][0]["data"]["offline_check_in"], true);
        assert_eq!(sent[1]["events"][0]["event_type"], "shift_close");
        assert_eq!(online.processed, 2);
        assert!(state(&conn, &open).is_none());
        assert!(state(&conn, &close).is_none());
    }

    /// A close waiting on an opening refused for good belongs to that
    /// opening's group: once the opening is set aside, the close may be.
    #[test]
    fn a_close_waiting_on_a_refused_opening_is_in_its_group() {
        let conn = test_connection();
        seed_terminal_context(&conn);
        let open = shift_open(&conn, "shift-refused-close", "staff-4");
        conn.execute(
                "UPDATE parity_sync_queue SET status = 'failed',
                        error_message = 'PARITY_ITEM_REJECTED:OFFLINE_CHECK_IN_CONFLICT: unresolved_shift'
                 WHERE id = ?1",
                params![open],
            )
            .unwrap();
        let close = shift_close(&conn, "shift-refused-close", "staff-4");
        let item = claimed(&conn, &close);
        let RequestPreparation::WaitingForShiftOpen { reason, shift_id } =
            prepare_request(&conn, &item).unwrap()
        else {
            panic!("the close waits for its opening");
        };
        assert_eq!(shift_id, "shift-refused-close");
        mark_waiting_for_shift_open(&conn, &item.id, &reason, item.claim_generation, &shift_id)
            .unwrap();
        assert_eq!(
            rows_waiting_on_queue_row(&conn, &open).unwrap(),
            vec![close.clone()]
        );
        assert_eq!(
            set_aside_queue_row(&conn, &close, "manager-1", "check_in_refused").unwrap_err(),
            "SET_ASIDE_NOT_ELIGIBLE"
        );
        set_aside_queue_row(&conn, &open, "manager-1", "check_in_refused").unwrap();
        set_aside_queue_row(&conn, &close, "manager-1", "check_in_refused").unwrap();
    }

    /// Setting aside the last row a Z waits for sends the Z in the next
    /// pass instead of at its 15 s recheck.
    #[test]
    fn a_set_aside_wakes_the_z_that_waited_for_it() {
        let conn = test_connection();
        seed_terminal_context(&conn);
        let z = queue_z(&conn, "z-woken", "2026-10-21T23:00:00Z");
        let payment = queue_row(
            &conn,
            "payments",
            "pay-woken",
            "INSERT",
            "payment",
            json!({"paymentId": "pay-woken", "orderId": "order-woken", "amount": 5.0}),
        );
        set_created_at(&conn, &payment, "2026-10-21T12:00:00Z");
        conn.execute(
            "UPDATE parity_sync_queue SET status = 'failed', attempts = 1,
                        error_message = 'HTTP_422_CLIENT_ERROR'
                 WHERE id = ?1",
            params![payment],
        )
        .unwrap();
        conn.execute(
            "UPDATE parity_sync_queue SET error_message = ?1, next_retry_at = ?2 WHERE id = ?3",
            params![
                WAITING_FOR_WINDOW_MONEY_REASON,
                (Utc::now() + ChronoDuration::seconds(15)).to_rfc3339(),
                z
            ],
        )
        .unwrap();

        set_aside_queue_row(&conn, &payment, "manager-1", "manager_reviewed").unwrap();
        assert_eq!(state(&conn, &z).unwrap().3, None, "the Z is due at once");
    }

    // ── Ω11: an order create waits for its checkout's loyalty release ───

    fn queue_loyalty_release(conn: &Connection, tx_id: &str, checkout_id: &str) -> String {
        enqueue(
            conn,
            &EnqueueInput {
                table_name: "loyalty_transactions".to_string(),
                record_id: tx_id.to_string(),
                operation: "DELETE".to_string(),
                data: json!({
                    "id": tx_id,
                    "transaction_type": "release",
                    "customer_id": "customer-1",
                    "organization_id": "org-1",
                    "order_id": checkout_id,
                    "points": -100,
                    "created_at": "2026-10-21T12:00:00Z"
                })
                .to_string(),
                organization_id: "org-1".to_string(),
                priority: Some(2),
                module_type: Some("loyalty".to_string()),
                conflict_strategy: Some("manual".to_string()),
                version: Some(1),
            },
        )
        .expect("enqueue loyalty release")
    }

    fn is_waiting_for_release(preparation: &RequestPreparation) -> bool {
        matches!(
            preparation,
            RequestPreparation::WaitingForParent { reason }
                if reason.starts_with(LOYALTY_WAITING_FOR_RELEASE)
        )
    }

    /// W10's order race: a checkout's points were released offline (a
    /// queued RELEASE op), then the same checkout was saved without them.
    /// Had the order's create reached the server first, the release would
    /// get `LOYALTY_ORDER_EXISTS` and the customer would lose the points.
    /// The create now waits for the release, spends no attempt, and is
    /// woken when the release lands, is settled for good or set aside.
    #[test]
    fn an_order_create_waits_for_its_checkouts_loyalty_release() {
        let conn = test_connection();
        seed_terminal_context(&conn);
        conn.execute(
            "INSERT INTO orders (id, client_request_id, items, total_amount, total_amount_cents,
                                     status, sync_status, created_at, updated_at)
                 VALUES ('order-loyalty', 'checkout-1', '[]', 9.0, 900, 'pending', 'pending',
                         datetime('now'), datetime('now'))",
            [],
        )
        .unwrap();
        let release = queue_loyalty_release(&conn, "loyalty-release-1", "checkout-1");
        let order = queue_row(
            &conn,
            "orders",
            "order-loyalty",
            "INSERT",
            "orders",
            json!({"orderId": "order-loyalty", "totalAmount": 9.0}),
        );
        let order_item = load_queue_row(&conn, &order).unwrap().unwrap();
        assert!(is_waiting_for_release(
            &prepare_request(&conn, &order_item).unwrap()
        ));

        // Another checkout's release does not hold it.
        let other = queue_loyalty_release(&conn, "loyalty-release-2", "checkout-2");
        conn.execute(
            "DELETE FROM parity_sync_queue WHERE id = ?1",
            params![release],
        )
        .unwrap();
        assert!(!is_waiting_for_release(
            &prepare_request(&conn, &order_item).unwrap()
        ));
        conn.execute(
            "DELETE FROM parity_sync_queue WHERE id = ?1",
            params![other],
        )
        .unwrap();

        // The wait spends no attempt; the release landing wakes it.
        let release = queue_loyalty_release(&conn, "loyalty-release-3", "checkout-1");
        let waiting = claimed(&conn, &order);
        let RequestPreparation::WaitingForParent { reason } =
            prepare_request(&conn, &waiting).unwrap()
        else {
            panic!("the order create waits for its release");
        };
        assert_eq!(reason, waiting_for_loyalty_release_reason("checkout-1"));
        mark_waiting_for_parent(&conn, &waiting.id, &reason, waiting.claim_generation).unwrap();
        let (status, attempts, _, next, _) = state(&conn, &order).unwrap();
        assert_eq!((status.as_str(), attempts), ("pending", 0));
        assert!(next.is_some());
        let landed = claimed(&conn, &release);
        mark_success(&conn, &release, landed.claim_generation).unwrap();
        wake_rows_after_success(&conn, &landed).unwrap();
        assert_eq!(state(&conn, &order).unwrap().3, None, "due at once");
        assert!(!is_waiting_for_release(
            &prepare_request(&conn, &order_item).unwrap()
        ));

        // Settled for good (`LOYALTY_ORDER_EXISTS`, the loop's retire arm):
        // the order is woken the same way.
        let release = queue_loyalty_release(&conn, "loyalty-release-4", "checkout-1");
        let waiting = claimed(&conn, &order);
        mark_waiting_for_parent(&conn, &waiting.id, &reason, waiting.claim_generation).unwrap();
        let settled = claimed(&conn, &release);
        retire_ended_loyalty_item(&conn, &settled).unwrap();
        wake_rows_after_success(&conn, &settled).unwrap();
        assert_eq!(state(&conn, &order).unwrap().3, None);

        // A failed release (it is the row Health shows) and a set-aside
        // one no longer hold the order.
        let release = queue_loyalty_release(&conn, "loyalty-release-5", "checkout-1");
        conn.execute(
                "UPDATE parity_sync_queue SET status = 'failed', error_message = 'HTTP_400_CLIENT_ERROR' WHERE id = ?1",
                params![release],
            )
            .unwrap();
        assert!(!is_waiting_for_release(
            &prepare_request(&conn, &order_item).unwrap()
        ));
        set_aside_queue_row(&conn, &release, "manager-1", "manager_reviewed").unwrap();
        conn.execute(
            "UPDATE parity_sync_queue SET status = 'pending' WHERE id = ?1",
            params![release],
        )
        .unwrap();
        assert!(!is_waiting_for_release(
            &prepare_request(&conn, &order_item).unwrap()
        ));
    }

    // ── Ω3: the Zs reach the server in window order ─────────────────────

    /// A Z waits for the Z before it, then for the money, shift and drawer
    /// rows of its own window; neither spends an attempt. Money after its
    /// cutoff and money set aside do not hold it.
    #[test]
    fn a_z_waits_for_the_z_before_it_and_for_its_window() {
        let conn = test_connection();
        seed_terminal_context(&conn);
        let z1 = queue_z(&conn, "z-day-1", "2026-10-20T23:00:00Z");
        let z2 = queue_z(&conn, "z-day-2", "2026-10-21T23:00:00Z");
        let later = load_queue_row(&conn, &z2).unwrap().unwrap();
        let earlier = load_queue_row(&conn, &z1).unwrap().unwrap();
        assert!(matches!(
            prepare_request(&conn, &later).unwrap(),
            RequestPreparation::WaitingForEarlierZ { .. }
        ));
        assert!(
            matches!(
                prepare_request(&conn, &earlier).unwrap(),
                RequestPreparation::Ready(_)
            ),
            "the earlier Z does not wait for the later one"
        );

        // Day 1's Z reached the server.
        conn.execute("DELETE FROM parity_sync_queue WHERE id = ?1", params![z1])
            .unwrap();
        let payment = queue_row(
            &conn,
            "payments",
            "pay-day-2",
            "INSERT",
            "payment",
            json!({"paymentId": "pay-day-2", "orderId": "order-day-2", "amount": 5.0}),
        );
        set_created_at(&conn, &payment, "2026-10-21T12:00:00Z");
        assert!(matches!(
            prepare_request(&conn, &later).unwrap(),
            RequestPreparation::WaitingForWindowMoney { .. }
        ));

        set_created_at(&conn, &payment, "2026-10-22T09:00:00Z");
        assert!(
            matches!(
                prepare_request(&conn, &later).unwrap(),
                RequestPreparation::Ready(_)
            ),
            "the next day's money does not hold day 2's Z"
        );

        set_created_at(&conn, &payment, "2026-10-21T12:00:00Z");
        conn.execute(
            "UPDATE parity_sync_queue SET status = 'failed', attempts = 1,
                        error_message = 'HTTP_422_CLIENT_ERROR'
                 WHERE id = ?1",
            params![payment],
        )
        .unwrap();
        assert!(
            matches!(
                prepare_request(&conn, &later).unwrap(),
                RequestPreparation::WaitingForWindowMoney { .. }
            ),
            "a refused payment of the window holds it"
        );
        set_aside_queue_row(&conn, &payment, "manager-1", "manager_reviewed").unwrap();
        assert!(
            matches!(
                prepare_request(&conn, &later).unwrap(),
                RequestPreparation::Ready(_)
            ),
            "a set-aside payment no longer holds it"
        );
    }

    /// The Z waiting for its window goes out in the same pass as the last
    /// row of that window, never before it, and spends no attempt.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_z_goes_out_right_after_the_last_row_of_its_window() {
        clear_terminal_identity();
        let _keyring =
            crate::tests::fake_keyring::install_seeded([("terminal_id", TEST_TERMINAL_ID)]);
        let conn = test_connection();
        seed_terminal_context(&conn);
        let z = queue_z(&conn, "z-window", "2026-10-21T23:00:00Z");
        let close = shift_close(&conn, "shift-window", "staff-1");
        set_created_at(&conn, &z, "2026-10-21T23:00:00Z");
        set_created_at(&conn, &close, "2026-10-21T22:00:00Z");
        // The close is in its backoff: the Z is claimed first and waits.
        conn.execute(
            "UPDATE parity_sync_queue SET attempts = 1, next_retry_at = ?1 WHERE id = ?2",
            params![
                (Utc::now() + ChronoDuration::seconds(30)).to_rfc3339(),
                close
            ],
        )
        .unwrap();
        let (conn, waiting) = run_offline_pass(conn).await;
        assert!(!waiting.stopped_on_transport_failure, "the Z sent nothing");
        let (status, attempts, error, _, _) = state(&conn, &z).unwrap();
        assert_eq!((status.as_str(), attempts), ("pending", 0));
        assert_eq!(error.as_deref(), Some(WAITING_FOR_WINDOW_MONEY_REASON));

        make_due(&conn, &close);
        let (conn, online, requests) = run_pass(
            conn,
            vec![
                shift_ok("shift-window"),
                MockResponse::json(200, r#"{"success":true,"id":"server-z"}"#),
            ],
        )
        .await;
        assert_eq!(requests.len(), 2);
        assert!(requests[0]
            .request_line
            .starts_with("POST /api/pos/shifts/sync"));
        assert!(requests[1]
            .request_line
            .starts_with("POST /api/pos/z-report/submit"));
        assert_eq!(online.processed, 2);
        assert!(state(&conn, &z).is_none());
    }

    // ── Ω4: unknown conflicts are kept; set aside is explicit ───────────

    /// An unknown 409 used to resolve "server wins" and delete the row:
    /// the record never reached the server. It now parks as a conflict,
    /// `UNKNOWN_CONFLICT_REVIEW`, kept for review and set-aside.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_unknown_409_parks_for_review_instead_of_deleting_the_row() {
        clear_terminal_identity();
        let _keyring =
            crate::tests::fake_keyring::install_seeded([("terminal_id", TEST_TERMINAL_ID)]);
        let conn = test_connection();
        seed_terminal_context(&conn);
        let coupon = enqueue(
            &conn,
            &EnqueueInput {
                table_name: "coupons".to_string(),
                record_id: "coupon-409".to_string(),
                operation: "UPDATE".to_string(),
                data: json!({"code": "SUMMER"}).to_string(),
                organization_id: "org-1".to_string(),
                priority: Some(0),
                module_type: Some("coupons".to_string()),
                conflict_strategy: Some("server-wins".to_string()),
                version: Some(1),
            },
        )
        .unwrap();
        let (conn, result, _) = run_pass(
            conn,
            vec![
                MockResponse::json(409, r#"{"success":false,"error":"Coupon is locked"}"#),
                MockResponse::json(404, r#"{"success":false}"#),
            ],
        )
        .await;
        assert_eq!((result.processed, result.conflicts), (0, 1));
        let (status, _, error, _, _) = state(&conn, &coupon).expect("the row is kept");
        assert_eq!(status, "conflict");
        assert_eq!(error.as_deref(), Some(UNKNOWN_CONFLICT_REVIEW));
    }

    /// A table's live status is still "server wins": the server owns it.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_table_status_409_still_resolves_server_wins() {
        clear_terminal_identity();
        let _keyring =
            crate::tests::fake_keyring::install_seeded([("terminal_id", TEST_TERMINAL_ID)]);
        let conn = test_connection();
        seed_terminal_context(&conn);
        let table = enqueue(
            &conn,
            &EnqueueInput {
                table_name: "restaurant_tables".to_string(),
                record_id: "table-7".to_string(),
                operation: "UPDATE".to_string(),
                data: json!({"status": "occupied", "updated_at": "2026-10-21T10:00:00Z"})
                    .to_string(),
                organization_id: "org-1".to_string(),
                priority: Some(0),
                module_type: Some("operations".to_string()),
                conflict_strategy: Some("server-wins".to_string()),
                version: Some(1),
            },
        )
        .unwrap();
        let (conn, result, _) = run_pass(
            conn,
            vec![
                MockResponse::json(409, r#"{"success":false,"error":"Table changed"}"#),
                MockResponse::json(404, r#"{"success":false}"#),
            ],
        )
        .await;
        assert_eq!(result.processed, 1);
        assert!(state(&conn, &table).is_none());
    }

    fn refused_payment(conn: &Connection, payment_id: &str) -> String {
        let id = queue_row(
            conn,
            "payments",
            payment_id,
            "INSERT",
            "payment",
            json!({"paymentId": payment_id, "orderId": "order-refused", "amount": 7.0}),
        );
        conn.execute(
            "UPDATE parity_sync_queue SET status = 'failed', attempts = 1,
                        error_message = 'HTTP_422_CLIENT_ERROR:POS_ORDER_CUSTOMER_UNKNOWN'
                 WHERE id = ?1",
            params![id],
        )
        .unwrap();
        id
    }

    /// A set-aside row stays in the queue with its status and payload,
    /// listed with who, when and why, audited, and never claimed, retried
    /// or revived; undoing it brings it back to the Z gates.
    #[test]
    fn a_set_aside_row_is_kept_audited_and_never_sent_until_undone() {
        let conn = test_connection();
        seed_terminal_context(&conn);
        crate::db::set_setting(&conn, "terminal", "organization_id", "org-1").unwrap();
        let id = refused_payment(&conn, "pay-refused");
        let before: (String, String, i64) = conn
            .query_row(
                "SELECT status, data, attempts FROM parity_sync_queue WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(get_closeout_blocking_status(&conn).unwrap().failed, 1);

        let entry = set_aside_queue_row(&conn, &id, "manager-1", "manager_reviewed").unwrap();
        assert_eq!(entry.queue_id, id);
        assert_eq!(entry.table_name, "payments");
        assert_eq!(entry.reason_code, "manager_reviewed");
        assert_eq!(entry.set_aside_by_staff_id, "manager-1");
        assert!(entry
            .server_message
            .as_deref()
            .is_some_and(|message| message.starts_with("HTTP_422_CLIENT_ERROR")));
        assert_eq!(list_set_aside_entries(&conn).unwrap(), vec![entry.clone()]);
        let after: (String, String, i64) = conn
            .query_row(
                "SELECT status, data, attempts FROM parity_sync_queue WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(after, before, "the row keeps its status and payload");
        let audited: (String, String, Option<String>) = conn
            .query_row(
                "SELECT action_id, issue_code, actor_staff_id FROM recovery_action_log
                     WHERE entity_id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            audited,
            (
                "parity_set_aside".to_string(),
                "manager_reviewed".to_string(),
                Some("manager-1".to_string())
            )
        );
        assert_eq!(
            get_closeout_blocking_status(&conn).unwrap().failed,
            0,
            "out of the Z gate"
        );
        assert_eq!(
            set_aside_queue_row(&conn, &id, "manager-1", "manager_reviewed").unwrap_err(),
            "SET_ASIDE_ALREADY"
        );

        // Every retry path skips it.
        assert_eq!(retry_items_by_module(&conn, "payment").unwrap().retried, 0);
        assert_eq!(
            renderer_retry_items_by_module(&conn, "payment")
                .unwrap()
                .retried,
            0
        );
        assert!(renderer_retryable_item_ids_by_module(&conn, "payment", 10)
            .unwrap()
            .is_empty());
        assert_eq!(
            renderer_retry_item(&conn, &id).unwrap_err(),
            PARITY_ITEM_SET_ASIDE
        );
        assert_eq!(retry_item(&conn, &id).unwrap_err(), PARITY_ITEM_SET_ASIDE);
        assert_eq!(
            renderer_retry_and_dequeue_exact(&conn, &id).unwrap_err(),
            PARITY_ITEM_SET_ASIDE
        );
        assert_eq!(
            clear_unsynced_items(&conn, "payments", "pay-refused").unwrap(),
            0
        );
        conn.execute(
                "UPDATE parity_sync_queue SET status = 'failed', attempts = ?1, error_message = 'NETWORK_ERROR' WHERE id = ?2",
                params![MAX_RETRY_ATTEMPTS, id],
            )
            .unwrap();
        resume_exhausted_transport_items(&conn).unwrap();
        assert_eq!(
            state(&conn, &id).unwrap().0,
            "failed",
            "never revived on its own"
        );
        // Even revived by some other path, it is never claimed.
        conn.execute(
            "UPDATE parity_sync_queue SET status = 'pending', next_retry_at = NULL WHERE id = ?1",
            params![id],
        )
        .unwrap();
        assert!(dequeue(&conn).unwrap().is_none());
        assert!(renderer_dequeue(&conn).unwrap().is_none());

        undo_set_aside(&conn, &id, "manager-2").unwrap();
        assert!(list_set_aside_entries(&conn).unwrap().is_empty());
        let undo_audit: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM recovery_action_log
                     WHERE entity_id = ?1 AND action_id = 'parity_set_aside_undo'
                       AND actor_staff_id = 'manager-2'",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(undo_audit, 1);
        assert_eq!(
            dequeue(&conn).unwrap().map(|item| item.id),
            Some(id.clone())
        );
        assert_eq!(
            undo_set_aside(&conn, &id, "manager-2").unwrap_err(),
            "SET_ASIDE_NOT_FOUND"
        );
    }

    /// Set aside is for a record refused for good that holds a Z: not a
    /// pending row, a transport failure, a server error or a customer
    /// directory row, and never without a manager and a reason.
    #[test]
    fn only_a_row_refused_for_good_may_be_set_aside() {
        let conn = test_connection();
        seed_terminal_context(&conn);
        let id = refused_payment(&conn, "pay-eligible");
        assert_eq!(
            set_aside_queue_row(&conn, &id, " ", "manager_reviewed").unwrap_err(),
            "SET_ASIDE_STAFF_REQUIRED"
        );
        assert_eq!(
            set_aside_queue_row(&conn, &id, "manager-1", " ;; ").unwrap_err(),
            "SET_ASIDE_REASON_INVALID"
        );
        assert_eq!(
            bounded_set_aside_reason("Deferred too many times (50×)").as_deref(),
            Some("Deferred_too_many_times__50")
        );
        assert_eq!(
            set_aside_queue_row(&conn, "missing", "manager-1", "manager_reviewed").unwrap_err(),
            "SET_ASIDE_NOT_FOUND"
        );
        for (status, error) in [
            ("pending", None),
            ("failed", Some("NETWORK_ERROR")),
            ("failed", Some("HTTP_500_SERVER_ERROR")),
            ("failed", Some("HTTP_429_RATE_LIMITED")),
            (
                "failed",
                Some("Parity sync request is missing terminal_id context"),
            ),
            ("processing", None),
        ] {
            conn.execute(
                "UPDATE parity_sync_queue SET status = ?1, error_message = ?2 WHERE id = ?3",
                params![status, error, id],
            )
            .unwrap();
            assert_eq!(
                set_aside_queue_row(&conn, &id, "manager-1", "manager_reviewed").unwrap_err(),
                "SET_ASIDE_NOT_ELIGIBLE",
                "{status} {error:?}"
            );
        }
        let customer = enqueue_test_item(
            &conn,
            "customers",
            "INSERT",
            "customer-refused",
            json!({"name": "Refused"}),
        );
        conn.execute(
                "UPDATE parity_sync_queue SET status = 'failed', error_message = 'HTTP_400_CLIENT_ERROR:INVALID_PHONE' WHERE id = ?1",
                params![customer],
            )
            .unwrap();
        assert_eq!(
            set_aside_queue_row(&conn, &customer, "manager-1", "manager_reviewed").unwrap_err(),
            "SET_ASIDE_NOT_A_Z_GATE"
        );
        // An unknown conflict and a refused offline check-in are eligible.
        for error in [
            UNKNOWN_CONFLICT_REVIEW,
            "PARITY_ITEM_REJECTED:OFFLINE_CHECK_IN_CONFLICT: refused",
        ] {
            conn.execute(
                    "UPDATE parity_sync_queue SET status = 'conflict', error_message = ?1 WHERE id = ?2",
                    params![error, id],
                )
                .unwrap();
            set_aside_queue_row(&conn, &id, "manager-1", "manager_reviewed").unwrap();
            undo_set_aside(&conn, &id, "manager-1").unwrap();
        }
    }

    /// A refused check-in and the rows that can only wait on it form one
    /// group: once the check-in is set aside, each of them may be too.
    #[test]
    fn the_rows_of_a_refused_check_in_can_be_set_aside_with_it() {
        let conn = test_connection();
        seed_terminal_context(&conn);
        let open = shift_open(&conn, "shift-refused", "staff-3");
        conn.execute(
                "UPDATE parity_sync_queue SET status = 'failed',
                        error_message = 'PARITY_ITEM_REJECTED:OFFLINE_CHECK_IN_CONFLICT: active_shift_elsewhere'
                 WHERE id = ?1",
                params![open],
            )
            .unwrap();
        let expense = queue_row(
            &conn,
            "shift_expenses",
            "expense-refused",
            "INSERT",
            "financial",
            json!({"expenseId": "expense-refused", "shiftId": "shift-refused", "staffId": "staff-3", "amount": 4.0}),
        );
        let item = claimed(&conn, &expense);
        let RequestPreparation::WaitingForShiftOpen { reason, shift_id } =
            prepare_request(&conn, &item).unwrap()
        else {
            panic!("the expense waits for its check-in");
        };
        mark_waiting_for_shift_open(&conn, &item.id, &reason, item.claim_generation, &shift_id)
            .unwrap();
        let (_, attempts, _, next, _) = state(&conn, &expense).unwrap();
        assert_eq!(attempts, 0);
        let next = parse_queue_timestamp(&next.unwrap()).unwrap();
        assert!(
            next > Utc::now() + ChronoDuration::seconds(SHIFT_OPEN_REFUSED_RECHECK_SECS - 10),
            "a refused check-in is looked at rarely"
        );

        assert_eq!(
            set_aside_queue_row(&conn, &expense, "manager-1", "check_in_refused").unwrap_err(),
            "SET_ASIDE_NOT_ELIGIBLE",
            "not before its check-in"
        );
        assert_eq!(
            rows_waiting_on_queue_row(&conn, &open).unwrap(),
            vec![expense.clone()]
        );
        set_aside_queue_row(&conn, &open, "manager-1", "check_in_refused").unwrap();
        set_aside_queue_row(&conn, &expense, "manager-1", "check_in_refused").unwrap();
        assert!(rows_waiting_on_queue_row(&conn, &open).unwrap().is_empty());
    }

    // ── Ω9: the monetary class ──────────────────────────────────────────

    /// Driver earnings, expenses and staff payments are `financial` rows:
    /// money, with the 5 min retry cap and the monetary dead-letter notice.
    #[test]
    fn financial_rows_are_money() {
        assert_eq!(
            monetary_dead_letter_category("financial"),
            Some(MonetaryDeadLetterCategory::Financial)
        );
        assert_eq!(
            compute_next_retry_delay_ms(MAX_MONETARY_RETRY_DELAY_MS, "financial"),
            MAX_MONETARY_RETRY_DELAY_MS
        );
        let conn = test_connection();
        let id = queue_row(
            &conn,
            "shift_expenses",
            "expense-dead",
            "INSERT",
            "financial",
            json!({"expenseId": "expense-dead", "shiftId": "shift-x", "amount": 2.0}),
        );
        conn.execute(
                "UPDATE parity_sync_queue SET status = 'processing', attempts = ?1, claim_generation = 4 WHERE id = ?2",
                params![MAX_RETRY_ATTEMPTS - 1, id],
            )
            .unwrap();
        let outcome = mark_failure(&conn, &id, "HTTP_422_CLIENT_ERROR", 4).unwrap();
        assert!(outcome.transitioned_to_dead_letter);
        assert_eq!(
            serde_json::to_value(outcome.monetary_notice.expect("notice")).unwrap(),
            json!({ "category": "financial" })
        );
    }

    // ── Ω13: the till's own time of money ───────────────────────────────

    /// Payment and refund bodies carry `clientOccurredAt`: the local row's
    /// `created_at`, normalized to RFC 3339 UTC (a SQLite
    /// `YYYY-MM-DD HH:MM:SS` value is stored as NULL by the server).
    #[test]
    fn payment_and_refund_bodies_carry_the_tills_own_time() {
        let conn = test_connection();
        seed_terminal_context(&conn);
        conn.execute_batch(
                "INSERT INTO orders (id, supabase_id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
                 VALUES ('order-time', '33333333-3333-4333-8333-333333333333', '[]', 9.0, 900, 'completed', 'synced', datetime('now'), datetime('now'));
                 INSERT INTO order_payments (id, order_id, method, amount, amount_cents, currency, status, sync_status, sync_state, remote_payment_id, created_at, updated_at)
                 VALUES ('pay-time', 'order-time', 'cash', 9.0, 900, 'EUR', 'completed', 'synced', 'applied', '44444444-4444-4444-8444-444444444444', '2026-10-15 08:30:00', datetime('now'));",
            )
            .unwrap();
        let payment = queue_item(
            "payments",
            "INSERT",
            "pay-time",
            json!({"paymentId": "pay-time", "orderId": "order-time", "amount": 9.0, "method": "cash"}),
        );
        let RequestPreparation::Ready(spec) = prepare_payment_request(
            &conn,
            &payment,
            &serde_json::from_str(&payment.data).unwrap(),
            TEST_TERMINAL_ID,
        )
        .unwrap() else {
            panic!("the payment is ready");
        };
        let body: Value = serde_json::from_str(spec.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["clientOccurredAt"], "2026-10-15T08:30:00.000Z");

        // The payment reached the server before its refund is sent.
        conn.execute(
                "UPDATE order_payments SET sync_state = 'applied', sync_status = 'synced' WHERE id = 'pay-time'",
                [],
            )
            .unwrap();
        conn.execute(
                "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, reason, created_at, updated_at)
                 VALUES ('adj-time', 'pay-time', 'order-time', 'refund', 2.0, 'Cold', '2026-10-15T09:45:00+03:00', datetime('now'))",
                [],
            )
            .unwrap();
        let adjustment = queue_item(
            "payment_adjustments",
            "INSERT",
            "adj-time",
            json!({"adjustmentId": "adj-time", "paymentId": "pay-time", "orderId": "order-time", "adjustmentType": "refund", "amount": 2.0, "reason": "Cold"}),
        );
        let spec = match prepare_adjustment_request(
            &conn,
            &adjustment,
            &serde_json::from_str(&adjustment.data).unwrap(),
            TEST_TERMINAL_ID,
        )
        .unwrap()
        {
            RequestPreparation::Ready(spec) => spec,
            other => panic!("the refund is ready: {other:?}"),
        };
        let body: Value = serde_json::from_str(spec.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["clientOccurredAt"], "2026-10-15T06:45:00.000Z");
    }
}
