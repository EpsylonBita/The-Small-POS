//! Cancelling an order that still owes money is explicit (item D1, fix
//! review 30/09/2026): a reason, the desktop's approval for money actions,
//! and an audit entry.
//!
//! Symptom: releasing a table relied on the server to cancel its order; the
//! server now frees the table and leaves an owing order open, so the order
//! lingered as an orphan: shown occupied, payable, not cancellable from the
//! check, exempt from the Z. The till now asks, and a cancellation needs a
//! reason and someone who may cancel: the cashier on shift here who holds the
//! right, with no second PIN (founder, 07/12/2026), or a holder's own PIN.

use rusqlite::params;
use serde_json::{json, Value};

use crate::auth::GuardedCommandError;
use crate::tests::fake_keyring;
use crate::tests::harness::TestDb;

const TERMINAL_ID: &str = "terminal-cancel";
const BRANCH_ID: &str = "branch-cancel";
const ORDER_ID: &str = "ord-cancel-owing";

const CASHIER_ID: &str = "11111111-1111-4111-8111-111111111111";

fn seed(conn: &rusqlite::Connection) {
    crate::db::set_setting(conn, "terminal", "__ignore_keyring", "1").unwrap();
    crate::db::set_setting(conn, "terminal", "terminal_id", TERMINAL_ID).unwrap();
    crate::db::set_setting(conn, "terminal", "branch_id", BRANCH_ID).unwrap();
    let hash = bcrypt::hash("4321", 4).unwrap();
    crate::db::set_setting(conn, "staff", "staff_pin_hash", &hash).unwrap();
    conn.execute(
        "INSERT INTO staff_shifts (id, staff_id, staff_name, branch_id, terminal_id,
            role_type, check_in_time, opening_cash_amount, opening_cash_amount_cents,
            status, sync_status, created_at, updated_at)
         VALUES ('shift-cancel', ?3, 'Cashier', ?1, ?2, 'cashier',
                 '2026-09-30T08:00:00Z', 100.0, 10000, 'active', 'pending',
                 '2026-09-30T08:00:00Z', '2026-09-30T08:00:00Z')",
        params![BRANCH_ID, TERMINAL_ID, CASHIER_ID],
    )
    .unwrap();
    seed_roster(conn, &["pos.orders.cancel"]);
    // A dine-in order that still owes 13.00.
    conn.execute(
        "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
            status, order_type, payment_status, sync_status, branch_id, terminal_id,
            created_at, updated_at)
         VALUES (?1, 'T-0005', '[]', 13.0, 1300, 'pending', 'dine-in', 'pending', 'synced',
                 ?2, ?3, '2026-09-30T10:00:00Z', '2026-09-30T10:00:00Z')",
        params![ORDER_ID, BRANCH_ID, TERMINAL_ID],
    )
    .unwrap();
}

/// What the saved staff list lets the cashier on shift do.
fn seed_roster(conn: &rusqlite::Connection, permissions: &[&str]) {
    let cache = json!({
        "version": 1, "branch_id": BRANCH_ID, "synced_at": "2026-09-30T08:00:00Z",
        "staff": [{
            "id": CASHIER_ID, "is_active": true, "can_login_pos": true,
            "permissions": permissions,
        }],
    });
    crate::db::set_setting(
        conn,
        "staff_auth_cache",
        &format!("branch_{BRANCH_ID}"),
        &cache.to_string(),
    )
    .unwrap();
}

fn error_code(error: &GuardedCommandError) -> &str {
    match error {
        GuardedCommandError::Structured(error) => error.code,
        _ => "",
    }
}

fn authorize(
    td: &TestDb,
    auth: &crate::auth::AuthState,
    reason: &str,
) -> Result<(String, String, crate::auth::MoneyApprover), GuardedCommandError> {
    crate::commands::orders::authorize_owing_order_cancel(
        &td.state,
        auth,
        Some(json!({ "orderId": ORDER_ID, "reason": reason })),
    )
}

