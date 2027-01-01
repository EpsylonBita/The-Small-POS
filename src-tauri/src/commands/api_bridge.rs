use chrono::Utc;
use rusqlite::OptionalExtension;
use serde_json::Value;
use tauri::Manager;

use crate::database_lock::run_blocking_command;
use crate::{api, db, value_str};
#[cfg(test)]
use crate::{read_local_json, write_local_json};

const ADMIN_API_CACHE_PREFIX: &str = "admin_api_get::";

#[derive(Debug)]
struct AdminFetchCompatPayload {
    path: String,
    options: serde_json::Value,
}

fn normalize_admin_fetch_body(body: Option<serde_json::Value>) -> Option<serde_json::Value> {
    body.map(|value| match value {
        serde_json::Value::String(ref serialized) => {
            serde_json::from_str(serialized).unwrap_or(value)
        }
        _ => value,
    })
}

fn table_mutation_outcome_payload(
    code: &str,
    reason: &str,
    status: Option<u16>,
) -> serde_json::Value {
    let prefix = format!("{code}: ");
    let reason = reason.strip_prefix(&prefix).unwrap_or(reason);
    serde_json::json!({"success":false,"error":format!("{code}: {reason}"),"code":code,"queued":code=="TABLE_MUTATION_RETAINED","status":status})
}

fn table_mutation_failure_payload(
    conn: &rusqlite::Connection,
    original: &crate::sync_queue::SyncQueueItem,
    error: &api::AdminFetchError,
) -> Result<serde_json::Value, String> {
    let waiting = crate::sync_queue::is_table_session_close_waiting_payment_response(
        error.status().unwrap_or(0),
        &error.to_string(),
        original,
    );
    let refused = !waiting
        && original.claim_generation == 1
        && original.attempts == 0
        && matches!(error.status(), Some(400 | 403 | 409 | 422));
    let reason = if waiting {
        "Waiting for local table payment sync".to_string()
    } else if refused {
        format!(
            "HTTP {}: TABLE_MUTATION_FIRST_DISPATCH_REFUSED {error}",
            error.status().unwrap()
        )
    } else {
        error.to_string()
    };
    let quarantined=match crate::sync_queue::fail_table_mutation(conn,original,&reason,refused) {
        Ok(count)=>count,
        Err(_)=>return Ok(table_mutation_outcome_payload("TABLE_MUTATION_RETAINED","The original remains saved, but retry bookkeeping could not be updated. Recover the saved original in Sync Health.",error.status())),
    };
    if crate::sync_queue::table_mutation_was_refused(conn, original)? {
        let mut answer = table_mutation_outcome_payload(
            "TABLE_MUTATION_REFUSED",
            &format!(
                "{error}. Batch stopped; {quarantined} unattempted later items were quarantined."
            ),
            error.status(),
        );
        answer["batch"] = serde_json::json!({"quarantined_count":quarantined});
        return Ok(answer);
    }
    if crate::sync_queue::table_mutation_is_unresolved(conn, original)? {
        return Ok(table_mutation_outcome_payload(
            "TABLE_MUTATION_RETAINED",
            &format!("The saved original is awaiting confirmation. {error}"),
            error.status(),
        ));
    }
    Ok(table_mutation_outcome_payload("TABLE_MUTATION_BLOCKED","The saved original is no longer available for this claimant; refresh the canonical checks before another action.",error.status()))
}

#[cfg(test)]
mod table_mutation_wire_tests {
    use super::*;
    use serde_json::{json, Value};
    const SESSION: &str = "11111111-1111-4111-8111-111111111111";
    const BRANCH: &str = "22222222-2222-4222-8222-222222222222";
    const TERMINAL: &str = "33333333-3333-4333-8333-333333333333";
    fn fixture() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::run_migrations_for_test(&conn);
        crate::sync_queue::create_tables(&conn).unwrap();
        for (key, value) in [
            ("__ignore_keyring", "1"),
            ("organization_id", "org-1"),
            ("branch_id", BRANCH),
            ("terminal_id", TERMINAL),
        ] {
            crate::db::set_setting(&conn, "terminal", key, value).unwrap();
        }
        conn
    }
    fn retain(conn: &rusqlite::Connection, body: &Value) -> crate::sync_queue::SyncQueueItem {
        crate::sync_queue::retain_table_mutation(
            conn,
            "PATCH",
            &format!("/api/pos/table-sessions/{SESSION}"),
            Some(body),
            "org-1",
            BRANCH,
            TERMINAL,
        )
        .unwrap()
        .unwrap()
    }
    #[test]
    fn entitlement_routes_never_adopt_a_generic_legacy_cache() {
        for path in [
            "/api/pos/modules/enabled?terminal_id=till",
            "/api/pos/modules/sync",
            "/api/pos/settings/till",
            "/api/pos/bootstrap",
        ] {
            assert!(is_module_entitlement_route(path));
            assert!(!is_cacheable_admin_get("GET", path));
        }
        assert!(!is_module_entitlement_route("/api/pos/suppliers"));
    }

    #[test]
    fn table_mutation_wire_serialized_patch_and_transfer_are_retained_before_transport() {
        for (method, suffix, body) in [
            (
                "PATCH",
                "",
                json!({"action":"set_guest_count","guest_count":3,"client_event_id":"patch-original"}),
            ),
            (
                "POST",
                "/items/transfer",
                json!({"order_item_id":"line","quantity":1,"target_table_id":"44444444-4444-4444-8444-444444444444","client_event_id":"transfer-original"}),
            ),
        ] {
            let conn = fixture();
            let parsed=parse_admin_fetch_payload(Some(json!({"path":format!("/api/pos/table-sessions/{SESSION}{suffix}"),"options":{"method":method,"body":body.to_string()}})),None).unwrap();
            let normalized =
                normalize_admin_fetch_body(parsed.options.get("body").cloned()).unwrap();
            assert_eq!(normalized, body);
            let original = crate::sync_queue::retain_table_mutation(
                &conn,
                method,
                &parsed.path,
                Some(&normalized),
                "org-1",
                BRANCH,
                TERMINAL,
            )
            .unwrap()
            .unwrap();
            let saved: Value = serde_json::from_str(&original.data).unwrap();
            assert_eq!(saved["client_event_id"], body["client_event_id"]);
            assert_eq!(original.status, "processing");
            assert_eq!(crate::sync_queue::get_length(&conn).unwrap(), 1);
        }
    }
    #[test]
    fn table_mutation_wire_close_waits_on_both_canonical_outstanding_money_spellings() {
        for message in [
            "Cannot close a table session with outstanding money",
            "Cannot close a table session with an outstanding balance",
        ] {
            let conn = fixture();
            let body = json!({"action":"close","status":"closed","force":false,"client_event_id":"original-close"});
            let original = retain(&conn, &body);
            let error = api::AdminFetchError::from_http_response_for_test(
                409,
                &json!({"success":false,"error":message}).to_string(),
            );
            let answer = table_mutation_failure_payload(&conn, &original, &error).unwrap();
            assert_eq!(answer["code"], "TABLE_MUTATION_RETAINED");
            assert_eq!(answer["queued"], true);
            assert!(!crate::sync_queue::table_mutation_was_refused(&conn, &original).unwrap());
            let saved: String = conn
                .query_row(
                    "SELECT data FROM parity_sync_queue WHERE id=?1",
                    [&original.id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(saved, original.data);
        }
    }
    #[test]
    fn table_mutation_wire_balance_words_cannot_downgrade_auth_or_non_close_refusal() {
        for (status, action) in [(403, "close"), (409, "set_guest_count")] {
            let conn = fixture();
            let original = retain(
                &conn,
                &json!({"action":action,"guest_count":2,"client_event_id":"original"}),
            );
            let error = api::AdminFetchError::from_http_response_for_test(
                status,
                r#"{"success":false,"error":"Cannot close a table session with an outstanding balance"}"#,
            );
            let answer = table_mutation_failure_payload(&conn, &original, &error).unwrap();
            assert_eq!(answer["code"], "TABLE_MUTATION_REFUSED");
            assert!(crate::sync_queue::table_mutation_was_refused(&conn, &original).unwrap());
        }
    }
    #[test]
    fn table_mutation_wire_5xx_timeout_and_later_auth_denial_keep_explicit_original() {
        for error in [
            api::AdminFetchError::transport("Connection timeout"),
            api::AdminFetchError::from_http_response_for_test(
                500,
                r#"{"success":false,"error":"TABLE_MUTATION_FIRST_DISPATCH_REFUSED network timeout"}"#,
            ),
        ] {
            let conn = fixture();
            let body = json!({"action":"close","client_event_id":"original"});
            let original = retain(&conn, &body);
            let answer = table_mutation_failure_payload(&conn, &original, &error).unwrap();
            assert_eq!(answer["code"], "TABLE_MUTATION_RETAINED");
            assert_eq!(answer["queued"], true);
            assert!(answer["error"]
                .as_str()
                .unwrap()
                .starts_with("TABLE_MUTATION_RETAINED:"));
            assert!(!crate::sync_queue::table_mutation_was_refused(&conn, &original).unwrap());
            let retry = retain(&conn, &body);
            assert_eq!(retry.data, original.data);
            let denial = table_mutation_failure_payload(
                &conn,
                &retry,
                &api::AdminFetchError::from_http_response_for_test(
                    403,
                    r#"{"success":false,"error":"authorization revoked"}"#,
                ),
            )
            .unwrap();
            assert_eq!(denial["code"], "TABLE_MUTATION_RETAINED");
            assert_eq!(denial["queued"], true);
        }
    }
    #[test]
    fn table_mutation_wire_first_refusal_does_not_trust_server_network_words() {
        let conn = fixture();
        let original = retain(
            &conn,
            &json!({"action":"close","client_event_id":"original"}),
        );
        let answer = table_mutation_failure_payload(
            &conn,
            &original,
            &api::AdminFetchError::from_http_response_for_test(
                409,
                r#"{"success":false,"error":"network timeout conflict"}"#,
            ),
        )
        .unwrap();
        assert_eq!(answer["code"], "TABLE_MUTATION_REFUSED");
        assert_eq!(answer["queued"], false);
        assert!(answer["error"]
            .as_str()
            .unwrap()
            .starts_with("TABLE_MUTATION_REFUSED:"));
        assert!(crate::sync_queue::table_mutation_was_refused(&conn, &original).unwrap());
    }
    #[test]
    fn table_mutation_wire_late_first_4xx_respects_newer_claim() {
        let conn = fixture();
        let body = json!({"action":"close","client_event_id":"original"});
        let old = retain(&conn, &body);
        crate::sync_queue::fail_table_mutation(&conn, &old, "unknown timeout", false).unwrap();
        let current = retain(&conn, &body);
        let answer = table_mutation_failure_payload(
            &conn,
            &old,
            &api::AdminFetchError::from_http_response_for_test(
                409,
                r#"{"success":false,"error":"conflict"}"#,
            ),
        )
        .unwrap();
        assert_eq!(answer["code"], "TABLE_MUTATION_RETAINED");
        assert_eq!(answer["queued"], true);
        let generation: i64 = conn
            .query_row(
                "SELECT claim_generation FROM parity_sync_queue WHERE id=?1",
                [&current.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(generation, current.claim_generation);
        assert!(!crate::sync_queue::table_mutation_was_refused(&conn, &old).unwrap());
    }
    #[test]
    fn table_mutation_wire_retry_bookkeeping_failure_keeps_retained_outcome() {
        let conn = fixture();
        let original = retain(
            &conn,
            &json!({"action":"close","client_event_id":"original"}),
        );
        conn.execute_batch("CREATE TRIGGER refuse_bookkeeping BEFORE UPDATE ON parity_sync_queue BEGIN SELECT RAISE(ABORT,'write failed'); END;").unwrap();
        let answer = table_mutation_failure_payload(
            &conn,
            &original,
            &api::AdminFetchError::transport("timeout"),
        )
        .unwrap();
        assert_eq!(answer["code"], "TABLE_MUTATION_RETAINED");
        assert_eq!(answer["queued"], true);
        assert!(crate::sync_queue::table_mutation_is_unresolved(&conn, &original).unwrap());
    }

    #[test]
    fn table_mutation_wire_refused_batch_exposes_only_proven_quarantine_count() {
        let conn = fixture();
        let bodies:Vec<_>=(0..2).map(|index|json!({"source_session_id":SESSION,"target_table_id":"44444444-4444-4444-8444-444444444444","order_item_id":"line","quantity":1,"client_batch_id":"wire-batch","client_batch_index":index,"client_event_id":format!("wire-event-{index}")})).collect();
        let inputs: Vec<_> = bodies
            .iter()
            .map(|body| crate::sync_queue::EnqueueInput {
                table_name: "restaurant_table_session_item_transfers".into(),
                record_id: SESSION.into(),
                operation: "INSERT".into(),
                data: body.to_string(),
                organization_id: "org-1".into(),
                module_type: Some("table_service".into()),
                priority: Some(0),
                conflict_strategy: Some("server-wins".into()),
                version: Some(1),
            })
            .collect();
        crate::sync_queue::enqueue_table_transfer_batch(&conn, &inputs).unwrap();
        let original = crate::sync_queue::retain_table_mutation(
            &conn,
            "POST",
            &format!("/api/pos/table-sessions/{SESSION}/items/transfer"),
            Some(&bodies[0]),
            "org-1",
            BRANCH,
            TERMINAL,
        )
        .unwrap()
        .unwrap();
        let answer = table_mutation_failure_payload(
            &conn,
            &original,
            &api::AdminFetchError::from_http_response_for_test(
                409,
                r#"{"success":false,"error":"network conflict"}"#,
            ),
        )
        .unwrap();
        assert_eq!(answer["code"], "TABLE_MUTATION_REFUSED");
        assert_eq!(answer["queued"], false);
        assert_eq!(answer["batch"]["quarantined_count"], 1);
    }
}

fn merge_json_options(base: serde_json::Value, overlay: serde_json::Value) -> serde_json::Value {
    match (base, overlay) {
        (serde_json::Value::Object(mut left), serde_json::Value::Object(right)) => {
            for (key, value) in right {
                left.insert(key, value);
            }
            serde_json::Value::Object(left)
        }
        (serde_json::Value::Object(left), serde_json::Value::Null) => {
            serde_json::Value::Object(left)
        }
        (_, value) => value,
    }
}

fn parse_admin_fetch_payload(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
) -> Result<AdminFetchCompatPayload, String> {
    let mut path: Option<String> = None;
    let mut options = serde_json::json!({});

    match arg0 {
        Some(serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                path = Some(trimmed.to_string());
            }
        }
        Some(serde_json::Value::Object(mut obj)) => {
            let payload = serde_json::Value::Object(obj.clone());
            path = value_str(&payload, &["path", "apiPath", "api_path", "endpoint"]);
            if let Some(nested_options) = obj.remove("options") {
                options = nested_options;
            } else {
                obj.remove("path");
                obj.remove("apiPath");
                obj.remove("api_path");
                obj.remove("endpoint");
                if !obj.is_empty() {
                    options = serde_json::Value::Object(obj);
                }
            }
        }
        _ => {}
    }

    if let Some(arg1_value) = arg1 {
        match arg1_value {
            serde_json::Value::String(s) => {
                if path.is_none() {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        path = Some(trimmed.to_string());
                    }
                }
            }
            value @ serde_json::Value::Object(_) => {
                options = merge_json_options(options, value);
            }
            serde_json::Value::Null => {}
            _ => {}
        }
    }

    let path = path.ok_or("Missing API path")?;
    let options = if options.is_object() {
        options
    } else {
        serde_json::json!({})
    };

    Ok(AdminFetchCompatPayload { path, options })
}

fn canonical_admin_route(path: &str) -> &str {
    path.split(['?', '#'])
        .next()
        .unwrap_or(path)
        .trim_end_matches('/')
}

fn is_caller_id_admin_route(path: &str) -> bool {
    let route = canonical_admin_route(path);
    route == "/api/pos/caller-id" || route.starts_with("/api/pos/caller-id/")
}

/// The customer directory, a customer search, one customer and its addresses:
/// personal data a privacy erasure (tombstone) must reach. This cache is not
/// tombstone-aware, so an erased customer stayed on the till inside every
/// saved search answer, with no expiry, and was served offline (14/10/2026).
/// They are never saved here; offline, the customer search reads
/// `customer_cache_v1`, which tombstones clean.
fn is_customer_admin_route(path: &str) -> bool {
    let route = canonical_admin_route(path);
    route == "/api/pos/customers" || route.starts_with("/api/pos/customers/")
}

fn decode_admin_route_once(route: &str) -> String {
    fn hex_value(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }

    let bytes = route.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
            {
                decoded.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn normalized_admin_route(path: &str) -> Option<String> {
    let mut decoded = canonical_admin_route(path).to_string();
    for _ in 0..8 {
        let next = decode_admin_route_once(&decoded);
        if next == decoded {
            break;
        }
        decoded = next;
    }
    if decode_admin_route_once(&decoded) != decoded {
        return None;
    }
    let decoded_route = decoded.split(['?', '#']).next().unwrap_or(decoded.as_str());
    if decoded_route.contains('\\') {
        return None;
    }
    let mut collapsed = String::with_capacity(decoded_route.len());
    for segment in decoded_route.split('/') {
        match segment {
            "" | "." => continue,
            ".." => return None,
            _ => {
                collapsed.push('/');
                collapsed.push_str(segment);
            }
        }
    }
    if collapsed.is_empty() {
        collapsed.push('/');
    }
    Some(collapsed)
}

fn is_repair_admin_route(path: &str) -> bool {
    let Some(route) = normalized_admin_route(path) else {
        return true;
    };
    route == "/api/pos/repairs" || route.starts_with("/api/pos/repairs/")
}

fn validate_generic_admin_fetch(_method: &str, path: &str) -> Result<(), &'static str> {
    if is_ai_receptionist_route(path) {
        return Err("AI_RECEPTIONIST_SCOPED_REQUEST_REQUIRED");
    }
    if is_repair_admin_route(path) {
        Err("REPAIR_TYPED_TRANSPORT_REQUIRED")
    } else {
        Ok(())
    }
}

/// True when the GET carries an `updated_since` delta cursor
/// (procurement-loop Task 10.1: `/api/pos/purchase-orders?updated_since=...`).
/// Delta pulls are point-in-time diffs: serving one from cache is
/// semantically wrong (the caller advances its cursor from `serverTime`),
/// and every sync cycle uses a fresh cursor value, so caching them would
/// also grow `local_settings` by one dead row per cycle forever. The
/// canonical (cursorless) path stays cacheable for offline fallback.
fn is_delta_cursor_admin_get(path: &str) -> bool {
    path.split_once('?')
        .map(|(_, query)| {
            query
                .split('&')
                .any(|pair| pair.starts_with("updated_since="))
        })
        .unwrap_or(false)
}

// Entitlements and module-bearing bootstrap/settings have dedicated scoped owners.
// Never serve an organization/group-wide generic response saved by an earlier build.
fn is_module_entitlement_route(path: &str) -> bool {
    let route = canonical_admin_route(path);
    route == "/api/pos/modules"
        || route.starts_with("/api/pos/modules/")
        || route == "/api/pos/bootstrap"
        || route.starts_with("/api/pos/settings/")
}

fn is_cacheable_admin_get(method: &str, path: &str) -> bool {
    let route = canonical_admin_route(path);
    let snapshot_page = matches!(
        route,
        "/api/pos/inventory"
            | "/api/pos/products"
            | "/api/pos/product-categories"
            | "/api/pos/loyalty/customers"
            | "/api/pos/sync/inventory_items"
            | "/api/pos/sync/retail_products"
    ) && path.split_once('?').is_some_and(|(_, query)| {
        query
            .split('&')
            .any(|part| matches!(part.split('=').next(), Some("offset" | "limit")))
    });
    method.eq_ignore_ascii_case("GET")
        && route.starts_with("/api/pos/")
        && !route.contains("/api/pos/auth")
        && !route.contains("/api/pos/updates")
        && !is_module_entitlement_route(path)
        // Platform availability must be live: a cached open/closed value can
        // mislead the operator after another device changes the shop status.
        && route != "/api/pos/platforms"
        && !route.starts_with("/api/pos/platforms/")
        // Gift card balances and redemptions are live money state; a cached
        // response must never stand in for them offline.
        && route != "/api/pos/gift-cards"
        && !route.starts_with("/api/pos/gift-cards/")
        // Manual card admission is decided only by a fresh server answer
        // (ManualCardAdmissionService refuses a cached one): caching it would
        // only store a stale answer nothing may use (review 06/10/2026).
        && route != "/api/pos/payments/manual-admission"
        // A Main's phone shifts gate its Z and its cashier's close (founder
        // rule 13/10/2026): a cached answer could show "no phone shift open"
        // while one is, and let either through offline.
        && route != "/api/pos/shifts/unit-readiness"
        // This response is personal to a verified staff session. Its durable
        // journal belongs to the service inbox; a terminal-wide GET cache must
        // never substitute another actor's snapshot or retain authorization.
        && route != "/api/pos/waiter-service-requests"
        && !route.starts_with("/api/pos/waiter-service-requests/")
        && !is_ai_receptionist_route(path)
        && !is_caller_id_admin_route(path)
        && !is_customer_admin_route(path)
        && !is_repair_admin_route(path)
        && !is_delta_cursor_admin_get(path)
        // Version fences and their pages must represent current server state.
        // Module snapshot owners retain the prior complete local snapshot on
        // outage; substituting individual cached pages can mix revisions.
        && route != "/api/pos/sync-version"
        && !snapshot_page
}

fn waiter_service_staff_session<'a>(
    method: &str,
    path: &str,
    options: &'a serde_json::Value,
) -> Result<Option<&'a str>, &'static str> {
    let waiter_service = matches!(method, "GET" | "POST")
        && canonical_admin_route(path) == "/api/pos/waiter-service-requests";
    let ai_receptionist = method == "POST" && ai_receptionist_handled_route(path);
    if !waiter_service && !ai_receptionist {
        return Ok(None);
    }
    let invalid = if ai_receptionist {
        "AI_RECEPTIONIST_STAFF_SESSION_REQUIRED"
    } else {
        "SERVICE_STAFF_SESSION_INVALID"
    };
    let Some(headers) = options.get("headers").and_then(|value| value.as_object()) else {
        return Ok(None);
    };
    let mut values = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("x-staff-session-id"));
    let Some((_, value)) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(invalid);
    }
    let session = value.as_str().ok_or(invalid)?;
    let parsed = uuid::Uuid::parse_str(session).map_err(|_| invalid)?;
    if parsed.to_string() != session.to_ascii_lowercase() {
        return Err(invalid);
    }
    Ok(Some(session))
}

