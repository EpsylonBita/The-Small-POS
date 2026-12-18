//! Open one local shift through the ordinary check-in accounting owner.
use super::{
    business::{self, args, BusinessApproval, BusinessOwner},
    contracts::Command,
    guards::{self, Scope},
    EFFECT, NOT_PROVEN, UNSUPPORTED,
};
use crate::{
    money::Cents,
    shifts::{self, ShiftOpening, SupportShiftOpening},
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::path::Path;

pub(super) struct ShiftOpen;

pub(super) struct Plan {
    id: String,
    staff_id: String,
    staff_name: String,
    role: String,
    opening_minor: i64,
    expected_minor: i64,
    currency: String,
    assignment: Option<(String, String)>,
}

fn drawer_role(role: &str) -> bool {
    matches!(role, "cashier" | "manager")
}

pub(super) fn valid_args(args: &Value) -> bool {
    let Some(opening) = args["opening_minor"].as_i64() else {
        return false;
    };
    (0..=9_007_199_254_740_991).contains(&opening)
        && match args["role"].as_str() {
            Some("cashier" | "driver") => true,
            Some("manager" | "kitchen") => opening == 0,
            _ => false,
        }
}

pub(super) fn money_legs_fit(args: &Value, legs: &[Value]) -> bool {
    if args["role"] != "driver" || args["opening_minor"] == 0 {
        return legs.is_empty();
    }
    let ([leg], Some(staff_id)) = (legs, args["staff_id"].as_str()) else {
        return false;
    };
    leg["leg_id"] == format!("move:{staff_id}")
        && leg["direction"] == "move"
        && leg["tender_from"] == "cash"
        && leg["tender_to"] == "staff_cash"
        && leg["amount_minor"] == args["opening_minor"]
        && leg.get("payment_ref").is_none()
}

/// True/false for a readable store module list, none when it proves neither.
fn gift_cards_module(live: &Path, scope: &Scope, admin_origin: &str) -> Option<bool> {
    let cache = crate::core_helpers::read_module_cache_for_support(
        live,
        &scope.organization_id,
        &scope.branch_id,
        &scope.terminal_id,
        admin_origin,
    )?;
    let modules = cache.get("apiModules")?.as_array()?;
    // An empty list says nothing about the store, as on Android and the screen.
    if modules.is_empty() {
        return None;
    }
    let mut gift_cards = false;
    for module in modules {
        let id = module.get("module_id")?.as_str()?;
        if id.trim().is_empty() {
            return None;
        }
        gift_cards |= id == "gift_cards";
    }
    Some(gift_cards)
}

pub(super) fn check_modules(
    live: &Path,
    scope: &Scope,
    c: &Command,
    admin_origin: Option<&str>,
) -> Result<(), String> {
    if args(c)["role"] == "cashier"
        && admin_origin.and_then(|origin| gift_cards_module(live, scope, origin)) != Some(false)
    {
        return Err(UNSUPPORTED.into());
    }
    Ok(())
}

fn derived_shift_exists(conn: &Connection, id: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM staff_shifts WHERE id=?1)",
        [id],
        |row| row.get(0),
    )
    .map_err(guards::error)
}

fn require_local_open_drawer(
    conn: &Connection,
    scope: &Scope,
    (shift, drawer): &(String, String),
) -> Result<(), String> {
    let open = conn
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM cash_drawer_sessions d JOIN staff_shifts s ON s.id=d.staff_shift_id
                WHERE d.id=?1 AND s.id=?2 AND d.closed_at IS NULL
                  AND d.branch_id=?3 AND s.branch_id=?3 AND d.terminal_id=?4
                  AND s.terminal_id=?4 AND s.check_out_time IS NULL)",
            params![drawer, shift, scope.branch_id, scope.terminal_id],
            |row| row.get::<_, bool>(0),
        )
        .map_err(guards::error)?;
    if !open {
        return Err(NOT_PROVEN.into());
    }
    Ok(())
}