#[test]
fn cancelling_an_owing_order_needs_a_reason_and_the_money_approval() {
    let _keyring =
        fake_keyring::install_seeded([("terminal_id", TERMINAL_ID), ("branch_id", BRANCH_ID)]);
    let td = TestDb::open();
    seed(&td.state.conn.lock().unwrap());
    let auth = crate::auth::AuthState::new();

    assert!(
        authorize(&td, &auth, "   ").is_err(),
        "no reason, no cancellation"
    );
    let refused = authorize(&td, &auth, "The customer left").expect_err("no session");
    assert_eq!(error_code(&refused), "AUTH_SESSION_REQUIRED");
    crate::auth::login(Some(json!({ "pin": "4321" })), &td.state, &auth).expect("staff login");

    // Without the right, neither the session nor the till's shared PIN is it.
    seed_roster(&td.state.conn.lock().unwrap(), &["pos.orders.update"]);
    crate::auth::confirm_privileged_action(
        Some(json!({ "pin": "4321", "scope": "cash_drawer_control" })),
        &td.state,
        &auth,
    )
    .expect("PIN confirmation");
    let refused = authorize(&td, &auth, "The customer left").expect_err("no right");
    assert_eq!(error_code(&refused), "REAUTH_REQUIRED");

    // The cashier on shift who holds it cancels with no second PIN, by name.
    seed_roster(&td.state.conn.lock().unwrap(), &["pos.orders.cancel"]);
    let (order_id, reason, approver) =
        authorize(&td, &auth, "  The customer left  ").expect("approved");
    assert_eq!(approver.via, "shift_permission");
    assert_eq!(approver.manager_staff_id.as_deref(), Some(CASHIER_ID));
    assert_eq!(order_id, ORDER_ID);
    assert_eq!(reason, "The customer left");
}

fn seed_payment(conn: &rusqlite::Connection, id: &str, status: &str) {
    conn.execute(
        "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
             sync_status, created_at, updated_at)
         VALUES (?1, ?2, 'cash', 5.0, 500, ?3, 'synced',
                 '2026-09-30T10:05:00Z', '2026-09-30T10:05:00Z')",
        params![id, ORDER_ID, status],
    )
    .expect("seed a payment");
}

/// Android parity: money taken on the order is voided or refunded from the
/// order first (or the rest is collected). Cancelling it here would take
/// back what the drawer counted for it while the payment stays recorded.
#[test]
fn an_order_money_was_taken_on_is_not_cancelled_here() {
    let _keyring =
        fake_keyring::install_seeded([("terminal_id", TERMINAL_ID), ("branch_id", BRANCH_ID)]);
    let td = TestDb::open();
    {
        let conn = td.state.conn.lock().unwrap();
        seed(&conn);
        seed_payment(&conn, "pay-voided", "voided");
    }
    let auth = crate::auth::AuthState::new();
    crate::auth::login(Some(json!({ "pin": "4321" })), &td.state, &auth).expect("staff login");
    // A voided payment is not money taken.
    authorize(&td, &auth, "The customer left").expect("nothing was taken");

    seed_payment(&td.state.conn.lock().unwrap(), "pay-part", "completed");
    let refused = authorize(&td, &auth, "The customer left").expect_err("money was taken");
    assert!(
        refused
            .to_string()
            .starts_with(crate::commands::orders::ORDER_HAS_PAYMENTS),
        "{refused}"
    );
    // Refused before any PIN is asked.
    let fresh = crate::auth::AuthState::new();
    let refused = authorize(&td, &fresh, "The customer left").expect_err("money was taken");
    assert!(refused
        .to_string()
        .starts_with(crate::commands::orders::ORDER_HAS_PAYMENTS));
}

const TABLE_SESSION: &str = "22222222-2222-4222-8222-222222222222";
const CHECK_IN: &str = "33333333-3333-4333-8333-333333333333";