fn is_ai_receptionist_route(path: &str) -> bool {
    canonical_admin_route(path).starts_with("/api/pos/ai-receptionist/")
}

fn ai_receptionist_handled_route(path: &str) -> bool {
    path.strip_prefix("/api/pos/ai-receptionist/messages/")
        .and_then(|path| path.strip_suffix("/handled"))
        .is_some_and(|id| {
            uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id.to_ascii_lowercase())
        })
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct AiReceptionistRequest {
    token: String,
    path: String,
    method: String,
    headers: Option<Value>,
    staff_id: Option<String>,
}

fn receptionist_hosted_session(
    db: &db::DbState,
    scope: &crate::support::guards::Scope,
    staff_id: &str,
) -> Option<String> {
    let staff_id = uuid::Uuid::parse_str(staff_id).ok()?.to_string();
    let now = chrono::Utc::now();
    let session = crate::hosted_staff_sessions::usable(&staff_id, now)?;
    if session.staff_id != staff_id
        || session.terminal_id != scope.terminal_id
        || session.checked_in_at > now
    {
        return None;
    }
    let conn = db.conn.lock().ok()?;
    let (marked, opened_at): (bool, String) = conn
        .query_row(
            "SELECT instr(COALESCE(notes,''), '[OPENED_BY_SUPPORT]') != 0, check_in_time
             FROM staff_shifts WHERE staff_id = ?1 AND terminal_id = ?2 AND branch_id = ?3 AND status = 'active'",
            rusqlite::params![staff_id, scope.terminal_id, scope.branch_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok()?;
    crate::auth::shift_can_lend_authority(
        &staff_id,
        &scope.terminal_id,
        marked,
        &opened_at,
        now,
        || Some(&session),
    )
    .then_some(session.session_id)
}

#[tauri::command]
pub(crate) async fn ai_receptionist_request(arg0: AiReceptionistRequest) -> Result<Value, String> {
    use crate::ai_receptionist::{active_scope, INBOX_PATH};
    use crate::main_thread::state;

    let unavailable = "AI_RECEPTIONIST_UNAVAILABLE";
    let handled = arg0.method == "POST" && ai_receptionist_handled_route(&arg0.path);
    if !handled && !(arg0.method == "GET" && arg0.path == INBOX_PATH) {
        return Err(unavailable.into());
    }
    let headers = serde_json::json!({"headers": arg0.headers});
    let provided_session = match waiter_service_staff_session(&arg0.method, &arg0.path, &headers) {
        Ok(session) => session,
        Err(code) => return Ok(serde_json::json!({"success":false,"code":code})),
    };
    let token = arg0.token;
    // Workers borrow managed state through the main-thread bridge; they never own an app handle.
    let read_scope = move |token: String| {
        run_blocking_command("ai_receptionist_request_scope", move || {
            let db = state::<db::DbState>();
            let sync = state::<std::sync::Arc<crate::sync::SyncState>>();
            active_scope(&db, &sync, Some(&token))
        })
    };
    let scope = read_scope(token.clone()).await?;
    let hosted_session = if let Some(staff_id) = arg0.staff_id.filter(|_| handled) {
        let scope = scope.clone();
        run_blocking_command("ai_receptionist_request_session", move || {
            Ok::<_, String>(receptionist_hosted_session(
                &state::<db::DbState>(),
                &scope,
                &staff_id,
            ))
        })
        .await?
    } else {
        None
    };
    let session = hosted_session.as_deref().or(provided_session);
    if handled && session.is_none() {
        return Ok(
            serde_json::json!({"success":false,"code":"AI_RECEPTIONIST_STAFF_SESSION_REQUIRED"}),
        );
    }
    let db = state::<db::DbState>();
    let (url, key) = crate::resolve_admin_endpoint(Some(&db))
        .await
        .map_err(|_| unavailable)?;
    // The endpoint resolver owns the key. Also prove its current managed
    // identity agrees with the observation before sending the fixed request.
    for (setting, expected) in [
        ("terminal_id", &scope.terminal_id),
        ("organization_id", &scope.organization_id),
        ("branch_id", &scope.branch_id),
    ] {
        if !crate::storage::get_credential_strict(setting)
            .is_ok_and(|value| value.is_some_and(|value| value.as_str() == expected.as_str()))
        {
            return Err(unavailable.into());
        }
    }
    if read_scope(token.clone()).await? != scope {
        return Err(unavailable.into());
    }
    let result = api::fetch_ai_receptionist(
        &url,
        &key,
        &arg0.path,
        &arg0.method,
        &scope.terminal_id,
        session,
    )
    .await;
    if read_scope(token).await? != scope {
        return Err(unavailable.into());
    }
    // Error bodies can contain arbitrary text. Return only the closed codes
    // the inbox handles. This dispatch has no queue, cache or auth-reset path.
    match result {
        Ok(data) => Ok(serde_json::json!({"success":true,"source":"remote","data":data})),
        Err(error) => {
            let code = match error.code() {
                Some("AI_RECEPTIONIST_STAFF_SESSION_REQUIRED") => {
                    "AI_RECEPTIONIST_STAFF_SESSION_REQUIRED"
                }
                Some("AI_RECEPTIONIST_MESSAGE_NOT_FOUND") => "AI_RECEPTIONIST_MESSAGE_NOT_FOUND",
                Some("AI_RECEPTIONIST_TERMINAL_REQUIRED") => "AI_RECEPTIONIST_TERMINAL_REQUIRED",
                Some("AI_RECEPTIONIST_INACTIVE") => "AI_RECEPTIONIST_INACTIVE",
                Some("PLUGIN_REQUIRED") => "PLUGIN_REQUIRED",
                _ => unavailable,
            };
            Ok(serde_json::json!({"success":false,"code":code}))
        }
    }
}

async fn admin_fetch_with_request_headers(
    db: &db::DbState,
    path: &str,
    method: &str,
    body: Option<serde_json::Value>,
    options: &serde_json::Value,
) -> Result<serde_json::Value, api::AdminFetchError> {
    if supplier_invoice_command(method, path) {
        let identity = {
            let conn = db
                .conn
                .lock()
                .map_err(|_| "SUPPLIER_STAFF_SESSION_REQUIRED")?;
            supplier_invoice_identity(&conn, options)
        };
        // Preview is read-only and is also our capability response. A legacy
        // draft has no ticket; preserve its old online behavior. A new ticket,
        // manual invoice or invoice PO command requires hosted identity locally
        // before dispatch, and the server independently verifies it.
        let required = supplier_invoice_requires_session(path, body.as_ref());
        if identity.is_err() && !required {
            return crate::admin_fetch_detailed(Some(db), path, method, body).await;
        }
        let (session, action_key) = identity?;
        crate::validate_admin_api_path(path)?;
        let (admin_url, api_key) = crate::resolve_admin_endpoint(Some(db)).await?;
        // The generic bridge ignores arbitrary headers. Only these two values
        // may cross this fixed supplier boundary; the session never enters JS.
        return api::fetch_raw_from_admin_detailed(
            &admin_url,
            &api_key,
            path,
            method,
            "application/json",
            &[
                ("x-staff-session-id", &session),
                ("idempotency-key", &action_key),
            ],
            serde_json::to_vec(&body.unwrap_or(Value::Null)).map_err(|e| e.to_string())?,
        )
        .await;
    }
    let session = waiter_service_staff_session(method, path, options).map_err(str::to_string)?;
    if let Some(session) = session {
        crate::validate_admin_api_path(path)?;
        let (admin_url, api_key) = crate::resolve_admin_endpoint(Some(db)).await?;
        api::fetch_from_admin_detailed_with_staff_session(
            &admin_url,
            &api_key,
            path,
            method,
            body,
            Some(session),
            api::DEFAULT_TIMEOUT,
        )
        .await
    } else {
        crate::admin_fetch_detailed(Some(db), path, method, body).await
    }
}

fn supplier_invoice_command(method: &str, path: &str) -> bool {
    method == "POST"
        && matches!(
            canonical_admin_route(path),
            "/api/pos/suppliers/import/preview"
                | "/api/pos/suppliers/import/commit"
                | "/api/pos/supplier-invoices"
        )
}

fn supplier_invoice_requires_session(path: &str, body: Option<&Value>) -> bool {
    canonical_admin_route(path) == "/api/pos/supplier-invoices"
        || body.is_some_and(|body| {
            body.pointer("/draft/humanImportTicket").is_some() || body.get("poLinkage").is_some()
        })
}

fn supplier_invoice_identity(
    conn: &rusqlite::Connection,
    options: &Value,
) -> Result<(String, String), String> {
    let denied = || "SUPPLIER_STAFF_SESSION_REQUIRED".to_string();
    let header = |name: &str| {
        options
            .get("headers")
            .and_then(Value::as_object)
            .and_then(|headers| {
                headers
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))
            })
            .and_then(|(_, value)| value.as_str())
    };
    let staff_id = header("x-supplier-staff-id").ok_or_else(denied)?;
    uuid::Uuid::parse_str(staff_id).map_err(|_| denied())?;
    let terminal = crate::terminal_helpers::resolve_canonical_terminal_identity_in_connection(conn)
        .ok_or_else(denied)?;
    let (marked, opened_at): (bool, String) = conn
        .query_row(
            "SELECT instr(COALESCE(notes,''), '[OPENED_BY_SUPPORT]') != 0, check_in_time
         FROM staff_shifts WHERE staff_id=?1 AND terminal_id=?2 AND status='active'",
            rusqlite::params![staff_id, terminal],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| denied())?;
    let now = Utc::now();
    let hosted = crate::hosted_staff_sessions::usable(staff_id, now)
        .filter(|session| {
            session.staff_id == staff_id
                && session.terminal_id == terminal
                && session.checked_in_at <= now
                && crate::auth::shift_can_lend_authority(
                    staff_id,
                    &terminal,
                    marked,
                    &opened_at,
                    now,
                    || Some(session),
                )
        })
        .ok_or_else(denied)?;
    let action_key = header("idempotency-key")
        .filter(|key| !key.is_empty() && key.len() <= 300 && !key.chars().any(char::is_control))
        .ok_or("INVOICE_HUMAN_IDEMPOTENCY_REQUIRED")?;
    Ok((hosted.session_id, action_key.to_string()))
}