impl BusinessOwner for ShiftOpen {
    const NAME: &'static str = "shift.open";
    const ENTITY_TYPE: &'static str = "shift";
    const TABLES: &'static [&'static str] = &[
        "staff_shifts",
        "cash_drawer_sessions",
        "driver_earnings",
        "parity_sync_queue",
        "recovery_action_log",
    ];
    const UPDATES_ONLY: &'static [&'static str] = &["driver_earnings"];
    type Plan = Plan;

    fn prepare(
        conn: &Connection,
        scope: &Scope,
        c: &Command,
    ) -> Result<(String, Plan, Value, Option<String>), String> {
        if crate::offline_check_in::waiter_terminal(conn) {
            return Err(UNSUPPORTED.into());
        }
        let args = args(c);
        if !valid_args(args) {
            return Err(EFFECT.into());
        }
        let staff_id = args["staff_id"].as_str().ok_or(EFFECT)?;
        let role = args["role"].as_str().ok_or(EFFECT)?;
        let opening_minor = args["opening_minor"].as_i64().ok_or(EFFECT)?;
        let staff_name = crate::auth::support_shift_staff_name(conn, &scope.branch_id, staff_id)
            .ok_or(EFFECT)?;
        let id = business::derived_id(Self::NAME, scope, c);
        let on_shift: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM staff_shifts WHERE staff_id=?1 AND status='active')",
                [staff_id],
                |row| row.get(0),
            )
            .map_err(guards::error)?;
        if on_shift || derived_shift_exists(conn, &id)? {
            return Err(EFFECT.into());
        }

        let cashiers = business::evidence_rows(
            conn,
            "SELECT json_quote(id) FROM staff_shifts
             WHERE branch_id=?1 AND terminal_id=?2 AND role_type='cashier'
               AND status='active' AND check_out_time IS NULL ORDER BY id",
            params![scope.branch_id, scope.terminal_id],
        )?;
        let cashier_active = !cashiers.is_empty();
        if (role == "cashier" && cashier_active) || (role != "cashier" && !cashier_active) {
            return Err(NOT_PROVEN.into());
        }

        let currency = shifts::require_operating_currency(conn, &scope.branch_id)
            .map_err(business::owner_refusal)?;
        let (previous_close, mut passed_on) = if drawer_role(role) {
            (
                shifts::last_counted_drawer_close(conn, &scope.terminal_id, &currency)
                    .map_err(business::owner_refusal)?,
                shifts::transferred_cash_staff_to_claim(conn, &scope.branch_id, &scope.terminal_id)
                    .map_err(business::owner_refusal)?,
            )
        } else {
            (None, Vec::new())
        };
        passed_on.sort_unstable();
        let expected_minor = previous_close
            .as_ref()
            .map_or(opening_minor, |close| close.0);

        let assignment = if role == "driver" {
            let assignment =
                shifts::find_active_cashier_assignment(conn, &scope.branch_id, &scope.terminal_id)
                    .map_err(business::owner_refusal)?
                    .ok_or(NOT_PROVEN)?;
            require_local_open_drawer(conn, scope, &assignment)?;
            Some(assignment)
        } else {
            None
        };
        let drawer = assignment
            .as_ref()
            .map(|(shift, drawer)| (shift, drawer, true));
        let evidence = json!({
            "id": id, "staff_id": staff_id, "staff_name": staff_name, "on_shift": on_shift,
            "role": role, "opening_minor": opening_minor, "currency": currency,
            "cashier_shifts": (role == "driver").then_some(cashiers),
            "drawer": drawer, "previous_close": previous_close, "passed_on": passed_on,
        });
        Ok((
            id.clone(),
            Plan {
                id,
                staff_id: staff_id.into(),
                staff_name,
                role: role.into(),
                opening_minor,
                expected_minor,
                currency,
                assignment,
            },
            evidence,
            None,
        ))
    }

    fn apply(
        conn: &Connection,
        scope: &Scope,
        _: &Command,
        plan: &Plan,
        approval: &BusinessApproval<'_>,
    ) -> Result<(Value, Value), String> {
        approval.actor(conn, Self::NAME)?;
        let opened = shifts::open_shift_in_transaction(
            conn,
            &ShiftOpening {
                shift_id: &plan.id,
                staff_id: &plan.staff_id,
                staff_name: Some(&plan.staff_name),
                branch_id: &scope.branch_id,
                terminal_id: &scope.terminal_id,
                role_type: &plan.role,
                opening_cash: Cents::new(plan.opening_minor).to_f64_dp2(),
                currency: &plan.currency,
                now: &chrono::Utc::now().to_rfc3339(),
                offline: false,
                ordinary_opening_offline: false,
                support: Some(SupportShiftOpening {
                    organization_id: &scope.organization_id,
                    opening_minor: plan.opening_minor,
                }),
            },
        )
        .map_err(business::owner_refusal)?;
        let (day_start, counted): (bool, i64) = conn
            .query_row(
                "SELECT is_day_start, opening_cash_amount_cents FROM staff_shifts WHERE id=?1",
                [&plan.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(guards::error)?;
        if day_start {
            return Err("APP_COMMAND_DENIED: live_plugin".into());
        }
        if counted != plan.opening_minor || opened.responsible_cashier_assignment != plan.assignment
        {
            return Err(EFFECT.into());
        }

        if let Some(assignment) = &opened.responsible_cashier_assignment {
            require_local_open_drawer(conn, scope, assignment)?;
        }
        let variance = counted.checked_sub(plan.expected_minor).ok_or(EFFECT)?;
        let mut verification = json!({
            "role": plan.role, "counted_minor": counted, "expected_minor": plan.expected_minor,
            "variance_minor": variance,
        });
        if drawer_role(&plan.role) {
            verification["passed_on"] = json!(opened.claimed_count);
        }
        if !super::delivery::valid_schema(
            super::schema("AppCommandVerificationSchema"),
            &json!({"shift":verification}),
            0,
        ) {
            return Err(EFFECT.into());
        }
        let legs = if plan.role == "driver" && counted > 0 {
            json!([{
                "leg_id": format!("move:{}", plan.staff_id), "direction": "move",
                "tender_from": "cash", "tender_to": "staff_cash", "amount_minor": counted,
                "currency": plan.currency,
            }])
        } else {
            json!([])
        };
        let event = shifts::shift_opening_response(
            &plan.id,
            &plan.staff_id,
            &plan.role,
            &plan.currency,
            opened.is_day_start,
            opened.drawer_continuity_warning,
            false,
            false,
        );
        Ok((legs, json!({"shift": verification, "event": event})))
    }

    fn bound(evidence: &Value) -> Value {
        evidence["shift"].clone()
    }

    fn applied(
        conn: &Connection,
        scope: &Scope,
        c: &Command,
        target: &str,
        _: &Value,
    ) -> Result<bool, String> {
        if target != business::derived_id(Self::NAME, scope, c) {
            return Ok(false);
        }
        // The atomic audit already proves the opening figures. The shift
        // can have been closed or synced since that audit was committed.
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM staff_shifts WHERE id=?1 AND branch_id=?2
               AND terminal_id=?3)",
            params![target, scope.branch_id, scope.terminal_id],
            |row| row.get(0),
        )
        .map_err(guards::error)
    }

    fn did_not_apply(conn: &Connection, scope: &Scope, c: &Command, intent: &Value) -> bool {
        let id = business::derived_id(Self::NAME, scope, c);
        intent["target"] == id && derived_shift_exists(conn, &id) == Ok(false)
    }

    fn sync_verification(_: &Connection, _: &Command) -> Result<Option<&'static str>, String> {
        Ok(Some("pending"))
    }

    fn notify(_: &tauri::AppHandle, target: &str, evidence: &Value) {
        crate::commands::shifts::schedule_immediate_sync("shift", target.to_owned());
        let _ = crate::main_thread::emit(
            "shift_updated",
            json!({"action": "open", "shift": evidence["event"], "bySupport": true}),
        );
    }
}