/// The owing order belongs to a table whose check the server knows.
fn seed_table(conn: &rusqlite::Connection) {
    // First: the saved staff list is kept under the till's organization.
    crate::db::set_setting(conn, "terminal", "organization_id", "org-cancel").unwrap();
    seed(conn);
    conn.execute(
        "UPDATE orders SET table_id = 'table-1', table_session_id = ?2 WHERE id = ?1",
        params![ORDER_ID, TABLE_SESSION],
    )
    .unwrap();
}

/// A check-in of the cashier that the server answered.
fn check_in(terminal: &str, lasts: chrono::Duration) {
    let now = chrono::Utc::now();
    let issued = now + lasts - chrono::Duration::hours(8);
    crate::hosted_staff_sessions::record_check_in(
        &crate::hosted_staff_sessions::check_in_reply(
            CASHIER_ID,
            CHECK_IN,
            terminal,
            "cashier",
            &["pos.orders.cancel"],
            now + lasts,
        ),
        CASHIER_ID,
        issued,
    );
}

fn authorize_with_pin(
    td: &TestDb,
    auth: &crate::auth::AuthState,
) -> Result<(String, String, crate::auth::MoneyApprover), GuardedCommandError> {
    crate::commands::orders::authorize_owing_order_cancel(
        &td.state,
        auth,
        Some(json!({ "orderId": ORDER_ID, "reason": "The customer left", "managerPin": "9999" })),
    )
}

/// The server takes a table's cancellation from the checked-in cashier in place
/// of their PIN. Without such a check-in the till asks for the PIN up front.
#[test]
fn the_cashier_on_shift_cancels_a_table_with_their_own_check_in_and_nobody_else() {
    let _keyring =
        fake_keyring::install_seeded([("terminal_id", TERMINAL_ID), ("branch_id", BRANCH_ID)]);
    let td = TestDb::open();
    seed_table(&td.state.conn.lock().unwrap());
    let auth = crate::auth::AuthState::new();
    crate::auth::login(Some(json!({ "pin": "4321" })), &td.state, &auth).expect("staff login");
    let asks_pin = |why: &str| {
        let refused = authorize(&td, &auth, "The customer left").expect_err(why);
        assert_eq!(error_code(&refused), "REAUTH_REQUIRED", "{why}");
    };

    asks_pin("checked in without the server");
    check_in("another-till", chrono::Duration::hours(1));
    asks_pin("checked in at another till");
    check_in(TERMINAL_ID, chrono::Duration::seconds(-1));
    asks_pin("the check-in expired");

    check_in(TERMINAL_ID, chrono::Duration::hours(1));
    let (_, _, approver) = authorize(&td, &auth, "The customer left").expect("approved");
    assert_eq!(approver.via, "shift_permission");
    assert_eq!(approver.manager_staff_id.as_deref(), Some(CASHIER_ID));

    // A PIN typed for a table names its own holder, never the cashier on shift.
    let refused = authorize_with_pin(&td, &auth).expect_err("no PIN was confirmed");
    assert_eq!(error_code(&refused), "REAUTH_REQUIRED");

    seed_roster(&td.state.conn.lock().unwrap(), &["pos.orders.update"]);
    asks_pin("the right was taken away");
    seed_roster(&td.state.conn.lock().unwrap(), &["pos.orders.cancel"]);
    td.state
        .conn
        .lock()
        .unwrap()
        .execute("UPDATE staff_shifts SET status = 'closed'", [])
        .unwrap();
    asks_pin("checked out");
}