fn admin_api_cache_key(path: &str) -> String {
    format!("{ADMIN_API_CACHE_PREFIX}{path}")
}

pub(crate) fn purge_caller_id_admin_cache(db: &db::DbState) -> Result<usize, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    conn.execute(
        "DELETE FROM local_settings
         WHERE setting_category = 'local'
           AND setting_key GLOB ?1",
        [format!("{ADMIN_API_CACHE_PREFIX}/api/pos/caller-id*")],
    )
    .map_err(|e| format!("purge legacy Caller ID API cache: {e}"))
}

/// Removes every customer answer an earlier build saved in this cache (see
/// [`is_customer_admin_route`]). Runs at startup, like the Caller ID purge.
fn cached_admin_keys(
    conn: &rusqlite::Connection,
    matches: fn(&str) -> bool,
) -> Result<Vec<String>, String> {
    let mut statement = conn.prepare("SELECT setting_key FROM local_settings WHERE setting_category='local' AND setting_key LIKE ?1")
        .map_err(|e| e.to_string())?;
    let rows = statement
        .query_map([format!("{ADMIN_API_CACHE_PREFIX}%")], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .filter(|key| {
            key.strip_prefix(ADMIN_API_CACHE_PREFIX)
                .is_some_and(matches)
        })
        .collect())
}

pub(crate) fn purge_customer_admin_cache(db: &db::DbState) -> Result<usize, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    // The statement is dropped before admission; never upgrade a probe snapshot.
    if cached_admin_keys(&conn, is_customer_admin_route)?.is_empty() {
        return Ok(0);
    }
    let transaction = crate::db::immediate_transaction(&conn)
        .map_err(|e| format!("begin saved customer API cache purge: {e}"))?;
    let keys = cached_admin_keys(&transaction, is_customer_admin_route)?;
    let mut removed = 0usize;
    for key in keys {
        let Some(path) = key.strip_prefix(ADMIN_API_CACHE_PREFIX) else {
            continue;
        };
        if !is_customer_admin_route(path) {
            continue;
        }
        removed = removed.saturating_add(
            transaction
                .execute(
                    "DELETE FROM local_settings
                     WHERE setting_category = 'local' AND setting_key = ?1",
                    [&key],
                )
                .map_err(|e| format!("delete saved customer API cache: {e}"))?,
        );
    }
    transaction
        .commit()
        .map_err(|e| format!("commit saved customer API cache purge: {e}"))?;
    Ok(removed)
}

pub(crate) fn purge_repair_admin_cache(db: &db::DbState) -> Result<usize, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    // The statement is dropped before admission; never upgrade a probe snapshot.
    if cached_admin_keys(&conn, is_repair_admin_route)?.is_empty() {
        return Ok(0);
    }
    let transaction = crate::db::immediate_transaction(&conn)
        .map_err(|e| format!("begin legacy repair API cache purge: {e}"))?;
    let keys = cached_admin_keys(&transaction, is_repair_admin_route)?;
    let mut removed = 0usize;
    for key in keys {
        let Some(path) = key.strip_prefix(ADMIN_API_CACHE_PREFIX) else {
            continue;
        };
        if !is_repair_admin_route(path) {
            continue;
        }
        removed = removed.saturating_add(
            transaction
                .execute(
                    "DELETE FROM local_settings
                     WHERE setting_category = 'local' AND setting_key = ?1",
                    [&key],
                )
                .map_err(|e| format!("delete legacy repair API cache: {e}"))?,
        );
    }
    transaction
        .commit()
        .map_err(|e| format!("commit legacy repair API cache purge: {e}"))?;
    Ok(removed)
}

fn admin_fetch_error_payload(
    error: &api::AdminFetchError,
    cacheable_get: bool,
) -> serde_json::Value {
    let status = error.status();
    let error_text = if cacheable_get {
        format!("{error}. No cached local copy is available yet for offline use.")
    } else {
        error.to_string()
    };
    let mut payload = serde_json::json!({
        "success": false,
        "error": error_text
    });
    if let Some(status) = status {
        payload["status"] = serde_json::json!(status);
    }
    // The office's bounded machine code (e.g. SUPPLIER_INVOICE_AMOUNT_HAS_PAYMENTS),
    // so a screen can name the refusal in words instead of its English text.
    if let Some(code) = error.code() {
        payload["code"] = serde_json::json!(code);
    }
    payload
}

pub(crate) fn cache_admin_get_response(
    db: &db::DbState,
    path: &str,
    response: &serde_json::Value,
) -> Result<(), String> {
    if is_repair_admin_route(path)
        || is_customer_admin_route(path)
        || is_module_entitlement_route(path)
    {
        return Ok(());
    }
    // Serialize borrowed data before taking the database lock. Building an
    // intermediate JSON value would copy the entire response tree.
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct CacheEntry<'a> {
        path: &'a str,
        cached_at: String,
        data: &'a serde_json::Value,
    }
    let raw = serde_json::to_string(&CacheEntry {
        path,
        cached_at: Utc::now().to_rfc3339(),
        data: response,
    })
    .map_err(|error| error.to_string())?;
    {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        db::set_setting(&conn, "local", &admin_api_cache_key(path), &raw)?;
    }

    if path.split('?').next() == Some("/api/pos/integrations") {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let cleared = crate::sync::clear_non_fiscal_order_receipt_numbers(&conn)?;
        if cleared > 0 {
            tracing::info!(
                cleared,
                "Cleared stale non-fiscal order receipt numbers after integrations cache refresh"
            );
        }
        crate::core_helpers::STORE_LEARNED.notify_one();
    }

    Ok(())
}

pub(crate) fn read_cached_admin_get_response(
    db: &db::DbState,
    path: &str,
) -> Option<(serde_json::Value, Option<String>)> {
    // A customer answer an earlier build saved is never served, even before
    // the startup purge has run.
    if is_repair_admin_route(path)
        || is_customer_admin_route(path)
        || is_module_entitlement_route(path)
    {
        return None;
    }
    let raw = {
        let conn = db.conn.lock().ok()?;
        db::get_setting(&conn, "local", &admin_api_cache_key(path))?
    };
    let mut envelope = serde_json::from_str::<serde_json::Value>(&raw).ok()?;
    let data = envelope.get_mut("data")?.take();
    if data.is_null() {
        return None;
    }
    let cached_at = envelope
        .get("cachedAt")
        .or_else(|| envelope.get("updatedAt"))
        .and_then(|value| value.as_str())
        .map(|value| value.to_string());
    Some((data, cached_at))
}

fn read_admin_get_fallback_after_error(
    db: &db::DbState,
    path: &str,
    cacheable_get: bool,
    error: &api::AdminFetchError,
) -> Option<(serde_json::Value, Option<String>)> {
    if !cacheable_get {
        return None;
    }
    // An observed denial is authoritative. It must reach module owners rather
    // than becoming a successful offline response from an earlier purchase.
    if matches!(error.status(), Some(401 | 403)) {
        if let Ok(conn) = db.conn.lock() {
            let _ = conn.execute(
                "DELETE FROM local_settings WHERE setting_category = 'local' AND setting_key = ?1",
                [admin_api_cache_key(path)],
            );
        }
        return None;
    }
    read_cached_admin_get_response(db, path)
}

/// The row a reservations answer holds for one server id (list or single read).
fn reservation_row_in_answer<'a>(data: &'a Value, server_id: &str) -> Option<&'a Value> {
    if let Some(items) = data.get("reservations").and_then(Value::as_array) {
        return items
            .iter()
            .find(|row| row["id"].as_str() == Some(server_id));
    }
    data.get("reservation")
        .filter(|row| row["id"].as_str() == Some(server_id))
}

/// Overlay this till's local reservation documents on a reservations answer.
///
/// `only_pending` (a fresh server answer): only a reservation with a change
/// still to replay shows its local document. A conflict parked on an existing
/// reservation is a kept draft, not a pending change, so the server row stays
/// on screen (vertical salon follow-ups item 3, 21/10/2026: a status refused
/// after another till's change is never shown over the server row). A create
/// in conflict still shows: that reservation exists nowhere else. Every other
/// local document, with nothing left to replay, takes the server's row from
/// this answer, so the offline fallback never brings a refused state back.
///
/// Otherwise (offline fallback) every local document is overlaid.
fn overlay_pending_reservations(
    db: &db::DbState,
    path: &str,
    data: &mut Value,
    only_pending: bool,
) -> Result<(), String> {
    if !path.starts_with("/api/pos/reservations") {
        return Ok(());
    }
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let org = crate::db::get_setting(&conn, "terminal", "organization_id")
        .or_else(|| crate::storage::get_credential("organization_id"))
        .unwrap_or_default();
    let branch = crate::db::get_setting(&conn, "terminal", "branch_id")
        .or_else(|| crate::storage::get_credential("branch_id"))
        .unwrap_or_default();
    let rows = {
        let mut stmt = conn
            .prepare(
                "SELECT l.local_id, l.server_id, l.data,
                        EXISTS(SELECT 1 FROM parity_sync_queue q
                                WHERE q.organization_id = l.organization_id
                                  AND q.table_name = 'reservations'
                                  AND q.record_id IN (l.local_id, l.server_id)
                                  AND (q.status <> 'conflict' OR q.operation = 'INSERT'))
                   FROM reservation_local_identity l
                  WHERE l.organization_id = ?1 AND l.branch_id = ?2",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(rusqlite::params![org, branch], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, bool>(3)?,
                ))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        rows
    };
    let url = reqwest::Url::parse(&format!("http://local{path}")).map_err(|e| e.to_string())?;
    let mut refreshed: Vec<(String, String)> = Vec::new();
    for (local, server, text, live) in rows {
        if only_pending && !live {
            let server_row = server
                .as_deref()
                .and_then(|server_id| reservation_row_in_answer(data, server_id))
                .filter(|row| {
                    row["organization_id"].as_str() == Some(org.as_str())
                        && row["branch_id"].as_str() == Some(branch.as_str())
                });
            if let Some(row) = server_row {
                if serde_json::from_str::<Value>(&text).ok().as_ref() != Some(row) {
                    refreshed.push((local, row.to_string()));
                }
            }
            continue;
        }
        let reservation: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        if let Some(items) = data.get_mut("reservations").and_then(Value::as_array_mut) {
            items.retain(|v| {
                v["id"] != local && server.as_ref().map(|id| v["id"] != *id).unwrap_or(true)
            });
            let matches = url.query_pairs().all(|(key, value)| match key.as_ref() {
                "date" => reservation["reservation_date"].as_str() == Some(value.as_ref()),
                "date_from" => reservation["reservation_date"]
                    .as_str()
                    .map(|d| d >= value.as_ref())
                    .unwrap_or(false),
                "date_to" => reservation["reservation_date"]
                    .as_str()
                    .map(|d| d <= value.as_ref())
                    .unwrap_or(false),
                "status" => {
                    value == "all" || reservation["status"].as_str() == Some(value.as_ref())
                }
                "table_id" => reservation["table_id"].as_str() == Some(value.as_ref()),
                "room_id" => reservation["room_id"].as_str() == Some(value.as_ref()),
                "kind" if value == "table" => reservation["room_id"].is_null(),
                "kind" if value == "room" => !reservation["room_id"].is_null(),
                "search" => format!(
                    "{} {}",
                    reservation["customer_name"].as_str().unwrap_or(""),
                    reservation["customer_phone"].as_str().unwrap_or("")
                )
                .to_lowercase()
                .contains(&value.to_lowercase()),
                _ => true,
            });
            if matches {
                items.push(reservation);
            }
        } else if path
            .split('?')
            .next()
            .map(|p| {
                p.ends_with(&format!("/{local}"))
                    || server
                        .as_ref()
                        .map(|id| p.ends_with(&format!("/{id}")))
                        .unwrap_or(false)
            })
            .unwrap_or(false)
        {
            data["reservation"] = reservation;
        }
    }
    for (local, row) in refreshed {
        conn.execute(
            "UPDATE reservation_local_identity SET data = ?1
              WHERE local_id = ?2 AND organization_id = ?3 AND branch_id = ?4",
            rusqlite::params![row, local, org, branch],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedAdminPathQuery {
    #[serde(default)]
    prefixes: Vec<String>,
}

pub(crate) fn list_cached_admin_get_paths(
    db: &db::DbState,
    prefixes: &[String],
) -> Result<Vec<String>, String> {
    let conn = db
        .lock_traced("admin_cache_list_paths")
        .map_err(|e| e.to_string())?;
    let scoped_prefix = format!(
        "shared_v2:{}:",
        crate::group_scope::SharedScope::read(&conn).key()
    );
    let mut stmt = conn
        .prepare(
            "SELECT setting_key
             FROM local_settings
             WHERE setting_category = 'local'
               AND (setting_key LIKE ?1 OR substr(setting_key,1,length(?2))=?2)
             ORDER BY setting_key ASC",
        )
        .map_err(|e| format!("prepare cached admin path query: {e}"))?;
    let rows = stmt
        .query_map(
            rusqlite::params![format!("{ADMIN_API_CACHE_PREFIX}%"), scoped_prefix],
            |row| row.get::<_, String>(0),
        )
        .map_err(|e| format!("query cached admin paths: {e}"))?;

    let trimmed_prefixes = prefixes
        .iter()
        .map(|prefix| prefix.trim().to_string())
        .filter(|prefix| !prefix.is_empty())
        .collect::<Vec<_>>();

    let mut paths = rows
        .filter_map(Result::ok)
        .filter_map(|setting_key| {
            setting_key
                .strip_prefix(&scoped_prefix)
                .unwrap_or(&setting_key)
                .strip_prefix(ADMIN_API_CACHE_PREFIX)
                .map(str::to_string)
        })
        .filter(|path| !is_repair_admin_route(path))
        .filter(|path| {
            trimmed_prefixes.is_empty()
                || trimmed_prefixes
                    .iter()
                    .any(|prefix| path.starts_with(prefix.as_str()))
        })
        .collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    Ok(paths)
}

#[tauri::command]
pub async fn admin_sync_terminal_config(
    db: tauri::State<'_, db::DbState>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    admin_sync_terminal_config_core(&db, &app).await
}

async fn admin_sync_terminal_config_core(
    db: &db::DbState,
    app: &impl crate::terminal_helpers::TerminalEventSink,
) -> Result<serde_json::Value, String> {
    crate::commands::settings::refresh_terminal_context_from_admin_with_completion(db, || {
        app.emit_json(
            "terminal_config_updated",
            serde_json::json!({ "source": "admin_sync_terminal_config" }),
        );
        Ok(())
    })
    .await?;
    Ok(serde_json::json!({ "success": true }))
}

fn admin_fetch_success_payload(
    data: serde_json::Value,
    meta: serde_json::Value,
) -> serde_json::Value {
    // Move the result into the IPC envelope, including for large cached GETs.
    let mut result = serde_json::json!({ "success": true, "status": 200, "meta": meta });
    result["data"] = data;
    result
}

#[tauri::command]
pub async fn api_fetch_from_admin(
    arg0: Option<serde_json::Value>,
    arg1: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<serde_json::Value, String> {
    let parsed = parse_admin_fetch_payload(arg0, arg1)?;
    let path = parsed.path;
    let opts = parsed.options;
    let method = opts
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or("GET")
        .trim()
        .to_uppercase();
    // RequestInit producers serialize JSON. Journal and transport consume the
    // same normalized value, before either may dispatch the request.
    let body = normalize_admin_fetch_body(opts.get("body").cloned());
    let query = opts.get("query").or_else(|| opts.get("params"));
    let mut final_path = if let Some(q) = query {
        crate::build_admin_query(&path, Some(q))
    } else {
        path.clone()
    };

    if let Err(error) = validate_generic_admin_fetch(&method, &final_path) {
        return Ok(serde_json::json!({
            "success": false,
            "error": error
        }));
    }

    if let Err(e) = crate::validate_admin_api_path(&final_path) {
        return Ok(serde_json::json!({
            "success": false,
            "error": e
        }));
    }
    if !matches!(method.as_str(), "GET" | "POST" | "PATCH" | "PUT" | "DELETE") {
        return Ok(serde_json::json!({
            "success": false,
            "error": "Unsupported HTTP method"
        }));
    }

    crate::hydrate_terminal_credentials_from_local_settings(&db);

    if let Some(id) = final_path
        .strip_prefix("/api/pos/reservations/")
        .map(str::to_string)
    {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let org = crate::db::get_setting(&conn, "terminal", "organization_id")
            .or_else(|| crate::storage::get_credential("organization_id"))
            .unwrap_or_default();
        let branch = crate::db::get_setting(&conn, "terminal", "branch_id")
            .or_else(|| crate::storage::get_credential("branch_id"))
            .unwrap_or_default();
        let identity=conn.query_row("SELECT server_id FROM reservation_local_identity WHERE local_id=?1 AND organization_id=?2 AND branch_id=?3",
          rusqlite::params![id,org,branch],|r|r.get::<_,Option<String>>(0)).optional().map_err(|e|e.to_string())?;
        match identity {
            Some(Some(remote)) => final_path = format!("/api/pos/reservations/{remote}"),
            Some(None) if method != "GET" => {
                return Ok(
                    serde_json::json!({"success":false,"error":"RESERVATION_CREATE_PENDING"}),
                )
            }
            Some(None) => {
                let text:String=conn.query_row("SELECT data FROM reservation_local_identity WHERE local_id=?1 AND organization_id=?2 AND branch_id=?3",
              rusqlite::params![id,org,branch],|r|r.get(0)).map_err(|e|e.to_string())?;
                let reservation: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
                return Ok(
                    serde_json::json!({"success":true,"data":{"success":true,"reservation":reservation},"meta":{"source":"local"}}),
                );
            }
            _ => {}
        }
    }

    let cacheable_get = is_cacheable_admin_get(&method, &final_path);
    let shared_scope = crate::group_scope::SharedScope::capture(&db)?;

    let table_original = {
        let conn = db
            .conn
            .lock()
            .map_err(|error| format!("db lock: {error}"))?;
        let context = |key: &str| {
            crate::db::get_setting(&conn, "terminal", key)
                .or_else(|| crate::storage::get_credential(key))
                .unwrap_or_default()
        };
        match crate::sync_queue::retain_table_mutation(
            &conn,
            &method,
            &final_path,
            body.as_ref(),
            &context("organization_id"),
            &context("branch_id"),
            &crate::terminal_helpers::resolve_canonical_terminal_identity_in_connection(&conn)
                .unwrap_or_default(),
        ) {
            Ok(original) => original,
            Err(error) => {
                let code = if error.starts_with("TABLE_MUTATION_RETAINED") {
                    "TABLE_MUTATION_RETAINED"
                } else {
                    "TABLE_MUTATION_BLOCKED"
                };
                return Ok(table_mutation_outcome_payload(code, &error, None));
            }
        }
    };

    // Only the startup or manual integration read can unlock a local inbox.
    // The session marker is IPC-only and is never sent to the server or cached.
    let receptionist = if method == "GET" && final_path == "/api/pos/integrations" {
        opts.get("receptionistSession")
            .and_then(Value::as_str)
            .and_then(|token| {
                crate::ai_receptionist::AssignmentRead::begin(
                    &crate::main_thread::state::<std::sync::Arc<crate::sync::SyncState>>(),
                    token,
                )
            })
    } else {
        None
    };
    match admin_fetch_with_request_headers(&db, &final_path, &method, body, &opts).await {
        Ok(mut v) => {
            if crate::group_scope::is_shared_path(&final_path) {
                shared_scope.ensure(&db)?;
            }
            if let Some(read) = receptionist {
                read.accept(
                    &db,
                    &crate::main_thread::state::<std::sync::Arc<crate::sync::SyncState>>(),
                    &v,
                );
            }
            // Staff PIN hashes (staff directory/schedule) never reach the
            // renderer or the response cache; the native directory refresh
            // keeps them in the OS credential store (staff_pin_vault.rs).
            crate::staff_pin_vault::redact_pin_hashes(&mut v);
            if let Some(original) = &table_original {
                let conn = db
                    .conn
                    .lock()
                    .map_err(|error| format!("db lock: {error}"))?;
                if let Err(error) =
                    crate::sync_queue::acknowledge_table_mutation(&conn, original, &v)
                {
                    // The server may have committed. Keep the exact original for
                    // replay/mirror recovery instead of authorizing a fresh event.
                    let _ = crate::sync_queue::mark_failure(
                        &conn,
                        &original.id,
                        "Table action is still syncing: canonical mirror unavailable",
                        original.claim_generation,
                    );
                    return Ok(table_mutation_outcome_payload("TABLE_MUTATION_RETAINED",&format!("Canonical acknowledgement must be recovered for the saved original. {error}"),None));
                }
            }
            if cacheable_get {
                overlay_pending_reservations(&db, &final_path, &mut v, true)?;
                let _ = cache_admin_get_response(&db, &final_path, &v);
            }

            Ok(admin_fetch_success_payload(
                v,
                serde_json::json!({ "source": "remote" }),
            ))
        }
        Err(e) => {
            if let Some(original) = &table_original {
                let conn = db
                    .conn
                    .lock()
                    .map_err(|error| format!("db lock: {error}"))?;
                return table_mutation_failure_payload(&conn, original, &e);
            }
            if crate::group_scope::is_shared_path(&final_path) {
                shared_scope.ensure(&db)?;
            }
            if let Some((mut cached_data, cached_at)) =
                read_admin_get_fallback_after_error(&db, &final_path, cacheable_get, &e)
            {
                crate::staff_pin_vault::redact_pin_hashes(&mut cached_data);
                overlay_pending_reservations(&db, &final_path, &mut cached_data, false)?;
                return Ok(admin_fetch_success_payload(
                    cached_data,
                    serde_json::json!({
                        "source": "cache",
                        "cachedAt": cached_at,
                        "offlineFallback": true,
                        "path": final_path,
                    }),
                ));
            }

            if cacheable_get
                && final_path.starts_with("/api/pos/reservations")
                && matches!(e.status(), None | Some(502 | 503 | 504))
            {
                let mut local = serde_json::json!({"success":true,"reservations":[]});
                overlay_pending_reservations(&db, &final_path, &mut local, false)?;
                if local["reservations"]
                    .as_array()
                    .is_some_and(|rows| !rows.is_empty())
                {
                    return Ok(
                        serde_json::json!({"success":true,"data":local,"meta":{"source":"local","offlineFallback":true}}),
                    );
                }
            }
            Ok(admin_fetch_error_payload(
                &e,
                cacheable_get && !matches!(e.status(), Some(401 | 403)),
            ))
        }
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CustomerMessagingRequestInput {
    staff_session_id: String,
    shift_staff_id: Option<String>,
    path: String,
    method: String,
    #[serde(default)]
    body: Option<serde_json::Value>,
}

fn validate_customer_messaging_request(
    input: &CustomerMessagingRequestInput,
) -> Result<(), &'static str> {
    let staff = uuid::Uuid::parse_str(input.staff_session_id.trim())
        .map_err(|_| "CUSTOMER_MESSAGING_STAFF_SESSION_REQUIRED")?;
    if staff.to_string() != input.staff_session_id.trim().to_ascii_lowercase() {
        return Err("CUSTOMER_MESSAGING_STAFF_SESSION_REQUIRED");
    }
    let method = input.method.trim().to_ascii_uppercase();
    let route = normalized_admin_route(&input.path).ok_or("CUSTOMER_MESSAGING_ROUTE_INVALID")?;
    let allowed = (matches!(method.as_str(), "GET" | "POST")
        && route == "/api/pos/customer-messaging")
        || (matches!(method.as_str(), "GET" | "POST" | "DELETE")
            && route == "/api/pos/customer-messaging/interests")
        || (method == "GET" && route == "/api/pos/customer-messaging/interests/catalog")
        || (method == "POST"
            && matches!(
                route.as_str(),
                "/api/pos/customer-messaging/messages/send"
                    | "/api/pos/customer-messaging/link-sessions"
            ))
        || (method == "POST"
            && route.starts_with("/api/pos/customer-messaging/messages/")
            && route.ends_with("/retry")
            && route
                .split('/')
                .nth(5)
                .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok()));
    if !allowed {
        return Err("CUSTOMER_MESSAGING_ROUTE_INVALID");
    }
    Ok(())
}

fn customer_messaging_failure(error: &api::AdminFetchError) -> &'static str {
    match (error.status(), error.code()) {
        (Some(401), _) | (Some(409), Some("CUSTOMER_MESSAGING_SESSION_EXPIRED")) => {
            "CUSTOMER_MESSAGING_STAFF_SESSION_REQUIRED"
        }
        // A missing catalog still permits the customer's messaging history.
        (Some(403), _)
            if error
                .app_error_field("error")
                .and_then(serde_json::Value::as_str)
                == Some("MODULE_REQUIRED") =>
        {
            "CUSTOMER_MESSAGING_CATALOG_UNAVAILABLE"
        }
        (Some(403), _) => "CUSTOMER_MESSAGING_ACCESS_DENIED",
        _ => "CUSTOMER_MESSAGING_UNAVAILABLE",
    }
}

#[tauri::command]
pub async fn customer_messaging_request(
    input: CustomerMessagingRequestInput,
    db: tauri::State<'_, db::DbState>,
) -> Result<serde_json::Value, String> {
    validate_customer_messaging_request(&input).map_err(str::to_string)?;
    // A device PIN is a local login. Read the active shift's hosted check-in
    // without publishing a Repairs session or asking for a Repairs right.
    let mut session_id = input.staff_session_id;
    if let Some(staff_id) = input.shift_staff_id {
        let hosted = run_blocking_command("customer_messaging_shift_session", move || {
            let state = crate::main_thread::state::<db::DbState>();
            let conn = state
                .conn
                .lock()
                .map_err(|_| "CUSTOMER_MESSAGING_STAFF_SESSION_REQUIRED".to_owned())?;
            crate::commands::repairs::prepare_repair_shift_actor_in(
                &conn,
                &staff_id,
                chrono::Utc::now(),
            )
            .map_err(|_| "CUSTOMER_MESSAGING_STAFF_SESSION_REQUIRED".to_owned())
        })
        .await?;
        if let Some(actor) = hosted {
            session_id = actor["sessionId"]
                .as_str()
                .ok_or("CUSTOMER_MESSAGING_STAFF_SESSION_REQUIRED")?
                .to_owned();
        }
    }
    crate::validate_admin_api_path(&input.path)?;
    crate::hydrate_terminal_credentials_from_local_settings(&db);
    let (admin_url, api_key) = crate::resolve_admin_endpoint(Some(&db))
        .await
        .map_err(|_| "CUSTOMER_MESSAGING_UNAVAILABLE")?;
    crate::api::fetch_from_admin_detailed_with_staff_session(
        &admin_url,
        &api_key,
        &input.path,
        &input.method,
        input.body,
        Some(session_id.trim()),
        crate::api::DEFAULT_TIMEOUT,
    )
    .await
    .map_err(|error| customer_messaging_failure(&error).to_owned())
}

// On the blocking pool, never the window thread or a runtime worker: it reads
// the main connection (field incident, see database_lock.rs).
#[tauri::command]
pub async fn api_list_cached_paths(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("api_list_cached_paths", move || {
        let db = app.state::<db::DbState>();
        let query: CachedAdminPathQuery = arg0
            .map(serde_json::from_value)
            .transpose()
            .unwrap_or_default()
            .unwrap_or_default();
        let paths = list_cached_admin_get_paths(&db, &query.prefixes)?;
        Ok(serde_json::json!({
            "success": true,
            "paths": paths,
        }))
    })
    .await
}

#[tauri::command]
pub async fn sync_test_parent_connection() -> Result<serde_json::Value, String> {
    // A cloud health response cannot authenticate a direct parent connection.
    // Keep the compatibility command explicit until both main apps have a
    // real authenticated LAN receiver and a durable delivery acknowledgement.
    Ok(serde_json::json!({
        "success": false,
        "isParentReachable": false,
        "code": "LAN_TRANSPORT_UNAVAILABLE",
        "transport": "direct_cloud",
        "error": "Direct LAN order transport is unavailable; orders use the cloud sync queue",
    }))
}

#[cfg(test)]
mod dto_tests {
    fn assert_supplier_and_receptionist_identity(marked: bool, checked_in: bool) {
        let _keyring = seed_command_identity("https://test.invalid");
        let db = crate::tests::harness::TestDb::open();
        seed_command_db(&db.state, "https://test.invalid");
        let staff = "55555555-5555-4555-8555-555555555555";
        let session = "66666666-6666-4666-8666-666666666666";
        let scope = crate::support::guards::Scope {
            organization_id: OLD_ORG.into(),
            branch_id: OLD_BRANCH.into(),
            terminal_id: OLD_TERMINAL.into(),
        };
        let now = chrono::Utc::now();
        let reply = crate::hosted_staff_sessions::check_in_reply(
            staff,
            session,
            OLD_TERMINAL,
            "cashier",
            &[],
            now + chrono::Duration::hours(1),
        );
        crate::hosted_staff_sessions::record_check_in(
            &reply,
            staff,
            if checked_in {
                now
            } else {
                now - chrono::Duration::minutes(5)
            },
        );
        db.state.conn.lock().unwrap().execute(
            "INSERT INTO staff_shifts(id,staff_id,terminal_id,branch_id,role_type,check_in_time,created_at,updated_at,notes)
             VALUES('marked-shift',?1,?2,?3,'cashier',?4,?4,?4,?5)",
            rusqlite::params![staff, OLD_TERMINAL, OLD_BRANCH, now.to_rfc3339(), marked.then_some(crate::shifts::SUPPORT_OPENING_NOTE)],
        ).unwrap();
        let supplier = || {
            supplier_invoice_identity(
                &db.state.conn.lock().unwrap(),
                &serde_json::json!({ "headers": { "x-supplier-staff-id": staff, "idempotency-key": "invoice-action" } }),
            )
        };
        if marked && !checked_in {
            assert_eq!(supplier().unwrap_err(), "SUPPLIER_STAFF_SESSION_REQUIRED");
            assert_eq!(receptionist_hosted_session(&db.state, &scope, staff), None);
        } else {
            assert_eq!(supplier().unwrap().0, session);
            assert_eq!(
                receptionist_hosted_session(&db.state, &scope, staff).as_deref(),
                Some(session)
            );
        }
    }

    #[test]
    fn support_opened_shift_cannot_reuse_supplier_or_receptionist_hosted_identity() {
        assert_supplier_and_receptionist_identity(true, false);
    }

    #[test]
    fn new_hosted_pin_check_in_restores_the_marked_supplier_and_receptionist_actor() {
        assert_supplier_and_receptionist_identity(true, true);
    }

    #[test]
    fn unmarked_supplier_and_receptionist_keep_their_hosted_actor() {
        assert_supplier_and_receptionist_identity(false, false);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn supplier_invoice_native_identity_is_hosted_scoped_and_sent_with_stable_key() {
        let server = crate::tests::fake_http::MockServer::new(r#"{"success":true}"#);
        let _keyring = seed_command_identity(&server.url);
        let db = crate::tests::harness::TestDb::open();
        let staff = "55555555-5555-4555-8555-555555555555";
        let session = "66666666-6666-4666-8666-666666666666";
        let options = serde_json::json!({ "headers": { "x-supplier-staff-id": staff,
            "idempotency-key": "same-invoice-action", "x-staff-session-id": "renderer-spoof" } });
        let body = serde_json::json!({ "draft": { "humanImportTicket": "opaque-ticket" } });
        {
            let conn = db.state.conn.lock().unwrap();
            for (key, value) in [
                ("terminal_id", OLD_TERMINAL),
                ("organization_id", OLD_ORG),
                ("branch_id", OLD_BRANCH),
                ("admin_dashboard_url", &server.url),
            ] {
                crate::db::set_setting(&conn, "terminal", key, value).unwrap();
            }
            conn.execute("INSERT INTO staff_shifts(id,staff_id,terminal_id,role_type,check_in_time,created_at,updated_at) VALUES('supplier-shift',?1,?2,'cashier','now','now','now')",
                rusqlite::params![staff, OLD_TERMINAL]).unwrap();
            assert!(
                supplier_invoice_identity(&conn, &options).is_err(),
                "offline check-in has no hosted proof"
            );
        }
        assert!(admin_fetch_with_request_headers(
            &db.state,
            "/api/pos/suppliers/import/commit",
            "POST",
            Some(body.clone()),
            &options
        )
        .await
        .is_err());
        assert_eq!(server.count(), 0);
        let now = chrono::Utc::now();
        let reply = crate::hosted_staff_sessions::check_in_reply(
            staff,
            session,
            OLD_TERMINAL,
            "cashier",
            &[],
            now + chrono::Duration::hours(1),
        );
        crate::hosted_staff_sessions::record_check_in(&reply, staff, now);
        for _ in 0..2 {
            admin_fetch_with_request_headers(
                &db.state,
                "/api/pos/suppliers/import/commit",
                "POST",
                Some(body.clone()),
                &options,
            )
            .await
            .unwrap();
        }
        let requests = server.recorded();
        assert_eq!(requests.len(), 2);
        for request in requests {
            assert_eq!(request.header("x-staff-session-id"), Some(session));
            assert_eq!(
                request.header("idempotency-key"),
                Some("same-invoice-action")
            );
            assert_eq!(request.header("x-supplier-staff-id"), None);
        }
        // Expiry, wrong terminal and checkout all stop before transport.
        let expired = crate::hosted_staff_sessions::check_in_reply(
            staff,
            session,
            OLD_TERMINAL,
            "cashier",
            &[],
            now - chrono::Duration::seconds(1),
        );
        crate::hosted_staff_sessions::record_check_in(&expired, staff, now);
        assert!(supplier_invoice_identity(&db.state.conn.lock().unwrap(), &options).is_err());
        let foreign = crate::hosted_staff_sessions::check_in_reply(
            staff,
            session,
            "another-terminal",
            "cashier",
            &[],
            now + chrono::Duration::hours(1),
        );
        crate::hosted_staff_sessions::record_check_in(&foreign, staff, now);
        assert!(supplier_invoice_identity(&db.state.conn.lock().unwrap(), &options).is_err());
        crate::hosted_staff_sessions::record_check_in(&reply, staff, now);
        db.state
            .conn
            .lock()
            .unwrap()
            .execute("UPDATE staff_shifts SET status='closed'", [])
            .unwrap();
        assert!(supplier_invoice_identity(&db.state.conn.lock().unwrap(), &options).is_err());
        assert_eq!(server.count(), 2);
    }

    #[test]
    fn supplier_invoice_legacy_response_needs_no_guessed_route_or_version() {
        assert!(!supplier_invoice_requires_session(
            "/api/pos/suppliers/import/preview",
            Some(&serde_json::json!({}))
        ));
        assert!(!supplier_invoice_requires_session(
            "/api/pos/suppliers/import/commit",
            Some(&serde_json::json!({ "draft": { "rows": [] } }))
        ));
        assert!(supplier_invoice_requires_session(
            "/api/pos/suppliers/import/commit",
            Some(&serde_json::json!({ "draft": { "humanImportTicket": "signed" } }))
        ));
        assert!(supplier_invoice_requires_session(
            "/api/pos/suppliers/import/commit",
            Some(&serde_json::json!({ "poLinkage": { "mode": "confirm_existing" } }))
        ));
        assert!(!supplier_invoice_command(
            "POST",
            "/api/pos/suppliers/import/commit-other"
        ));
    }
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;

    const OLD_ORG: &str = "11111111-1111-4111-8111-111111111111";
    const OLD_BRANCH: &str = "22222222-2222-4222-8222-222222222222";
    const OLD_TERMINAL: &str = "33333333-3333-4333-8333-333333333333";
    const NEW_ORG: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const NEW_BRANCH: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

    #[test]
    fn waiter_service_header_is_narrow_uuid_only_and_never_a_cached_get() {
        let opts =
            serde_json::json!({"headers":{"X-Staff-Session-Id":OLD_ORG,"x-terminal-id":"forged"}});
        for method in ["GET", "POST"] {
            assert_eq!(
                waiter_service_staff_session(method, "/api/pos/waiter-service-requests", &opts),
                Ok(Some(OLD_ORG))
            );
        }
        for path in [
            "/api/pos/orders",
            "/api/pos/waiter-service-requests/other",
            "https://other/api/pos/waiter-service-requests",
            "/api/pos/waiter-service-requests/../orders",
        ] {
            assert_eq!(waiter_service_staff_session("GET", path, &opts), Ok(None));
        }
        assert_eq!(
            waiter_service_staff_session("DELETE", "/api/pos/waiter-service-requests", &opts),
            Ok(None)
        );
        for value in [
            serde_json::json!("bad\r\nheader"),
            serde_json::json!(true),
            serde_json::json!(format!(" {OLD_ORG}")),
        ] {
            assert!(waiter_service_staff_session(
                "GET",
                "/api/pos/waiter-service-requests",
                &serde_json::json!({"headers":{"x-staff-session-id":value}})
            )
            .is_err());
        }
        assert!(!is_cacheable_admin_get(
            "GET",
            "/api/pos/waiter-service-requests?limit=30"
        ));
    }

    #[test]
    fn ai_receptionist_staff_header_is_bodyless_post_route_uuid_only() {
        let path = format!("/api/pos/ai-receptionist/messages/{OLD_TERMINAL}/handled");
        let opts = serde_json::json!({"headers":{"X-Staff-Session-Id":OLD_ORG}});
        assert_eq!(
            waiter_service_staff_session("POST", &path, &opts),
            Ok(Some(OLD_ORG))
        );
        for method in ["GET", "PATCH", "PUT", "DELETE"] {
            assert_eq!(waiter_service_staff_session(method, &path, &opts), Ok(None));
        }
        for invalid in [
            format!("{path}/"),
            format!("{path}?next=1"),
            format!("{path}#fragment"),
            "/api/pos/ai-receptionist/messages/not-a-uuid/handled".into(),
            "/api/pos/ai-receptionist/inbox".into(),
        ] {
            assert_eq!(
                waiter_service_staff_session("POST", &invalid, &opts),
                Ok(None)
            );
            assert!(!is_cacheable_admin_get("GET", &invalid));
            assert!(validate_generic_admin_fetch("POST", &invalid).is_err());
        }
        for headers in [
            serde_json::json!({"x-staff-session-id":true}),
            serde_json::json!({"x-staff-session-id":"not-a-uuid"}),
            serde_json::json!({"X-Staff-Session-Id":OLD_ORG,"x-staff-session-id":NEW_ORG}),
        ] {
            assert_eq!(
                waiter_service_staff_session(
                    "POST",
                    &path,
                    &serde_json::json!({"headers": headers})
                ),
                Err("AI_RECEPTIONIST_STAFF_SESSION_REQUIRED")
            );
        }
        assert!(
            serde_json::from_value::<AiReceptionistRequest>(serde_json::json!({
                "token": OLD_ORG, "path": path, "method": "POST", "body": {}
            }))
            .is_err()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ai_receptionist_hosted_session_is_branch_scoped_and_sent_bodyless() {
        let server = crate::tests::fake_http::MockServer::new(r#"{"success":true}"#);
        let _keyring = seed_command_identity(&server.url);
        let db = crate::tests::harness::TestDb::open();
        let scope = crate::support::guards::Scope {
            organization_id: OLD_ORG.into(),
            branch_id: OLD_BRANCH.into(),
            terminal_id: OLD_TERMINAL.into(),
        };
        let staff = "55555555-5555-4555-8555-555555555555";
        let session = "66666666-6666-4666-8666-666666666666";
        let now = chrono::Utc::now();
        let reply = crate::hosted_staff_sessions::check_in_reply(
            staff,
            session,
            OLD_TERMINAL,
            "cashier",
            &[],
            now + chrono::Duration::hours(1),
        );
        crate::hosted_staff_sessions::record_check_in(&reply, staff, now);
        assert!(receptionist_hosted_session(&db.state, &scope, staff).is_none());
        db.state.conn.lock().unwrap().execute(
            "INSERT INTO staff_shifts(id,staff_id,terminal_id,branch_id,role_type,check_in_time,created_at,updated_at)
             VALUES('phone-message-shift',?1,?2,?3,'cashier','now','now','now')",
            rusqlite::params![staff, OLD_TERMINAL, OLD_BRANCH],
        ).unwrap();
        let scoped = receptionist_hosted_session(&db.state, &scope, staff).unwrap();
        assert_eq!(scoped, session);
        let other_branch = crate::support::guards::Scope {
            branch_id: NEW_BRANCH.into(),
            ..scope
        };
        assert!(receptionist_hosted_session(&db.state, &other_branch, staff).is_none());
        api::fetch_ai_receptionist(
            &server.url,
            "test-key",
            &format!("/api/pos/ai-receptionist/messages/{OLD_ORG}/handled"),
            "POST",
            OLD_TERMINAL,
            Some(&scoped),
        )
        .await
        .unwrap();
        let recorded = server.recorded();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].header("x-staff-session-id"), Some(session));
        assert_eq!(recorded[0].header("x-terminal-id"), Some(OLD_TERMINAL));
        assert!(recorded[0].body.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    #[serial_test::serial]
    async fn waiter_service_native_dispatch_preserves_pin_session_but_not_caller_terminal_headers()
    {
        let server = crate::tests::fake_http::MockServer::new("{\"success\":true}");
        let _keyring = seed_command_identity(server.url.as_str());
        let database = crate::tests::harness::TestDb::open();
        seed_command_db(&database.state, server.url.as_str());
        let options = serde_json::json!({"headers":{"x-staff-session-id":NEW_ORG,"x-terminal-id":"forged","x-pos-api-key":"forged"}});
        for method in ["GET", "POST"] {
            let body = (method == "POST")
                .then(|| serde_json::json!({"action":"resolve","client_event_id":"original"}));
            admin_fetch_with_request_headers(
                &database.state,
                "/api/pos/waiter-service-requests",
                method,
                body,
                &options,
            )
            .await
            .expect("native dispatch");
        }
        let requests = server.recorded();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_eq!(request.header("x-staff-session-id"), Some(NEW_ORG));
            assert_eq!(request.header("x-terminal-id"), Some(OLD_TERMINAL));
            assert_ne!(request.header("x-pos-api-key"), Some("forged"));
        }
        assert_eq!(
            requests[1].json_body().unwrap()["client_event_id"],
            "original"
        );
    }

    #[tokio::test]
    async fn parent_connection_test_refuses_to_use_cloud_health_as_parent_proof() {
        let result = sync_test_parent_connection()
            .await
            .expect("transport status");
        assert_eq!(result["success"], false);
        assert_eq!(result["isParentReachable"], false);
        assert_eq!(result["code"], "LAN_TRANSPORT_UNAVAILABLE");
        assert_eq!(result["transport"], "direct_cloud");
    }

    #[test]
    fn customer_messaging_denials_are_bounded_and_catalog_specific() {
        for (status, body, expected) in [
            (401, "{}", "CUSTOMER_MESSAGING_STAFF_SESSION_REQUIRED"),
            (
                403,
                r#"{"code":"CUSTOMER_MESSAGING_PERMISSION_DENIED"}"#,
                "CUSTOMER_MESSAGING_ACCESS_DENIED",
            ),
            (
                403,
                r#"{"error":"MODULE_REQUIRED"}"#,
                "CUSTOMER_MESSAGING_CATALOG_UNAVAILABLE",
            ),
            (
                409,
                r#"{"code":"CUSTOMER_MESSAGING_SESSION_EXPIRED"}"#,
                "CUSTOMER_MESSAGING_STAFF_SESSION_REQUIRED",
            ),
            (
                409,
                r#"{"code":"CUSTOMER_MESSAGING_INTEREST_REJECTED"}"#,
                "CUSTOMER_MESSAGING_UNAVAILABLE",
            ),
            (
                503,
                r#"{"error":"service details"}"#,
                "CUSTOMER_MESSAGING_UNAVAILABLE",
            ),
        ] {
            let error = crate::api::AdminFetchError::from_http_response_for_test(status, body);
            assert_eq!(super::customer_messaging_failure(&error), expected);
        }
    }

    #[test]
    fn customer_messaging_bridge_accepts_only_fixed_routes_and_uuid_session() {
        let valid = CustomerMessagingRequestInput {
            staff_session_id: OLD_ORG.to_string(),
            shift_staff_id: None,
            path: format!("/api/pos/customer-messaging?customer_id={NEW_ORG}&limit=25"),
            method: "GET".to_string(),
            body: None,
        };
        assert_eq!(validate_customer_messaging_request(&valid), Ok(()));

        let preference = CustomerMessagingRequestInput {
            staff_session_id: OLD_ORG.to_string(),
            shift_staff_id: None,
            path: "/api/pos/customer-messaging".to_string(),
            method: "POST".to_string(),
            body: Some(serde_json::json!({
                "customer_id": NEW_ORG,
                "decision": "no_preference",
                "channel": null,
                "connection_id": null,
                "purpose": "transactional"
            })),
        };
        assert_eq!(validate_customer_messaging_request(&preference), Ok(()));

        for (method, path, allowed) in [
            ("GET", "interests?customer_id=123", true),
            ("POST", "interests", true),
            ("DELETE", "interests?customer_id=123&interest_id=456", true),
            (
                "GET",
                "interests/catalog?event_type=product.available",
                true,
            ),
            ("POST", "interests/catalog", false),
            ("DELETE", "interests/catalog", false),
            ("GET", "interests/customers", false),
            ("PUT", "interests", false),
        ] {
            let input = CustomerMessagingRequestInput {
                staff_session_id: OLD_ORG.to_string(),
                shift_staff_id: None,
                path: format!("/api/pos/customer-messaging/{path}"),
                method: method.to_string(),
                body: None,
            };
            assert_eq!(validate_customer_messaging_request(&input).is_ok(), allowed);
        }

        let hostile = CustomerMessagingRequestInput {
            path: "/api/pos/plugin-credentials".to_string(),
            ..valid
        };
        assert_eq!(
            validate_customer_messaging_request(&hostile),
            Err("CUSTOMER_MESSAGING_ROUTE_INVALID")
        );
        let invalid_session = CustomerMessagingRequestInput {
            staff_session_id: "attacker-session".to_string(),
            shift_staff_id: None,
            path: "/api/pos/customer-messaging/messages/send".to_string(),
            method: "POST".to_string(),
            body: Some(serde_json::json!({})),
        };
        assert_eq!(
            validate_customer_messaging_request(&invalid_session),
            Err("CUSTOMER_MESSAGING_STAFF_SESSION_REQUIRED")
        );
    }

    #[derive(Default)]
    struct CaptureTerminalEvents {
        events: Mutex<Vec<(String, serde_json::Value)>>,
    }

    impl crate::terminal_helpers::TerminalEventSink for CaptureTerminalEvents {
        fn emit_json(&self, event: &str, payload: serde_json::Value) {
            self.events
                .lock()
                .expect("capture terminal event")
                .push((event.to_string(), payload));
        }
    }

    impl CaptureTerminalEvents {
        fn len(&self) -> usize {
            self.events.lock().expect("read terminal events").len()
        }
    }

    fn keyring_identity_snapshot() -> Vec<(String, Option<String>)> {
        [
            "terminal_id",
            "organization_id",
            "branch_id",
            "admin_dashboard_url",
            "pos_api_key",
            "ghost_mode_feature_enabled",
            crate::storage::KEY_REPAIR_ACTOR_ATTESTATION_V1,
            "pos_session",
        ]
        .into_iter()
        .map(|key| (key.to_string(), crate::storage::get_credential(key)))
        .collect()
    }

    fn seed_command_identity(server_url: &str) -> crate::tests::fake_keyring::Guard {
        let scope = serde_json::json!({
            "version": 1,
            "organization_id": OLD_ORG,
            "branch_id": OLD_BRANCH,
            "terminal_id": OLD_TERMINAL,
            "scope_token": "44444444-4444-4444-8444-444444444444",
            "scope_epoch": 3,
            "transition_pending": false,
            "reset_pending": false,
            "offline_terminal_token": null,
            "offline_sequence_lease_start": null,
            "offline_sequence_lease_end": null
        });
        crate::tests::fake_keyring::install_seeded([
            ("terminal_id".to_string(), OLD_TERMINAL.to_string()),
            ("organization_id".to_string(), OLD_ORG.to_string()),
            ("branch_id".to_string(), OLD_BRANCH.to_string()),
            ("admin_dashboard_url".to_string(), server_url.to_string()),
            ("pos_api_key".to_string(), "compat-api-key".to_string()),
            (
                crate::storage::KEY_REPAIR_SCOPE_V1.to_string(),
                scope.to_string(),
            ),
            (
                crate::storage::KEY_REPAIR_QUEUE_AES_KEY_V1.to_string(),
                "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=".to_string(),
            ),
            (
                crate::storage::KEY_REPAIR_ACTOR_ATTESTATION_V1.to_string(),
                "old-actor".to_string(),
            ),
            ("pos_session".to_string(), "old-staff-session".to_string()),
        ])
    }

    fn seed_command_db(state: &db::DbState, server_url: &str) {
        let connection = state.conn.lock().expect("seed managed command db");
        for (key, value) in [
            ("terminal_id", OLD_TERMINAL),
            ("organization_id", OLD_ORG),
            ("branch_id", OLD_BRANCH),
            ("admin_dashboard_url", server_url),
        ] {
            db::set_setting(&connection, "terminal", key, value).expect("seed identity mirror");
        }
        connection
            .execute(
                "INSERT INTO repair_cache (
                    organization_id, branch_id, terminal_id, repair_id, display_number,
                    status, authoritative_status, priority, intake_mode,
                    authoritative_version, optimistic_version, scope_generation,
                    workspace_nonce, workspace_ciphertext, dirty, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, 'R-COMPAT', 'received', 'received',
                           'normal', 'standard', 0, 1, 3, zeroblob(12), zeroblob(24),
                           1, datetime('now'), datetime('now'))",
                rusqlite::params![
                    OLD_ORG,
                    OLD_BRANCH,
                    OLD_TERMINAL,
                    "55555555-5555-4555-8555-555555555555"
                ],
            )
            .expect("seed old repair row");
        connection
            .execute(
                "INSERT INTO parity_sync_queue (
                    id, table_name, record_id, operation, data, organization_id,
                    created_at, retry_delay_ms, module_type, conflict_strategy,
                    version, repair_aggregate_id, status
                 ) VALUES (?1, 'repairs', ?2, 'INSERT', 'opaque', ?3,
                           datetime('now'), 1000, 'repairs', 'manual', 0, ?2, 'pending')",
                rusqlite::params![
                    "66666666-6666-4666-8666-666666666666",
                    "55555555-5555-4555-8555-555555555555",
                    OLD_ORG
                ],
            )
            .expect("seed old repair queue row");
    }

    #[tokio::test(flavor = "current_thread")]
    #[serial_test::serial]
    async fn registered_admin_sync_identity_change_uses_canonical_purge_before_one_success() {
        let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
        let response = serde_json::json!({
            "terminal_id": OLD_TERMINAL,
            "organization_id": NEW_ORG,
            "branch_id": NEW_BRANCH,
            "ghost_mode_feature_enabled": true
        });
        let server = crate::tests::fake_http::MockServer::new(response.to_string());
        let _keyring = seed_command_identity(server.url.as_str());
        let database = crate::tests::harness::TestDb::open();
        seed_command_db(&database.state, server.url.as_str());
        let events = CaptureTerminalEvents::default();

        let result = super::admin_sync_terminal_config_core(&database.state, &events)
            .await
            .expect("canonical compatibility refresh");
        assert_eq!(
            result.get("success").and_then(|value| value.as_bool()),
            Some(true)
        );
        assert_eq!(
            crate::storage::get_credential("organization_id").as_deref(),
            Some(NEW_ORG)
        );
        assert_eq!(
            crate::storage::get_credential("branch_id").as_deref(),
            Some(NEW_BRANCH)
        );
        assert!(
            crate::storage::get_credential(crate::storage::KEY_REPAIR_ACTOR_ATTESTATION_V1)
                .is_none()
        );
        assert!(crate::storage::get_credential("pos_session").is_none());
        let connection = database.state.conn.lock().expect("verify purge");
        let repair_rows: i64 = connection
            .query_row("SELECT COUNT(*) FROM repair_cache", [], |row| row.get(0))
            .expect("count repair rows");
        let queue_rows: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue WHERE module_type = 'repairs'",
                [],
                |row| row.get(0),
            )
            .expect("count repair queue rows");
        drop(connection);
        assert_eq!((repair_rows, queue_rows), (0, 0));
        assert_eq!(events.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    #[serial_test::serial]
    async fn registered_admin_sync_missing_identity_has_zero_mutation_and_zero_success() {
        let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
        let server = crate::tests::fake_http::MockServer::new(
            serde_json::json!({ "terminal_id": OLD_TERMINAL }).to_string(),
        );
        let _keyring = seed_command_identity(server.url.as_str());
        let database = crate::tests::harness::TestDb::open();
        seed_command_db(&database.state, server.url.as_str());
        let events = CaptureTerminalEvents::default();
        let before_keyring = keyring_identity_snapshot();
        let before_db = {
            let connection = database.state.conn.lock().expect("snapshot db");
            db::get_all_settings(&connection)
        };

        super::admin_sync_terminal_config_core(&database.state, &events)
            .await
            .expect_err("missing authoritative tenant identity must fail");

        assert_eq!(keyring_identity_snapshot(), before_keyring);
        let after_db = {
            let connection = database.state.conn.lock().expect("verify db");
            db::get_all_settings(&connection)
        };
        assert_eq!(after_db, before_db);
        assert_eq!(events.len(), 0);
    }

    #[tokio::test(flavor = "current_thread")]
    #[serial_test::serial]
    async fn registered_admin_sync_missing_managed_url_never_uses_matching_sqlite_fallback() {
        let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
        let server = crate::tests::fake_http::MockServer::new(
            serde_json::json!({
                "terminal_id": OLD_TERMINAL,
                "organization_id": OLD_ORG,
                "branch_id": OLD_BRANCH
            })
            .to_string(),
        );
        let _keyring = crate::tests::fake_keyring::install_seeded([
            ("terminal_id", OLD_TERMINAL),
            ("organization_id", OLD_ORG),
            ("branch_id", OLD_BRANCH),
            ("pos_api_key", "plain-api-key"),
        ]);
        let database = crate::tests::harness::TestDb::open();
        seed_command_db(&database.state, server.url.as_str());
        let events = CaptureTerminalEvents::default();
        let before = keyring_identity_snapshot();

        super::admin_sync_terminal_config_core(&database.state, &events)
            .await
            .expect_err("registered command must require managed Admin URL");

        assert_eq!(server.count(), 0);
        assert_eq!(events.len(), 0);
        assert_eq!(keyring_identity_snapshot(), before);
        assert!(crate::storage::get_credential("admin_dashboard_url").is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    #[serial_test::serial]
    async fn registered_admin_sync_same_identity_emits_one_bounded_success() {
        let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
        let response = serde_json::json!({
            "terminal_id": OLD_TERMINAL,
            "organization_id": OLD_ORG,
            "branch_id": OLD_BRANCH
        });
        let server = crate::tests::fake_http::MockServer::new(response.to_string());
        let _keyring = seed_command_identity(server.url.as_str());
        let database = crate::tests::harness::TestDb::open();
        seed_command_db(&database.state, server.url.as_str());
        let events = CaptureTerminalEvents::default();

        super::admin_sync_terminal_config_core(&database.state, &events)
            .await
            .expect("same-identity compatibility refresh");

        assert_eq!(events.len(), 1);
        let connection = database.state.conn.lock().expect("verify rows retained");
        let repair_rows: i64 = connection
            .query_row("SELECT COUNT(*) FROM repair_cache", [], |row| row.get(0))
            .expect("count repair rows");
        assert_eq!(repair_rows, 1);
    }

    #[tokio::test(flavor = "current_thread")]
    #[serial_test::serial]
    async fn identity_change_secondary_sqlite_failure_never_publishes_b_or_success() {
        let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
        let response = serde_json::json!({
            "terminal_id": OLD_TERMINAL,
            "organization_id": NEW_ORG,
            "branch_id": NEW_BRANCH,
            "ghost_mode_feature_enabled": true
        });
        let server = crate::tests::fake_http::MockServer::new(response.to_string());
        let _keyring = seed_command_identity(server.url.as_str());
        let database = crate::tests::harness::TestDb::open();
        seed_command_db(&database.state, server.url.as_str());
        {
            let connection = database
                .state
                .conn
                .lock()
                .expect("inject secondary failure");
            connection
                .execute_batch(
                    "CREATE TRIGGER fail_compat_secondary_write
                     BEFORE INSERT ON local_settings
                     WHEN NEW.setting_category = 'terminal'
                      AND NEW.setting_key = 'ghost_mode_feature_enabled'
                      AND NEW.setting_value = 'true'
                     BEGIN
                       SELECT RAISE(ABORT, 'private secondary write failure');
                     END;",
                )
                .expect("install secondary failure trigger");
        }
        let events = CaptureTerminalEvents::default();

        let error = super::admin_sync_terminal_config_core(&database.state, &events)
            .await
            .expect_err("secondary failure must fail closed before B publication");
        assert!(!error.contains("private secondary write failure"));
        assert_eq!(events.len(), 0);
        let published_b = crate::storage::get_credential("organization_id").as_deref()
            == Some(NEW_ORG)
            || crate::storage::get_credential("branch_id").as_deref() == Some(NEW_BRANCH);
        let pending =
            crate::commands::settings::terminal_connection_rebind_pending(&database.state)
                .expect("read durable candidate marker");
        assert!(
            !published_b || pending,
            "B became usable after a failed secondary generation"
        );
    }

    fn test_db_state() -> db::DbState {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS local_settings (
                id TEXT PRIMARY KEY DEFAULT (lower(hex(randomblob(16)))),
                setting_category TEXT NOT NULL,
                setting_key TEXT NOT NULL,
                setting_value TEXT NOT NULL,
                last_sync TEXT DEFAULT '',
                created_at TEXT DEFAULT (datetime('now')),
                updated_at TEXT DEFAULT (datetime('now')),
                UNIQUE(setting_category, setting_key)
            );",
        )
        .expect("create local_settings");
        db::DbState {
            conn: Mutex::new(conn),
            db_path: PathBuf::from(":memory:"),
        }
    }

    // Vertical salon follow-ups item 3 (21/10/2026).
    fn reservation_overlay_state() -> db::DbState {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        crate::db::run_migrations_for_test(&conn);
        crate::sync_queue::create_tables(&conn).expect("create sync queue tables");
        crate::db::set_setting(&conn, "terminal", "organization_id", OLD_ORG).unwrap();
        crate::db::set_setting(&conn, "terminal", "branch_id", OLD_BRANCH).unwrap();
        db::DbState {
            conn: Mutex::new(conn),
            db_path: PathBuf::from(":memory:"),
        }
    }

    fn reservation_row(id: &str, status: &str) -> Value {
        serde_json::json!({
            "id": id,
            "organization_id": OLD_ORG,
            "branch_id": OLD_BRANCH,
            "status": status,
            "reservation_date": "2026-10-21",
            "customer_name": "Guest",
        })
    }

    fn reservation_status_in(answer: &Value, id: &str) -> Option<String> {
        answer["reservations"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"] == id))
            .and_then(|row| row["status"].as_str())
            .map(str::to_string)
    }

    #[test]
    fn reservation_overlay_never_shows_a_refused_status_over_the_server_row() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = reservation_overlay_state();
        let (refused, created, edited) = ("res-refused", "res-local-create", "res-edited");
        {
            let conn = db.conn.lock().unwrap();
            for (local, server, doc) in [
                (
                    refused,
                    Some(refused),
                    reservation_row(refused, "confirmed"),
                ),
                (created, None, reservation_row(created, "pending")),
                (edited, Some(edited), reservation_row(edited, "confirmed")),
            ] {
                conn.execute(
                    "INSERT INTO reservation_local_identity(local_id,server_id,organization_id,branch_id,data)
                     VALUES(?1,?2,?3,?4,?5)",
                    rusqlite::params![local, server, OLD_ORG, OLD_BRANCH, doc.to_string()],
                )
                .unwrap();
            }
            for (id, record, operation, status) in [
                // The status change the server refused, kept as a draft.
                ("q-refused", refused, "UPDATE", "conflict"),
                // Legitimate pending rows keep showing.
                ("q-create", created, "INSERT", "pending"),
                ("q-edit", edited, "UPDATE", "pending"),
            ] {
                conn.execute(
                    "INSERT INTO parity_sync_queue(id,table_name,record_id,operation,data,organization_id,module_type,status)
                     VALUES(?1,'reservations',?2,?3,'{\"status\":\"confirmed\"}',?4,'hospitality',?5)",
                    rusqlite::params![id, record, operation, OLD_ORG, status],
                )
                .unwrap();
            }
        }
        let path = "/api/pos/reservations?date=2026-10-21";

        let mut answer = serde_json::json!({"success": true, "reservations": [
            reservation_row(refused, "cancelled"),
            reservation_row(edited, "pending"),
        ]});
        overlay_pending_reservations(&db, path, &mut answer, true).unwrap();
        assert_eq!(
            reservation_status_in(&answer, refused).as_deref(),
            Some("cancelled")
        );
        assert_eq!(
            reservation_status_in(&answer, edited).as_deref(),
            Some("confirmed")
        );
        assert_eq!(
            reservation_status_in(&answer, created).as_deref(),
            Some("pending")
        );

        // The local document took the server row, so the offline fallback
        // (every local document) never brings the refused status back.
        let stored: String = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT data FROM reservation_local_identity WHERE local_id=?1",
                [refused],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&stored).unwrap(),
            reservation_row(refused, "cancelled")
        );
        let mut offline = serde_json::json!({"success": true, "reservations": []});
        overlay_pending_reservations(&db, path, &mut offline, false).unwrap();
        assert_eq!(
            reservation_status_in(&offline, refused).as_deref(),
            Some("cancelled")
        );
        assert_eq!(
            reservation_status_in(&offline, edited).as_deref(),
            Some("confirmed")
        );
        assert_eq!(
            reservation_status_in(&offline, created).as_deref(),
            Some("pending")
        );

        // A single read keeps the server row too.
        let mut single = serde_json::json!({"success": true, "reservation": reservation_row(refused, "cancelled")});
        overlay_pending_reservations(
            &db,
            &format!("/api/pos/reservations/{refused}"),
            &mut single,
            true,
        )
        .unwrap();
        assert_eq!(single["reservation"]["status"], "cancelled");

        // A server row of another branch never lands in this branch's document.
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE reservation_local_identity SET data=?1 WHERE local_id=?2",
                rusqlite::params![reservation_row(refused, "confirmed").to_string(), refused],
            )
            .unwrap();
        }
        let mut foreign = reservation_row(refused, "no_show");
        foreign["branch_id"] = serde_json::json!(NEW_BRANCH);
        let mut answer = serde_json::json!({"success": true, "reservations": [foreign]});
        overlay_pending_reservations(&db, path, &mut answer, true).unwrap();
        let stored: String = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT data FROM reservation_local_identity WHERE local_id=?1",
                [refused],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&stored).unwrap()["status"],
            "confirmed"
        );
    }

    #[test]
    fn parse_admin_fetch_payload_supports_legacy_tuple() {
        let parsed = parse_admin_fetch_payload(
            Some(serde_json::json!("/api/pos/coupons")),
            Some(serde_json::json!({
                "method": "post",
                "body": { "name": "happy-hour" }
            })),
        )
        .expect("legacy tuple should parse");

        assert_eq!(parsed.path, "/api/pos/coupons");
        assert_eq!(
            parsed.options.get("method").and_then(|v| v.as_str()),
            Some("post")
        );
    }

    #[test]
    fn parse_admin_fetch_payload_supports_object_payload() {
        let parsed = parse_admin_fetch_payload(
            Some(serde_json::json!({
                "path": "/api/pos/tables",
                "method": "GET",
                "query": { "limit": 100 }
            })),
            None,
        )
        .expect("object payload should parse");

        assert_eq!(parsed.path, "/api/pos/tables");
        assert_eq!(
            parsed
                .options
                .get("query")
                .and_then(|v| v.get("limit"))
                .and_then(|v| v.as_i64()),
            Some(100)
        );
    }

    #[test]
    fn parse_admin_fetch_payload_merges_options_from_arg1() {
        let parsed = parse_admin_fetch_payload(
            Some(serde_json::json!({
                "path": "/api/pos/services",
                "options": { "method": "GET" }
            })),
            Some(serde_json::json!({
                "query": { "active": true }
            })),
        )
        .expect("options merge should parse");

        assert_eq!(
            parsed.options.get("method").and_then(|v| v.as_str()),
            Some("GET")
        );
        assert_eq!(
            parsed
                .options
                .get("query")
                .and_then(|v| v.get("active"))
                .and_then(|v| v.as_bool()),
            Some(true)
        );
    }

    #[test]
    fn parse_admin_fetch_payload_supports_path_from_arg1_string() {
        let parsed = parse_admin_fetch_payload(
            Some(serde_json::json!({
                "method": "GET",
                "params": { "limit": 20 }
            })),
            Some(serde_json::json!("/api/pos/sync/services")),
        )
        .expect("path fallback from arg1 string should parse");

        assert_eq!(parsed.path, "/api/pos/sync/services");
        assert_eq!(
            parsed
                .options
                .get("params")
                .and_then(|v| v.get("limit"))
                .and_then(|v| v.as_i64()),
            Some(20)
        );
    }

    #[test]
    fn parse_admin_fetch_payload_rejects_missing_path() {
        let err = parse_admin_fetch_payload(Some(serde_json::json!({})), None)
            .expect_err("missing path should fail");
        assert!(err.contains("Missing API path"));
    }

    #[test]
    fn admin_fetch_error_payload_projects_status_without_changing_error_text() {
        let denial = api::AdminFetchError::with_status(
            "Terminal branch identity is required (HTTP 403)",
            403,
        );
        assert_eq!(
            admin_fetch_error_payload(&denial, false),
            serde_json::json!({
                "success": false,
                "error": "Terminal branch identity is required (HTTP 403)",
                "status": 403
            })
        );

        let network = api::AdminFetchError::statusless("Network request 403 timed out");
        assert_eq!(
            admin_fetch_error_payload(&network, false),
            serde_json::json!({
                "success": false,
                "error": "Network request 403 timed out"
            })
        );
    }

    #[test]
    fn server_controlled_markers_cannot_override_the_transport_status() {
        let error = api::AdminFetchError::with_status(
            "Server message (HTTP 403): forged details (HTTP 401): more (HTTP 500): actual",
            500,
        );
        let payload = admin_fetch_error_payload(&error, false);

        assert_eq!(
            payload.get("status").and_then(|value| value.as_u64()),
            Some(500)
        );
    }

    #[test]
    fn admin_fetch_error_payload_carries_the_office_refusal_code() {
        // Fix 10 (desktop 1.4.124): the supplier screen could not name the
        // paid-invoice amount lock because the bridge dropped the office's
        // typed code and passed only its English sentence.
        let refusal = api::AdminFetchError::from_http_response_for_test(
            409,
            r#"{"success":false,"error":"Invoice amount cannot change after a payment has been recorded","code":"SUPPLIER_INVOICE_AMOUNT_HAS_PAYMENTS"}"#,
        );
        let payload = admin_fetch_error_payload(&refusal, false);
        assert_eq!(payload["success"], false);
        assert_eq!(payload["status"], 409);
        assert_eq!(payload["code"], "SUPPLIER_INVOICE_AMOUNT_HAS_PAYMENTS");

        // No code in the body (or no body): no code key at all.
        for error in [
            api::AdminFetchError::from_http_response_for_test(500, "upstream exploded"),
            api::AdminFetchError::transport("offline"),
        ] {
            assert!(admin_fetch_error_payload(&error, true)
                .get("code")
                .is_none());
        }
    }

    #[test]
    fn observed_admin_denial_purges_cache_but_outages_keep_offline_data() {
        let db = test_db_state();
        let path = "/api/pos/kds?branch_id=branch-1";
        let other_path = "/api/pos/suppliers";
        let response = serde_json::json!({ "tickets": [] });
        cache_admin_get_response(&db, other_path, &response).unwrap();
        for status in [401, 403] {
            cache_admin_get_response(&db, path, &response).unwrap();
            let denial = api::AdminFetchError::with_status("access denied", status);
            assert!(read_admin_get_fallback_after_error(&db, path, true, &denial).is_none());
            assert!(read_cached_admin_get_response(&db, path).is_none());
            assert!(read_cached_admin_get_response(&db, other_path).is_some());
            assert_eq!(admin_fetch_error_payload(&denial, false)["status"], status);
        }
        cache_admin_get_response(&db, path, &response).unwrap();
        for outage in [
            api::AdminFetchError::statusless("network 403 timeout"),
            api::AdminFetchError::with_status("upstream message (HTTP 401)", 503),
        ] {
            assert_eq!(
                read_admin_get_fallback_after_error(&db, path, true, &outage)
                    .unwrap()
                    .0,
                response
            );
            assert!(read_admin_get_fallback_after_error(&db, path, false, &outage).is_none());
        }
    }

    #[test]
    fn cacheable_admin_get_only_applies_to_pos_get_routes() {
        assert!(is_cacheable_admin_get("GET", "/api/pos/suppliers"));
        assert!(is_cacheable_admin_get(
            "get",
            "/api/pos/tables?branch_id=branch-1"
        ));
        assert!(!is_cacheable_admin_get("POST", "/api/pos/suppliers"));
        assert!(!is_cacheable_admin_get("GET", "/api/admin/users"));
    }

    #[test]
    fn gift_card_routes_are_never_offline_cacheable() {
        for path in [
            "/api/pos/gift-cards",
            "/api/pos/gift-cards/",
            "/api/pos/gift-cards?status=active",
            "/api/pos/gift-cards/status",
            "/api/pos/gift-cards/lookup?card_number=GC1",
        ] {
            assert!(
                !is_cacheable_admin_get("GET", path),
                "{path} must stay live"
            );
        }
        assert!(is_cacheable_admin_get("GET", "/api/pos/gift-cardsets"));
    }

    #[test]
    fn phone_shift_readiness_is_never_offline_cacheable() {
        for path in [
            "/api/pos/shifts/unit-readiness",
            "/api/pos/shifts/unit-readiness/",
            "/api/pos/shifts/unit-readiness?since=2026-10-14T06%3A00%3A00.000Z",
        ] {
            assert!(
                !is_cacheable_admin_get("GET", path),
                "{path} must stay live"
            );
        }
    }

    #[test]
    fn manual_card_admission_is_never_offline_cacheable() {
        for path in [
            "/api/pos/payments/manual-admission",
            "/api/pos/payments/manual-admission?terminal_id=terminal-1",
        ] {
            assert!(!is_cacheable_admin_get("GET", path), "{path}");
        }
    }

    #[test]
    fn platform_availability_is_never_offline_cacheable() {
        for path in [
            "/api/pos/platforms",
            "/api/pos/platforms/",
            "/api/pos/platforms?refresh=1",
            "/api/pos/platforms#status",
            "/api/pos/platforms/efood",
        ] {
            assert!(!is_cacheable_admin_get("GET", path));
        }
        assert!(is_cacheable_admin_get("GET", "/api/pos/integrations"));
    }

    #[test]
    fn snapshot_version_fences_and_pages_cannot_use_generic_offline_fallback() {
        assert!(!is_cacheable_admin_get(
            "GET",
            "/api/pos/sync-version?module=inventory"
        ));
        for route in [
            "inventory",
            "products",
            "product-categories",
            "loyalty/customers",
            "sync/inventory_items",
            "sync/retail_products",
        ] {
            assert!(!is_cacheable_admin_get(
                "GET",
                &format!("/api/pos/{route}?limit=200&offset=0")
            ));
            assert!(!is_cacheable_admin_get(
                "GET",
                &format!("/api/pos/{route}?offset=200")
            ));
        }
        assert!(is_cacheable_admin_get(
            "GET",
            "/api/pos/inventory?low_stock=true"
        ));
        assert!(is_cacheable_admin_get("GET", "/api/pos/products"));
    }

    #[test]
    fn delta_cursor_gets_are_not_offline_cacheable() {
        // The canonical PO snapshot path stays cacheable for offline
        // fallback, but point-in-time delta pulls must never be cached:
        // wrong semantics on replay, and one dead row per cursor forever.
        assert!(is_cacheable_admin_get("GET", "/api/pos/purchase-orders"));
        assert!(is_cacheable_admin_get(
            "GET",
            "/api/pos/purchase-orders?status=ordered"
        ));
        assert!(!is_cacheable_admin_get(
            "GET",
            "/api/pos/purchase-orders?updated_since=2026-08-05T10%3A00%3A00.000Z"
        ));
        assert!(!is_cacheable_admin_get(
            "GET",
            "/api/pos/purchase-orders?status=ordered&updated_since=2026-08-05T10%3A00%3A00.000Z"
        ));
    }

    #[test]
    fn caller_id_namespace_is_not_offline_cacheable() {
        for path in [
            "/api/pos/caller-id",
            "/api/pos/caller-id/",
            "/api/pos/caller-id/config",
            "/api/pos/caller-id/events",
            "/api/pos/caller-id/events/",
            "/api/pos/caller-id/events?cursor=next",
            "/api/pos/caller-id/events#pending",
        ] {
            assert!(
                !is_cacheable_admin_get("GET", path),
                "Caller ID live route must not be cached: {path}"
            );
        }
        assert!(is_cacheable_admin_get("GET", "/api/pos/suppliers"));
    }

    #[test]
    fn repair_get_namespace_is_never_cached_and_legacy_rows_are_purged() {
        for path in [
            "/api/pos/repairs",
            "/api/pos/repairs/",
            "/api/pos/repairs?status=ready",
            "/api/pos/repairs/settings",
            "/api/pos/repairs/88888888-8888-4888-8888-888888888888",
            "/api/pos/repairs/88888888-8888-4888-8888-888888888888/attachments?limit=20",
        ] {
            assert!(
                !is_cacheable_admin_get("GET", path),
                "repair route must not use generic Admin GET cache: {path}"
            );
        }
        assert!(is_cacheable_admin_get("GET", "/api/pos/repairs-export"));
        assert!(is_cacheable_admin_get("GET", "/api/pos/suppliers"));

        let db = test_db_state();
        let repair_path = "/api/pos/repairs?status=ready";
        let near_prefix_path = "/api/pos/repairs-export?format=csv";
        let ordinary_path = "/api/pos/suppliers";
        let repair_key = admin_api_cache_key(repair_path);
        let equivalent_repair_paths = [
            "/api/pos/%72epairs?status=ready",
            "/api/pos/%2572epairs/settings",
            "/api/pos//repairs/88888888-8888-4888-8888-888888888888",
            "/api/pos/./repairs/88888888-8888-4888-8888-888888888888",
            "/api/pos/%255crepairs/88888888-8888-4888-8888-888888888888",
        ];
        let near_prefix_key = admin_api_cache_key(near_prefix_path);
        write_local_json(
            &db,
            &repair_key,
            &serde_json::json!({
                "path": repair_path,
                "cachedAt": "2026-08-26T10:00:00Z",
                "data": { "repairs": [{ "intake_notes": "legacy PII" }] }
            }),
        )
        .expect("seed legacy repair cache");
        for path in equivalent_repair_paths {
            write_local_json(
                &db,
                &admin_api_cache_key(path),
                &serde_json::json!({
                    "path": path,
                    "cachedAt": "2026-08-26T10:00:00Z",
                    "data": { "repairs": [{ "diagnosis": "legacy encoded PII" }] }
                }),
            )
            .expect("seed equivalent legacy repair cache");
        }
        write_local_json(
            &db,
            &near_prefix_key,
            &serde_json::json!({
                "path": near_prefix_path,
                "cachedAt": "2026-08-26T10:00:00Z",
                "data": { "items": [] }
            }),
        )
        .expect("seed near-prefix cache");
        cache_admin_get_response(&db, ordinary_path, &serde_json::json!({ "items": [] }))
            .expect("seed ordinary cache");

        assert!(read_cached_admin_get_response(&db, repair_path).is_none());
        assert!(read_cached_admin_get_response(&db, ordinary_path).is_some());
        let listed = list_cached_admin_get_paths(&db, &[]).expect("list cache paths");
        assert!(!listed.iter().any(|path| is_repair_admin_route(path)));
        assert!(listed.contains(&ordinary_path.to_string()));

        assert_eq!(
            purge_repair_admin_cache(&db).expect("purge legacy repair cache"),
            1 + equivalent_repair_paths.len()
        );
        assert!(read_local_json(&db, &repair_key)
            .expect("read purged repair cache key")
            .is_null());
        for path in equivalent_repair_paths {
            assert!(
                read_local_json(&db, &admin_api_cache_key(path))
                    .expect("read equivalent purged repair cache key")
                    .is_null(),
                "equivalent repair cache path was retained: {path}"
            );
        }
        assert!(!read_local_json(&db, &near_prefix_key)
            .expect("read retained near-prefix cache key")
            .is_null());
        assert!(read_cached_admin_get_response(&db, ordinary_path).is_some());

        cache_admin_get_response(
            &db,
            "/api/pos/repairs/settings",
            &serde_json::json!({ "settings": { "private": true } }),
        )
        .expect("repair cache write is a safe no-op");
        assert!(
            read_local_json(&db, &admin_api_cache_key("/api/pos/repairs/settings"))
                .expect("read repair cache no-op key")
                .is_null()
        );
    }

    #[test]
    fn generic_admin_bridge_rejects_every_repair_namespace_form_and_method() {
        let repair_paths = [
            "/api/pos/repairs",
            "/api/pos/repairs/",
            "/api/pos/repairs?status=ready",
            "/api/pos/repairs#fragment",
            "/api/pos/repairs/settings",
            "/api/pos/%72epairs",
            "/api/pos/%2572epairs",
            "/api/pos/repairs%2F88888888-8888-4888-8888-888888888888",
            "/api/pos/repairs%252F88888888-8888-4888-8888-888888888888",
            "/api/pos//repairs",
            "/api/pos/./repairs",
            "/api/pos/%2e/repairs",
            "/api/pos/%2E/repairs",
            "/api/pos/%252e/repairs",
            "/api/pos\\repairs",
            "/api/pos/%5crepairs",
            "/api/pos/%255crepairs",
        ];
        for method in ["GET", "POST", "PATCH", "PUT", "DELETE"] {
            for path in repair_paths {
                assert_eq!(
                    validate_generic_admin_fetch(method, path),
                    Err("REPAIR_TYPED_TRANSPORT_REQUIRED"),
                    "generic {method} unexpectedly allowed {path}"
                );
            }
        }
        for allowed in [
            "/api/pos/repairs-export",
            "/api/pos/repairs-export?format=csv",
            "/api/pos/suppliers?search=repairs%2Fready",
        ] {
            assert_eq!(validate_generic_admin_fetch("GET", allowed), Ok(()));
        }
    }

    /// Privacy erasure (14/10/2026): every customer search answer was saved
    /// per query, with no expiry, and a tombstone only reached
    /// `customer_cache_v1`, so an erased customer stayed on the till inside
    /// them and was served offline.
    #[test]
    fn customer_answers_are_never_offline_cacheable() {
        for path in [
            "/api/pos/customers",
            "/api/pos/customers/",
            "/api/pos/customers?search=6948&phone=6948",
            "/api/pos/customers?page=1&limit=500",
            "/api/pos/customers#list",
            "/api/pos/customers/cust-1",
            "/api/pos/customers/cust-1/addresses",
        ] {
            assert!(!is_cacheable_admin_get("GET", path), "{path}");
        }
        assert!(is_cacheable_admin_get("GET", "/api/pos/suppliers"));
    }

    #[test]
    fn saved_customer_answers_are_purged_and_never_served() {
        let db = test_db_state();
        let saved_search = "/api/pos/customers?search=maria&phone=maria";
        let saved_addresses = "/api/pos/customers/cust-1/addresses";
        let ordinary = "/api/pos/suppliers";
        // Rows an earlier build saved.
        for path in [saved_search, saved_addresses] {
            write_local_json(
                &db,
                &admin_api_cache_key(path),
                &serde_json::json!({
                    "path": path,
                    "cachedAt": "2026-10-01T10:00:00Z",
                    "data": {
                        "success": true,
                        "customers": [{ "id": "cust-1", "name": "Μαρία", "phone": "6948128474" }]
                    }
                }),
            )
            .expect("seed a saved customer answer");
        }
        cache_admin_get_response(&db, ordinary, &serde_json::json!({ "items": [] }))
            .expect("seed ordinary cache");

        // Never served, not even before the startup purge.
        assert!(read_cached_admin_get_response(&db, saved_search).is_none());
        // A new answer is not saved.
        cache_admin_get_response(
            &db,
            "/api/pos/customers?search=ada",
            &serde_json::json!({ "success": true, "customers": [{ "id": "cust-2" }] }),
        )
        .expect("customer answer refused quietly");

        assert_eq!(purge_customer_admin_cache(&db).expect("purge"), 2);
        assert_eq!(
            list_cached_admin_get_paths(&db, &[]).expect("list cache paths"),
            vec![ordinary.to_string()]
        );
    }

    #[test]
    fn caller_id_cache_purge_removes_legacy_sensitive_rows_only() {
        let db = test_db_state();
        let sensitive_path = "/api/pos/caller-id/config";
        let ordinary_path = "/api/pos/suppliers";
        cache_admin_get_response(
            &db,
            sensitive_path,
            &serde_json::json!({
                "sourceLines": [{ "credentials": { "present": true } }]
            }),
        )
        .expect("seed sensitive legacy cache");
        cache_admin_get_response(
            &db,
            ordinary_path,
            &serde_json::json!({
                "items": []
            }),
        )
        .expect("seed ordinary cache");

        purge_caller_id_admin_cache(&db).expect("purge Caller ID cache");

        assert!(read_cached_admin_get_response(&db, sensitive_path).is_none());
        assert!(read_cached_admin_get_response(&db, ordinary_path).is_some());
    }

    #[test]
    fn admin_success_moves_large_payloads_into_both_ipc_envelopes() {
        for meta in [
            serde_json::json!({ "source": "remote" }),
            serde_json::json!({
                "source": "cache", "offlineFallback": true,
                "path": "/api/pos/suppliers", "cachedAt": "2026-01-01T00:00:00Z"
            }),
        ] {
            let data = serde_json::json!({ "items": [{ "detail": "x".repeat(64 * 1024) }] });
            let original = data["items"][0]["detail"].as_str().unwrap().as_ptr();
            let reply = admin_fetch_success_payload(data, meta.clone());
            assert_eq!(reply["success"], true);
            assert_eq!(reply["status"], 200);
            assert_eq!(reply["meta"], meta);
            assert_eq!(
                reply["data"]["items"][0]["detail"]
                    .as_str()
                    .unwrap()
                    .as_ptr(),
                original
            );
        }
    }

    #[test]
    fn cache_reads_legacy_timestamps_and_ignores_malformed_or_empty_entries() {
        let db = test_db_state();
        let path = "/api/pos/suppliers";
        let key = admin_api_cache_key(path);
        let seed = |raw| db::set_setting(&db.conn.lock().unwrap(), "local", &key, raw).unwrap();
        seed(r#"{"updatedAt":"then","data":{"items":[]}}"#);
        assert_eq!(
            read_cached_admin_get_response(&db, path),
            Some((serde_json::json!({ "items": [] }), Some("then".into())))
        );
        for raw in ["{", "{}", r#"{"data":null}"#] {
            seed(raw);
            assert!(read_cached_admin_get_response(&db, path).is_none());
        }
    }

    #[test]
    fn admin_api_cache_round_trips_from_local_settings() {
        let db = test_db_state();
        let path = "/api/pos/inventory?branch_id=branch-1";
        let response = serde_json::json!({
            "success": true,
            "items": [{ "id": "inv-1" }]
        });

        cache_admin_get_response(&db, path, &response).expect("cache response");
        let (cached_data, cached_at) =
            read_cached_admin_get_response(&db, path).expect("cached response");

        assert_eq!(cached_data, response);
        assert!(cached_at.is_some());
    }
}