/// A saved table cancellation that may already have returned money is finished
/// by the person who approved it.
#[test]
fn a_saved_table_cancellation_that_may_have_moved_money_stays_its_approvers() {
    let _keyring =
        fake_keyring::install_seeded([("terminal_id", TERMINAL_ID), ("branch_id", BRANCH_ID)]);
    let td = TestDb::open();
    seed_table(&td.state.conn.lock().unwrap());
    let auth = crate::auth::AuthState::new();
    crate::auth::login(Some(json!({ "pin": "4321" })), &td.state, &auth).expect("staff login");
    check_in(TERMINAL_ID, chrono::Duration::hours(1));
    let event = "44444444-4444-4444-8444-444444444444";
    let resume = || {
        crate::commands::orders::authorize_owing_order_cancel(
            &td.state,
            &auth,
            Some(json!({
                "orderId": ORDER_ID, "reason": "The customer left", "clientEventId": event,
            })),
        )
    };
    resume().expect("nothing was saved yet");

    for (approved_by, allowed) in [("someone-else", false), (CASHIER_ID, true)] {
        {
            let conn = td.state.conn.lock().unwrap();
            crate::table_manual_cancellation::save_for_test(
                &conn,
                "org-cancel",
                BRANCH_ID,
                TERMINAL_ID,
                event,
                ORDER_ID,
                TABLE_SESSION,
                approved_by,
            );
        }
        assert_eq!(resume().is_ok(), allowed, "approved by {approved_by}");
    }
}

#[test]
fn the_cancellation_audit_names_who_why_and_what_was_owed() {
    let _keyring =
        fake_keyring::install_seeded([("terminal_id", TERMINAL_ID), ("branch_id", BRANCH_ID)]);
    let td = TestDb::open();
    seed(&td.state.conn.lock().unwrap());
    let auth = crate::auth::AuthState::new();
    crate::auth::login(Some(json!({ "pin": "4321" })), &td.state, &auth).expect("staff login");

    // What it owes is read before the cancellation reverses what it counted.
    let owed = crate::commands::orders::owing_order_outstanding_cents(&td.state, ORDER_ID)
        .expect("what the order owes");
    assert_eq!(owed, 1300);
    crate::commands::orders::record_owing_order_cancel_audit(
        &td.state,
        &auth,
        ORDER_ID,
        "The customer left",
        Some(owed),
        &crate::auth::MoneyApprover {
            manager_staff_id: None,
            via: "shift_session",
        },
    )
    .expect("the audit entry");

    let conn = td.state.conn.lock().unwrap();
    let (issue_code, actor, payload): (String, Option<String>, String) = conn
        .query_row(
            "SELECT issue_code, actor_staff_id, payload_json FROM recovery_action_log
             WHERE action_id = 'order_cancel_owing' AND order_id = ?1",
            params![ORDER_ID],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("the audit entry");
    assert_eq!(issue_code, "order_owes_money");
    assert_eq!(actor.as_deref(), Some(CASHIER_ID));
    let payload: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(payload["reason"], "The customer left");
    assert_eq!(payload["outstandingCents"], 1300, "what it still owed");
    assert!(payload["cancelledAt"]
        .as_str()
        .is_some_and(|at| !at.is_empty()));
}

#[test]
fn an_unreadable_amount_is_recorded_as_unknown_never_as_zero() {
    let _keyring =
        fake_keyring::install_seeded([("terminal_id", TERMINAL_ID), ("branch_id", BRANCH_ID)]);
    let td = TestDb::open();
    seed(&td.state.conn.lock().unwrap());
    let auth = crate::auth::AuthState::new();
    crate::auth::login(Some(json!({ "pin": "4321" })), &td.state, &auth).expect("staff login");

    crate::commands::orders::record_owing_order_cancel_audit(
        &td.state,
        &auth,
        ORDER_ID,
        "The customer left",
        None,
        &crate::auth::MoneyApprover {
            manager_staff_id: None,
            via: "shift_session",
        },
    )
    .expect("the audit entry");

    let conn = td.state.conn.lock().unwrap();
    let payload: String = conn
        .query_row(
            "SELECT payload_json FROM recovery_action_log
             WHERE action_id = 'order_cancel_owing' AND order_id = ?1",
            params![ORDER_ID],
            |row| row.get(0),
        )
        .expect("the audit entry");
    let payload: Value = serde_json::from_str(&payload).unwrap();
    assert!(payload["outstandingCents"].is_null(), "unknown, not 0");
}
