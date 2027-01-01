//! Shift management for The Small POS.
//!
//! Implements shift open/close lifecycle with cash variance calculation,
//! matching the Electron POS shift-handlers.ts logic. Supports cashier,
//! manager, driver, kitchen, and server roles.
//!
//! Phase 4B scope: open, close, get_active, get_active_by_terminal,
//! get_active_by_terminal_loose, get_active_cashier_by_terminal,
//! get_active_cashier_by_terminal_loose.

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{collections::BTreeMap, future::Future};
use tracing::{info, warn};
use uuid::Uuid;

use crate::db::DbState;
use crate::driver_collections::DriverCollections;
use crate::kept_tips::{Line as KeptTipLine, Role as KeptTipRole, Snapshot as KeptTipSnapshot};
use crate::money::Cents;
use crate::offline_check_in::CheckInAdmission;
use crate::{business_day, order_ownership, payment_integrity, storage, sync_queue};

#[derive(Debug)]
struct CheckInEligibility {
    business_day_start_at: String,
    has_cashier_for_business_day: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct ShiftBusinessDayContext {
    pub(crate) report_date: String,
    pub(crate) period_start_at: String,
}

impl CheckInEligibility {
    fn requires_cashier_first(&self) -> bool {
        !self.has_cashier_for_business_day
    }

    fn as_value(&self) -> Value {
        serde_json::json!({
            "businessDayStartAt": self.business_day_start_at,
            "hasCashierForBusinessDay": self.has_cashier_for_business_day,
            "requiresCashierFirst": self.requires_cashier_first(),
        })
    }
}

pub(crate) fn resolve_shift_business_day_context(
    conn: &Connection,
    branch_id: &str,
    fallback_at: &str,
    stored_report_date: Option<&str>,
    stored_period_start_at: Option<&str>,
) -> ShiftBusinessDayContext {
    let period_start_at = stored_period_start_at
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string())
        .unwrap_or_else(|| business_day::resolve_period_start(conn, branch_id, Some(fallback_at)));

    let report_date = stored_report_date
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string())
        .unwrap_or_else(|| {
            // R5 (13/10/2026): the POS day's first check-in dates it.
            let day_start_at = business_day::first_check_in_after(
                conn,
                branch_id,
                &period_start_at,
                business_day::open_period_lower_bound_inclusive(conn, branch_id),
                Some(fallback_at),
            )
            .unwrap_or_else(|| fallback_at.to_string());
            business_day::report_date_for_pos_day(
                Some(&day_start_at),
                &period_start_at,
                fallback_at,
                crate::store_time::resolve_store_time_zone(conn),
            )
        });

    ShiftBusinessDayContext {
        report_date,
        period_start_at,
    }
}

fn block_on_shift_close_repair_future<F>(future: F) -> F::Output
where
    F: Future,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => tokio::task::block_in_place(|| handle.block_on(future)),
        Err(_) => tauri::async_runtime::block_on(future),
    }
}

fn load_checkout_payment_blockers_with_auto_repair(
    db: &DbState,
    branch_id: &str,
    period_start_at: &str,
    cutoff_at: &str,
) -> Result<Vec<payment_integrity::UnsettledPaymentBlocker>, String> {
    let load_blockers = || {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        payment_integrity::load_branch_window_payment_blockers(
            &conn,
            branch_id,
            period_start_at,
            Some(cutoff_at),
            true,
        )
    };

    let initial_blockers = load_blockers()?;
    let blocking_order_ids: Vec<String> = initial_blockers
        .iter()
        .filter(|blocker| blocker.missing_local_payment_row())
        .map(|blocker| blocker.order_id.clone())
        .collect();

    if blocking_order_ids.is_empty() {
        return Ok(initial_blockers);
    }

    match block_on_shift_close_repair_future(crate::sync::repair_local_payment_mirrors_for_orders(
        db,
        &blocking_order_ids,
    )) {
        Ok(_) => load_blockers(),
        Err(error) => {
            warn!(
                branch_id = %branch_id,
                order_ids = ?blocking_order_ids,
                error = %error,
                "Failed to auto-repair payment mirrors before shift close"
            );
            Ok(initial_blockers)
        }
    }
}

// ---------------------------------------------------------------------------
// Open shift
// ---------------------------------------------------------------------------

/// An aggregate has a unit only when every recorded contributor agrees. Historical
/// missing provenance stays unknown, even if today's country happens to match.
pub(crate) fn shift_summary_currency(
    conn: &Connection,
    shift_id: &str,
) -> Result<Option<String>, String> {
    let Some(currency) = recorded_operating_currency(conn, "staff_shifts", shift_id)? else {
        return Ok(None);
    };
    let uncertain: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM (
           SELECT currency FROM cash_drawer_sessions WHERE staff_shift_id=?1
           UNION ALL SELECT currency FROM orders WHERE staff_shift_id=?1 AND COALESCE(is_ghost,0)=0
           UNION ALL SELECT op.currency FROM order_payments op JOIN orders o ON o.id=op.order_id WHERE COALESCE(op.staff_shift_id,o.staff_shift_id)=?1 AND op.status IN ('completed','refunded') AND COALESCE(o.is_ghost,0)=0
           UNION ALL SELECT currency FROM shift_expenses WHERE staff_shift_id=?1
           UNION ALL SELECT currency FROM driver_earnings WHERE staff_shift_id=?1
           UNION ALL SELECT currency FROM staff_payments WHERE cashier_shift_id=?1
           UNION ALL SELECT currency FROM staff_shifts WHERE transferred_to_cashier_shift_id=?1
           UNION ALL SELECT currency FROM satellite_cash_handovers WHERE cashier_shift_id=?1 AND state='applied'
         ) WHERE currency IS NULL OR currency<>?2)", params![shift_id,currency], |row|row.get(0))
        .map_err(|error|format!("read shift currency provenance: {error}"))?;
    Ok((!uncertain).then_some(currency))
}

/// Open a new shift for a staff member.
///
/// Creates a `staff_shifts` row and, for cashier roles, a matching
/// `cash_drawer_sessions` row. Returns error if staff already has an active shift.
/// A validated snapshot may authorize new money only for this terminal's branch.
pub(crate) fn require_operating_currency(
    conn: &Connection,
    branch_id: &str,
) -> Result<String, String> {
    if crate::db::get_setting(conn, "terminal", "branch_id").as_deref() != Some(branch_id) {
        return Err("OPERATING_CURRENCY_BRANCH_MISMATCH".to_string());
    }
    crate::fiscal::payload_builder::resolve_store_currency_code(conn)
        .ok_or_else(|| "STORE_CURRENCY_UNAVAILABLE".to_string())
}

pub(crate) fn recorded_operating_currency(
    conn: &Connection,
    table: &str,
    id: &str,
) -> Result<Option<String>, String> {
    if !matches!(
        table,
        "orders"
            | "staff_shifts"
            | "cash_drawer_sessions"
            | "shift_expenses"
            | "driver_earnings"
            | "staff_payments"
    ) {
        return Err("OPERATING_CURRENCY_INVALID_TABLE".to_string());
    }
    conn.query_row(
        &format!("SELECT currency FROM {table} WHERE id = ?1"),
        params![id],
        |row| row.get::<_, Option<String>>(0),
    )
    .optional()
    .map(|value| value.flatten())
    .map_err(crate::edit_settlement_recovery::storage_error)
}

pub(crate) fn require_shift_operating_currency(
    conn: &Connection,
    shift_id: &str,
) -> Result<String, String> {
    let (branch_id, currency): (String, Option<String>) = conn
        .query_row(
            "SELECT branch_id, currency FROM staff_shifts WHERE id = ?1",
            params![shift_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(crate::edit_settlement_recovery::storage_error)?;
    let currency = currency.ok_or_else(|| "SHIFT_CURRENCY_UNAVAILABLE".to_string())?;
    if require_operating_currency(conn, &branch_id)? != currency {
        return Err("SHIFT_CURRENCY_MISMATCH".to_string());
    }
    Ok(currency)
}

/// Add a known recorded snapshot only; legacy bodies keep their original key shape.
pub(crate) fn append_recorded_operating_currency(
    conn: &Connection,
    table: &str,
    id: &str,
    payload: &mut Value,
) -> Result<(), String> {
    if let Some(currency) = recorded_operating_currency(conn, table, id)? {
        if payload
            .get("currency")
            .and_then(Value::as_str)
            .is_some_and(|existing| existing != currency)
        {
            return Err("OPERATING_CURRENCY_MISMATCH".to_string());
        }
        payload["currency"] = Value::String(currency);
    }
    Ok(())
}

/// An ordinary opening (tests): the `shift_open` command always passes the
/// admission of the person's check-in.
#[cfg(test)]
pub fn open_shift(db: &DbState, payload: &Value) -> Result<Value, String> {
    open_shift_with_admission(db, payload, &CheckInAdmission::Ordinary)
}

/// [`open_shift`] for a check-in whose PIN was checked as `admission` says.
/// A PIN this till checked itself (the server could not be reached) opens a
/// shift of any role (founder, 15/10/2026), and its queued open carries
/// `offline_check_in: true` for the server's re-check (founder decision
/// 13/10/2026; Android parity). A gift-card store's cashier opens an ordinary
/// drawer then, whose queued open also carries `ordinary_opening_offline:
/// true` for the server's review (founder, 21/10/2026, Ω7), as does a
/// server-checked cashier opening the renderer asks to flag.
pub(crate) fn open_shift_with_admission(
    db: &DbState,
    payload: &Value,
    admission: &CheckInAdmission,
) -> Result<Value, String> {
    let offline = matches!(admission, CheckInAdmission::Offline);
    // Read before the database lock: the module list is a file of its own.
    let gift_cards_store = offline && crate::offline_check_in::gift_cards_store(db);
    let conn = db.conn.lock().map_err(|e| e.to_string())?;

    let normalize_runtime_identity = |value: String| -> Option<String> {
        let trimmed = value.trim().to_string();
        if trimmed.is_empty() {
            return None;
        }
        let lower = trimmed.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "default-branch" | "default-terminal" | "default-organization" | "default-org"
        ) {
            return None;
        }
        Some(trimmed)
    };

    let staff_id = str_field(payload, "staffId")
        .or_else(|| str_field(payload, "staff_id"))
        .ok_or("Missing staffId")?;

    // Wave 1 C15: keyring is authoritative when provisioned.
    //
    // Threat model: the renderer-supplied `branchId` / `terminalId` in the
    // payload used to be preferred over the keyring, so a tampered renderer
    // could open a shift against any tenant by choosing an arbitrary ID.
    //
    // New resolution (per identity):
    //   - keyring EMPTY, renderer supplies   → renderer (onboarding/tests)
    //   - keyring has X, renderer EMPTY      → keyring
    //   - keyring has X, renderer has X      → keyring (match; safe)
    //   - keyring has X, renderer has Y ≠ X  → REJECT with tenant-mismatch
    //
    // Keyring emptiness alone is not an error here — the admin-API key
    // check at the ingress layer already gates unprovisioned terminals out
    // of production tenants; onboarding tests legitimately open shifts
    // before the keyring is populated.
    let resolve_tenant_id = |renderer_key_camel: &str,
                             renderer_key_snake: &str,
                             keyring_key: &str|
     -> Result<String, String> {
        let renderer = str_field(payload, renderer_key_camel)
            .or_else(|| str_field(payload, renderer_key_snake))
            .and_then(&normalize_runtime_identity);
        let keyring = storage::get_credential(keyring_key).and_then(&normalize_runtime_identity);
        match (keyring, renderer) {
            (Some(k), Some(r)) if k != r => Err(format!(
                "Tenant mismatch: renderer {renderer_key_camel} ({r:?}) does not match provisioned {keyring_key} ({k:?})"
            )),
            (Some(k), _) => Ok(k),
            (None, Some(r)) => Ok(r),
            (None, None) => Err(format!("Missing {renderer_key_camel}")),
        }
    };

    let branch_id = resolve_tenant_id("branchId", "branch_id", "branch_id")?;
    let terminal_id = resolve_tenant_id("terminalId", "terminal_id", "terminal_id")?;
    let currency = require_operating_currency(&conn, &branch_id)?;
    let role_type = str_field(payload, "roleType")
        .or_else(|| str_field(payload, "role_type"))
        .unwrap_or_else(|| "cashier".to_string());
    let role_type = match role_type.trim().to_ascii_lowercase().as_str() {
        "waiter" => "server".to_string(),
        role @ ("cashier" | "manager" | "driver" | "kitchen" | "server") => role.to_string(),
        _ => return Err("UNSUPPORTED_SHIFT_ROLE".to_string()),
    };
    let offline_opening = if offline {
        Some(crate::offline_check_in::check_offline_opening(
            &role_type,
            gift_cards_store,
            crate::offline_check_in::waiter_terminal(&conn),
        )?)
    } else {
        None
    };
    // Ω7: the hosted original opening needs the server, so the drawer opens
    // as an ordinary one, flagged for the server's review. Gift-card sales
    // stay online-only (`commands/gift_cards.rs`).
    let ordinary_opening_offline = offline_opening
        == Some(crate::offline_check_in::OfflineOpening::OrdinaryFlagged)
        || crate::offline_check_in::ordinary_opening_flag_requested(payload, &role_type);
    let staff_name = str_field(payload, "staffName").or_else(|| str_field(payload, "staff_name"));
    let requested_opening_cash = num_field(payload, "openingCash")
        .or_else(|| num_field(payload, "opening_cash"))
        .or_else(|| num_field(payload, "startingAmount"))
        .or_else(|| num_field(payload, "starting_amount"))
        .unwrap_or(0.0);
    let opening_cash = if is_non_financial_shift_role(&role_type) {
        0.0
    } else {
        requested_opening_cash
    };

    let shift_id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();

    // Wave 2a C2: open the transaction FIRST. The duplicate-shift check
    // used to run here (lines 186–199 on HEAD) outside any transaction.
    // Two terminals racing to open a shift for the same staff could both
    // pass the pre-check and then both INSERT successfully, violating
    // the "one active shift per staff" invariant. Moving the SELECT
    // inside `BEGIN IMMEDIATE` — combined with the partial UNIQUE index
    // added in `migrate_v46` as defence-in-depth — serialises the
    // check-then-insert under SQLite's WAL write lock.
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| format!("begin transaction: {e}"))?;

    let result = open_shift_in_transaction(
        &conn,
        &ShiftOpening {
            shift_id: &shift_id,
            staff_id: &staff_id,
            staff_name: staff_name.as_deref(),
            branch_id: &branch_id,
            terminal_id: &terminal_id,
            role_type: &role_type,
            opening_cash,
            currency: &currency,
            now: &now,
            offline,
            ordinary_opening_offline,
            support: None,
        },
    );
    let opened = match result {
        Ok(opened) => {
            conn.execute_batch("COMMIT")
                .map_err(|e| format!("commit: {e}"))?;
            opened
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(e);
        }
    };

    info!(shift_id = %shift_id, staff_id = %staff_id, role = %role_type, "Shift opened");

    Ok(shift_opening_response(
        &shift_id,
        &staff_id,
        &role_type,
        &currency,
        opened.is_day_start,
        opened.drawer_continuity_warning,
        offline,
        ordinary_opening_offline,
    ))
}

pub(crate) struct ShiftOpening<'a> {
    pub(crate) shift_id: &'a str,
    pub(crate) staff_id: &'a str,
    pub(crate) staff_name: Option<&'a str>,
    pub(crate) branch_id: &'a str,
    pub(crate) terminal_id: &'a str,
    pub(crate) role_type: &'a str,
    pub(crate) opening_cash: f64,
    pub(crate) currency: &'a str,
    pub(crate) now: &'a str,
    pub(crate) offline: bool,
    pub(crate) ordinary_opening_offline: bool,
    pub(crate) support: Option<SupportShiftOpening<'a>>,
}

#[derive(Clone, Copy)]
pub(crate) struct SupportShiftOpening<'a> {
    pub(crate) organization_id: &'a str,
    pub(crate) opening_minor: i64,
}

pub(crate) struct ShiftOpened {
    pub(crate) is_day_start: bool,
    pub(crate) drawer_continuity_warning: Option<Value>,
    pub(crate) claimed_count: usize,
    pub(crate) responsible_cashier_assignment: Option<(String, String)>,
}

pub(crate) const SUPPORT_OPENING_NOTE: &str = "[OPENED_BY_SUPPORT] Opened by remote support";

pub(crate) fn add_support_opening_to_shift_payload(
    conn: &Connection,
    shift_id: &str,
    payload: &mut Value,
) -> Result<(), String> {
    let opened_by_support = conn
        .query_row(
            "SELECT instr(COALESCE(notes,''), '[OPENED_BY_SUPPORT]') > 0 FROM staff_shifts WHERE id = ?1",
            [shift_id],
            |row| row.get::<_, bool>(0),
        )
        .optional()
        .map_err(|error| format!("read shift opening note: {error}"))?;
    if opened_by_support == Some(true) {
        payload["opened_by_support"] = Value::Bool(true);
    }
    Ok(())
}

/// Ordinary opening accounting. The caller owns the write transaction.
pub(crate) fn open_shift_in_transaction(
    conn: &Connection,
    opening: &ShiftOpening<'_>,
) -> Result<ShiftOpened, String> {
    let ShiftOpening {
        shift_id,
        staff_id,
        staff_name,
        branch_id,
        terminal_id,
        role_type,
        opening_cash,
        currency,
        now,
        offline,
        ordinary_opening_offline,
        support,
    } = *opening;
    // Re-check inside the transaction: this is the authoritative
    // guard. Any concurrent writer that beat us to `BEGIN IMMEDIATE`
    // has already committed their INSERT, so their row is visible.
    let existing: Option<String> = conn
        .query_row(
            "SELECT id FROM staff_shifts WHERE staff_id = ?1 AND status = 'active'",
            params![staff_id],
            |row| row.get(0),
        )
        .ok();

    if let Some(existing_id) = existing {
        return Err(format!(
            "Staff member already has an active shift ({})",
            existing_id
        ));
    }

    let check_in_eligibility = resolve_check_in_eligibility(conn, branch_id, terminal_id)?;
    // Derive this from the same Z-period guard as cashier-first check-in,
    // inside the transaction; a renderer flag is not authoritative.
    let is_day_start = role_type.trim().eq_ignore_ascii_case("cashier")
        && check_in_eligibility.requires_cashier_first();
    if !role_type.trim().eq_ignore_ascii_case("cashier")
        && check_in_eligibility.requires_cashier_first()
    {
        return Err(
            "The first check-in for this business day must be a cashier. Start a cashier shift first."
                .to_string(),
        );
    }

    let responsible_cashier_assignment = if role_returns_cash(role_type) {
        find_active_cashier_assignment(conn, branch_id, terminal_id)?
    } else {
        None
    };
    if let Some((cashier_shift_id, _)) = &responsible_cashier_assignment {
        if require_shift_operating_currency(conn, cashier_shift_id)? != currency {
            return Err("SHIFT_CURRENCY_MISMATCH".to_string());
        }
    }
    let responsible_cashier_shift_id = responsible_cashier_assignment
        .as_ref()
        .map(|(cashier_shift_id, _)| cashier_shift_id.clone());
    // On a pristine terminal the pre-insert boundary is the epoch sentinel.
    // Once this first shift exists, the normal fallback resolves to `now`.
    // Persist that same boundary so the queued day-start remains current.
    let period_start_at =
        if business_day::is_epoch_timestamp(&check_in_eligibility.business_day_start_at) {
            now.to_owned()
        } else {
            check_in_eligibility.business_day_start_at.clone()
        };
    // The shift belongs to the open POS day, dated by its first check-in
    // after the last Z (this one when it starts the day), as the Z dates
    // it (founder rule R5, 13/10/2026; Android parity). Dating it by the
    // last Z filed a morning opening under the previous evening's date
    // whenever that Z ran before midnight. Only a check-in starts the
    // staff's day: an order synced in after a 23:30 Z must not date the
    // 09:00 opening by the previous evening.
    let day_start_at = business_day::first_check_in_after(
        conn,
        branch_id,
        &period_start_at,
        business_day::open_period_lower_bound_inclusive(conn, branch_id),
        Some(now),
    )
    .unwrap_or_else(|| now.to_owned());
    let shift_business_day = ShiftBusinessDayContext {
        report_date: business_day::report_date_for_pos_day(
            Some(&day_start_at),
            &period_start_at,
            now,
            crate::store_time::resolve_store_time_zone(conn),
        ),
        period_start_at,
    };

    // W4c dual-write: every monetary REAL column gets its `_cents` sibling.
    let opening_cash_cents = support.map_or_else(
        || Cents::round_half_even(opening_cash).as_i64(),
        |opening| opening.opening_minor,
    );
    conn.execute(
        "INSERT INTO staff_shifts (
            id, staff_id, staff_name, branch_id, terminal_id, role_type,
            check_in_time, report_date, period_start_at,
            opening_cash_amount, opening_cash_amount_cents,
            status, calculation_version, transferred_to_cashier_shift_id,
            sync_status, created_at, updated_at, is_day_start, currency, notes
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'active', 2, ?12, 'pending', ?13, ?13, ?14, ?15, ?16)",
        params![
            shift_id,
            staff_id,
            staff_name,
            branch_id,
            terminal_id,
            role_type,
            now,
            shift_business_day.report_date.as_str(),
            shift_business_day.period_start_at.as_str(),
            opening_cash,
            opening_cash_cents,
            responsible_cashier_shift_id,
            now,
            is_day_start,
            currency,
            support.map(|_| SUPPORT_OPENING_NOTE),
        ],
    )
    .map_err(|e| format!("insert shift: {e}"))?;

    let mut drawer_continuity_warning = None;
    let mut claimed_count = 0;
    // Create cash drawer session for cashier/manager roles
    if role_type == "cashier" || role_type == "manager" {
        // Z-17/08 forensics, defect 4: on clean nights the typed closing
        // count carries to the next opening TO THE CENT (132,98→132,98,
        // 140,45→140,45…) — nobody touches the drawer in between. The
        // night the books diverged, the till closed on a round "150,00"
        // and the same cashier opened "124,67" with zero logged activity
        // between: the closing count was never a real count. Surface the
        // break at the moment it becomes visible instead of letting it
        // surface as a phantom ±25€ in the next Z.
        // Only genuinely counted closes qualify (reconciled = 1): the
        // stuck-shift recovery flow force-closes drawers with a synthetic
        // closing_amount of 0 and no count — comparing against that
        // sentinel would greet every recovery with a false alarm.
        let previous_close = last_counted_drawer_close(conn, terminal_id, currency)?;
        if let Some((previous_closing_cents, closed_at, _)) = previous_close {
            if previous_closing_cents != opening_cash_cents {
                let previous = Cents::new(previous_closing_cents).to_f64_dp2();
                warn!(
                    terminal_id = %terminal_id,
                    previous_closing = previous,
                    opening = opening_cash,
                    closed_at = %closed_at,
                    "Drawer continuity break: opening differs from the terminal's last closing count"
                );
                drawer_continuity_warning = Some(serde_json::json!({
                    "previousClosing": previous,
                    "opening": opening_cash,
                    "differenceCents": opening_cash_cents - previous_closing_cents,
                    "previousClosedAt": closed_at,
                }));
            }
        }

        let drawer_id = Uuid::new_v4().to_string();
        // W4c dual-write: opening_amount → opening_amount_cents.
        conn.execute(
            "INSERT INTO cash_drawer_sessions (
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents, opened_at, created_at, updated_at, currency
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?10)",
            params![
                drawer_id,
                shift_id,
                staff_id,
                branch_id,
                terminal_id,
                opening_cash,
                opening_cash_cents,
                now,
                now,
                currency,
            ],
        )
        .map_err(|e| format!("insert cash drawer: {e}"))?;

        // Inherit transferred driver shifts from previous cashier.
        // These are drivers with is_transfer_pending = 1 who haven't checked out yet.
        claimed_count = claim_transferred_cash_staff(
            conn,
            branch_id,
            terminal_id,
            shift_id,
            now,
            support.map(|opening| opening.organization_id),
        )?;

        if claimed_count > 0 {
            info!(
                cashier_shift = %shift_id,
                claimed_staff = claimed_count,
                "Claimed transferred cash-return staff for cashier handoff"
            );
        }
    }

    // Driver/server starting amount: deduct from the responsible cashier drawer.
    if role_returns_cash(role_type) && opening_cash > 0.0 {
        match responsible_cashier_assignment.as_ref() {
            Some((_cashier_shift_id, drawer_id)) => {
                // W4c dual-write: driver_cash_given → driver_cash_given_cents.
                conn.execute(
                    "UPDATE cash_drawer_sessions SET
                        driver_cash_given = COALESCE(driver_cash_given, 0) + ?1,
                        driver_cash_given_cents = COALESCE(driver_cash_given_cents, 0) + ?2,
                        updated_at = ?3
                     WHERE id = ?4",
                    params![opening_cash, opening_cash_cents, now, drawer_id],
                )
                .map_err(|e| format!("update cashier drawer for staff starting amount: {e}"))?;
                info!(
                    staff_shift = %shift_id,
                    cashier_drawer = %drawer_id,
                    amount = %opening_cash,
                    role = %role_type,
                    "Cash-return staff starting amount deducted from cashier drawer"
                );
            }
            None => {
                return Err(
                    "No active cashier found. A cashier must be checked in before staff can take starting amounts.".to_string()
                );
            }
        }
    }

    // Wave 5 Session 6: shift-open row enqueued via parity queue. The
    // parity dispatcher has no dedicated case for "staff_shifts" so the
    // endpoint is resolved via module_type="shifts" → /api/pos/shifts/sync
    // (same admin endpoint the legacy drain hit). idempotency_key is now
    // read from staff_shifts.idempotency_key (v47/v49) instead of the
    // volatile per-enqueue UUID (C17).
    let mut sync_payload = build_shift_open_sync_payload(
        shift_id,
        staff_id,
        staff_name,
        branch_id,
        terminal_id,
        role_type,
        opening_cash,
        opening_cash_cents,
        now,
        shift_business_day.report_date.as_str(),
        shift_business_day.period_start_at.as_str(),
        2,
        responsible_cashier_assignment
            .as_ref()
            .map(|(cashier_shift_id, _)| cashier_shift_id.as_str()),
        responsible_cashier_assignment
            .as_ref()
            .map(|(_, drawer_id)| drawer_id.as_str()),
    );

    sync_payload["isDayStart"] = Value::Bool(is_day_start);
    sync_payload["currency"] = Value::String(currency.to_owned());
    if support.is_some() {
        sync_payload["opened_by_support"] = Value::Bool(true);
    }
    if offline {
        // Travels with the queued open only; the shift sync spreads it
        // into the `shift_open` event the server re-checks.
        sync_payload["offline_check_in"] = Value::Bool(true);
    }
    if ordinary_opening_offline {
        // The same way: the server flags the shift
        // `gift_card_ordinary_opening` (`offline-check-in.ts`).
        sync_payload["ordinary_opening_offline"] = Value::Bool(true);
    }

    sync_queue::enqueue_shift_payload(
        conn,
        shift_id,
        "INSERT",
        &sync_payload,
        support.map(|opening| opening.organization_id),
    )
    .map_err(|e| format!("enqueue shift sync: {e}"))?;

    Ok(ShiftOpened {
        is_day_start,
        drawer_continuity_warning,
        claimed_count,
        responsible_cashier_assignment,
    })
}

pub(crate) fn last_counted_drawer_close(
    conn: &Connection,
    terminal_id: &str,
    currency: &str,
) -> Result<Option<(i64, String, String)>, String> {
    conn.query_row(
        "SELECT COALESCE(closing_amount_cents, CAST(ROUND(closing_amount * 100) AS INTEGER), 0),
                COALESCE(closed_at, ''), id
         FROM cash_drawer_sessions
         WHERE terminal_id = ?1 AND closed_at IS NOT NULL
           AND COALESCE(reconciled, 0) = 1 AND currency = ?2
         ORDER BY closed_at DESC
         LIMIT 1",
        params![terminal_id, currency],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .optional()
    .map_err(|e| format!("query previous drawer close: {e}"))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn shift_opening_response(
    shift_id: &str,
    staff_id: &str,
    role_type: &str,
    currency: &str,
    is_day_start: bool,
    drawer_continuity_warning: Option<Value>,
    offline: bool,
    ordinary_opening_offline: bool,
) -> Value {
    let mut response = serde_json::json!({
        "success": true,
        "shiftId": shift_id,
        "currency": currency,
        "isDayStart": is_day_start,
        "message": format!("Shift opened for {} ({})", staff_id, role_type)
    });
    if let Some(warning) = drawer_continuity_warning {
        response["drawerContinuityWarning"] = warning;
    }
    if offline {
        response["offlineCheckIn"] = Value::Bool(true);
    }
    if ordinary_opening_offline {
        response["ordinaryOpeningOffline"] = Value::Bool(true);
    }
    response
}

fn build_shift_open_sync_payload(
    shift_id: &str,
    staff_id: &str,
    staff_name: Option<&str>,
    branch_id: &str,
    terminal_id: &str,
    role_type: &str,
    opening_cash: f64,
    opening_cash_cents: i64,
    check_in_time: &str,
    report_date: &str,
    period_start_at: &str,
    calculation_version: i64,
    responsible_cashier_shift_id: Option<&str>,
    responsible_cashier_drawer_id: Option<&str>,
) -> Value {
    // W4d-i: emit BOTH legacy float (`openingCash`, `borrowedStartingAmount`)
    // and integer cents (`opening_cash_cents`, `borrowed_starting_amount_cents`)
    // keys. Admin-dashboard still reads the float keys; cents are forward-compat.
    let mut payload = serde_json::json!({
        "shiftId": shift_id,
        "staffId": staff_id,
        "staffName": staff_name,
        "branchId": branch_id,
        "terminalId": terminal_id,
        "roleType": role_type,
        "openingCash": opening_cash,
        "opening_cash_cents": opening_cash_cents,
        "checkInTime": check_in_time,
        "reportDate": report_date,
        "periodStartAt": period_start_at,
        "calculationVersion": calculation_version,
    });

    if role_returns_cash(role_type) && opening_cash > 0.0 {
        payload["responsibleCashierShiftId"] = responsible_cashier_shift_id
            .map(|value| Value::String(value.to_string()))
            .unwrap_or(Value::Null);
        payload["responsibleCashierDrawerId"] = responsible_cashier_drawer_id
            .map(|value| Value::String(value.to_string()))
            .unwrap_or(Value::Null);
        payload["startingAmountSourceCashierShiftId"] =
            payload["responsibleCashierShiftId"].clone();
        payload["borrowedStartingAmount"] = serde_json::json!(opening_cash);
        payload["borrowed_starting_amount_cents"] = serde_json::json!(opening_cash_cents);
    }

    payload
}

fn load_cash_drawer_snapshot_for_shift(
    conn: &Connection,
    shift_id: &str,
) -> Result<Option<Value>, String> {
    conn.query_row(
        // W4b-ii: read all 12 monetary columns from their cents siblings
        // with COALESCE-real fallback (removed in 4e). The round_half_even
        // pre-conversion the 4d-replay had at the JSON-emit boundary
        // becomes a no-op now that the source is already integer cents.
        "SELECT id, cashier_id,
                COALESCE(opening_amount_cents, CAST(ROUND(opening_amount * 100) AS INTEGER), 0),
                COALESCE(closing_amount_cents, CAST(ROUND(closing_amount * 100) AS INTEGER)),
                COALESCE(expected_amount_cents, CAST(ROUND(expected_amount * 100) AS INTEGER)),
                COALESCE(variance_amount_cents, CAST(ROUND(variance_amount * 100) AS INTEGER)),
                COALESCE(total_cash_sales_cents, CAST(ROUND(total_cash_sales * 100) AS INTEGER), 0),
                COALESCE(total_card_sales_cents, CAST(ROUND(total_card_sales * 100) AS INTEGER), 0),
                COALESCE(total_refunds_cents, CAST(ROUND(total_refunds * 100) AS INTEGER), 0),
                COALESCE(total_expenses_cents, CAST(ROUND(total_expenses * 100) AS INTEGER), 0),
                COALESCE(cash_drops_cents, CAST(ROUND(cash_drops * 100) AS INTEGER), 0),
                COALESCE(driver_cash_given_cents, CAST(ROUND(driver_cash_given * 100) AS INTEGER), 0),
                COALESCE(driver_cash_returned_cents, CAST(ROUND(driver_cash_returned * 100) AS INTEGER), 0),
                COALESCE(total_staff_payments_cents, CAST(ROUND(total_staff_payments * 100) AS INTEGER), 0),
                opened_at, closed_at, reconciled,
                reconciled_at, reconciled_by, currency
         FROM cash_drawer_sessions
         WHERE staff_shift_id = ?1",
        params![shift_id],
        |row| {
            // W4d-i: emit BOTH legacy float and integer cents keys for the
            // 12 monetary drawer fields. Admin still reads the float keys.
            let opening_amount_cents = row.get::<_, i64>(2)?;
            let closing_amount_cents = row.get::<_, Option<i64>>(3)?;
            let expected_amount_cents = row.get::<_, Option<i64>>(4)?;
            let variance_amount_cents = row.get::<_, Option<i64>>(5)?;
            let total_cash_sales_cents = row.get::<_, i64>(6)?;
            let total_card_sales_cents = row.get::<_, i64>(7)?;
            let total_refunds_cents = row.get::<_, i64>(8)?;
            let total_expenses_cents = row.get::<_, i64>(9)?;
            let cash_drops_cents = row.get::<_, i64>(10)?;
            let driver_cash_given_cents = row.get::<_, i64>(11)?;
            let driver_cash_returned_cents = row.get::<_, i64>(12)?;
            let total_staff_payments_cents = row.get::<_, i64>(13)?;
            let mut snapshot = serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "cashierId": row.get::<_, Option<String>>(1)?,
                "openingAmount": Cents::new(opening_amount_cents).to_f64_dp2(),
                "opening_amount_cents": opening_amount_cents,
                "closingAmount": closing_amount_cents.map(|c| Cents::new(c).to_f64_dp2()),
                "closing_amount_cents": closing_amount_cents,
                "expectedAmount": expected_amount_cents.map(|c| Cents::new(c).to_f64_dp2()),
                "expected_amount_cents": expected_amount_cents,
                "varianceAmount": variance_amount_cents.map(|c| Cents::new(c).to_f64_dp2()),
                "variance_amount_cents": variance_amount_cents,
                "totalCashSales": Cents::new(total_cash_sales_cents).to_f64_dp2(),
                "total_cash_sales_cents": total_cash_sales_cents,
                "totalCardSales": Cents::new(total_card_sales_cents).to_f64_dp2(),
                "total_card_sales_cents": total_card_sales_cents,
                "totalRefunds": Cents::new(total_refunds_cents).to_f64_dp2(),
                "total_refunds_cents": total_refunds_cents,
                "totalExpenses": Cents::new(total_expenses_cents).to_f64_dp2(),
                "total_expenses_cents": total_expenses_cents,
                "cashDrops": Cents::new(cash_drops_cents).to_f64_dp2(),
                "cash_drops_cents": cash_drops_cents,
                "driverCashGiven": Cents::new(driver_cash_given_cents).to_f64_dp2(),
                "driver_cash_given_cents": driver_cash_given_cents,
                "driverCashReturned": Cents::new(driver_cash_returned_cents).to_f64_dp2(),
                "driver_cash_returned_cents": driver_cash_returned_cents,
                "totalStaffPayments": Cents::new(total_staff_payments_cents).to_f64_dp2(),
                "total_staff_payments_cents": total_staff_payments_cents,
                "openedAt": row.get::<_, String>(14)?,
                "closedAt": row.get::<_, Option<String>>(15)?,
                "reconciled": row.get::<_, Option<i64>>(16)?.unwrap_or(0) != 0,
                "reconciledAt": row.get::<_, Option<String>>(17)?,
                "reconciledBy": row.get::<_, Option<String>>(18)?,
            });
            if let Some(currency) = row.get::<_, Option<String>>(19)? { snapshot["currency"] = Value::String(currency); }
            Ok(snapshot)
        },
    )
    .optional()
    .map_err(|e| format!("load shift cash drawer snapshot: {e}"))
}

// ---------------------------------------------------------------------------
// Close shift
// ---------------------------------------------------------------------------

/// Close an active shift. Calculates expected cash and variance.
///
/// For cashier/manager: expected = opening + cash_sales - refunds - expenses
///   - deducted_staff_payments - drops - driver_cash_given + driver_cash_returned
///     For driver: expected = opening + cash_collected - expenses - tips
///     For server: expected = opening + cash_collected - expenses
///
/// For calculation_version >= 2, recorded staff payouts for the cashier shift are
/// used as the source of truth, with the cash drawer aggregate as a fallback.
pub fn close_shift(db: &DbState, payload: &Value) -> Result<Value, String> {
    close_shift_with_support(db, payload, None)
}
/// Optional support observer owns no business policy: the normal owner still
/// performs every eligibility/accounting check. Refusal rolls back its close.
pub(crate) fn close_shift_with_support(
    db: &DbState,
    payload: &Value,
    support: Option<&dyn Fn(&rusqlite::Connection, bool) -> Result<(), String>>,
) -> Result<Value, String> {
    match close_shift_attempt(db, payload, support, true) {
        Err(error) if error == KEPT_TIPS_WRITE_ROLLED_BACK => {
            close_shift_attempt(db, payload, support, false)
        }
        result => result,
    }
}

const KEPT_TIPS_WRITE_ROLLED_BACK: &str = "KEPT_TIPS_WRITE_ROLLED_BACK";
const WAITER_KEPT_TIPS: &str = "shift_waiter_kept_tips";
const WAITER_KEPT_TIP_TOTALS: &str = "shift_waiter_kept_tip_totals";

/// Isolate optional snapshot writes, including partial statement writes.
/// During close, a full SQLite rollback causes one retry without the primary
/// snapshot write. After commit this savepoint owns its own transaction.
fn freeze_optional_kept_tips(
    conn: &Connection,
    category: &str,
    shift_id: &str,
    value: &Value,
    now: &str,
) -> Result<bool, String> {
    if let Err(error) = conn.execute_batch("SAVEPOINT kept_tips_close") {
        warn!(%error, %category, "Could not start kept tips snapshot write");
        return if conn.is_autocommit() {
            Err(KEPT_TIPS_WRITE_ROLLED_BACK.into())
        } else {
            Ok(false)
        };
    }
    let write = conn.execute(
        "INSERT INTO local_settings(setting_category,setting_key,setting_value,updated_at)
         VALUES(?1,?2,?3,?4)",
        params![category, shift_id, value.to_string(), now],
    );
    if matches!(&write, Ok(1)) && conn.execute_batch("RELEASE kept_tips_close").is_ok() {
        return Ok(true);
    }
    warn!(?write, %category, "Could not store kept tips snapshot");
    if conn.is_autocommit()
        || conn
            .execute_batch("ROLLBACK TO kept_tips_close; RELEASE kept_tips_close")
            .is_err()
    {
        if !conn.is_autocommit() {
            conn.execute_batch("ROLLBACK")
                .map_err(|e| format!("rollback close: {e}"))?;
        }
        return Err(KEPT_TIPS_WRITE_ROLLED_BACK.into());
    }
    Ok(false)
}

fn close_shift_attempt(
    db: &DbState,
    payload: &Value,
    support: Option<&dyn Fn(&Connection, bool) -> Result<(), String>>,
    capture_kept_tips: bool,
) -> Result<Value, String> {
    let plan = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        match prepare_shift_close(&conn, payload)? {
            Ok(plan) => plan,
            Err(response) => return Ok(response),
        }
    };
    if matches!(plan.role_type.as_str(), "cashier" | "manager") {
        let blockers = if support.is_some() {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            payment_integrity::load_branch_window_payment_blockers(
                &conn,
                &plan.shift_branch_id,
                plan.shift_business_day.period_start_at.as_str(),
                Some(plan.now.as_str()),
                true,
            )?
        } else {
            load_checkout_payment_blockers_with_auto_repair(
                db,
                &plan.shift_branch_id,
                plan.shift_business_day.period_start_at.as_str(),
                plan.now.as_str(),
            )?
        };
        if !blockers.is_empty() {
            return Ok(payment_integrity::build_unsettled_payment_blocker_response(
                "Cannot close shift",
                &blockers,
            ));
        }
    }

    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    crate::satellite_handover::ensure_receiver_can_close(&conn, &plan.shift_id)?;
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| format!("begin transaction: {e}"))?;
    let result = (|| {
        if let Some(check) = support {
            check(&conn, false)?;
        }
        let accounting =
            account_shift_close(&conn, &plan, capture_kept_tips, support.is_some(), false)?;
        if accounting.is_ok() {
            if let Some(check) = support {
                check(&conn, true)?;
            }
        }
        Ok::<_, String>(accounting)
    })();
    let accounting = match result {
        Ok(Ok(accounting)) => accounting,
        Ok(Err(response)) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Ok(response);
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(error);
        }
    };
    if let Err(e) = conn.execute_batch("COMMIT") {
        if accounting.gift_original.is_some() {
            let _ = conn.execute_batch("ROLLBACK");
        }
        return Err(format!("commit: {e}"));
    }
    if let Some(snapshot) = accounting.waiter_snapshot_fallback.as_ref() {
        // A failed fallback only rolls back its own savepoint after commit.
        let _ = freeze_optional_kept_tips(
            &conn,
            WAITER_KEPT_TIP_TOTALS,
            &plan.shift_id,
            snapshot,
            &plan.now,
        );
    }

    if let Some(original) = accounting.gift_original.as_ref() {
        info!(
            shift_id = %plan.shift_id,
            closing_key = %original.closing_key,
            "Gift-bound shift closed locally; pending financial confirmation"
        );
        return Ok(gift_close_response(&conn, &plan.shift_id, original, false));
    }
    info!(shift_id = %plan.shift_id, variance = %accounting.variance, "Shift closed");
    accounting.response(&conn, &plan.shift_id)
}

struct ShiftCloseAccounting {
    expected: f64,
    variance: f64,
    closing: f64,
    gift_original: Option<crate::gift_financial_closing::ClosingOriginal>,
    waiter_snapshot_fallback: Option<Value>,
    support: Option<SupportShiftClose>,
}

impl ShiftCloseAccounting {
    fn response(&self, conn: &Connection, shift_id: &str) -> Result<Value, String> {
        let mut response = json!({
            "success": true,
            "shiftId": shift_id,
            "variance": self.variance,
            "expected": self.expected,
            "closing": self.closing,
            "currency": shift_summary_currency(conn, shift_id)?,
            "message": format!("Shift closed. Variance: {:.2}", self.variance)
        });
        if let Some(collections) = load_frozen_net_collections(conn, shift_id)? {
            response["netCollections"] = collections;
        }
        Ok(response)
    }
}

pub(crate) struct SupportShiftClose {
    pub currency: Option<String>,
    pub expected_minor: i64,
    pub counted_minor: i64,
    pub variance_minor: i64,
    pub kept_tips_minor: Option<i64>,
    pub payout_minor: i64,
    pub receiving_drawer: Option<(String, String)>,
    pub passed_on: Vec<String>,
    pub collections: Option<Value>,
    pub sales: (i64, f64, f64, f64),
    pub deliveries: Vec<Value>,
    pub kept_tips: Option<Value>,
}

/// The business frame owns commit/rollback, including a kept-tips rollback.
/// This path deliberately never invokes the staff payment auto-repair preflight.
pub(crate) fn close_shift_in_support_transaction(
    conn: &Connection,
    payload: &Value,
) -> Result<(SupportShiftClose, Value), String> {
    debug_assert!(!conn.is_autocommit());
    let plan = prepare_shift_close(conn, payload)?.map_err(shift_close_refusal)?;
    crate::satellite_handover::ensure_receiver_can_close(conn, &plan.shift_id)?;
    let accounting =
        account_shift_close(conn, &plan, true, true, true)?.map_err(shift_close_refusal)?;
    let response = accounting.response(conn, &plan.shift_id)?;
    Ok((
        accounting.support.expect("support close accounting"),
        response,
    ))
}

fn shift_close_refusal(response: Value) -> String {
    response["code"]
        .as_str()
        .or(response["errorCode"].as_str())
        .unwrap_or("Cannot close shift")
        .to_owned()
}

struct ShiftClosePlan {
    shift_id: String,
    staff_id: String,
    staff_name: Option<String>,
    role_type: String,
    opening_cash: f64,
    calc_version: i32,
    shift_branch_id: String,
    shift_terminal_id: String,
    shift_check_in_time: String,
    shift_business_day: ShiftBusinessDayContext,
    closing_cash: f64,
    closed_by: Option<String>,
    payment_amount: Option<f64>,
    close_notes: Option<String>,
    opened_by_support: bool,
    shown_driver_tips: Option<Cents>,
    shown_driver_payout: Option<Cents>,
    shown_waiter_tips: Option<Cents>,
    shown_waiter_payout: Option<Cents>,
    gift_preparation: Option<GiftClosingPreparation>,
    gift_opening_key: Option<String>,
    clock: chrono::DateTime<Utc>,
    now: String,
}

fn prepare_shift_close(
    conn: &Connection,
    payload: &Value,
) -> Result<Result<ShiftClosePlan, Value>, String> {
    let shift_id = str_field(payload, "shiftId")
        .or_else(|| str_field(payload, "shift_id"))
        .ok_or("Missing shiftId")?;
    if crate::repairs::shift_has_pending_money(conn, &shift_id)? {
        return Err("REPAIR_REPORTING_EVIDENCE_REQUIRED".into());
    }
    let closing_cash = num_field(payload, "closingCash")
        .or_else(|| num_field(payload, "closing_cash"))
        .ok_or("Missing closingCash")?;
    let raw_closed_by = str_field(payload, "closedBy").or_else(|| str_field(payload, "closed_by"));
    let closed_by = sanitize_database_uuid(raw_closed_by.clone());
    let payment_amount =
        num_field(payload, "paymentAmount").or_else(|| num_field(payload, "payment_amount"));
    let shown_driver_tips =
        num_field(payload, "expectedDriverKeptTips").map(Cents::round_half_even);
    let shown_driver_payout =
        num_field(payload, "expectedDriverPayout").map(Cents::round_half_even);

    let shown_waiter_tips =
        num_field(payload, "expectedWaiterKeptTips").map(Cents::round_half_even);
    let shown_waiter_payout =
        num_field(payload, "expectedWaiterPayout").map(Cents::round_half_even);

    if raw_closed_by.is_some() && closed_by.is_none() {
        warn!(
            shift_id = %shift_id,
            closed_by = raw_closed_by.as_deref().unwrap_or_default(),
            "Ignoring non-UUID closedBy for shift close"
        );
    }

    // A gift-bound close carries its explicitly approved preparation; the
    // ordinary close input is unchanged.
    let gift_preparation = match parse_gift_closing_preparation(payload, closing_cash) {
        Ok(preparation) => preparation,
        Err(message) => {
            return Ok(Err(gift_closing_refusal(
                "INVALID_GIFT_CLOSING_PREPARATION",
                &message,
            )))
        }
    };
    let clock = Utc::now();
    // The gift closing journal pins one millisecond `Z` closing instant.
    let now = if gift_preparation.is_some() {
        clock.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    } else {
        clock.to_rfc3339()
    };

    // A gift-bound shift resolves its retained original before the
    // active-only query: a retry returns it unchanged, never recaptures it.
    let gift_opening_key = {
        let opening_key = gift_opening_key_for_shift(conn, &shift_id)?;
        if let Some(opening_key) = opening_key.as_deref() {
            if let Some(original) =
                crate::gift_financial_closing::load_original_for_opening(conn, opening_key)?
            {
                return Ok(Err(retained_gift_close(
                    conn,
                    &shift_id,
                    &original,
                    gift_preparation.as_ref(),
                )));
            }
        }
        opening_key
    };
    match (&gift_opening_key, &gift_preparation) {
        (Some(_), None) => {
            return Ok(Err(gift_closing_refusal(
                "GIFT_CLOSING_PREPARATION_REQUIRED",
                "This shift has a financial opening; its close needs an approved gift preparation",
            )))
        }
        (None, Some(_)) => {
            return Ok(Err(gift_closing_refusal(
                "GIFT_CLOSING_NOT_APPLICABLE",
                "This shift has no financial opening; close it without a gift preparation",
            )))
        }
        _ => {}
    }

    // Fetch the active shift (include branch_id/terminal_id for driver return + transfer logic)
    let (
        staff_id,
        staff_name,
        role_type,
        opening_cash,
        calc_version,
        shift_branch_id,
        shift_terminal_id,
        shift_check_in_time,
        shift_business_day,
        opened_by_support,
    ) = {
        let shift = conn
            .query_row(
                // W4b-ii: cents-with-real-fallback shim (removed in 4e).
                "SELECT id, staff_id, staff_name, role_type,
                        COALESCE(opening_cash_amount_cents, CAST(ROUND(opening_cash_amount * 100) AS INTEGER), 0),
                        calculation_version,
                        branch_id, terminal_id, check_in_time, report_date, period_start_at,
                        instr(COALESCE(notes,''), '[OPENED_BY_SUPPORT]') > 0
                 FROM staff_shifts WHERE id = ?1 AND status = 'active'",
                params![shift_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, String>(3)?,
                        Cents::new(row.get::<_, i64>(4)?).to_f64_dp2(),
                        row.get::<_, Option<i32>>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, Option<String>>(7)?,
                        row.get::<_, String>(8)?,
                        row.get::<_, Option<String>>(9)?,
                        row.get::<_, Option<String>>(10)?,
                        row.get::<_, bool>(11)?,
                    ))
                },
            )
            .map_err(|_| format!("No active shift found with id {shift_id}"))?;

        let (
            _id,
            staff_id,
            staff_name,
            role_type,
            opening_cash,
            calc_version,
            shift_branch_id,
            shift_terminal_id,
            shift_check_in_time,
            stored_report_date,
            stored_period_start_at,
            opened_by_support,
        ) = shift;
        let shift_branch_id = shift_branch_id.unwrap_or_default();
        let shift_terminal_id = shift_terminal_id.unwrap_or_default();
        let shift_business_day = resolve_shift_business_day_context(
            conn,
            &shift_branch_id,
            &now,
            stored_report_date.as_deref(),
            stored_period_start_at.as_deref(),
        );

        (
            staff_id,
            staff_name,
            role_type,
            opening_cash,
            calc_version.unwrap_or(1),
            shift_branch_id,
            shift_terminal_id,
            shift_check_in_time,
            shift_business_day,
            opened_by_support,
        )
    };
    Ok(Ok(ShiftClosePlan {
        shift_id,
        staff_id,
        staff_name,
        role_type,
        opening_cash,
        calc_version,
        shift_branch_id,
        shift_terminal_id,
        shift_check_in_time,
        shift_business_day,
        closing_cash,
        closed_by,
        payment_amount,
        close_notes: opened_by_support
            .then(|| str_field(payload, "notes"))
            .flatten(),
        opened_by_support,
        shown_driver_tips,
        shown_driver_payout,
        shown_waiter_tips,
        shown_waiter_payout,
        gift_preparation,
        gift_opening_key,
        clock,
        now,
    }))
}

/// All ordinary checkout writes are made here on the caller's transaction.
fn account_shift_close(
    conn: &Connection,
    plan: &ShiftClosePlan,
    capture_kept_tips: bool,
    closed_by_support: bool,
    app_command: bool,
) -> Result<Result<ShiftCloseAccounting, Value>, String> {
    let ShiftClosePlan {
        shift_id,
        staff_id,
        staff_name,
        role_type,
        opening_cash,
        calc_version,
        shift_branch_id,
        shift_terminal_id,
        shift_check_in_time,
        shift_business_day,
        closing_cash,
        closed_by,
        payment_amount,
        close_notes,
        opened_by_support,
        shown_driver_tips,
        shown_driver_payout,
        shown_waiter_tips,
        shown_waiter_payout,
        gift_preparation,
        gift_opening_key,
        clock,
        now,
    } = plan;
    let opening_cash = *opening_cash;
    let calc_version = *calc_version;
    let closing_cash = *closing_cash;
    let payment_amount = *payment_amount;
    let shown_driver_tips = *shown_driver_tips;
    let shown_driver_payout = *shown_driver_payout;
    let shown_waiter_tips = *shown_waiter_tips;
    let shown_waiter_payout = *shown_waiter_payout;
    let clock = *clock;
    let is_non_financial_role = is_non_financial_shift_role(role_type);
    let closing_cash_to_persist = if is_non_financial_role {
        0.0
    } else {
        closing_cash
    };

    let order_financial_expr = business_day::order_financial_timestamp_expr("o");
    let persisted_payment_amount =
        if role_type == "cashier" || role_type == "manager" || is_non_financial_role {
            None
        } else {
            payment_amount
        };

    // The gift-bound admission rereads the confirmed opening, its open
    // mirrors, current hosted fingerprint and unresolved funding under this
    // write lock; an error or blocker rolls back, with no hosted read.
    let gift_admission = match (gift_opening_key.as_deref(), gift_preparation.as_ref()) {
        (Some(opening_key), Some(preparation)) => {
            match admit_gift_close(conn, opening_key, preparation, shift_id, role_type) {
                Ok(admission) => Some(admission),
                Err((code, message)) => {
                    return Ok(Err(gift_closing_refusal(code, message)));
                }
            }
        }
        _ => None,
    };

    order_ownership::repair_historical_pickup_financial_attribution(conn, shift_branch_id, now)?;

    if role_type == "cashier" || role_type == "manager" {
        let blockers = payment_integrity::load_branch_window_payment_blockers(
            conn,
            shift_branch_id,
            shift_business_day.period_start_at.as_str(),
            Some(now.as_str()),
            true,
        )?;
        if !blockers.is_empty() {
            return Ok(Err(
                payment_integrity::build_unsettled_payment_blocker_response(
                    "Cannot close shift",
                    &blockers,
                ),
            ));
        }
    }

    let mut changed_checkout = None;
    let mut waiter_snapshot_fallback = None;
    let result = (|| -> Result<ShiftCloseAccounting, String> {
        let mut drawer_payout = None;
        let mut kept_tips_minor = None;
        let mut deliveries = Vec::new();
        let mut passed_on = Vec::new();
        let mut kept_tips_for_sync = None;
        let mut payout_drawer = None;
        #[allow(clippy::needless_late_init)]
        let expected: f64;
        let mut returned_cash_target: Option<(String, String, f64)> = None;

        if role_type == "cashier" || role_type == "manager" {
            // Move only the return obligation. The float physically left this
            // drawer, so its original driver_cash_given deduction stays here.
            passed_on = transfer_active_cash_staff(
                conn,
                shift_branch_id,
                shift_terminal_id,
                shift_id,
                now,
            )?;

            // Require active cash-return staff to have an explicit successor
            // or a pending handover before closing their cashier.
            // `transfer_active_cash_staff` has already run. Any drivers
            // that were successfully transferred to a specific next
            // cashier have `transferred_to_cashier_shift_id` set;
            // drivers for which the transfer target is not yet known
            // are marked with `is_transfer_pending = 1`. Either form
            // is acceptable — the outstanding cash obligation moves
            // with the driver. An "orphan" here is a driver who is
            // BOTH unassigned AND not flagged pending — meaning
            // transfer never happened and their return obligation is unowned.
            let orphan_active_dependent_drivers: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM staff_shifts
                     WHERE status = 'active'
                       AND role_type IN ('driver', 'server')
                       AND branch_id = ?1
                       AND check_in_time >= ?2
                       AND check_in_time <= ?3
                       AND transferred_to_cashier_shift_id IS NULL
                       AND COALESCE(is_transfer_pending, 0) = 0",
                    params![shift_branch_id, shift_check_in_time.as_str(), now.as_str()],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            if orphan_active_dependent_drivers > 0 {
                return Err(format!(
                    "Cannot close cashier shift: {} driver/server shift(s) in this business day \
                     are still active and not transferred. Close or transfer them first.",
                    orphan_active_dependent_drivers
                ));
            }

            // Reconcile custody from the same immutable ledger read shown in preview.
            let cashier_cash = cashier_cash_totals(conn, shift_id, shift_check_in_time, Some(now))?;
            let reconciled_cash_sales = Cents::new(cashier_cash.collections_cents).to_f64_dp2();
            let reconciled_refunds = Cents::new(cashier_cash.refunds_cents).to_f64_dp2();
            let reconciled_card_sales: f64 = conn
                .query_row(
                    &format!(
                        "SELECT COALESCE(SUM(COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER))), 0)
                 FROM orders o
                 LEFT JOIN order_payments op ON op.order_id = o.id
                 WHERE COALESCE(op.staff_shift_id, o.staff_shift_id) = ?1
                   AND op.method = 'card'
                   AND (op.status IN ('completed', 'refunded') AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = ''))
                   AND COALESCE(o.is_ghost, 0) = 0
                   AND COALESCE(o.is_test, 0) = 0
                   AND LOWER(COALESCE(o.status, '')) NOT IN ('cancelled', 'canceled')
                   AND {order_financial_expr} >= ?2
                   AND {order_financial_expr} <= ?3"
                    ),
                    params![shift_id, shift_check_in_time, now],
                    |row| row.get::<_, i64>(0).map(|c| Cents::new(c).to_f64_dp2()),
                )
                .unwrap_or(0.0);
            let reconciled_expenses: f64 = conn
                .query_row(
                    "SELECT COALESCE(SUM(COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER))), 0)
                 FROM shift_expenses
                 WHERE staff_shift_id = ?1
                   AND (expense_type IS NULL OR expense_type != 'staff_payment')",
                    params![shift_id],
                    |row| row.get::<_, i64>(0).map(|c| Cents::new(c).to_f64_dp2()),
                )
                .unwrap_or(0.0);
            let reconciled_staff_payments: f64 = conn
                .query_row(
                    "SELECT COALESCE(SUM(amount), 0)
                 FROM staff_payments
                 WHERE cashier_shift_id = ?1",
                    params![shift_id],
                    |row| row.get(0),
                )
                .unwrap_or(0.0);

            // Write reconciled values to cash_drawer_sessions (W4c dual-write).
            let reconciled_cash_sales_cents =
                Cents::round_half_even(reconciled_cash_sales).as_i64();
            let reconciled_card_sales_cents =
                Cents::round_half_even(reconciled_card_sales).as_i64();
            let reconciled_refunds_cents = Cents::round_half_even(reconciled_refunds).as_i64();
            let reconciled_expenses_cents = Cents::round_half_even(reconciled_expenses).as_i64();
            let reconciled_staff_payments_cents =
                Cents::round_half_even(reconciled_staff_payments).as_i64();
            conn.execute(
                "UPDATE cash_drawer_sessions SET
                total_cash_sales = ?1, total_cash_sales_cents = ?2,
                total_card_sales = ?3, total_card_sales_cents = ?4,
                total_refunds = ?5, total_refunds_cents = ?6,
                total_expenses = ?7, total_expenses_cents = ?8,
                total_staff_payments = ?9, total_staff_payments_cents = ?10,
                updated_at = ?11
             WHERE staff_shift_id = ?12",
                params![
                    reconciled_cash_sales,
                    reconciled_cash_sales_cents,
                    reconciled_card_sales,
                    reconciled_card_sales_cents,
                    reconciled_refunds,
                    reconciled_refunds_cents,
                    reconciled_expenses,
                    reconciled_expenses_cents,
                    reconciled_staff_payments,
                    reconciled_staff_payments_cents,
                    now,
                    shift_id,
                ],
            )
            .map_err(|e| format!("reconcile drawer totals: {e}"))?;

            // Fetch cash drawer session totals (now reconciled).
            // W4b-ii: cents-with-real-fallback shim (removed in 4e).
            let drawer = conn
                .query_row(
                    "SELECT
                        COALESCE(total_cash_sales_cents, CAST(ROUND(total_cash_sales * 100) AS INTEGER), 0),
                        COALESCE(total_refunds_cents, CAST(ROUND(total_refunds * 100) AS INTEGER), 0),
                        COALESCE(total_expenses_cents, CAST(ROUND(total_expenses * 100) AS INTEGER), 0),
                        COALESCE(cash_drops_cents, CAST(ROUND(cash_drops * 100) AS INTEGER), 0),
                        COALESCE(driver_cash_given_cents, CAST(ROUND(driver_cash_given * 100) AS INTEGER), 0),
                        COALESCE(driver_cash_returned_cents, CAST(ROUND(driver_cash_returned * 100) AS INTEGER), 0),
                        COALESCE(total_staff_payments_cents, CAST(ROUND(total_staff_payments * 100) AS INTEGER), 0)
                 FROM cash_drawer_sessions WHERE staff_shift_id = ?1",
                    params![shift_id],
                    |row| {
                        Ok((
                            Cents::new(row.get::<_, i64>(0).unwrap_or(0)).to_f64_dp2(),
                            Cents::new(row.get::<_, i64>(1).unwrap_or(0)).to_f64_dp2(),
                            Cents::new(row.get::<_, i64>(2).unwrap_or(0)).to_f64_dp2(),
                            Cents::new(row.get::<_, i64>(3).unwrap_or(0)).to_f64_dp2(),
                            Cents::new(row.get::<_, i64>(4).unwrap_or(0)).to_f64_dp2(),
                            Cents::new(row.get::<_, i64>(5).unwrap_or(0)).to_f64_dp2(),
                            Cents::new(row.get::<_, i64>(6).unwrap_or(0)).to_f64_dp2(),
                        ))
                    },
                )
                .unwrap_or((0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0));

            let (
                cash_sales,
                refunds,
                expenses,
                drops,
                driver_given,
                driver_returned,
                staff_payments,
            ) = drawer;
            let deducted_staff_payments = if calc_version >= 2 {
                let recorded_staff_payouts: f64 = conn
                    .query_row(
                        "SELECT COALESCE(SUM(amount), 0)
                         FROM staff_payments
                         WHERE cashier_shift_id = ?1",
                        params![shift_id],
                        |row| row.get(0),
                    )
                    .unwrap_or(0.0);

                if recorded_staff_payouts > 0.0 {
                    recorded_staff_payouts
                } else {
                    staff_payments
                }
            } else {
                staff_payments
            };

            // Outstanding wallets are not drawer cash. Only a recorded return
            // credits the receiving drawer, including the original float.
            expected = (Cents::round_half_even(opening_cash) + Cents::round_half_even(cash_sales)
                - Cents::round_half_even(refunds)
                - Cents::round_half_even(expenses)
                - Cents::round_half_even(deducted_staff_payments)
                - Cents::round_half_even(drops)
                - Cents::round_half_even(driver_given)
                + Cents::round_half_even(driver_returned))
            .to_f64_dp2();
        } else if is_non_financial_role {
            expected = 0.0;
        } else {
            // Driver / server cash return. Driver tips are kept by the driver,
            // so they are removed from the cash handed back to the cashier.
            let cash_collected = if role_returns_cash(role_type) {
                compute_shift_cash_collected(conn, shift_id, role_type)?
            } else {
                let (_, cash_collected, _, _) = compute_shift_payment_totals_in_window(
                    conn,
                    shift_id,
                    role_type,
                    Some(shift_check_in_time.as_str()),
                    Some(now.as_str()),
                )?;
                cash_collected
            };

            // Sum expenses for this shift
            let expenses = compute_shift_expenses_total_in_window(
                conn,
                shift_id,
                Some(shift_check_in_time.as_str()),
                Some(now.as_str()),
            );
            let _legacy_payment_amount = payment_amount.unwrap_or(0.0);
            expected = if role_type == "driver" {
                let mut tips = compute_driver_shift_kept_tips_in_window(
                    conn,
                    shift_id,
                    Some(shift_check_in_time.as_str()),
                    Some(now.as_str()),
                )?;
                let due =
                    calculate_driver_return(opening_cash, cash_collected, expenses, tips.total);
                drawer_payout = driver_drawer_payout(due, tips.total);
                let payout_to_confirm = drawer_payout.unwrap_or(0.0);
                kept_tips_minor = Some(Cents::round_half_even(tips.total).as_i64());
                if app_command && drawer_payout.is_some() && closing_cash != 0.0 {
                    return Err("DRIVER_CHECKOUT_CHANGED".into());
                }
                // A manual cash count cannot represent a drawer payout.
                let invalid_count = closing_cash < 0.0 && drawer_payout.is_none();
                // The checkout screen always sends the two figures it showed. A
                // caller without a preview (support's confirmed close of a stuck
                // shift) sends neither and keeps the rule it had: a signed count
                // must match the payout.
                let screen_confirmed = shown_driver_tips.is_some() || shown_driver_payout.is_some();
                let changed_figures = screen_confirmed
                    && (shown_driver_tips != Some(Cents::round_half_even(tips.total))
                        || shown_driver_payout != Some(Cents::round_half_even(payout_to_confirm)));
                let stale_count = !screen_confirmed
                    && closing_cash < 0.0
                    && Cents::round_half_even(closing_cash) != Cents::round_half_even(due);
                if changed_figures || invalid_count || stale_count {
                    // The screen replaces its figures with these, so the
                    // deliveries come along: the lines must add up to the
                    // new amount to return.
                    let collections = driver_shift_collections(
                        conn,
                        shift_id,
                        Some(shift_check_in_time.as_str()),
                        Some(now.as_str()),
                        opening_cash,
                        expenses,
                        due,
                    )
                    .ok();
                    changed_checkout = Some((
                        "DRIVER_CHECKOUT_CHANGED",
                        "driverCheckout",
                        json!({
                            "amountToReturn": due,
                            "tipsReceived": tips.total,
                            "driverKeptTipLines": tips.lines,
                            "driverDrawerPayout": payout_to_confirm,
                            "driverCollections": collections,
                        }),
                    ));
                    return Err("DRIVER_CHECKOUT_CHANGED".to_string());
                }
                if capture_kept_tips && tips.total > 0.0 {
                    let wire_value = compute_live_driver_kept_tips_in_window(
                        conn,
                        shift_id,
                        Some(shift_check_in_time),
                        Some(now),
                        true,
                    )
                    .ok()
                    .and_then(|wire_tips| {
                        KeptTipSnapshot::try_new(KeptTipRole::Driver, wire_tips.wire_lines)
                    })
                    .filter(|snapshot| {
                        snapshot.total_cents == Cents::round_half_even(tips.total).as_i64()
                    })
                    .and_then(|mut snapshot| {
                        snapshot.payout_cents = Cents::round_half_even(payout_to_confirm).as_i64();
                        snapshot.wire_value()
                    });
                    if let Some(value) = wire_value {
                        if freeze_optional_kept_tips(
                            conn,
                            "shift_driver_kept_tips_wire",
                            shift_id,
                            &value,
                            now,
                        )? {
                            kept_tips_for_sync = Some(value);
                        }
                    }
                }
                // Freeze the same delivery rows as the checkout preview, inside the close.
                tips.checkout_deliveries = Some(read_driver_checkout_deliveries(
                    conn,
                    shift_id,
                    tips.checkout_earning_ids.as_ref(),
                )?);
                if app_command {
                    deliveries = tips
                        .checkout_deliveries
                        .iter()
                        .flatten()
                        .map(|row| {
                            json!([
                                row.order_id,
                                row.status,
                                row.total_amount_cents,
                                row.cash_collected_cents,
                                row.card_amount_cents,
                                row.tip_amount_cents,
                                row.total_earning_cents
                            ])
                        })
                        .collect();
                    deliveries.sort_by_cached_key(Value::to_string);
                }
                conn.execute(
                    "INSERT INTO local_settings(setting_category,setting_key,setting_value,updated_at)
                     VALUES('shift_driver_kept_tips',?1,?2,?3)",
                    params![shift_id, serde_json::to_string(&tips).map_err(|e| e.to_string())?, now],
                ).map_err(|e| format!("freeze driver tips: {e}"))?;
                due
            } else if is_waiter_role(role_type) {
                let tips = read_waiter_kept_tips(conn, shift_id).ok();
                let can_freeze_lines = capture_kept_tips && tips.is_some();
                let mut confirmed_tips =
                    tips.unwrap_or_else(|| KeptTipSnapshot::empty(KeptTipRole::Waiter));
                let due =
                    waiter_cash_due(opening_cash, cash_collected, expenses, &mut confirmed_tips);
                drawer_payout = (confirmed_tips.payout_cents > 0)
                    .then(|| Cents::new(confirmed_tips.payout_cents).to_f64_dp2());
                let screen_confirmed = shown_waiter_tips.is_some() || shown_waiter_payout.is_some();
                let changed_figures = screen_confirmed
                    && (shown_waiter_tips != Some(Cents::new(confirmed_tips.total_cents))
                        || shown_waiter_payout != Some(Cents::new(confirmed_tips.payout_cents)));
                let invalid_count = closing_cash < 0.0 && drawer_payout.is_none();
                let stale_count = !screen_confirmed
                    && closing_cash < 0.0
                    && Cents::round_half_even(closing_cash) != Cents::round_half_even(due);
                if changed_figures || invalid_count || stale_count {
                    changed_checkout = Some((
                        "WAITER_CHECKOUT_CHANGED",
                        "waiterCheckout",
                        json!({
                            "amountToReturn": due,
                            "tipsReceived": Cents::new(confirmed_tips.total_cents).to_f64_dp2(),
                            "keptTips": confirmed_tips,
                        }),
                    ));
                    return Err("WAITER_CHECKOUT_CHANGED".to_string());
                }
                let snapshot = json!(&confirmed_tips);
                let lines_frozen = can_freeze_lines
                    && freeze_optional_kept_tips(conn, WAITER_KEPT_TIPS, shift_id, &snapshot, now)?;
                if confirmed_tips.total_cents > 0 {
                    kept_tips_for_sync = confirmed_tips.wire_value();
                    if !lines_frozen {
                        waiter_snapshot_fallback = Some(snapshot);
                    }
                }
                due
            } else {
                opening_cash + cash_collected - expenses
            };
        }

        if drawer_payout.is_some() {
            payout_drawer = resolve_cashier_drawer_for_staff_return(
                conn,
                shift_id,
                shift_branch_id,
                shift_terminal_id,
            )?;
            if payout_drawer.is_none() {
                return Err(missing_staff_return_drawer(role_type));
            }
        }

        // A gift-bound close keeps the ordinary reconciliation, which must
        // still equal its approved local ordinary cents (drift rolls back and
        // needs renewed approval). The drawer then expects that ordinary cash
        // plus the confirmed gift cash, against the exact counted cents.
        let gift_terms = gift_preparation
            .as_ref()
            .filter(|_| gift_admission.is_some());
        let (expected, closing_cash_to_persist) = match gift_terms {
            Some(preparation) => {
                if Cents::round_half_even(expected).as_i64()
                    != preparation.approved_ordinary_expected_cents
                {
                    return Err(GIFT_TERMS_CHANGED.to_string());
                }
                (
                    Cents::new(preparation.local_preview().expected_cents).to_f64_dp2(),
                    Cents::new(preparation.counted_cents).to_f64_dp2(),
                )
            }
            None => (
                expected,
                drawer_payout.map_or(closing_cash_to_persist, |amount| -amount),
            ),
        };

        let variance = if is_non_financial_role {
            0.0
        } else {
            (Cents::round_half_even(closing_cash_to_persist) - Cents::round_half_even(expected))
                .to_f64_dp2()
        };
        let variance = match gift_terms {
            Some(preparation) => {
                Cents::new(preparation.counted_cents - preparation.local_preview().expected_cents)
                    .to_f64_dp2()
            }
            None => variance,
        };

        // Update cash drawer session (if cashier/manager) and persist the
        // reconciliation metadata captured during closeout.
        // W4c dual-write: closing_amount, expected_amount, variance_amount.
        let closing_cash_to_persist_cents =
            Cents::round_half_even(closing_cash_to_persist).as_i64();
        let expected_cents = Cents::round_half_even(expected).as_i64();
        let variance_cents = Cents::round_half_even(variance).as_i64();

        let shift_currency = recorded_operating_currency(conn, "staff_shifts", shift_id)?;
        let net_collections =
            compute_shift_net_collections(conn, shift_id, role_type, shift_check_in_time, now)?;
        // Keep the headline with its close, even after the Z removes payments.
        if let Some(collections) = &net_collections {
            conn.execute(
                "INSERT OR IGNORE INTO local_settings(setting_category,setting_key,setting_value,updated_at)
                 VALUES('shift_net_collections_v1',?1,?2,?3)",
                params![shift_id, collections.to_string(), now],
            ).map_err(|e| format!("freeze shift collections: {e}"))?;
        }
        // The shift-close sync payload, shared by the ordinary close and the
        // prospective gift-bound original.
        let close_sync_payload = |totals: (i64, f64, f64, f64), cash_drawer: Option<Value>| {
            let (order_count, shift_cash_sales, shift_card_sales, total_sales) = totals;
            let mut sync_payload = serde_json::json!({
                "shiftId": shift_id,
                "staffId": staff_id,
                "staffName": staff_name,
                "branchId": shift_branch_id,
                "terminalId": shift_terminal_id,
                "roleType": role_type,
                "openingCash": opening_cash,
                "checkInTime": shift_check_in_time,
                "checkOutTime": now,
                "reportDate": shift_business_day.report_date.as_str(),
                "periodStartAt": shift_business_day.period_start_at.as_str(),
                "calculationVersion": calc_version,
                "totalOrdersCount": order_count,
                "totalSalesAmount": total_sales,
                "totalCashSales": shift_cash_sales,
                "totalCardSales": shift_card_sales,
                "closingCash": closing_cash_to_persist,
                "expectedCash": expected,
                "variance": variance,
                "closedBy": closed_by,
                "paymentAmount": persisted_payment_amount,
            });
            if *opened_by_support {
                sync_payload["opened_by_support"] = Value::Bool(true);
            }
            if closed_by_support {
                sync_payload["closed_by_support"] = Value::Bool(true);
            }
            if let Some(tips) = &kept_tips_for_sync {
                sync_payload["keptTips"] = tips.clone();
            }
            if let Some(currency) = &shift_currency {
                sync_payload["currency"] = Value::String(currency.clone());
            }
            if let Some(collections) = &net_collections {
                sync_payload["netCollections"] = collections.clone();
            }
            if let Some(drawer_snapshot) = cash_drawer {
                sync_payload["cashDrawer"] = drawer_snapshot;
            }
            sync_payload
        };

        // The gift-bound original is captured while both mirrors are still
        // open: the prospective closed payload under a new closing key,
        // queued once for its actual parity queue item and journaled exactly.
        // The mirrors close below in this same transaction.
        let gift_original = match (gift_admission.as_ref(), gift_terms) {
            (Some(admission), Some(preparation)) => {
                let totals = compute_shift_close_totals(
                    conn,
                    shift_id,
                    role_type,
                    shift_check_in_time,
                    now,
                )?;
                let mut drawer = load_cash_drawer_snapshot_for_shift(conn, shift_id)?
                    .ok_or("The gift-bound close requires its original cash drawer")?;
                for (key, value) in [
                    (
                        "closingAmount",
                        serde_json::json!(Cents::new(closing_cash_to_persist_cents).to_f64_dp2()),
                    ),
                    (
                        "closing_amount_cents",
                        serde_json::json!(closing_cash_to_persist_cents),
                    ),
                    (
                        "expectedAmount",
                        serde_json::json!(Cents::new(expected_cents).to_f64_dp2()),
                    ),
                    ("expected_amount_cents", serde_json::json!(expected_cents)),
                    (
                        "varianceAmount",
                        serde_json::json!(Cents::new(variance_cents).to_f64_dp2()),
                    ),
                    ("variance_amount_cents", serde_json::json!(variance_cents)),
                    ("closedAt", serde_json::json!(now)),
                    ("reconciled", Value::Bool(true)),
                    ("reconciledAt", serde_json::json!(now)),
                    ("reconciledBy", serde_json::json!(closed_by)),
                ] {
                    drawer[key] = value;
                }
                let mut body = close_sync_payload(totals, Some(drawer));
                let closing_key = Uuid::new_v4().to_string();
                body["idempotencyKey"] = Value::String(closing_key.clone());
                let queue_item_id = sync_queue::enqueue_payload_item(
                    conn,
                    "staff_shifts",
                    shift_id,
                    "UPDATE",
                    &body,
                    Some(1),
                    Some("shifts"),
                    Some("manual"),
                    Some(1),
                )
                .map_err(|e| format!("enqueue shift close sync: {e}"))?;
                let capture = gift_closing_capture(
                    admission,
                    preparation,
                    closing_key,
                    queue_item_id,
                    now,
                    body,
                );
                let (original, _) =
                    crate::gift_financial_closing::capture_original(conn, &capture, clock)
                        .map_err(|e| e.to_string())?;
                Some(original)
            }
            _ => None,
        };

        if role_type == "cashier" || role_type == "manager" {
            conn.execute(
                "UPDATE cash_drawer_sessions SET
                    closing_amount = ?1, closing_amount_cents = ?2,
                    expected_amount = ?3, expected_amount_cents = ?4,
                    variance_amount = ?5, variance_amount_cents = ?6,
                    reconciled = 1,
                    closed_at = ?7, reconciled_at = ?7, reconciled_by = ?8,
                    updated_at = ?7
                 WHERE staff_shift_id = ?9",
                params![
                    closing_cash_to_persist,
                    closing_cash_to_persist_cents,
                    expected,
                    expected_cents,
                    variance,
                    variance_cents,
                    now,
                    closed_by.as_deref(),
                    shift_id,
                ],
            )
            .map_err(|e| format!("update cash drawer: {e}"))?;
        }

        if role_returns_cash(role_type) {
            let receiving_drawer = match payout_drawer {
                Some(drawer) => Some(drawer),
                None => resolve_cashier_drawer_for_staff_return(
                    conn,
                    shift_id,
                    shift_branch_id,
                    shift_terminal_id,
                )?,
            };
            match receiving_drawer {
                Some((cashier_shift_id, drawer_id)) => {
                    require_same_recorded_shift_currency(conn, shift_id, &cashier_shift_id)?;
                    if recorded_operating_currency(conn, "cash_drawer_sessions", &drawer_id)?
                        != recorded_operating_currency(conn, "staff_shifts", shift_id)?
                    {
                        return Err("SHIFT_CURRENCY_MISMATCH: receiver drawer must retain the original staff currency".to_string());
                    }
                    // W4c dual-write: driver_cash_returned → driver_cash_returned_cents.
                    conn.execute(
                        "UPDATE cash_drawer_sessions SET
                            driver_cash_returned = COALESCE(driver_cash_returned, 0) + ?1,
                            driver_cash_returned_cents = COALESCE(driver_cash_returned_cents,
                                CAST(ROUND(driver_cash_returned * 100) AS INTEGER), 0) + ?2,
                            updated_at = ?3
                         WHERE id = ?4",
                        params![
                            closing_cash_to_persist,
                            closing_cash_to_persist_cents,
                            now,
                            drawer_id
                        ],
                    )
                    .map_err(|e| format!("update cashier drawer for staff return: {e}"))?;
                    returned_cash_target = Some((
                        cashier_shift_id.clone(),
                        drawer_id.clone(),
                        closing_cash_to_persist,
                    ));
                    info!(
                        staff_shift = %shift_id,
                        cashier_shift = %cashier_shift_id,
                        cashier_drawer = %drawer_id,
                        actual_return = %closing_cash_to_persist,
                        role = %role_type,
                        "Cash-return staff checkout recorded on cashier drawer"
                    );
                }
                None => {
                    if closing_cash_to_persist_cents > 0 {
                        return Err(missing_staff_return_drawer(role_type));
                    }
                    warn!(
                        staff_shift = %shift_id,
                        branch_id = %shift_branch_id,
                        role = %role_type,
                        "No active cashier drawer found for staff cash return"
                    );
                }
            }
        }

        // Compute staff earnings for this shift (all role types)
        if role_type == "driver" {
            freeze_driver_earning_tenders(conn, shift_id, now)?;
        }
        let (order_count, shift_cash_sales, shift_card_sales, total_sales) =
            compute_shift_close_totals(conn, shift_id, role_type, shift_check_in_time, now)?;

        // Update the shift record (W4c dual-write: 7 monetary columns mirror).
        // Note: `closing_cash_to_persist_cents`, `expected_cents`, `variance_cents`
        // were computed for the cash-drawer reconciliation update above and are
        // reused here. The other four cents values are computed inline below.
        let persisted_payment_amount_cents =
            persisted_payment_amount.map(|v| Cents::round_half_even(v).as_i64());
        let total_sales_cents = Cents::round_half_even(total_sales).as_i64();
        let shift_cash_sales_cents = Cents::round_half_even(shift_cash_sales).as_i64();
        let shift_card_sales_cents = Cents::round_half_even(shift_card_sales).as_i64();
        conn.execute(
            "UPDATE staff_shifts SET
                check_out_time = ?1,
                closing_cash_amount = ?2, closing_cash_amount_cents = ?3,
                expected_cash_amount = ?4, expected_cash_amount_cents = ?5,
                cash_variance = ?6, cash_variance_cents = ?7,
                status = 'closed',
                payment_amount = ?8, payment_amount_cents = ?9,
                closed_by = ?10, sync_status = 'pending', updated_at = ?1,
                total_orders_count = ?12,
                total_sales_amount = ?13, total_sales_amount_cents = ?14,
                total_cash_sales = ?15, total_cash_sales_cents = ?16,
                total_card_sales = ?17, total_card_sales_cents = ?18,
                report_date = COALESCE(report_date, ?19),
                period_start_at = COALESCE(period_start_at, ?20),
                notes = CASE WHEN ?21 IS NULL THEN notes ELSE notes || ' | ' || ?21 END
             WHERE id = ?11",
            params![
                now,
                closing_cash_to_persist,
                closing_cash_to_persist_cents,
                expected,
                expected_cents,
                variance,
                variance_cents,
                persisted_payment_amount,
                persisted_payment_amount_cents,
                closed_by,
                shift_id,
                order_count,
                total_sales,
                total_sales_cents,
                shift_cash_sales,
                shift_cash_sales_cents,
                shift_card_sales,
                shift_card_sales_cents,
                shift_business_day.report_date.as_str(),
                shift_business_day.period_start_at.as_str(),
                close_notes,
            ],
        )
        .map_err(|e| format!("close shift: {e}"))?;

        // Wave 5 Session 6: shift-close row now flows through parity queue.
        // Same module_type="shifts" routing as shift-open above.
        let cash_drawer_snapshot = load_cash_drawer_snapshot_for_shift(conn, shift_id)?;
        let mut sync_payload = close_sync_payload(
            (order_count, shift_cash_sales, shift_card_sales, total_sales),
            cash_drawer_snapshot,
        );
        if drawer_payout.is_some() {
            sync_payload["returnedCashAmount"] = json!(closing_cash_to_persist);
        }
        if let Some((cashier_shift_id, drawer_id, returned_amount)) = &returned_cash_target {
            sync_payload["returnedCashTargetCashierShiftId"] =
                Value::String(cashier_shift_id.clone());
            sync_payload["returnedCashTargetDrawerId"] = Value::String(drawer_id.clone());
            sync_payload["returnedCashAmount"] = serde_json::json!(returned_amount);
            sync_payload["resolvedCashierShiftId"] = Value::String(cashier_shift_id.clone());
            sync_payload["resolvedCashierDrawerId"] = Value::String(drawer_id.clone());
        }

        if let Some(original) = gift_original.as_ref() {
            // The gift-bound original was queued once before the mirrors
            // closed; the closed rows must reproduce it exactly.
            let mut captured: Value = serde_json::from_str(&original.request_body_json)
                .map_err(|e| format!("read captured gift close: {e}"))?;
            if let Some(body) = captured.as_object_mut() {
                body.remove("idempotencyKey");
            }
            if captured != sync_payload {
                return Err(
                    "The closed shift differs from its captured gift-bound original".to_string(),
                );
            }
        } else {
            sync_queue::enqueue_payload_item(
                conn,
                "staff_shifts",
                shift_id,
                "UPDATE",
                &sync_payload,
                Some(1),
                Some("shifts"),
                Some("manual"),
                Some(1),
            )
            .map_err(|e| format!("enqueue shift close sync: {e}"))?;
        }

        let remaining_active_shifts: i64 = conn
            .query_row(
                "SELECT COUNT(*)
                 FROM staff_shifts
                 WHERE branch_id = ?1
                   AND status = 'active'",
                params![shift_branch_id],
                |row| row.get(0),
            )
            .unwrap_or(0);

        if remaining_active_shifts == 0 {
            crate::zreport::ensure_pending_z_report_context_for_branch(conn, shift_branch_id, now)?;
        }

        let closing = if is_waiter_role(role_type) {
            closing_cash_to_persist
        } else {
            drawer_payout.map_or(closing_cash, |amount| -amount)
        };
        let counted_minor = Cents::round_half_even(closing_cash).as_i64();
        let counted_variance = if app_command {
            counted_minor
                .checked_sub(expected_cents)
                .ok_or("DRIVER_CHECKOUT_CHANGED")?
        } else {
            variance_cents
        };
        Ok(ShiftCloseAccounting {
            expected,
            variance,
            closing,
            gift_original,
            waiter_snapshot_fallback: None,
            support: app_command.then(|| SupportShiftClose {
                currency: shift_currency,
                expected_minor: expected_cents,
                counted_minor,
                variance_minor: counted_variance,
                kept_tips_minor,
                payout_minor: Cents::round_half_even(drawer_payout.unwrap_or(0.0)).as_i64(),
                receiving_drawer: returned_cash_target.map(|(shift, drawer, _)| (shift, drawer)),
                passed_on,
                collections: net_collections,
                sales: (order_count, shift_cash_sales, shift_card_sales, total_sales),
                deliveries,
                kept_tips: kept_tips_for_sync,
            }),
        })
    })();

    match result {
        Ok(mut accounting) => {
            accounting.waiter_snapshot_fallback = waiter_snapshot_fallback;
            Ok(Ok(accounting))
        }
        Err(e) => {
            if let Some((code, key, checkout)) = changed_checkout {
                let mut response = json!({"success": false, "code": code});
                response[key] = checkout;
                return Ok(Err(response));
            }
            if e == GIFT_TERMS_CHANGED {
                return Ok(Err(gift_closing_refusal(
                    GIFT_TERMS_CHANGED,
                    "The reconciled ordinary cash differs from its approved local terms; renew the approval",
                )));
            }
            Err(e)
        }
    }
}

fn missing_staff_return_drawer(role_type: &str) -> String {
    format!("Cannot close {role_type} shift with returned cash but no active cashier drawer")
}

/// Refusal code of a gift-bound close whose reconciled ordinary cash drifted
/// from its approved local terms.
const GIFT_TERMS_CHANGED: &str = "GIFT_CLOSING_TERMS_CHANGED";

/// Largest integer a JSON number carries exactly (2^53 - 1).
const MAX_SAFE_CENTS: i64 = 9_007_199_254_740_991;

const GIFT_STORE_FAILED: (&str, &str) = (
    "LOCAL_STORE_FAILED",
    "The local financial journal could not be read",
);

/// The explicitly approved preparation of a gift-bound close
/// (`giftClosing`): the exact counted cents, the complete current hosted
/// drawer fingerprint and the separately approved local ordinary cents.
struct GiftClosingPreparation {
    counted_cents: i64,
    confirmed_drawer: crate::gift_financial_opening::DrawerState,
    approved_ordinary_expected_cents: i64,
}

impl GiftClosingPreparation {
    /// The local approved preview the journal stores: the confirmed version,
    /// ACK and gift cash with the approved ordinary cash and their sum.
    fn local_preview(&self) -> crate::gift_financial_opening::DrawerState {
        crate::gift_financial_opening::DrawerState {
            ordinary_expected_cents: self.approved_ordinary_expected_cents,
            expected_cents: self.approved_ordinary_expected_cents
                + self.confirmed_drawer.gift_cash_cents,
            ..self.confirmed_drawer.clone()
        }
    }
}

/// The trusted scope and confirmed opening a gift-bound close was admitted
/// on, reread under its write lock.
struct GiftCloseAdmission {
    scope: crate::gift_financial_opening::OpeningScope,
    intent: crate::gift_financial_opening::OpeningIntent,
}

fn gift_closing_refusal(code: &str, message: &str) -> Value {
    serde_json::json!({ "success": false, "code": code, "error": message })
}

fn exact_object<'a>(
    value: &'a Value,
    keys: &[&str],
    name: &str,
) -> Result<&'a serde_json::Map<String, Value>, String> {
    let object = value
        .as_object()
        .ok_or_else(|| format!("{name} must be an object"))?;
    if object.len() != keys.len() || !keys.iter().all(|key| object.contains_key(*key)) {
        return Err(format!("{name} must carry exactly {}", keys.join(", ")));
    }
    Ok(object)
}

fn safe_integer(
    object: &serde_json::Map<String, Value>,
    key: &str,
    min: i64,
) -> Result<i64, String> {
    object
        .get(key)
        .and_then(Value::as_i64)
        .filter(|value| (min..=MAX_SAFE_CENTS).contains(value))
        .ok_or_else(|| format!("{key} must be a safe integer"))
}

/// Parses the strict `giftClosing` preparation. `closingCash` stays the
/// ordinary input and must state the same exact count.
fn parse_gift_closing_preparation(
    payload: &Value,
    closing_cash: f64,
) -> Result<Option<GiftClosingPreparation>, String> {
    let raw = match payload.get("giftClosing") {
        None | Some(Value::Null) => return Ok(None),
        Some(raw) => raw,
    };
    let preparation = exact_object(
        raw,
        &["countedCents", "drawer", "approvedOrdinaryExpectedCents"],
        "giftClosing",
    )?;
    let drawer = exact_object(
        &preparation["drawer"],
        &[
            "version",
            "acknowledgementId",
            "giftCashCents",
            "ordinaryExpectedCents",
            "expectedCents",
        ],
        "giftClosing.drawer",
    )?;
    let acknowledgement_id = match &drawer["acknowledgementId"] {
        Value::Null => None,
        Value::String(ack) if !ack.trim().is_empty() => Some(ack.clone()),
        _ => return Err("acknowledgementId must be a nonblank string or null".to_string()),
    };
    let prepared = GiftClosingPreparation {
        counted_cents: safe_integer(preparation, "countedCents", 0)?,
        confirmed_drawer: crate::gift_financial_opening::DrawerState {
            version: safe_integer(drawer, "version", 0)?,
            acknowledgement_id,
            gift_cash_cents: safe_integer(drawer, "giftCashCents", 0)?,
            ordinary_expected_cents: safe_integer(
                drawer,
                "ordinaryExpectedCents",
                -MAX_SAFE_CENTS,
            )?,
            expected_cents: safe_integer(drawer, "expectedCents", -MAX_SAFE_CENTS)?,
        },
        approved_ordinary_expected_cents: safe_integer(
            preparation,
            "approvedOrdinaryExpectedCents",
            -MAX_SAFE_CENTS,
        )?,
    };
    let preview = prepared.local_preview().expected_cents;
    let safe = |cents: i64| (-MAX_SAFE_CENTS..=MAX_SAFE_CENTS).contains(&cents);
    if !safe(preview) || !safe(prepared.counted_cents - preview) {
        return Err("the approved preview and its variance must be safe integer cents".to_string());
    }
    if (closing_cash * 100.0 - prepared.counted_cents as f64).abs() > 1e-6 {
        return Err("closingCash must state countedCents exactly".to_string());
    }
    Ok(Some(prepared))
}

pub(crate) fn gift_opening_key_for_shift(
    conn: &Connection,
    shift_id: &str,
) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT opening_key FROM gift_financial_openings WHERE lower(shift_id) = lower(?1)",
        params![shift_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(|e| format!("load shift financial opening: {e}"))
}

/// Closed-shift recompute, snapshot replacement and unfinished shift-row
/// clearing refuse a shift bound to a persisted gift financial opening: its
/// first count, closing key and canonical projection stay authoritative,
/// pending or confirmed. A failed opening read refuses too.
const GIFT_BOUND_SHIFT_REWRITE_REFUSED: &str = "GIFT_BOUND_SHIFT_REWRITE_REFUSED";

fn refuse_gift_bound_shift_rewrite(conn: &Connection, shift_id: &str) -> Result<(), String> {
    if gift_opening_key_for_shift(conn, shift_id)?.is_some() {
        return Err(format!(
            "{GIFT_BOUND_SHIFT_REWRITE_REFUSED}: shift {shift_id} is bound to a gift financial opening; its closing original cannot be recomputed or replaced"
        ));
    }
    Ok(())
}

/// Rereads, under the close's write lock, the trusted scope, the confirmed
/// usable opening with its proof pins and complete hosted fingerprint, the
/// absence of a closing original, both open mirrors and unresolved funding.
fn admit_gift_close(
    conn: &Connection,
    opening_key: &str,
    preparation: &GiftClosingPreparation,
    shift_id: &str,
    role_type: &str,
) -> Result<GiftCloseAdmission, (&'static str, &'static str)> {
    use crate::gift_financial_opening::{self as opening, OpeningState};
    if role_type != "cashier" {
        return Err((
            "GIFT_CLOSING_CASHIER_REQUIRED",
            "Only the cashier shift of a financial opening closes through it",
        ));
    }
    let scope = opening::trusted_scope(conn).ok_or((
        "TERMINAL_SCOPE_UNAVAILABLE",
        "Terminal organization, branch and terminal identity are required",
    ))?;
    let intent = opening::load_intent(conn, opening_key)
        .map_err(|_| GIFT_STORE_FAILED)?
        .ok_or((
            "FINANCIAL_OPENING_REQUIRED",
            "The financial opening of this shift was not found",
        ))?;
    match intent.state {
        OpeningState::ConfirmedUsable => {}
        OpeningState::Pending => {
            return Err((
                "FINANCIAL_OPENING_PENDING",
                "The financial opening is not confirmed yet",
            ))
        }
        _ => return Err(("OPENING_UNUSABLE", "The financial opening is not usable")),
    }
    if intent.organization_id != scope.organization_id
        || intent.branch_id != scope.branch_id
        || intent.terminal_id != scope.terminal_id
        || !intent.shift_id.eq_ignore_ascii_case(shift_id)
    {
        return Err((
            "GIFT_CLOSING_SCOPE_MISMATCH",
            "The terminal scope differs from the financial opening",
        ));
    }
    if intent.owner_terminal_db_id.is_none() || intent.source_terminal_db_id.is_none() {
        return Err((
            "OPENING_PROOF_INCOMPLETE",
            "The financial opening lacks its terminal proof",
        ));
    }
    if !opening::closing_drawer_matches(conn, &intent, &preparation.confirmed_drawer) {
        return Err((
            "GIFT_CLOSING_DRAWER_CHANGED",
            "The hosted drawer changed since the approval; prepare the close again",
        ));
    }
    if crate::gift_financial_closing::load_original_for_opening(conn, opening_key)
        .map_err(|_| GIFT_STORE_FAILED)?
        .is_some()
    {
        return Err((
            "GIFT_CLOSING_ORIGINAL_EXISTS",
            "This shift already has a closing original; retry the close",
        ));
    }
    let mirror_open: bool = conn
        .query_row(
            "SELECT EXISTS (
                SELECT 1 FROM staff_shifts s
                JOIN cash_drawer_sessions d ON d.id = ?2 AND d.staff_shift_id = s.id
                WHERE s.id = ?1 AND s.status = 'active' AND s.role_type = 'cashier'
                  AND lower(s.staff_id) = lower(?3) AND d.closed_at IS NULL)",
            params![intent.shift_id, intent.drawer_id, intent.staff_id],
            |row| row.get(0),
        )
        .map_err(|_| GIFT_STORE_FAILED)?;
    if !mirror_open {
        return Err((
            "ORIGINAL_DRAWER_CLOSED",
            "The original shift or drawer is no longer open",
        ));
    }
    match crate::commands::gift_card_funding::unresolved_funding(
        conn,
        Some(intent.shift_id.as_str()),
    ) {
        Ok(unresolved) if unresolved.is_empty() => Ok(GiftCloseAdmission { scope, intent }),
        Ok(_) => Err((
            "GIFT_FUNDING_UNRESOLVED",
            "Gift card funding of this shift is still unresolved",
        )),
        Err(_) => Err((
            "FUNDING_BLOCKER_UNAVAILABLE",
            "Gift card funding blockers could not be read",
        )),
    }
}

/// The capture input: scope from the trusted terminal, actor, pins and
/// currency from the stored opening, never renderer identity.
fn gift_closing_capture(
    admission: &GiftCloseAdmission,
    preparation: &GiftClosingPreparation,
    closing_key: String,
    queue_item_id: String,
    closed_at: &str,
    request_body: Value,
) -> crate::gift_financial_closing::ClosingCapture {
    let intent = &admission.intent;
    crate::gift_financial_closing::ClosingCapture {
        closing_key,
        opening_key: intent.opening_key.clone(),
        queue_item_id,
        organization_id: admission.scope.organization_id.clone(),
        branch_id: admission.scope.branch_id.clone(),
        terminal_id: admission.scope.terminal_id.clone(),
        staff_id: intent.staff_id.clone(),
        shift_id: intent.shift_id.clone(),
        drawer_id: intent.drawer_id.clone(),
        owner_terminal_db_id: intent.owner_terminal_db_id.clone().unwrap_or_default(),
        source_terminal_db_id: intent.source_terminal_db_id.clone().unwrap_or_default(),
        currency: intent.currency.clone(),
        counted_cents: preparation.counted_cents,
        closed_at: closed_at.to_string(),
        confirmed_drawer: preparation.confirmed_drawer.clone(),
        drawer: preparation.local_preview(),
        request_body,
    }
}

/// A retained original answers a retry unchanged; a conflicting count,
/// approval or scope is refused and never recaptured.
fn retained_gift_close(
    conn: &Connection,
    shift_id: &str,
    original: &crate::gift_financial_closing::ClosingOriginal,
    preparation: Option<&GiftClosingPreparation>,
) -> Value {
    let Some(preparation) = preparation else {
        return gift_closing_refusal(
            "GIFT_CLOSING_PREPARATION_REQUIRED",
            "This shift has a financial opening; its close needs an approved gift preparation",
        );
    };
    let Some(scope) = crate::gift_financial_opening::trusted_scope(conn) else {
        return gift_closing_refusal(
            "TERMINAL_SCOPE_UNAVAILABLE",
            "Terminal organization, branch and terminal identity are required",
        );
    };
    if scope.organization_id != original.organization_id
        || scope.branch_id != original.branch_id
        || scope.terminal_id != original.terminal_id
    {
        return gift_closing_refusal(
            "GIFT_CLOSING_SCOPE_MISMATCH",
            "The terminal scope differs from the closing original",
        );
    }
    if preparation.counted_cents != original.counted_cents
        || preparation.local_preview() != original.drawer
    {
        return gift_closing_refusal(
            "GIFT_CLOSING_ORIGINAL_CONFLICT",
            "This shift was closed with a different count or approval; it is not recaptured",
        );
    }
    gift_close_response(conn, shift_id, original, true)
}

/// Pending closes display their local preview. Confirmed replays display only
/// the frozen canonical proof, while retaining the original capture separately.
fn gift_close_response(
    conn: &Connection,
    shift_id: &str,
    original: &crate::gift_financial_closing::ClosingOriginal,
    replayed: bool,
) -> Value {
    let confirmed = matches!(
        original.state,
        crate::gift_financial_closing::ClosingState::Confirmed
    );
    let (drawer, variance_cents, closed_at) = if confirmed {
        match crate::gift_financial_closing::load_adopted(conn, &original.closing_key) {
            Ok(Some(adopted)) if adopted.original == *original => {
                let canonical = &adopted.proof.drawer;
                (
                    crate::gift_financial_opening::DrawerState {
                        version: canonical.version,
                        acknowledgement_id: canonical.acknowledgement_id.clone(),
                        gift_cash_cents: canonical.gift_cash_cents,
                        ordinary_expected_cents: canonical.ordinary_expected_cents,
                        expected_cents: canonical.expected_cents,
                    },
                    adopted.variance_cents(),
                    adopted.canonical_closed_at,
                )
            }
            _ => return gift_closing_refusal(
                "GIFT_CLOSING_PROOF_UNAVAILABLE",
                "The confirmed closing proof could not be verified; retain the original for recovery",
            ),
        }
    } else {
        (
            original.drawer.clone(),
            original.variance_cents,
            original.closed_at.clone(),
        )
    };
    serde_json::json!({
        "success": true,
        "shiftId": shift_id,
        "currency": shift_summary_currency(conn, shift_id).ok().flatten(),
        "variance": Cents::new(variance_cents).to_f64_dp2(),
        "expected": Cents::new(drawer.expected_cents).to_f64_dp2(),
        "closing": Cents::new(original.counted_cents).to_f64_dp2(),
        "message": if confirmed {
            "Shift closed; financial closing confirmed"
        } else {
            "Shift closed locally; pending financial confirmation"
        },
        "giftFinancialClosing": {
            "state": if confirmed { "confirmed" } else { "pending_financial_confirmation" },
            "pendingFinancialConfirmation": !confirmed,
            "closingKey": original.closing_key,
            "openingKey": original.opening_key,
            "queueItemId": original.queue_item_id,
            "requestBody": serde_json::from_str::<Value>(&original.request_body_json)
                .unwrap_or(Value::Null),
            "countedCents": original.counted_cents,
            "closedAt": closed_at,
            "capturedAt": original.closed_at,
            "drawer": {
                "version": drawer.version,
                "acknowledgementId": drawer.acknowledgement_id,
                "giftCashCents": drawer.gift_cash_cents,
                "ordinaryExpectedCents": drawer.ordinary_expected_cents,
                "expectedCents": drawer.expected_cents,
            },
            "varianceCents": variance_cents,
            "replayed": replayed,
        },
    })
}

// ---------------------------------------------------------------------------
// Shift queries
// ---------------------------------------------------------------------------

/// Get the active shift for a staff member.
pub fn get_active(db: &DbState, staff_id: &str) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    query_shift(
        &conn,
        "SELECT * FROM staff_shifts WHERE staff_id = ?1 AND status = 'active'
         ORDER BY check_in_time DESC LIMIT 1",
        params![staff_id],
    )
}

/// Read one branch-scoped snapshot for the staff picker, across its terminals.
/// The local DB belongs to one terminal identity (staff_shifts has no org column).
/// Newest rows come first so callers retain get_active's newest-per-staff rule.
pub fn get_active_for_branch(db: &DbState, branch_id: &str) -> Result<Value, String> {
    if branch_id.trim().is_empty() {
        return Err("Missing branchId".into());
    }
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare(
            "SELECT * FROM staff_shifts WHERE branch_id = ?1 AND status = 'active'
             ORDER BY check_in_time DESC",
        )
        .map_err(|e| e.to_string())?;
    let col_names: Vec<String> = stmt
        .column_names()
        .into_iter()
        .map(str::to_string)
        .collect();
    let rows = stmt
        .query_map(params![branch_id], |row| {
            let mut obj = serde_json::Map::new();
            for (i, name) in col_names.iter().enumerate() {
                obj.insert(name.clone(), row_value_at(row, i));
            }
            Ok(Value::Object(obj))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(Value::Array(rows))
}

/// Get the active shift for a specific branch + terminal (strict match).
pub fn get_active_by_terminal(
    db: &DbState,
    branch_id: &str,
    terminal_id: &str,
) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    query_shift(
        &conn,
        "SELECT * FROM staff_shifts WHERE branch_id = ?1 AND terminal_id = ?2 AND status = 'active'
         ORDER BY check_in_time DESC LIMIT 1",
        params![branch_id, terminal_id],
    )
}

/// Get the active shift for a terminal (loose match — no branch filter).
pub fn get_active_by_terminal_loose(db: &DbState, terminal_id: &str) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    query_shift(
        &conn,
        "SELECT * FROM staff_shifts WHERE terminal_id = ?1 AND status = 'active'
         ORDER BY check_in_time DESC LIMIT 1",
        params![terminal_id],
    )
}

/// Get the active cashier shift for a specific branch + terminal.
pub fn get_active_cashier_by_terminal(
    db: &DbState,
    branch_id: &str,
    terminal_id: &str,
) -> Result<Value, String> {
    use crate::order_ownership::{ACTIVE_CASHIER_SHIFT, CASHIER_DRAWER_FIRST};
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    query_shift(
        &conn,
        &format!(
            "SELECT ss.* FROM staff_shifts ss
         WHERE ss.branch_id = ?1 AND ss.terminal_id = ?2 AND {ACTIVE_CASHIER_SHIFT}
         ORDER BY {CASHIER_DRAWER_FIRST} LIMIT 1"
        ),
        params![branch_id, terminal_id],
    )
}

/// Get the active drawer-owner shift for a terminal without relying on branch context.
///
/// This is used when the local branch cache is stale but the terminal ID is still
/// correct. It intentionally prefers cashier/manager rows over newer non-cash roles.
pub fn get_active_cashier_by_terminal_loose(
    db: &DbState,
    terminal_id: &str,
) -> Result<Value, String> {
    use crate::order_ownership::{ACTIVE_CASHIER_SHIFT, CASHIER_DRAWER_FIRST};
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    query_shift(
        &conn,
        &format!(
            "SELECT ss.* FROM staff_shifts ss
         WHERE ss.terminal_id = ?1 AND {ACTIVE_CASHIER_SHIFT}
         ORDER BY {CASHIER_DRAWER_FIRST} LIMIT 1"
        ),
        params![terminal_id],
    )
}

pub fn get_check_in_eligibility(
    db: &DbState,
    branch_id: &str,
    terminal_id: &str,
) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let eligibility = resolve_check_in_eligibility(&conn, branch_id, terminal_id)?;
    Ok(eligibility.as_value())
}

/// Get a specific shift by its ID.
pub fn get_shift_by_id(db: &DbState, shift_id: &str) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    query_shift(
        &conn,
        "SELECT * FROM staff_shifts WHERE id = ?1 LIMIT 1",
        params![shift_id],
    )
}

pub fn get_shift_sync_state(db: &DbState, shift_id: &str) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let shift_sync_status: Option<String> = conn
        .query_row(
            "SELECT sync_status
             FROM staff_shifts
             WHERE id = ?1
             LIMIT 1",
            params![shift_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("load shift sync status: {e}"))?;

    let Some(shift_sync_status) = shift_sync_status else {
        return Err(format!("No shift found with id {shift_id}"));
    };

    // Wave 5 Session 6: union parity_sync_queue (new canonical queue for
    // staff_shifts) with the legacy sync_queue so a shift created either
    // before or after the producer cutover reports its live state. Parity's
    // 'processing' status is projected back to the legacy 'in_progress'
    // label so the renderer's enum check remains stable.
    let queue_row: Option<(
        String,
        Option<String>,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = conn
        .query_row(
            "SELECT status, last_error, retry_count, next_retry_at, created_at, updated_at
             FROM (
                 SELECT
                     CASE status WHEN 'processing' THEN 'in_progress' ELSE status END AS status,
                     error_message AS last_error,
                     attempts AS retry_count,
                     next_retry_at,
                     created_at,
                     COALESCE(last_attempt, created_at) AS updated_at
                 FROM parity_sync_queue
                 WHERE table_name = 'staff_shifts'
                   AND record_id = ?1
                   AND status IN ('pending', 'processing', 'failed', 'conflict')
                 UNION ALL
                 SELECT status, last_error, retry_count, next_retry_at, created_at, updated_at
                 FROM sync_queue
                 WHERE entity_type = 'shift'
                   AND entity_id = ?1
                   AND status IN ('failed', 'in_progress', 'queued_remote', 'pending')
             )
             ORDER BY datetime(updated_at) DESC, datetime(created_at) DESC
             LIMIT 1",
            params![shift_id],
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
        .optional()
        .map_err(|e| format!("load shift sync queue state: {e}"))?;

    let (queue_status, last_error, retry_count, next_retry_at, queue_created_at, queue_updated_at) =
        match queue_row {
            Some((
                queue_status,
                last_error,
                retry_count,
                next_retry_at,
                queue_created_at,
                queue_updated_at,
            )) => (
                Some(queue_status),
                last_error,
                retry_count,
                next_retry_at,
                queue_created_at,
                queue_updated_at,
            ),
            None => (None, None, 0_i64, None, None, None),
        };

    Ok(serde_json::json!({
        "shiftId": shift_id,
        "shiftSyncStatus": shift_sync_status,
        "queueStatus": queue_status,
        "lastError": last_error,
        "retryCount": retry_count,
        "nextRetryAt": next_retry_at,
        "queueCreatedAt": queue_created_at,
        "queueUpdatedAt": queue_updated_at,
    }))
}

// ---------------------------------------------------------------------------
// Shift summary
// ---------------------------------------------------------------------------

struct CashierCashTotals {
    collections_cents: i64,
    repair_cash_cents: i64,
    refunds_cents: i64,
    currency: Option<String>,
}

impl CashierCashTotals {
    fn as_json(&self) -> Value {
        serde_json::json!({
            "cashCollections": Cents::new(self.collections_cents).to_f64_dp2(),
            "cashCollectionsCents": self.collections_cents,
            "repairCash": Cents::new(self.repair_cash_cents).to_f64_dp2(),
            "cashRefunds": Cents::new(self.refunds_cents).to_f64_dp2(),
            "cashRefundsCents": self.refunds_cents,
            "currency": self.currency,
        })
    }
}

/// Net cash in the server's repair projection belongs to this drawer.
pub(crate) fn repair_drawer_cash_cents(conn: &Connection, shift_id: &str) -> Result<i64, String> {
    conn.query_row(
        "SELECT COALESCE(repair_cash_sales, 0) FROM staff_shifts WHERE id = ?1",
        [shift_id],
        |row| row.get::<_, f64>(0),
    )
    .optional()
    .map(|amount| Cents::round_half_even(amount.unwrap_or_default()).as_i64())
    .map_err(|error| format!("read repair drawer cash: {error}"))
}

// A replacement drawer receives the driver's cash after the original sale.
const DELIVERY_CASH_RETURNED_AT: &str = "CASE
    WHEN op.method='cash' AND op.staff_shift_id=?1 AND json_valid(op.metadata)
    THEN CASE WHEN julianday(json_extract(op.metadata,'$.delivery_cash_returned_at')) IS NOT NULL
         THEN json_extract(op.metadata,'$.delivery_cash_returned_at') END END";

// A captured support receipt belongs to its named drawer even after checkout.
fn shift_receipt_window() -> String {
    format!("
    (?2 IS NULL OR julianday(COALESCE({DELIVERY_CASH_RETURNED_AT},op.created_at))>=julianday(?2))
    AND (?3 IS NULL OR julianday(COALESCE({DELIVERY_CASH_RETURNED_AT},op.created_at))<=julianday(?3)
        OR (op.staff_shift_id=?1 AND json_valid(op.metadata) AND json_extract(op.metadata,'$.support_actor') IS NOT NULL))
    AND NOT (COALESCE(op.payment_origin,'')='sync_reconstructed' AND json_valid(op.metadata)
             AND json_extract(op.metadata,'$.server_created_at') IS NOT NULL)")
}

/// Drawer custody is independent of recognized sales. Cancellation cannot erase
/// received cash, and a card receipt returned as cash is a real drawer payout.
/// Reuse this exact read for preview, close, and authorized close corrections.
fn cashier_cash_totals(
    conn: &Connection,
    shift_id: &str,
    window_start: &str,
    window_end: Option<&str>,
) -> Result<CashierCashTotals, String> {
    let currency = recorded_operating_currency(conn, "staff_shifts", shift_id)?;
    let unit = currency.as_deref().unwrap_or_default();
    let (collections_cents, unknown_collection): (i64, bool) = conn.query_row(
        &format!("SELECT COALESCE(SUM(COALESCE(op.amount_cents,CAST(ROUND(op.amount*100) AS INTEGER))
                  - CASE WHEN json_valid(op.metadata)
                         THEN MAX(0, MIN(COALESCE(op.amount_cents,CAST(ROUND(op.amount*100) AS INTEGER)),
                             CAST(COALESCE(json_extract(op.metadata,'$.delivery_driver_refund_cents'),0) AS INTEGER)))
                         ELSE 0 END),0),
                COALESCE(MAX(op.currency IS NULL OR op.currency<>?4),0)
         FROM order_payments op JOIN orders o ON o.id=op.order_id
         WHERE COALESCE(op.staff_shift_id,o.staff_shift_id)=?1
           AND (op.staff_shift_id IS NOT NULL OR NOT EXISTS(SELECT 1 FROM driver_earnings de WHERE de.order_id=o.id))
           AND op.method='cash' AND op.status IN ('completed','refunded')
           AND NOT (COALESCE(op.payment_origin,'')='sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id,''))='')
           AND COALESCE(o.is_ghost,0)=0 AND COALESCE(o.is_test,0)=0
           AND COALESCE(o.order_context,'') <> 'repair_settlement'
           AND {}", shift_receipt_window()),
        params![shift_id,window_start,window_end,unit], |row|Ok((row.get(0)?,row.get(1)?))
    ).map_err(|error|format!("read cashier cash collections: {error}"))?;
    let refund_is_cash = crate::refunds::refund_counts_as_cash_sql("pa", "op");
    let refund_paid_by_drawer = crate::refunds::refund_paid_by_drawer_sql("pa", "o");
    let (refunds_cents, unknown_refund): (i64, bool) = conn.query_row(
        &format!("SELECT COALESCE(SUM(COALESCE(pa.amount_cents,CAST(ROUND(pa.amount*100) AS INTEGER))),0),
                         COALESCE(MAX(op.currency IS NULL OR op.currency<>?4),0)
         FROM payment_adjustments pa JOIN orders o ON o.id=pa.order_id
         LEFT JOIN order_payments op ON op.id=pa.payment_id AND op.order_id=o.id
         WHERE pa.adjustment_type='refund' AND {refund_is_cash} AND {refund_paid_by_drawer}
           AND COALESCE(o.is_ghost,0)=0 AND COALESCE(o.is_test,0)=0
           AND COALESCE(o.order_context,'') <> 'repair_settlement'
           AND ((LOWER(TRIM(COALESCE(pa.cash_handler,'')))='cashier_drawer' AND pa.staff_shift_id=?1)
                OR (TRIM(COALESCE(pa.cash_handler,''))='' AND COALESCE(pa.staff_shift_id,op.staff_shift_id,o.staff_shift_id)=?1))
           AND julianday(pa.created_at)>=julianday(?2)
           AND (?3 IS NULL OR julianday(pa.created_at)<=julianday(?3)
             OR (pa.staff_shift_id=?1 AND pa.sync_state='applied' AND pa.imported_remote=0
                 AND (pa.adjustment_context='edit_settlement' OR pa.idempotency_key LIKE 'table-cancel:%')))"),
        params![shift_id,window_start,window_end,unit], |row|Ok((row.get(0)?,row.get(1)?))
    ).map_err(|error|format!("read cashier cash refunds: {error}"))?;
    // A legacy sale header is not a cash movement. Keep the all-sales aggregate
    // unknown while allowing the independently recorded drawer unit to display.
    let other_unknown: bool = conn.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM cash_drawer_sessions WHERE staff_shift_id=?1)
          OR EXISTS(SELECT 1 FROM (
            SELECT currency FROM cash_drawer_sessions WHERE staff_shift_id=?1
            UNION ALL SELECT currency FROM shift_expenses WHERE staff_shift_id=?1
            UNION ALL SELECT currency FROM staff_payments WHERE cashier_shift_id=?1
            UNION ALL SELECT currency FROM staff_shifts WHERE transferred_to_cashier_shift_id=?1
            UNION ALL SELECT currency FROM satellite_cash_handovers WHERE cashier_shift_id=?1 AND state='applied'
            UNION ALL SELECT currency FROM staff_order_cash_returns WHERE receiving_cashier_shift_id=?1
          ) WHERE currency IS NULL OR currency<>?2)",
        params![shift_id,unit], |row|row.get(0)
    ).map_err(|error|format!("read cashier drawer currency: {error}"))?;
    let repair_cash_cents = repair_drawer_cash_cents(conn, shift_id)?;
    Ok(CashierCashTotals {
        collections_cents: collections_cents + repair_cash_cents,
        repair_cash_cents,
        refunds_cents,
        currency: if unknown_collection || unknown_refund || other_unknown {
            None
        } else {
            currency
        },
    })
}

/// Get a summary of a shift: totals, payment breakdown, expenses, variance.
pub fn get_shift_summary(db: &DbState, shift_id: &str) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let order_financial_expr = business_day::order_financial_timestamp_expr("o");

    // --- 1. Fetch the shift ---
    let (role_type, branch_id, terminal_id, check_in_time, shift): (
        String,
        String,
        String,
        String,
        Value,
    ) = conn
        .query_row(
            // W4b-ii: cents-with-real-fallback shim on 8 monetary columns
            // (cols 5,6,7,8,12,13,14,18). 4e removes the COALESCE arms.
            "SELECT id, staff_id, staff_name, role_type, status,
                    COALESCE(opening_cash_amount_cents, CAST(ROUND(opening_cash_amount * 100) AS INTEGER), 0),
                    COALESCE(closing_cash_amount_cents, CAST(ROUND(closing_cash_amount * 100) AS INTEGER)),
                    COALESCE(expected_cash_amount_cents, CAST(ROUND(expected_cash_amount * 100) AS INTEGER)),
                    COALESCE(cash_variance_cents, CAST(ROUND(cash_variance * 100) AS INTEGER)),
                    check_in_time, check_out_time, total_orders_count,
                    COALESCE(total_sales_amount_cents, CAST(ROUND(total_sales_amount * 100) AS INTEGER), 0),
                    COALESCE(total_cash_sales_cents, CAST(ROUND(total_cash_sales * 100) AS INTEGER), 0),
                    COALESCE(total_card_sales_cents, CAST(ROUND(total_card_sales * 100) AS INTEGER), 0),
                    branch_id, terminal_id, calculation_version,
                    COALESCE(payment_amount_cents, CAST(ROUND(payment_amount * 100) AS INTEGER)), currency
             FROM staff_shifts WHERE id = ?1",
            params![shift_id],
            |row| {
                let rt: String = row.get(3)?;
                let bi: String = row.get::<_, Option<String>>(15)?.unwrap_or_default();
                let ti: String = row.get::<_, Option<String>>(16)?.unwrap_or_default();
                let ci: String = row.get(9)?;
                let val = serde_json::json!({
                    "id": row.get::<_, String>(0)?,
                    "currency": row.get::<_, Option<String>>(19)?,
                    "staff_id": row.get::<_, String>(1)?,
                    "staff_name": row.get::<_, Option<String>>(2)?,
                    "role_type": &rt,
                    "status": row.get::<_, String>(4)?,
                    "opening_cash_amount": Cents::new(row.get::<_, i64>(5)?).to_f64_dp2(),
                    "closing_cash_amount": row.get::<_, Option<i64>>(6)?
                        .map(|c| Cents::new(c).to_f64_dp2()),
                    "expected_cash_amount": row.get::<_, Option<i64>>(7)?
                        .map(|c| Cents::new(c).to_f64_dp2()),
                    "cash_variance": row.get::<_, Option<i64>>(8)?
                        .map(|c| Cents::new(c).to_f64_dp2()),
                    "check_in_time": &ci,
                    "check_out_time": row.get::<_, Option<String>>(10)?,
                    "total_orders_count": row.get::<_, i64>(11)?,
                    "total_sales_amount": Cents::new(row.get::<_, i64>(12)?).to_f64_dp2(),
                    "total_cash_sales": Cents::new(row.get::<_, i64>(13)?).to_f64_dp2(),
                    "total_card_sales": Cents::new(row.get::<_, i64>(14)?).to_f64_dp2(),
                    "branch_id": &bi,
                    "terminal_id": &ti,
                    "calculation_version": row.get::<_, i64>(17)?,
                    "payment_amount": row.get::<_, Option<i64>>(18)?
                        .map(|c| Cents::new(c).to_f64_dp2()),
                });
                Ok((rt, bi, ti, ci, val))
            },
        )
        .map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => format!("Shift not found: {shift_id}"),
            _ => format!("query shift: {e}"),
        })?;

    // --- 2. Cash drawer session (all roles may have one) ---
    let cashier_check_out_time = shift.get("check_out_time").and_then(Value::as_str);

    let cash_drawer: Value = conn
        .query_row(
            // W4b-ii: cents-with-real-fallback shim on 12 monetary columns.
            "SELECT id,
                    COALESCE(opening_amount_cents, CAST(ROUND(opening_amount * 100) AS INTEGER), 0),
                    COALESCE(closing_amount_cents, CAST(ROUND(closing_amount * 100) AS INTEGER)),
                    COALESCE(expected_amount_cents, CAST(ROUND(expected_amount * 100) AS INTEGER)),
                    COALESCE(variance_amount_cents, CAST(ROUND(variance_amount * 100) AS INTEGER)),
                    COALESCE(total_cash_sales_cents, CAST(ROUND(total_cash_sales * 100) AS INTEGER), 0),
                    COALESCE(total_card_sales_cents, CAST(ROUND(total_card_sales * 100) AS INTEGER), 0),
                    COALESCE(total_refunds_cents, CAST(ROUND(total_refunds * 100) AS INTEGER), 0),
                    COALESCE(total_expenses_cents, CAST(ROUND(total_expenses * 100) AS INTEGER), 0),
                    COALESCE(cash_drops_cents, CAST(ROUND(cash_drops * 100) AS INTEGER), 0),
                    COALESCE(driver_cash_given_cents, CAST(ROUND(driver_cash_given * 100) AS INTEGER), 0),
                    COALESCE(driver_cash_returned_cents, CAST(ROUND(driver_cash_returned * 100) AS INTEGER), 0),
                    COALESCE(total_staff_payments_cents, CAST(ROUND(total_staff_payments * 100) AS INTEGER), 0),
                    opened_at, closed_at, reconciled, currency
             FROM cash_drawer_sessions WHERE staff_shift_id = ?1",
            params![shift_id],
            |row| {
                Ok(serde_json::json!({
                    "id": row.get::<_, String>(0)?,
                    "currency": row.get::<_, Option<String>>(16)?,
                    "opening_amount": Cents::new(row.get::<_, i64>(1)?).to_f64_dp2(),
                    "closing_amount": row.get::<_, Option<i64>>(2)?.map(|c| Cents::new(c).to_f64_dp2()),
                    "expected_amount": row.get::<_, Option<i64>>(3)?.map(|c| Cents::new(c).to_f64_dp2()),
                    "variance_amount": row.get::<_, Option<i64>>(4)?.map(|c| Cents::new(c).to_f64_dp2()),
                    "total_cash_sales": Cents::new(row.get::<_, i64>(5)?).to_f64_dp2(),
                    "total_card_sales": Cents::new(row.get::<_, i64>(6)?).to_f64_dp2(),
                    "total_refunds": Cents::new(row.get::<_, i64>(7)?).to_f64_dp2(),
                    "total_expenses": Cents::new(row.get::<_, i64>(8)?).to_f64_dp2(),
                    "cash_drops": Cents::new(row.get::<_, i64>(9)?).to_f64_dp2(),
                    "driver_cash_given": Cents::new(row.get::<_, i64>(10)?).to_f64_dp2(),
                    "driver_cash_returned": Cents::new(row.get::<_, i64>(11)?).to_f64_dp2(),
                    "total_staff_payments": Cents::new(row.get::<_, i64>(12)?).to_f64_dp2(),
                    "opened_at": row.get::<_, String>(13)?,
                    "closed_at": row.get::<_, Option<String>>(14)?,
                    "reconciled": row.get::<_, i64>(15)? != 0,
                }))
            },
        )
        .unwrap_or(Value::Null);

    let shift_end_param = cashier_check_out_time;

    // --- 3. Sales breakdown by order_type × payment_method ---
    let breakdown_sql = format!(
        "SELECT COALESCE(o.order_type, 'dine-in'), op.method,
                COUNT(DISTINCT o.id), COALESCE(SUM(op.amount), 0)
         FROM order_payments op
         JOIN orders o ON o.id = op.order_id
         WHERE COALESCE(op.staff_shift_id, o.staff_shift_id) = ?1
           AND (op.status IN ('completed', 'refunded') AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = ''))
           AND COALESCE(o.is_ghost, 0) = 0
           AND o.status NOT IN ('cancelled', 'canceled')
           {}
           AND (?4 = 'driver' OR COALESCE({DELIVERY_CASH_RETURNED_AT}, {order_financial_expr}) >= ?2)
           AND (?3 IS NULL OR COALESCE({DELIVERY_CASH_RETURNED_AT}, {order_financial_expr}) <= ?3)
         GROUP BY COALESCE(o.order_type, 'dine-in'), op.method",
        role_order_type_filter_sql(&role_type, "o")
    );
    let mut breakdown_stmt = conn
        .prepare(&breakdown_sql)
        .map_err(|e| format!("prepare breakdown: {e}"))?;

    let rows: Vec<(String, String, i64, f64)> = breakdown_stmt
        .query_map(
            params![shift_id, check_in_time, shift_end_param, role_type],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, f64>(3)?,
                ))
            },
        )
        .map_err(|e| format!("query breakdown: {e}"))?
        .filter_map(|r| r.ok())
        .collect();

    // «Υπηρεσίες» (`service`) is in-store money, like a pickup.
    let instore_types = ["dine-in", "takeaway", "pickup", "service"];
    let is_instore = |t: &str| instore_types.contains(&t);

    #[allow(clippy::type_complexity)]
    let sum_by = |f: &dyn Fn(&(String, String, i64, f64)) -> bool| -> f64 {
        rows.iter().filter(|r| f(r)).map(|r| r.3).sum()
    };
    #[allow(clippy::type_complexity)]
    let count_by = |f: &dyn Fn(&(String, String, i64, f64)) -> bool| -> i64 {
        rows.iter().filter(|r| f(r)).map(|r| r.2).sum()
    };

    let summary_now = Utc::now().to_rfc3339();
    let (order_count, _, _, order_sales) = compute_shift_close_totals(
        &conn,
        shift_id,
        &role_type,
        &check_in_time,
        shift_end_param.unwrap_or(&summary_now),
    )?;

    let breakdown = serde_json::json!({
        "instore": {
            "cashTotal": sum_by(&|r| is_instore(&r.0) && r.1 == "cash"),
            "cardTotal": sum_by(&|r| is_instore(&r.0) && r.1 == "card"),
            "cashCount": count_by(&|r| is_instore(&r.0) && r.1 == "cash"),
            "cardCount": count_by(&|r| is_instore(&r.0) && r.1 == "card"),
        },
        "delivery": {
            "cashTotal": sum_by(&|r| !is_instore(&r.0) && r.1 == "cash"),
            "cardTotal": sum_by(&|r| !is_instore(&r.0) && r.1 == "card"),
            "cashCount": count_by(&|r| !is_instore(&r.0) && r.1 == "cash"),
            "cardCount": count_by(&|r| !is_instore(&r.0) && r.1 == "card"),
        },
        "overall": {
            "cashTotal": sum_by(&|r| r.1 == "cash"),
            "cardTotal": sum_by(&|r| r.1 == "card"),
            "totalCount": order_count,
            "totalAmount": order_sales,
        }
    });

    // --- 4. Canceled orders breakdown ---
    // W6: `orders.payment_method` was dropped in v55. Derive the method
    // per cancelled order inline via a subquery that matches
    // `payments::derive_payment_method` semantics (multi-method =
    // "split"; one method = that method; zero rows =
    // "pending"). The consumer at `canceled_rows.iter().find(|r| r.0 ==
    // "cash")` etc. only keys on "cash"/"card" buckets; the new
    // "pending" bucket (for fully-voided cancels) is silently
    // discarded, matching the old behavior where cancelled orders
    // without a stored method defaulted to 'cash' then were still
    // bucketed correctly by the consumer.
    let canceled_sql = format!(
        "SELECT COALESCE((
                SELECT CASE
                    WHEN COUNT(DISTINCT LOWER(TRIM(method))) > 1
                      THEN 'split'
                    ELSE LOWER(TRIM(MIN(method)))
                END
                FROM order_payments
                WHERE order_id = orders.id
                  AND status = 'completed'
                  AND TRIM(COALESCE(method, '')) != ''
            ), 'pending') AS pm,
            COUNT(*),
            COALESCE(SUM(COALESCE(total_amount_cents, CAST(ROUND(total_amount * 100) AS INTEGER))), 0)
         FROM orders
         WHERE staff_shift_id = ?1
           AND COALESCE(is_ghost, 0) = 0
           AND status IN ('cancelled', 'canceled', 'refunded')
           {}
         GROUP BY pm",
        role_order_type_filter_sql(&role_type, "orders")
    );
    let mut canceled_stmt = conn
        .prepare(&canceled_sql)
        .map_err(|e| format!("prepare canceled: {e}"))?;

    let canceled_rows: Vec<(String, i64, f64)> = canceled_stmt
        .query_map(params![shift_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                // W4b-ii: SUM is integer cents now; expose as f64 to
                // keep the existing tuple type and downstream JSON
                // shape (canceled_orders.cashTotal/cardTotal).
                Cents::new(row.get::<_, i64>(2)?).to_f64_dp2(),
            ))
        })
        .map_err(|e| format!("query canceled: {e}"))?
        .filter_map(|r| r.ok())
        .collect();

    let canceled_cash = canceled_rows.iter().find(|r| r.0 == "cash");
    let canceled_card = canceled_rows.iter().find(|r| r.0 == "card");

    let canceled_orders = serde_json::json!({
        "cashTotal": canceled_cash.map_or(0.0, |r| r.2),
        "cardTotal": canceled_card.map_or(0.0, |r| r.2),
        "cashCount": canceled_cash.map_or(0, |r| r.1),
        "cardCount": canceled_card.map_or(0, |r| r.1),
    });

    // --- 5. Cash refunds ---
    // The drawer's cash refunds only (shared rules R2 and R5, round 3).
    let refund_is_cash = crate::refunds::refund_counts_as_cash_sql("pa", "op");
    let refund_paid_by_drawer = crate::refunds::refund_paid_by_drawer_sql("pa", "o");
    // W4b-ii: cents-with-real-fallback shim (removed in 4e).
    let cash_refunds: f64 = conn
        .query_row(
            &format!(
                "SELECT COALESCE(SUM(COALESCE(pa.amount_cents, CAST(ROUND(pa.amount * 100) AS INTEGER))), 0)
             FROM payment_adjustments pa
             JOIN order_payments op ON op.id = pa.payment_id
             JOIN orders o ON o.id = op.order_id
             WHERE COALESCE(op.staff_shift_id, o.staff_shift_id) = ?1
               AND pa.adjustment_type = 'refund'
               AND {refund_is_cash}
               AND {refund_paid_by_drawer}
               AND COALESCE(o.is_ghost, 0) = 0
               AND {order_financial_expr} >= ?2
               AND (?3 IS NULL OR {order_financial_expr} <= ?3)"
            ),
            params![shift_id, check_in_time, shift_end_param],
            |row| row.get::<_, i64>(0).map(|c| Cents::new(c).to_f64_dp2()),
        )
        .unwrap_or(0.0);

    // --- 6. Expense items array + total ---
    let mut exp_stmt = conn
        .prepare(
            // W4b-ii: cents-with-real-fallback shim (removed in 4e).
            "SELECT id, expense_type,
                    COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER), 0),
                    description, receipt_number, status, created_at
             FROM shift_expenses WHERE staff_shift_id = ?1
             ORDER BY created_at ASC",
        )
        .map_err(|e| format!("prepare expenses: {e}"))?;

    let expense_items: Vec<Value> = exp_stmt
        .query_map(params![shift_id], |row| {
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "expense_type": row.get::<_, String>(1)?,
                "amount": Cents::new(row.get::<_, i64>(2)?).to_f64_dp2(),
                "description": row.get::<_, String>(3)?,
                "receipt_number": row.get::<_, Option<String>>(4)?,
                "status": row.get::<_, String>(5)?,
                "created_at": row.get::<_, String>(6)?,
            }))
        })
        .map_err(|e| format!("query expenses: {e}"))?
        .filter_map(|r| r.ok())
        .collect();

    let total_expenses: f64 = expense_items
        .iter()
        .map(|e| e["amount"].as_f64().unwrap_or(0.0))
        .sum();

    // --- 7. Tips credited to this exact staff shift ---
    // Payment collection and tip ownership are intentionally independent:
    // a cashier may collect a waiter/driver tip. Attribute by the durable
    // recipient shift written on order_payments, never by the payment owner.
    let tip_sql = format!(
        "SELECT op.id, op.order_id,
                COALESCE(NULLIF(TRIM(o.display_order_number), ''), o.order_number),
                COALESCE(
                    op.tip_amount_cents,
                    CAST(ROUND(op.tip_amount * 100) AS INTEGER),
                    0
                ),
                op.tip_recipient_role, op.created_at, o.plugin, o.ghost_metadata, o.order_number
         FROM order_payments op
         JOIN orders o ON o.id = op.order_id
         WHERE op.tip_recipient_staff_shift_id = ?1
           AND (op.status = 'completed' AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = ''))
           AND COALESCE(o.is_ghost, 0) = 0
           AND o.status NOT IN ('cancelled', 'canceled', 'refunded')
           AND {order_financial_expr} >= ?2
           AND (?3 IS NULL OR {order_financial_expr} <= ?3)
         ORDER BY op.created_at ASC"
    );
    let mut tip_stmt = conn
        .prepare(&tip_sql)
        .map_err(|e| format!("prepare shift tip allocations: {e}"))?;
    let tip_allocations: Vec<Value> = tip_stmt
        .query_map(params![shift_id, check_in_time, shift_end_param], |row| {
            let number: Option<String> = row.get(2)?;
            let box_label = crate::box_slip::checkout_number(
                row.get::<_, Option<String>>(6)?.as_deref(),
                number.as_deref(),
                row.get::<_, Option<String>>(7)?.as_deref(),
                row.get::<_, Option<String>>(8)?.as_deref(),
            );
            let mut detail = serde_json::json!({
                "paymentId": row.get::<_, String>(0)?,
                "orderId": row.get::<_, String>(1)?,
                "orderNumber": box_label.as_ref().or(number.as_ref()),
                "amount": Cents::new(row.get::<_, i64>(3)?).to_f64_dp2(),
                "recipientRole": row.get::<_, Option<String>>(4)?,
                "createdAt": row.get::<_, String>(5)?,
            });
            if let Some(label) = box_label {
                detail["box_order_label"] = Value::String(label);
            }
            Ok(detail)
        })
        .map_err(|e| format!("query shift tip allocations: {e}"))?
        .filter_map(Result::ok)
        .collect();
    let tips_received = tip_allocations
        .iter()
        .map(|entry| entry["amount"].as_f64().unwrap_or(0.0))
        .sum::<f64>();

    // --- 8. Driver data (role-dependent) ---
    let mut driver_deliveries: Vec<Value> = Vec::new();
    let mut transferred_drivers: Vec<Value> = Vec::new();
    let mut transferred_waiters: Vec<Value> = Vec::new();
    let mut waiter_tables: Vec<Value> = Vec::new();
    let mut staff_payments: Vec<Value> = Vec::new();
    let mut cashier_orders: Vec<Value> = Vec::new();
    let mut kept_tips = DriverKeptTips::default();
    let mut driver_tally = DriverDeliveriesTally::default();

    if role_type == "cashier" || role_type == "manager" {
        cashier_orders =
            build_cashier_order_history(&conn, shift_id, &check_in_time, cashier_check_out_time)?;
        driver_deliveries = build_cashier_staff_checkout_rows(
            &conn,
            shift_id,
            &branch_id,
            &terminal_id,
            &check_in_time,
            cashier_check_out_time,
        )?;
        transferred_drivers =
            build_inherited_cash_staff_rows(&conn, shift_id, &check_in_time, "driver")?;
        transferred_waiters =
            build_inherited_cash_staff_rows(&conn, shift_id, &check_in_time, "server")?;
        staff_payments = load_cashier_staff_payments(&conn, shift_id)?;
    } else if role_type == "driver" {
        // Backfill: create missing driver_earnings from orders assigned to this driver
        let driver_staff_id = shift["staff_id"].as_str().unwrap_or("");
        if !driver_staff_id.is_empty()
            && shift["status"].as_str() == Some("active")
            && shift["check_out_time"].is_null()
        {
            // W6: `orders.payment_method` was dropped in v55. Drop the
            // column from the SELECT; the Rust re-derives the method
            // from `order_payments` sums below anyway (cash/card
            // conditional), so the stored column was only a fallback
            // for the no-payment-rows case where it always defaulted to
            // 'cash' on NULL. Keep that default explicitly.
            // W4b-ii: cents-with-real-fallback shim (removed in 4e).
            let mut missing_stmt = conn
                .prepare(
                    "SELECT o.id,
                            COALESCE(o.total_amount_cents, CAST(ROUND(o.total_amount * 100) AS INTEGER), 0),
                            COALESCE(o.delivery_fee_cents, CAST(ROUND(o.delivery_fee * 100) AS INTEGER), 0),
                            COALESCE(o.tip_amount_cents, CAST(ROUND(o.tip_amount * 100) AS INTEGER), 0),
                            o.branch_id
                     FROM orders o
                     WHERE (o.driver_id = ?1 OR o.staff_shift_id = ?2)
                       AND o.order_type = 'delivery'
                       AND COALESCE(o.is_ghost, 0) = 0
                       AND o.created_at >= ?3
                       AND NOT EXISTS (SELECT 1 FROM driver_earnings de WHERE de.order_id = o.id)",
                )
                .map_err(|e| format!("prepare backfill: {e}"))?;
            let now = chrono::Utc::now().to_rfc3339();
            let backfill_rows: Vec<(String, f64, f64, f64, String)> = missing_stmt
                .query_map(params![driver_staff_id, shift_id, check_in_time], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        // W4b-ii: cents → f64-dp2.
                        Cents::new(row.get::<_, i64>(1).unwrap_or(0)).to_f64_dp2(),
                        Cents::new(row.get::<_, i64>(2).unwrap_or(0)).to_f64_dp2(),
                        Cents::new(row.get::<_, i64>(3).unwrap_or(0)).to_f64_dp2(),
                        row.get::<_, String>(4).unwrap_or_default(),
                    ))
                })
                .map_err(|e| format!("backfill query: {e}"))?
                .filter_map(|r| r.ok())
                .collect();

            let mut backfilled = 0;
            for (oid, _total, del_fee, tip, bid) in &backfill_rows {
                // Summary reads must keep working when one earning cannot be queued.
                // A savepoint also works if the caller already owns a transaction.
                if let Err(error) = conn.execute_batch("SAVEPOINT driver_earning_backfill") {
                    tracing::warn!(order_id = %oid, %error, "Could not start driver earning backfill");
                    continue;
                }
                let result = (|| -> Result<usize, String> {
                    let (_, cash, card, _total_paid) =
                        compute_shift_payment_totals_for_order(&conn, oid)?;
                    let payment_method = if cash > 0.0 && card > 0.0 {
                        "mixed".to_string()
                    } else if card > 0.0 {
                        "card".to_string()
                    } else {
                        "cash".to_string()
                    };
                    let shift_unit = recorded_operating_currency(&conn, "staff_shifts", shift_id)?;
                    let order_unit = recorded_operating_currency(&conn, "orders", oid)?;
                    let original_currency = match (&shift_unit, &order_unit) {
                        (Some(shift), Some(order)) if shift == order => Some(shift.clone()),
                        _ => None,
                    };
                    let eid = uuid::Uuid::new_v4().to_string();
                    let delivery_fee_cents = Cents::round_half_even(*del_fee).as_i64();
                    let tip_cents = Cents::round_half_even(*tip).as_i64();
                    let total_earning = *del_fee + *tip;
                    let total_earning_cents = Cents::round_half_even(total_earning).as_i64();
                    let cash_cents = Cents::round_half_even(cash).as_i64();
                    let card_cents = Cents::round_half_even(card).as_i64();
                    let inserted = conn
                        .execute(
                            "INSERT OR IGNORE INTO driver_earnings (
                        id, driver_id, staff_shift_id, order_id, branch_id,
                        delivery_fee, delivery_fee_cents,
                        tip_amount, tip_amount_cents,
                        total_earning, total_earning_cents,
                        payment_method,
                        cash_collected, cash_collected_cents,
                        card_amount, card_amount_cents,
                        cash_to_return, cash_to_return_cents,
                        settled, created_at, updated_at, currency
                    ) VALUES (
                        ?1, ?2, ?3, ?4, ?5,
                        ?6, ?7, ?8, ?9, ?10, ?11,
                        ?12, ?13, ?14, ?15, ?16, ?13, ?14,
                        0, ?17, ?17, ?18
                    )",
                            params![
                                eid,
                                driver_staff_id,
                                shift_id,
                                oid,
                                bid,
                                del_fee,
                                delivery_fee_cents,
                                tip,
                                tip_cents,
                                total_earning,
                                total_earning_cents,
                                payment_method,
                                cash,
                                cash_cents,
                                card,
                                card_cents,
                                now,
                                original_currency
                            ],
                        )
                        .map_err(|e| format!("insert backfilled driver earning: {e}"))?;
                    if inserted > 0 {
                        let payload =
                            order_ownership::build_driver_earning_sync_payload(&conn, &eid)?;
                        order_ownership::enqueue_or_refresh_driver_earning_sync_row(
                            &conn, &eid, &payload,
                        )?;
                    }
                    Ok(inserted)
                })()
                .and_then(|inserted| {
                    conn.execute_batch("RELEASE driver_earning_backfill")
                        .map_err(|e| format!("release driver earning backfill: {e}"))?;
                    Ok(inserted)
                });
                match result {
                    Ok(inserted) => backfilled += inserted,
                    Err(error) => {
                        if let Err(rollback_error) = conn.execute_batch(
                            "ROLLBACK TO driver_earning_backfill; RELEASE driver_earning_backfill",
                        ) {
                            tracing::warn!(order_id = %oid, %rollback_error, "Could not roll back driver earning backfill");
                        }
                        tracing::warn!(order_id = %oid, %error, "Could not backfill and queue driver earning");
                    }
                }
            }
            if backfilled > 0 {
                info!("Backfilled {backfilled} driver_earnings for shift {shift_id}");
            }
        }

        kept_tips = compute_driver_shift_kept_tips_in_window(
            &conn,
            shift_id,
            Some(&check_in_time),
            shift_end_param,
        )?;

        let checkout_deliveries = take_driver_checkout_deliveries(&conn, shift_id, &mut kept_tips)?;
        if checkout_deliveries.is_empty() {
            driver_tally.add_payments_without_deliveries(&conn, shift_id)?;
        } else {
            driver_tally.add_reviewed(&conn, shift_id)?;
        }
        // Whether the customer paid the platform online is read from the
        // order each time, live or closed: it is not part of the frozen
        // amounts, so a slip printed before this mark existed reprints with it.
        for delivery in checkout_deliveries {
            let money = read_delivery_other_money(&conn, &delivery.order_id)?;
            driver_tally.add(&delivery, money);
            driver_deliveries.push(delivery.into_summary(money));
        }
    } else if is_waiter_role(&role_type) {
        waiter_tables = build_waiter_tables(&conn, shift_id)?;
    }

    // --- Build response matching Electron POS shape ---
    let overall = &breakdown["overall"];
    let orders_count = overall["totalCount"].as_i64().unwrap_or(0);
    let sales_amount = overall["totalAmount"].as_f64().unwrap_or(0.0);
    let driver_shift_closed =
        role_type == "driver" && (shift["status"] == "closed" || shift_end_param.is_some());
    let waiter_shift_closed =
        is_waiter_role(&role_type) && (shift["status"] == "closed" || shift_end_param.is_some());
    let mut waiter_tips = if waiter_shift_closed {
        load_frozen_waiter_kept_tips(&conn, shift_id)?
    } else if is_waiter_role(&role_type) {
        read_waiter_kept_tips(&conn, shift_id).ok()
    } else {
        None
    };
    let resolved_tips_received = if role_type == "driver" {
        kept_tips.total
    } else if let Some(tips) = &waiter_tips {
        Cents::new(tips.total_cents).to_f64_dp2()
    } else {
        tips_received
    };
    let amount_to_return = if driver_shift_closed {
        shift["expected_cash_amount"].as_f64()
    } else if role_type == "driver" {
        let opening = shift["opening_cash_amount"].as_f64().unwrap_or(0.0);
        let cash_collected = compute_shift_cash_collected(&conn, shift_id, "driver")?;
        Some(calculate_driver_return(
            opening,
            cash_collected,
            total_expenses,
            resolved_tips_received,
        ))
    } else if waiter_shift_closed {
        waiter_tips
            .as_ref()
            .and_then(|_| shift["expected_cash_amount"].as_f64())
    } else if let Some(tips) = &mut waiter_tips {
        let opening = shift["opening_cash_amount"].as_f64().unwrap_or(0.0);
        let cash = compute_shift_cash_collected(&conn, shift_id, &role_type)?;
        Some(waiter_cash_due(opening, cash, total_expenses, tips))
    } else {
        None
    };

    let mut result = serde_json::json!({
        "currency": shift_summary_currency(&conn, shift_id)?,
        "shift": shift,
        "cashDrawer": cash_drawer,
        "expenses": expense_items,
        "totalExpenses": total_expenses,
        "breakdown": breakdown,
        "canceledOrders": canceled_orders,
        "cashRefunds": cash_refunds,
        "driverDeliveries": driver_deliveries,
        "waiterTables": waiter_tables,
        "staffPayments": staff_payments,
        "tipsReceived": resolved_tips_received,
        "amountToReturn": amount_to_return,
        "tipAllocations": tip_allocations,
        "ordersCount": orders_count,
        "salesAmount": sales_amount,
    });

    if let Some(tips) = waiter_tips {
        result["keptTips"] = json!(tips);
    }

    if role_type == "driver" {
        let opening = result["shift"]["opening_cash_amount"]
            .as_f64()
            .unwrap_or(0.0);
        result["driverCollections"] = json!(driver_tally.settle(
            opening,
            total_expenses,
            kept_tips.total,
            amount_to_return.unwrap_or(0.0),
        ));
    }

    if role_type == "driver" && kept_tips.total > 0.0 {
        result["driverKeptTipLines"] = json!(kept_tips.lines);
        let settled_return = if driver_shift_closed {
            shift["closing_cash_amount"].as_f64()
        } else {
            amount_to_return
        };
        if let Some(payout) =
            settled_return.and_then(|due| driver_drawer_payout(due, kept_tips.total))
        {
            result["driverDrawerPayout"] = json!(payout);
        }
    }

    if !transferred_drivers.is_empty() {
        result["transferredDrivers"] = serde_json::json!(transferred_drivers);
    }

    if !transferred_waiters.is_empty() {
        result["transferredWaiters"] = serde_json::json!(transferred_waiters);
    }

    if role_type == "cashier" || role_type == "manager" {
        result["cashierOrders"] = serde_json::json!(cashier_orders);
        let cash = cashier_cash_totals(&conn, shift_id, &check_in_time, shift_end_param)?;
        result["cashRefunds"] = serde_json::json!(Cents::new(cash.refunds_cents).to_f64_dp2());
        result["cashierCash"] = cash.as_json();
    }

    let net_collections = if cashier_check_out_time.is_some()
        || result["shift"]["status"] == "closed"
    {
        load_frozen_net_collections(&conn, shift_id)?
    } else {
        compute_shift_net_collections(&conn, shift_id, &role_type, &check_in_time, &summary_now)?
    };
    if let Some(collections) = net_collections {
        result["netCollections"] = collections;
    }

    Ok(result)
}

// ---------------------------------------------------------------------------
// Expense management
// ---------------------------------------------------------------------------

/// Record an expense during a shift.
///
/// Inserts into `shift_expenses`, updates the cash drawer session's
/// `total_expenses`, and enqueues for sync.
pub fn record_expense(db: &DbState, payload: &Value) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;

    let shift_id = str_field(payload, "shiftId")
        .or_else(|| str_field(payload, "shift_id"))
        .ok_or("Missing shiftId")?;
    let amount = num_field(payload, "amount").ok_or("Missing amount")?;
    if amount <= 0.0 {
        return Err("Amount must be positive".into());
    }
    let expense_type = str_field(payload, "expenseType")
        .or_else(|| str_field(payload, "expense_type"))
        .unwrap_or_else(|| "other".to_string());
    let description = str_field(payload, "description").ok_or("Missing description")?;
    let receipt_number =
        str_field(payload, "receiptNumber").or_else(|| str_field(payload, "receipt_number"));

    // Verify shift exists and is active
    let (staff_id, branch_id): (String, String) = conn
        .query_row(
            "SELECT staff_id, branch_id FROM staff_shifts WHERE id = ?1 AND status = 'active'",
            params![shift_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| format!("No active shift found with id {shift_id}"))?;

    let currency = require_shift_operating_currency(&conn, &shift_id)?;
    let expense_id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();

    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| format!("begin transaction: {e}"))?;

    let result = record_expense_in_connection(
        &conn,
        ExpenseRecord {
            expense_id: &expense_id,
            shift_id: &shift_id,
            staff_id: &staff_id,
            branch_id: &branch_id,
            currency: &currency,
            expense_type: &expense_type,
            amount,
            description: &description,
            receipt_number: receipt_number.as_deref(),
        },
        &now,
    );

    match result {
        Ok(()) => {
            conn.execute_batch("COMMIT")
                .map_err(|e| format!("commit: {e}"))?;
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(e);
        }
    }

    info!(expense_id = %expense_id, shift_id = %shift_id, amount = %amount, "Expense recorded");

    Ok(serde_json::json!({
        "success": true,
        "expenseId": expense_id,
        "message": format!("Expense of {:.2} recorded", amount),
    }))
}

pub(crate) struct ExpenseRecord<'a> {
    pub expense_id: &'a str,
    pub shift_id: &'a str,
    pub staff_id: &'a str,
    pub branch_id: &'a str,
    pub currency: &'a str,
    pub expense_type: &'a str,
    pub amount: f64,
    pub description: &'a str,
    pub receipt_number: Option<&'a str>,
}

pub(crate) fn record_expense_in_connection(
    conn: &Connection,
    expense: ExpenseRecord<'_>,
    now: &str,
) -> Result<(), String> {
    let ExpenseRecord {
        expense_id,
        shift_id,
        staff_id,
        branch_id,
        currency,
        expense_type,
        amount,
        description,
        receipt_number,
    } = expense;
    // W4c dual-write: shift_expenses.amount and cash_drawer_sessions.total_expenses.
    let amount_cents = Cents::round_half_even(amount).as_i64();
    conn.execute(
        "INSERT INTO shift_expenses (
            id, staff_shift_id, staff_id, branch_id, expense_type,
            amount, amount_cents, description, receipt_number, status, sync_status,
            created_at, updated_at, currency
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'pending', 'pending', ?10, ?10, ?11)",
        params![
            expense_id,
            shift_id,
            staff_id,
            branch_id,
            expense_type,
            amount,
            amount_cents,
            description,
            receipt_number,
            now,
            currency,
        ],
    )
    .map_err(|e| format!("insert expense: {e}"))?;

    // Update cash drawer total_expenses (if cashier/manager).
    conn.execute(
        "UPDATE cash_drawer_sessions SET
            total_expenses = COALESCE(total_expenses, 0) + ?1,
            total_expenses_cents = COALESCE(total_expenses_cents, 0) + ?2,
            updated_at = ?3
         WHERE staff_shift_id = ?4",
        params![amount, amount_cents, now, shift_id],
    )
    .map_err(|e| format!("update drawer expenses: {e}"))?;

    // Wave 5 Session 6: enqueue via canonical parity queue. Idempotency
    // key now flows from `shift_expenses.idempotency_key` (populated by
    // v47/v49) inside `prepare_financial_request`, so the producer no
    // longer stamps a volatile UUID per-enqueue (C17).
    let sync_payload = serde_json::json!({
        "currency": currency,
        "expenseId": expense_id,
        "shiftId": shift_id,
        "staffId": staff_id,
        "branchId": branch_id,
        "expenseType": expense_type,
        "amount": amount,
        "description": description,
        "receiptNumber": receipt_number,
        "status": "pending",
        "createdAt": now,
        "updatedAt": now,
    });

    sync_queue::enqueue_payload_item(
        conn,
        "shift_expenses",
        expense_id,
        "INSERT",
        &sync_payload,
        Some(1),
        Some("financial"),
        Some("manual"),
        Some(1),
    )
    .map_err(|e| format!("enqueue expense sync: {e}"))?;

    Ok(())
}

/// Get all expenses for a shift.
pub fn get_expenses(db: &DbState, shift_id: &str) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;

    let mut stmt = conn
        .prepare(
            // W4b-ii: cents-with-real-fallback shim (removed in 4e).
            "SELECT id, staff_shift_id, staff_id, branch_id, expense_type,
                    COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER), 0),
                    description, receipt_number, status,
                    approved_by, approved_at, rejection_reason,
                    created_at, updated_at, currency
             FROM shift_expenses
             WHERE staff_shift_id = ?1
             ORDER BY created_at DESC",
        )
        .map_err(|e| e.to_string())?;

    let rows = stmt
        .query_map(params![shift_id], |row| {
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "shift_id": row.get::<_, String>(1)?,
                "staff_id": row.get::<_, String>(2)?,
                "branch_id": row.get::<_, String>(3)?,
                "expense_type": row.get::<_, String>(4)?,
                "amount": Cents::new(row.get::<_, i64>(5)?).to_f64_dp2(),
                "description": row.get::<_, String>(6)?,
                "receipt_number": row.get::<_, Option<String>>(7)?,
                "status": row.get::<_, String>(8)?,
                "approved_by": row.get::<_, Option<String>>(9)?,
                "approved_at": row.get::<_, Option<String>>(10)?,
                "rejection_reason": row.get::<_, Option<String>>(11)?,
                "created_at": row.get::<_, String>(12)?,
                "updated_at": row.get::<_, String>(13)?,
                "currency": row.get::<_, Option<String>>(14)?,
            }))
        })
        .map_err(|e| e.to_string())?;

    let mut expenses = Vec::new();
    for row in rows {
        match row {
            Ok(expense) => expenses.push(expense),
            Err(e) => warn!("skipping malformed expense row: {e}"),
        }
    }

    Ok(serde_json::json!(expenses))
}

/// Delete a previously recorded shift expense.
///
/// Removes the local row, recomputes the owning drawer's expense total, and
/// enqueues a canonical delete sync row after clearing any unfinished queue
/// rows for the same expense so the stale local insert cannot be replayed.
pub fn delete_expense(db: &DbState, payload: &Value) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;

    let expense_id = str_field(payload, "expenseId")
        .or_else(|| str_field(payload, "expense_id"))
        .or_else(|| str_field(payload, "id"))
        .ok_or("Missing expenseId")?;
    let shift_id = str_field(payload, "shiftId")
        .or_else(|| str_field(payload, "shift_id"))
        .or_else(|| str_field(payload, "staffShiftId"))
        .or_else(|| str_field(payload, "staff_shift_id"))
        .ok_or("Missing shiftId")?;

    // W4b-ii: cents-with-real-fallback shim (removed in 4e).
    let expense_row: Option<(String, String, f64)> = conn
        .query_row(
            "SELECT staff_shift_id, branch_id,
                    COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER), 0)
             FROM shift_expenses
             WHERE id = ?1",
            params![expense_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    Cents::new(row.get::<_, i64>(2)?).to_f64_dp2(),
                ))
            },
        )
        .optional()
        .map_err(|e| format!("load expense: {e}"))?;

    let Some((stored_shift_id, branch_id, amount)) = expense_row else {
        return Err("Expense not found".into());
    };

    if stored_shift_id != shift_id {
        return Err(format!("Expense does not belong to shift {shift_id}"));
    }

    let now = Utc::now().to_rfc3339();

    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| format!("begin transaction: {e}"))?;

    let result = (|| -> Result<(), String> {
        conn.execute(
            "DELETE FROM shift_expenses WHERE id = ?1",
            params![expense_id],
        )
        .map_err(|e| format!("delete expense: {e}"))?;

        let remaining_total = compute_shift_expenses_total(&conn, &stored_shift_id);
        // W4c dual-write: recompute_drawer_expenses → cents sibling.
        let remaining_total_cents = Cents::round_half_even(remaining_total).as_i64();
        conn.execute(
            "UPDATE cash_drawer_sessions SET
                total_expenses = ?1,
                total_expenses_cents = ?2,
                updated_at = ?3
             WHERE staff_shift_id = ?4",
            params![remaining_total, remaining_total_cents, now, stored_shift_id],
        )
        .map_err(|e| format!("recompute drawer expenses: {e}"))?;

        // Clear lingering legacy-queue rows for this expense. Session 7 will
        // seal/drop the legacy table once all deployed terminals have drained
        // their backlog; until then, transitional producers must continue to
        // invalidate pre-migration rows so the DELETE is authoritative.
        conn.execute(
            "DELETE FROM sync_queue
             WHERE entity_type = 'shift_expense'
               AND entity_id = ?1
               AND status NOT IN ('synced', 'applied')",
            params![expense_id],
        )
        .map_err(|e| format!("clear unfinished legacy expense queue rows: {e}"))?;

        // Clear lingering parity-queue rows so the pending INSERT is superseded.
        sync_queue::clear_unsynced_items(&conn, "shift_expenses", &expense_id)
            .map_err(|e| format!("clear unfinished parity expense queue rows: {e}"))?;

        let sync_payload = serde_json::json!({
            "expenseId": expense_id,
            "shiftId": stored_shift_id,
            "staffShiftId": stored_shift_id,
            "branchId": branch_id,
            "amount": amount,
            "deletedAt": now,
        });

        sync_queue::enqueue_payload_item(
            &conn,
            "shift_expenses",
            &expense_id,
            "DELETE",
            &sync_payload,
            Some(1),
            Some("financial"),
            Some("manual"),
            Some(1),
        )
        .map_err(|e| format!("enqueue expense delete sync: {e}"))?;

        Ok(())
    })();

    match result {
        Ok(()) => {
            conn.execute_batch("COMMIT")
                .map_err(|e| format!("commit: {e}"))?;
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(e);
        }
    }

    info!(
        expense_id = %expense_id,
        shift_id = %stored_shift_id,
        amount = %amount,
        "Expense deleted"
    );

    Ok(serde_json::json!({
        "success": true,
        "expenseId": expense_id,
        "shiftId": stored_shift_id,
    }))
}

// ---------------------------------------------------------------------------
// Staff payment management
// ---------------------------------------------------------------------------

pub(crate) fn ensure_staff_payments_table(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS staff_payments (
            id TEXT PRIMARY KEY,
            cashier_shift_id TEXT NOT NULL,
            paid_to_staff_id TEXT NOT NULL,
            amount REAL NOT NULL,
            payment_type TEXT NOT NULL DEFAULT 'wage',
            notes TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL DEFAULT (datetime('now'))
        );
        CREATE INDEX IF NOT EXISTS idx_staff_payments_cashier_shift_id
            ON staff_payments(cashier_shift_id);
        CREATE INDEX IF NOT EXISTS idx_staff_payments_paid_to_staff_id
            ON staff_payments(paid_to_staff_id);
        CREATE INDEX IF NOT EXISTS idx_staff_payments_created_at
            ON staff_payments(created_at);
        ",
    )
    .map_err(|e| format!("ensure staff_payments table: {e}"))?;

    let has_updated_at: bool = conn
        .query_row(
            "SELECT EXISTS(
                SELECT 1
                FROM pragma_table_info('staff_payments')
                WHERE name = 'updated_at'
            )",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);

    if !has_updated_at {
        conn.execute(
            "ALTER TABLE staff_payments
             ADD COLUMN updated_at TEXT",
            [],
        )
        .map_err(|e| format!("add staff_payments.updated_at: {e}"))?;
    }

    conn.execute(
        "UPDATE staff_payments
         SET updated_at = COALESCE(NULLIF(trim(updated_at), ''), created_at)
         WHERE updated_at IS NULL OR trim(updated_at) = ''",
        [],
    )
    .map_err(|e| format!("backfill staff_payments.updated_at: {e}"))?;

    Ok(())
}

fn compute_staff_payments_total(conn: &Connection, cashier_shift_id: &str) -> Result<f64, String> {
    // A read: the table exists since v96. Support runs this under a write guard that refuses
    // `CREATE TABLE IF NOT EXISTS` even when there is nothing to create.
    if !crate::payment_review::table_exists(conn, "staff_payments")? {
        ensure_staff_payments_table(conn)?;
    }
    conn.query_row(
        "SELECT COALESCE(SUM(amount), 0)
         FROM staff_payments
         WHERE cashier_shift_id = ?1",
        params![cashier_shift_id],
        |row| row.get(0),
    )
    .map_err(|e| format!("compute staff payment total: {e}"))
}

/// Clear unfinished sync rows for an entity across BOTH queues. Session 7
/// will seal/drop the legacy `sync_queue` once deployed terminals drain;
/// until then, helpers that supersede a pending mutation must invalidate
/// rows on both tables so the new canonical row is authoritative.
///
/// `legacy_entity_type` is the `sync_queue.entity_type` value (e.g. `"shift"`,
/// `"staff_payment"`). `parity_table_name` is the matching `parity_sync_queue.table_name`
/// value (e.g. `"staff_shifts"`, `"staff_payments"`).
fn clear_unfinished_sync_queue_rows(
    conn: &Connection,
    legacy_entity_type: &str,
    parity_table_name: &str,
    entity_id: &str,
) -> Result<(), String> {
    clear_unfinished_legacy_rows(conn, legacy_entity_type, entity_id)?;
    sync_queue::clear_unsynced_items(conn, parity_table_name, entity_id)
        .map_err(|e| format!("clear unfinished {parity_table_name} parity queue rows: {e}"))?;
    Ok(())
}

fn clear_unfinished_legacy_rows(
    conn: &Connection,
    legacy_entity_type: &str,
    entity_id: &str,
) -> Result<(), String> {
    if legacy_entity_type == "shift" {
        refuse_gift_bound_shift_rewrite(conn, entity_id)?;
    }
    conn.execute(
        "DELETE FROM sync_queue
         WHERE entity_type = ?1
           AND entity_id = ?2
           AND status NOT IN ('synced', 'applied')",
        params![legacy_entity_type, entity_id],
    )
    .map_err(|e| format!("clear unfinished {legacy_entity_type} legacy queue rows: {e}"))?;
    Ok(())
}

fn recompute_active_cashier_staff_payment_total(
    conn: &Connection,
    cashier_shift_id: &str,
    written_at: &str,
) -> Result<f64, String> {
    let total_staff_payments = compute_staff_payments_total(conn, cashier_shift_id)?;
    // W4c dual-write: recompute_active_drawer_staff_payments → cents sibling.
    let total_staff_payments_cents = Cents::round_half_even(total_staff_payments).as_i64();
    let updated = conn
        .execute(
            "UPDATE cash_drawer_sessions
             SET total_staff_payments = ?1,
                 total_staff_payments_cents = ?2,
                 updated_at = ?3
             WHERE staff_shift_id = ?4",
            params![
                total_staff_payments,
                total_staff_payments_cents,
                written_at,
                cashier_shift_id
            ],
        )
        .map_err(|e| format!("recompute active drawer staff payments: {e}"))?;

    if updated == 0 {
        return Err(format!(
            "No cash drawer session found for cashier shift {cashier_shift_id}"
        ));
    }

    Ok(total_staff_payments)
}

// The receipt transition and this local entry commit together. A refusal can
// also come after a receipt was counted during the original shift.
pub(crate) fn refresh_reviewed_collection(
    conn: &Connection,
    payment_id: &str,
    at: &str,
) -> Result<(), String> {
    let row = conn.query_row(
        "SELECT s.id,s.branch_id,s.check_out_time,s.status,p.status,p.method,p.amount_cents,
                COALESCE(p.tip_amount_cents,CAST(ROUND(p.tip_amount*100) AS INTEGER),0),
                EXISTS(SELECT 1 FROM cash_drawer_sessions d WHERE d.staff_shift_id=s.id AND d.closed_at IS NOT NULL)
         FROM order_payments p JOIN staff_shifts s ON s.id=p.staff_shift_id
         JOIN orders o ON o.id=p.order_id AND o.branch_id=s.branch_id WHERE p.id=?1",
        [payment_id],
        |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,Option<String>>(2)?,
            r.get::<_,String>(3)?,r.get::<_,String>(4)?,r.get::<_,String>(5)?,
            r.get::<_,i64>(6)?,r.get::<_,i64>(7)?,r.get::<_,bool>(8)?)),
    ).optional().map_err(|e|e.to_string())?;
    let Some((shift, branch, end, status, receipt, method, cents, tips, drawer)) = row else {
        return Ok(());
    };
    let refused = receipt == crate::payment_review::DUPLICATE_REVIEW_PAYMENT_STATUS;
    if status != "closed" {
        if refused {
            crate::payments::record_drawer_collection(
                conn,
                &shift,
                None,
                &method,
                Cents::new(-cents).to_f64_dp2(),
                -cents,
                at,
            )?;
        }
        return Ok(());
    }
    let Some(end) = end else { return Ok(()) };
    if crate::business_day::issued_z_cutoff(conn, &branch)
        .or_else(|| crate::business_day::last_z_anchor_utc(conn))
        .is_some_and(|cutoff| crate::business_day::instant_at_or_after(&cutoff, &end))
    {
        return Ok(());
    }

    let direction: i64 = if refused { -1 } else { 1 };
    let entry = json!({"tender":method,"amount":cents*direction,"tips":tips*direction,"direction":direction});
    let inserted = conn
        .execute(
            "INSERT INTO local_settings(setting_category,setting_key,setting_value,updated_at)
         VALUES('shift_review_collection',?1,?2,?3)
         ON CONFLICT(setting_category,setting_key) DO NOTHING",
            params![
                format!("{shift}:{payment_id}:{direction}"),
                entry.to_string(),
                at
            ],
        )
        .map_err(|e| e.to_string())?;
    if inserted == 1 && drawer {
        // The review itself belongs only to the slip. Later changes start here.
        let ledger = ReviewedShiftLedger::read(conn, &shift)?;
        ledger.save(conn, &shift)?;
        if method == "cash" {
            refresh_drawer_after_receipt(conn, &shift, at)?;
        }
    }
    Ok(())
}

/// Run in the receipt transaction so a closed Z leaves the receipt pending.
pub(crate) fn refresh_drawer_after_receipt(
    conn: &Connection,
    shift: &str,
    at: &str,
) -> Result<(), String> {
    let closed: Option<(String,String)> = conn
        .query_row(
            "SELECT check_out_time,COALESCE(branch_id,'') FROM staff_shifts WHERE id=?1 AND status='closed'
         AND role_type IN ('cashier','manager')",
            [shift],
            |row| Ok((row.get(0)?,row.get(1)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    if let Some((end, branch)) = closed {
        if crate::business_day::issued_z_cutoff(conn, &branch)
            .or_else(|| crate::business_day::last_z_anchor_utc(conn))
            .is_some_and(|cutoff| crate::business_day::instant_at_or_after(&cutoff, &end))
        {
            return Err("PAID_EDIT_DRAWER_UNAVAILABLE".into());
        }
        if let Some(key) = gift_opening_key_for_shift(conn, shift)? {
            let original = crate::gift_financial_closing::load_original_for_opening(conn, &key)?
                .ok_or(GIFT_BOUND_SHIFT_REWRITE_REFUSED)?;
            let start: String = conn
                .query_row(
                    "SELECT check_in_time FROM staff_shifts WHERE id=?1",
                    [shift],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())?;
            let cash = cashier_cash_totals(conn, shift, &start, Some(&end))?;
            let (_, posted) = crate::gift_financial_closing::repair_component(conn, shift)?;
            let sales = cash.collections_cents - cash.repair_cash_cents + posted;
            conn.execute("UPDATE cash_drawer_sessions SET total_cash_sales_cents=?1,total_cash_sales=?1/100.0,
                total_refunds_cents=?2,total_refunds=?2/100.0 WHERE id=?3 AND staff_shift_id=?4",
                params![sales,cash.refunds_cents,original.drawer_id,shift]).map_err(|e|e.to_string())?;
            let revision = drawer_revision(conn, shift, at, &end)?;
            let body = crate::gift_financial_closing::correction_body(conn, &original, &revision)?;
            let expected = body["expected_cash_cents"]
                .as_i64()
                .ok_or(GIFT_BOUND_SHIFT_REWRITE_REFUSED)?;
            let variance = original.counted_cents - expected;
            conn.execute(
                "UPDATE cash_drawer_sessions SET expected_amount_cents=?1,expected_amount=?1/100.0,
                variance_amount_cents=?2,variance_amount=?2/100.0,updated_at=?3 WHERE id=?4",
                params![expected, variance, at, original.drawer_id],
            )
            .map_err(|e| e.to_string())?;
            conn.execute("UPDATE staff_shifts SET expected_cash_amount_cents=?1,expected_cash_amount=?1/100.0,
                cash_variance_cents=?2,cash_variance=?2/100.0,updated_at=?3,sync_status='pending' WHERE id=?4",
                params![expected,variance,at,shift]).map_err(|e|e.to_string())?;
            refresh_after_review(conn, shift, true)?;
            return sync_queue::queue_gift_close_correction(conn, &original, &body);
        }
        recompute_closed_cashier_shift_financial_snapshot(conn, shift, at)?;
        replace_unfinished_shift_sync_rows_with_current_snapshot(conn, shift, at)?;
    }
    Ok(())
}

pub(crate) fn recompute_closed_cashier_shift_financial_snapshot(
    conn: &Connection,
    shift_id: &str,
    written_at: &str,
) -> Result<(f64, f64), String> {
    refuse_gift_bound_shift_rewrite(conn, shift_id)?;
    let (
        role_type,
        opening_cash,
        _calc_version,
        check_in_time,
        check_out_time,
        closing_cash_amount,
    ): (String, f64, i64, String, String, f64) = conn
        .query_row(
            // W4b-ii: cents-with-real-fallback shim (removed in 4e).
            "SELECT role_type,
                    COALESCE(opening_cash_amount_cents, CAST(ROUND(opening_cash_amount * 100) AS INTEGER), 0),
                    calculation_version,
                    check_in_time, check_out_time,
                    COALESCE(closing_cash_amount_cents, CAST(ROUND(closing_cash_amount * 100) AS INTEGER), 0)
             FROM staff_shifts
             WHERE id = ?1
               AND status = 'closed'",
            params![shift_id],
            |row| {
                Ok((
                    row.get(0)?,
                    Cents::new(row.get::<_, i64>(1)?).to_f64_dp2(),
                    row.get(2)?,
                    row.get(3)?,
                    row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                    Cents::new(row.get::<_, i64>(5)?).to_f64_dp2(),
                ))
            },
        )
        .map_err(|e| format!("load closed shift context: {e}"))?;

    if role_type != "cashier" && role_type != "manager" {
        return Err(format!(
            "Staff payments can only be corrected on cashier or manager shifts ({shift_id})"
        ));
    }

    if check_out_time.trim().is_empty() {
        return Err(format!("Closed shift {shift_id} is missing check_out_time"));
    }

    let cashier_cash = cashier_cash_totals(conn, shift_id, &check_in_time, Some(&check_out_time))?;
    let reconciled_cash_sales = Cents::new(cashier_cash.collections_cents).to_f64_dp2();
    let reconciled_refunds = Cents::new(cashier_cash.refunds_cents).to_f64_dp2();
    let reconciled_expenses: f64 = conn
        .query_row(
            "SELECT COALESCE(SUM(COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER))), 0)
             FROM shift_expenses
             WHERE staff_shift_id = ?1
               AND (expense_type IS NULL OR expense_type != 'staff_payment')",
            params![shift_id],
            |row| row.get::<_, i64>(0).map(|c| Cents::new(c).to_f64_dp2()),
        )
        .unwrap_or(0.0);

    let reconciled_staff_payments = compute_staff_payments_total(conn, shift_id)?;

    // W4c dual-write: reconciled drawer totals mirror onto cents siblings.
    let reconciled_cash_sales_cents = Cents::round_half_even(reconciled_cash_sales).as_i64();
    let reconciled_refunds_cents = Cents::round_half_even(reconciled_refunds).as_i64();
    let reconciled_expenses_cents = Cents::round_half_even(reconciled_expenses).as_i64();
    let reconciled_staff_payments_cents =
        Cents::round_half_even(reconciled_staff_payments).as_i64();
    // W4b-ii: cents-with-real-fallback shim (removed in 4e).
    let (cash_drops, driver_cash_given, driver_cash_returned): (f64, f64, f64) = conn
        .query_row(
            "SELECT COALESCE(cash_drops_cents, CAST(ROUND(cash_drops * 100) AS INTEGER), 0),
                    COALESCE(driver_cash_given_cents, CAST(ROUND(driver_cash_given * 100) AS INTEGER), 0),
                    COALESCE(driver_cash_returned_cents, CAST(ROUND(driver_cash_returned * 100) AS INTEGER), 0)
             FROM cash_drawer_sessions
             WHERE staff_shift_id = ?1",
            params![shift_id],
            |row| {
                Ok((
                    Cents::new(row.get::<_, i64>(0)?).to_f64_dp2(),
                    Cents::new(row.get::<_, i64>(1)?).to_f64_dp2(),
                    Cents::new(row.get::<_, i64>(2)?).to_f64_dp2(),
                ))
            },
        )
        .map_err(|e| format!("load closed drawer cash movement totals: {e}"))?;

    // calc_version currently has no behavioural difference for staff-payment
    // deduction; both V1 and V2 use `reconciled_staff_payments` directly.
    // Keeping the binding makes the intent explicit if a future calc_version
    // wants to diverge.
    let deducted_staff_payments = reconciled_staff_payments;

    let expected = (Cents::round_half_even(opening_cash)
        + Cents::round_half_even(reconciled_cash_sales)
        - Cents::round_half_even(reconciled_refunds)
        - Cents::round_half_even(reconciled_expenses)
        - Cents::round_half_even(deducted_staff_payments)
        - Cents::round_half_even(cash_drops)
        - Cents::round_half_even(driver_cash_given)
        + Cents::round_half_even(driver_cash_returned))
    .to_f64_dp2();
    let variance = (Cents::round_half_even(closing_cash_amount) - Cents::round_half_even(expected))
        .to_f64_dp2();

    // W4c dual-write: corrected expected/variance and shift snapshot mirror.
    let expected_cents_corrected = Cents::round_half_even(expected).as_i64();
    let variance_cents_corrected = Cents::round_half_even(variance).as_i64();
    let drawer_updated = conn
        .execute(
            "UPDATE cash_drawer_sessions SET
                total_cash_sales = ?1, total_cash_sales_cents = ?2,
                total_refunds = ?3, total_refunds_cents = ?4,
                total_expenses = ?5, total_expenses_cents = ?6,
                total_staff_payments = ?7, total_staff_payments_cents = ?8,
                expected_amount = ?9, expected_amount_cents = ?10,
                variance_amount = ?11, variance_amount_cents = ?12,
                updated_at = ?13
             WHERE staff_shift_id = ?14",
            params![
                reconciled_cash_sales,
                reconciled_cash_sales_cents,
                reconciled_refunds,
                reconciled_refunds_cents,
                reconciled_expenses,
                reconciled_expenses_cents,
                reconciled_staff_payments,
                reconciled_staff_payments_cents,
                expected,
                expected_cents_corrected,
                variance,
                variance_cents_corrected,
                written_at,
                shift_id,
            ],
        )
        .map_err(|e| format!("update corrected closed drawer snapshot: {e}"))?;
    if drawer_updated == 0 {
        return Err(format!(
            "No cash drawer session found for closed cashier shift {shift_id}"
        ));
    }

    if refresh_after_review(conn, shift_id, false)? {
        conn.execute("UPDATE staff_shifts SET expected_cash_amount=?1,expected_cash_amount_cents=?2,
            cash_variance=?3,cash_variance_cents=?4,sync_status='pending',updated_at=?5 WHERE id=?6",
            params![expected,expected_cents_corrected,variance,variance_cents_corrected,written_at,shift_id])
            .map_err(|e|e.to_string())?;
        return Ok((expected, variance));
    }

    let (
        reconciled_order_count,
        reported_cash_sales,
        reconciled_card_sales,
        reconciled_total_sales,
    ) = compute_shift_close_totals(
        conn,
        shift_id,
        &role_type,
        check_in_time.as_str(),
        check_out_time.as_str(),
    )?;

    let (repair_orders,repair_sales,repair_cash,repair_card):(i64,f64,f64,f64)=conn.query_row(
        "SELECT COALESCE(repair_orders_count,0),COALESCE(repair_tender_sales,0),
                COALESCE(repair_cash_sales,0),COALESCE(repair_card_sales,0) FROM staff_shifts WHERE id=?1",
        [shift_id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))
    ).map_err(|e|e.to_string())?;
    let reconciled_order_count = reconciled_order_count + repair_orders;
    let reported_cash_sales = reported_cash_sales + repair_cash;
    let reconciled_card_sales = reconciled_card_sales + repair_card;
    let reconciled_total_sales = reconciled_total_sales + repair_sales;
    let reconciled_card_sales_cents = Cents::round_half_even(reconciled_card_sales).as_i64();
    let reconciled_total_sales_cents = Cents::round_half_even(reconciled_total_sales).as_i64();
    conn.execute(
        "UPDATE cash_drawer_sessions SET total_card_sales = ?1, total_card_sales_cents = ?2
         WHERE staff_shift_id = ?3",
        params![reconciled_card_sales, reconciled_card_sales_cents, shift_id],
    )
    .map_err(|e| format!("recompute closed drawer card sales: {e}"))?;

    conn.execute(
        "UPDATE staff_shifts SET
            expected_cash_amount = ?1, expected_cash_amount_cents = ?2,
            cash_variance = ?3, cash_variance_cents = ?4,
            total_orders_count = ?5,
            total_sales_amount = ?6, total_sales_amount_cents = ?7,
            total_cash_sales = ?8, total_cash_sales_cents = ?9,
            total_card_sales = ?10, total_card_sales_cents = ?11,
            sync_status = 'pending',
            updated_at = ?12
         WHERE id = ?13",
        params![
            expected,
            expected_cents_corrected,
            variance,
            variance_cents_corrected,
            reconciled_order_count,
            reconciled_total_sales,
            reconciled_total_sales_cents,
            reported_cash_sales,
            Cents::round_half_even(reported_cash_sales).as_i64(),
            reconciled_card_sales,
            reconciled_card_sales_cents,
            written_at,
            shift_id,
        ],
    )
    .map_err(|e| format!("update corrected closed shift snapshot: {e}"))?;

    if let Some(collections) =
        compute_shift_net_collections(conn, shift_id, &role_type, &check_in_time, &check_out_time)?
    {
        crate::db::set_setting(
            conn,
            "shift_net_collections_v1",
            shift_id,
            &collections.to_string(),
        )?;
    }
    Ok((expected, variance))
}

fn build_shift_update_sync_payload_from_db(
    conn: &Connection,
    shift_id: &str,
) -> Result<String, String> {
    let (
        staff_id,
        staff_name,
        branch_id,
        terminal_id,
        role_type,
        opening_cash,
        check_in_time,
        check_out_time,
        report_date,
        period_start_at,
        calculation_version,
        total_orders_count,
        total_sales_amount,
        total_cash_sales,
        total_card_sales,
        closing_cash_amount,
        expected_cash_amount,
        cash_variance,
        payment_amount,
        closed_by,
    ): (
        String,
        Option<String>,
        String,
        String,
        String,
        f64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        i64,
        f64,
        f64,
        f64,
        Option<f64>,
        Option<f64>,
        Option<f64>,
        Option<f64>,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT staff_id, staff_name, branch_id, terminal_id, role_type,
                    opening_cash_amount, check_in_time, check_out_time,
                    report_date, period_start_at, calculation_version,
                    total_orders_count, total_sales_amount, total_cash_sales,
                    total_card_sales, closing_cash_amount, expected_cash_amount,
                    cash_variance, payment_amount, closed_by
             FROM staff_shifts
             WHERE id = ?1",
            params![shift_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                    row.get(10)?,
                    row.get(11)?,
                    row.get(12)?,
                    row.get(13)?,
                    row.get(14)?,
                    row.get(15)?,
                    row.get(16)?,
                    row.get(17)?,
                    row.get(18)?,
                    row.get(19)?,
                ))
            },
        )
        .map_err(|e| format!("load shift sync payload source: {e}"))?;

    let fallback_at = check_out_time.as_deref().unwrap_or(&check_in_time);
    let shift_business_day = resolve_shift_business_day_context(
        conn,
        &branch_id,
        fallback_at,
        report_date.as_deref(),
        period_start_at.as_deref(),
    );

    // W4d-i: emit BOTH legacy float and integer cents keys for the 8
    // monetary shift-update fields. Admin-dashboard still reads the
    // float keys; cents are forward-compat.
    let mut payload = serde_json::json!({
        "shiftId": shift_id,
        "staffId": staff_id,
        "staffName": staff_name,
        "branchId": branch_id,
        "terminalId": terminal_id,
        "roleType": role_type,
        "openingCash": opening_cash,
        "opening_cash_cents": Cents::round_half_even(opening_cash).as_i64(),
        "checkInTime": check_in_time,
        "checkOutTime": check_out_time,
        "reportDate": shift_business_day.report_date,
        "periodStartAt": shift_business_day.period_start_at,
        "calculationVersion": calculation_version,
        "totalOrdersCount": total_orders_count,
        "totalSalesAmount": total_sales_amount,
        "total_sales_amount_cents": Cents::round_half_even(total_sales_amount).as_i64(),
        "totalCashSales": total_cash_sales,
        "total_cash_sales_cents": Cents::round_half_even(total_cash_sales).as_i64(),
        "totalCardSales": total_card_sales,
        "total_card_sales_cents": Cents::round_half_even(total_card_sales).as_i64(),
        "closingCash": closing_cash_amount,
        "closing_cash_cents": closing_cash_amount.map(|v| Cents::round_half_even(v).as_i64()),
        "expectedCash": expected_cash_amount,
        "expected_cash_cents": expected_cash_amount.map(|v| Cents::round_half_even(v).as_i64()),
        "variance": cash_variance,
        "cash_variance_cents": cash_variance.map(|v| Cents::round_half_even(v).as_i64()),
        "closedBy": closed_by,
        "paymentAmount": payment_amount,
        "payment_amount_cents": payment_amount.map(|v| Cents::round_half_even(v).as_i64()),
    });

    if let Some(drawer_snapshot) = load_cash_drawer_snapshot_for_shift(conn, shift_id)? {
        payload["cashDrawer"] = drawer_snapshot;
    }

    append_recorded_operating_currency(conn, "staff_shifts", shift_id, &mut payload)?;
    if let Some(collections) = stored_net_collections(conn, shift_id)? {
        payload["netCollections"] = collections;
    }
    add_support_opening_to_shift_payload(conn, shift_id, &mut payload)?;
    if check_out_time.is_some() {
        let tips = if is_waiter_role(&role_type) {
            load_frozen_waiter_kept_tips(conn, shift_id)
                .ok()
                .flatten()
                .filter(|tips| tips.total_cents > 0)
                .and_then(|tips| tips.wire_value())
        } else if role_type == "driver" {
            crate::db::get_setting(conn, "shift_driver_kept_tips_wire", shift_id)
                .and_then(|raw| serde_json::from_str(&raw).ok())
        } else {
            None
        };
        if let Some(tips) = tips {
            payload["keptTips"] = tips;
        }
    }
    Ok(payload.to_string())
}

// PostgreSQL stores microseconds. Two local writes may share a clock tick.
fn drawer_revision(
    conn: &Connection,
    shift: &str,
    at: &str,
    checkout: &str,
) -> Result<String, String> {
    let previous: Option<String> = conn
        .query_row(
            "SELECT json_extract(data,'$.updatedAt') FROM parity_sync_queue
         WHERE table_name='staff_shifts' AND operation='UPDATE' AND record_id=?1
           AND json_type(CASE WHEN json_valid(data) THEN data END,'$.updatedAt')='text'
         ORDER BY rowid DESC LIMIT 1",
            [shift],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let Ok(instant) = chrono::DateTime::parse_from_rfc3339(at) else {
        return Ok(at.to_owned());
    };
    let allocated = crate::db::read_setting_strict(conn, "drawer_revision", shift)?;
    let prior = [Some(checkout), previous.as_deref(), allocated.as_deref()]
        .into_iter()
        .flatten()
        .filter_map(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .max();
    let revision = if let Some(last) =
        prior.filter(|prev| prev.timestamp_micros() >= instant.timestamp_micros())
    {
        (last + chrono::Duration::milliseconds(1))
            .to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
    } else if instant.timestamp_subsec_nanos() % 1000 != 0 {
        instant.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
    } else {
        at.to_owned()
    };
    // The acknowledged queue row disappears, but its revision must survive.
    crate::db::set_setting(conn, "drawer_revision", shift, &revision)?;
    Ok(revision)
}

pub(crate) fn replace_unfinished_shift_sync_rows_with_current_snapshot(
    conn: &Connection,
    shift_id: &str,
    written_at: &str,
) -> Result<(), String> {
    refuse_gift_bound_shift_rewrite(conn, shift_id)?;
    // Wave 5 Session 6: corrected-snapshot shift UPDATE flows through the
    // parity queue. `build_shift_update_sync_payload_from_db` currently
    // returns a String (legacy API), so we parse it back to Value so the
    // parity helper can accept it without double-stringification.
    let sync_payload_str = build_shift_update_sync_payload_from_db(conn, shift_id)?;
    let mut sync_payload: Value = serde_json::from_str(&sync_payload_str)
        .map_err(|e| format!("parse corrected shift snapshot payload: {e}"))?;
    if sync_payload["checkOutTime"].is_string() {
        sync_payload["updatedAt"] = Value::String(written_at.to_owned());
    }
    let drawer_correction = sync_payload["checkOutTime"].is_string()
        && sync_payload["closingCash"].is_number()
        && sync_payload["cashDrawer"].is_object();
    if drawer_correction {
        sync_payload["updatedAt"] = Value::from(drawer_revision(
            conn,
            shift_id,
            written_at,
            sync_payload["checkOutTime"].as_str().unwrap_or_default(),
        )?);
        let version: i64 = conn
            .query_row(
                "SELECT COALESCE(repair_projection_version,0) FROM staff_shifts WHERE id=?1",
                [shift_id],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if version > 0 {
            sync_payload["repair_projection_version"] = Value::from(version);
            sync_payload["repair_cash_sales_cents"] =
                Value::from(repair_drawer_cash_cents(conn, shift_id)?);
        }
    }
    if sync_payload["roleType"]
        .as_str()
        .is_some_and(is_waiter_role)
        && sync_payload["checkOutTime"].is_string()
    {
        preserve_queued_waiter_kept_tips(conn, shift_id, &mut sync_payload)?;
    }
    // Retire stale legacy snapshots, keeping each revision on the parity queue.
    if drawer_correction {
        clear_unfinished_legacy_rows(conn, "shift", shift_id)?;
    } else {
        clear_unfinished_sync_queue_rows(conn, "shift", "staff_shifts", shift_id)?;
    }

    sync_queue::enqueue_payload_item(
        conn,
        "staff_shifts",
        shift_id,
        "UPDATE",
        &sync_payload,
        Some(1),
        Some("shifts"),
        Some("manual"),
        Some(1),
    )
    .map_err(|e| format!("enqueue corrected shift snapshot sync: {e}"))?;

    Ok(())
}

fn preserve_queued_waiter_kept_tips(
    conn: &Connection,
    shift_id: &str,
    payload: &mut Value,
) -> Result<(), String> {
    // A queued close can hold confirmed receipt IDs missing from the settings
    // snapshot. Read them before replacing the unfinished close.
    let not_set_aside = sync_queue::set_aside_exclusion_sql("q");
    let mut stmt = conn
        .prepare(&format!(
            "SELECT q.data FROM parity_sync_queue q
             WHERE q.table_name = 'staff_shifts' AND q.record_id = ?1 AND q.operation = 'UPDATE'
               AND q.status IN ('pending', 'failed', 'conflict') AND {not_set_aside}
             ORDER BY q.created_at DESC, q.id DESC"
        ))
        .map_err(|e| format!("prepare queued waiter snapshots: {e}"))?;
    let rows = stmt
        .query_map([shift_id], |row| row.get::<_, String>(0))
        .map_err(|e| format!("query queued waiter snapshots: {e}"))?;
    let mut line_count = payload["keptTips"]["lines"].as_array().map_or(0, Vec::len);
    for row in rows {
        let raw = row.map_err(|e| format!("read queued waiter snapshot: {e}"))?;
        let Ok(mut queued) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if let Some(tips) = KeptTipSnapshot::read_wire(&queued["keptTips"]) {
            if tips.role_type == KeptTipRole::Waiter && tips.lines.len() > line_count {
                line_count = tips.lines.len();
                payload["keptTips"] = queued["keptTips"].take();
            }
        }
    }
    Ok(())
}

fn build_staff_payment_sync_payload(
    payment_id: &str,
    cashier_shift_id: &str,
    paid_to_staff_id: &str,
    amount: f64,
    payment_type: &str,
    notes: Option<&str>,
    created_at: &str,
    updated_at: &str,
) -> String {
    // W4d-i: emit BOTH `amount` (legacy float) and `amount_cents` (new
    // integer). Admin-dashboard still reads the float key.
    serde_json::json!({
        "id": payment_id,
        "cashierShiftId": cashier_shift_id,
        "paidByCashierShiftId": cashier_shift_id,
        "paidToStaffId": paid_to_staff_id,
        "amount": amount,
        "amount_cents": Cents::round_half_even(amount).as_i64(),
        "paymentType": payment_type,
        "notes": notes,
        "createdAt": created_at,
        "updatedAt": updated_at,
    })
    .to_string()
}

fn enqueue_staff_payment_upsert_sync(
    conn: &Connection,
    payment_id: &str,
    cashier_shift_id: &str,
    paid_to_staff_id: &str,
    amount: f64,
    payment_type: &str,
    notes: Option<&str>,
    created_at: &str,
    updated_at: &str,
    operation: &str,
) -> Result<(), String> {
    clear_unfinished_sync_queue_rows(conn, "staff_payment", "staff_payments", payment_id)?;

    // Wave 5 Session 6: staff_payments upsert flows through the parity
    // queue's financial dispatcher (/api/pos/financial/sync via
    // prepare_financial_request on table_name="staff_payments"). Note:
    // staff_payments was explicitly excluded from v47 (per db.rs:3056) so
    // the idempotency key falls back to the deterministic synthetic
    // `entity:staff_payments:{payment_id}` — still stable enough for
    // exactly-once because the payment id never changes across retries.
    let sync_payload_str = build_staff_payment_sync_payload(
        payment_id,
        cashier_shift_id,
        paid_to_staff_id,
        amount,
        payment_type,
        notes,
        created_at,
        updated_at,
    );
    let mut sync_payload: Value = serde_json::from_str(&sync_payload_str)
        .map_err(|e| format!("parse staff payment upsert payload: {e}"))?;

    append_recorded_operating_currency(conn, "staff_payments", payment_id, &mut sync_payload)?;
    let parity_op = operation.to_uppercase();
    sync_queue::enqueue_payload_item(
        conn,
        "staff_payments",
        payment_id,
        &parity_op,
        &sync_payload,
        Some(1),
        Some("financial"),
        Some("manual"),
        Some(1),
    )
    .map_err(|e| format!("enqueue staff payment {operation} sync: {e}"))?;

    Ok(())
}

fn enqueue_staff_payment_delete_sync(
    conn: &Connection,
    payment_id: &str,
    cashier_shift_id: &str,
    paid_to_staff_id: &str,
    deleted_at: &str,
) -> Result<(), String> {
    clear_unfinished_sync_queue_rows(conn, "staff_payment", "staff_payments", payment_id)?;

    let sync_payload = serde_json::json!({
        "id": payment_id,
        "cashierShiftId": cashier_shift_id,
        "paidByCashierShiftId": cashier_shift_id,
        "paidToStaffId": paid_to_staff_id,
        "deletedAt": deleted_at,
        "updatedAt": deleted_at,
    });

    sync_queue::enqueue_payload_item(
        conn,
        "staff_payments",
        payment_id,
        "DELETE",
        &sync_payload,
        Some(1),
        Some("financial"),
        Some("manual"),
        Some(1),
    )
    .map_err(|e| format!("enqueue staff payment delete sync: {e}"))?;

    Ok(())
}

fn reconcile_cashier_shift_after_staff_payment_mutation(
    conn: &Connection,
    shift_id: &str,
    written_at: &str,
) -> Result<(), String> {
    let (role_type, status): (String, String) = conn
        .query_row(
            "SELECT role_type, status
             FROM staff_shifts
             WHERE id = ?1",
            params![shift_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| format!("load shift role/status for staff payment correction: {e}"))?;

    if role_type != "cashier" && role_type != "manager" {
        return Err(format!(
            "Staff payments can only be corrected on cashier or manager shifts ({shift_id})"
        ));
    }

    if status == "closed" {
        recompute_closed_cashier_shift_financial_snapshot(conn, shift_id, written_at)?;
        replace_unfinished_shift_sync_rows_with_current_snapshot(conn, shift_id, written_at)?;
    } else {
        recompute_active_cashier_staff_payment_total(conn, shift_id, written_at)?;
    }

    Ok(())
}

pub fn record_staff_payment(db: &DbState, payload: &Value) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    ensure_staff_payments_table(&conn)?;

    let cashier_shift_id = str_field(payload, "cashierShiftId")
        .or_else(|| str_field(payload, "cashier_shift_id"))
        .ok_or("Missing cashierShiftId")?;
    let paid_to_staff_id = str_field(payload, "paidToStaffId")
        .or_else(|| str_field(payload, "paid_to_staff_id"))
        .or_else(|| str_field(payload, "recipientStaffId"))
        .or_else(|| str_field(payload, "recipient_staff_id"))
        .or_else(|| str_field(payload, "staffId"))
        .or_else(|| str_field(payload, "staff_id"))
        .ok_or("Missing paidToStaffId")?;
    let amount = num_field(payload, "amount").ok_or("Missing amount")?;
    if amount <= 0.0 {
        return Err("Amount must be positive".into());
    }
    let payment_type = str_field(payload, "paymentType")
        .or_else(|| str_field(payload, "payment_type"))
        .unwrap_or_else(|| "wage".to_string());
    let notes = str_field(payload, "notes");

    let role_type: String = conn
        .query_row(
            "SELECT role_type
             FROM staff_shifts
             WHERE id = ?1",
            params![cashier_shift_id],
            |row| row.get(0),
        )
        .map_err(|e| format!("load cashier shift for staff payment: {e}"))?;
    if role_type != "cashier" && role_type != "manager" {
        return Err("Staff payments require a cashier or manager drawer".into());
    }

    let currency = require_shift_operating_currency(&conn, &cashier_shift_id)?;
    let payment_id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();

    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| format!("begin transaction: {e}"))?;

    let result = (|| -> Result<(), String> {
        conn.execute(
            "INSERT INTO staff_payments (
                id, cashier_shift_id, paid_to_staff_id, amount, payment_type,
                notes, created_at, updated_at, currency
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8)",
            params![
                payment_id,
                cashier_shift_id,
                paid_to_staff_id,
                amount,
                payment_type,
                notes,
                now,
                currency,
            ],
        )
        .map_err(|e| format!("insert staff payment: {e}"))?;

        reconcile_cashier_shift_after_staff_payment_mutation(&conn, &cashier_shift_id, &now)?;
        enqueue_staff_payment_upsert_sync(
            &conn,
            &payment_id,
            &cashier_shift_id,
            &paid_to_staff_id,
            amount,
            &payment_type,
            notes.as_deref(),
            &now,
            &now,
            "insert",
        )?;

        Ok(())
    })();

    match result {
        Ok(()) => {
            conn.execute_batch("COMMIT")
                .map_err(|e| format!("commit: {e}"))?;
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(error);
        }
    }

    Ok(serde_json::json!({
        "success": true,
        "paymentId": payment_id,
    }))
}

pub fn update_staff_payment(db: &DbState, payload: &Value) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    ensure_staff_payments_table(&conn)?;

    let payment_id = str_field(payload, "paymentId")
        .or_else(|| str_field(payload, "payment_id"))
        .or_else(|| str_field(payload, "id"))
        .ok_or("Missing paymentId")?;
    let cashier_shift_id = str_field(payload, "cashierShiftId")
        .or_else(|| str_field(payload, "cashier_shift_id"))
        .ok_or("Missing cashierShiftId")?;
    let paid_to_staff_id = str_field(payload, "paidToStaffId")
        .or_else(|| str_field(payload, "paid_to_staff_id"))
        .or_else(|| str_field(payload, "recipientStaffId"))
        .or_else(|| str_field(payload, "recipient_staff_id"))
        .or_else(|| str_field(payload, "staffId"))
        .or_else(|| str_field(payload, "staff_id"))
        .ok_or("Missing paidToStaffId")?;
    let amount = num_field(payload, "amount").ok_or("Missing amount")?;
    if amount <= 0.0 {
        return Err("Amount must be positive".into());
    }
    let payment_type = str_field(payload, "paymentType")
        .or_else(|| str_field(payload, "payment_type"))
        .unwrap_or_else(|| "wage".to_string());
    let notes = str_field(payload, "notes");

    let (stored_shift_id, created_at): (String, String) = conn
        .query_row(
            "SELECT cashier_shift_id, created_at
             FROM staff_payments
             WHERE id = ?1",
            params![payment_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| "Staff payment not found".to_string())?;

    if stored_shift_id != cashier_shift_id {
        return Err(format!(
            "Staff payment does not belong to cashier shift {cashier_shift_id}"
        ));
    }

    let now = Utc::now().to_rfc3339();

    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| format!("begin transaction: {e}"))?;

    let result = (|| -> Result<(), String> {
        conn.execute(
            "UPDATE staff_payments
             SET paid_to_staff_id = ?1,
                 amount = ?2,
                 payment_type = ?3,
                 notes = ?4,
                 updated_at = ?5
             WHERE id = ?6",
            params![
                paid_to_staff_id,
                amount,
                payment_type,
                notes,
                now,
                payment_id,
            ],
        )
        .map_err(|e| format!("update staff payment: {e}"))?;

        reconcile_cashier_shift_after_staff_payment_mutation(&conn, &cashier_shift_id, &now)?;
        enqueue_staff_payment_upsert_sync(
            &conn,
            &payment_id,
            &cashier_shift_id,
            &paid_to_staff_id,
            amount,
            &payment_type,
            notes.as_deref(),
            &created_at,
            &now,
            "update",
        )?;

        Ok(())
    })();

    match result {
        Ok(()) => {
            conn.execute_batch("COMMIT")
                .map_err(|e| format!("commit: {e}"))?;
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(error);
        }
    }

    Ok(serde_json::json!({
        "success": true,
        "paymentId": payment_id,
    }))
}

pub fn delete_staff_payment(db: &DbState, payload: &Value) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    ensure_staff_payments_table(&conn)?;

    let payment_id = str_field(payload, "paymentId")
        .or_else(|| str_field(payload, "payment_id"))
        .or_else(|| str_field(payload, "id"))
        .ok_or("Missing paymentId")?;
    let cashier_shift_id = str_field(payload, "cashierShiftId")
        .or_else(|| str_field(payload, "cashier_shift_id"))
        .ok_or("Missing cashierShiftId")?;

    let (stored_shift_id, paid_to_staff_id): (String, String) = conn
        .query_row(
            "SELECT cashier_shift_id, paid_to_staff_id
             FROM staff_payments
             WHERE id = ?1",
            params![payment_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| "Staff payment not found".to_string())?;

    if stored_shift_id != cashier_shift_id {
        return Err(format!(
            "Staff payment does not belong to cashier shift {cashier_shift_id}"
        ));
    }

    let now = Utc::now().to_rfc3339();

    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| format!("begin transaction: {e}"))?;

    let result = (|| -> Result<(), String> {
        conn.execute(
            "DELETE FROM staff_payments WHERE id = ?1",
            params![payment_id],
        )
        .map_err(|e| format!("delete staff payment: {e}"))?;

        reconcile_cashier_shift_after_staff_payment_mutation(&conn, &cashier_shift_id, &now)?;
        enqueue_staff_payment_delete_sync(
            &conn,
            &payment_id,
            &cashier_shift_id,
            &paid_to_staff_id,
            &now,
        )?;

        Ok(())
    })();

    match result {
        Ok(()) => {
            conn.execute_batch("COMMIT")
                .map_err(|e| format!("commit: {e}"))?;
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(error);
        }
    }

    Ok(serde_json::json!({
        "success": true,
        "paymentId": payment_id,
    }))
}

// ---------------------------------------------------------------------------
// Cash-return staff helpers
// ---------------------------------------------------------------------------

pub fn is_non_financial_shift_role(role_type: &str) -> bool {
    matches!(role_type.trim().to_ascii_lowercase().as_str(), "kitchen")
}

fn role_returns_cash(role_type: &str) -> bool {
    role_type == "driver" || is_waiter_role(role_type)
}

pub(crate) fn is_waiter_role(role_type: &str) -> bool {
    matches!(role_type, "server" | "waiter")
}

/// Only a still-open first cashier in the current Z window may cause an
/// external shop-open side effect. Missing/legacy data fails closed while the
/// ordinary shift record remains eligible for financial synchronization.
pub(crate) fn efood_day_start_eligible(
    conn: &Connection,
    shift_id: &str,
    branch_id: &str,
    terminal_id: &str,
    payload: &Value,
) -> bool {
    if payload.get("isDayStart").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    let Some(period) = payload.get("periodStartAt").and_then(Value::as_str) else {
        return false;
    };
    if period != business_day::resolve_period_start(conn, branch_id, None) {
        return false;
    }
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM staff_shifts
         WHERE id = ?1 AND branch_id = ?2 AND terminal_id = ?3
           AND role_type = 'cashier' AND status = 'active'
           AND is_day_start = 1 AND period_start_at = ?4)",
        params![shift_id, branch_id, terminal_id, period],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

fn resolve_check_in_eligibility(
    conn: &rusqlite::Connection,
    branch_id: &str,
    terminal_id: &str,
) -> Result<CheckInEligibility, String> {
    let business_day_start_at = business_day::resolve_period_start(conn, branch_id, None);
    let has_cashier_for_business_day = conn
        .query_row(
            "SELECT EXISTS(
                SELECT 1
                FROM staff_shifts
                WHERE role_type = 'cashier'
                  AND (?1 = '' OR branch_id = ?1 OR branch_id IS NULL)
                  AND (?2 = '' OR terminal_id = ?2 OR terminal_id IS NULL)
                  AND check_in_time >= ?3
            )",
            params![branch_id, terminal_id, business_day_start_at.as_str()],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|e| format!("query check-in eligibility: {e}"))?;

    Ok(CheckInEligibility {
        business_day_start_at,
        has_cashier_for_business_day,
    })
}

pub(crate) fn find_active_cashier_assignment(
    conn: &rusqlite::Connection,
    branch_id: &str,
    terminal_id: &str,
) -> Result<Option<(String, String)>, String> {
    let assignment = conn
        .query_row(
            "SELECT ss.id, cds.id
         FROM cash_drawer_sessions cds
         INNER JOIN staff_shifts ss ON cds.staff_shift_id = ss.id
         WHERE cds.branch_id = ?1
           AND ss.status = 'active'
           AND ss.role_type IN ('cashier', 'manager')
           AND cds.closed_at IS NULL
         ORDER BY
           CASE WHEN cds.terminal_id = ?2 THEN 0 ELSE 1 END,
           ss.check_in_time ASC
         LIMIT 1",
            params![branch_id, terminal_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .ok();

    Ok(assignment)
}

fn compute_shift_expenses_total_in_window(
    conn: &rusqlite::Connection,
    shift_id: &str,
    window_start: Option<&str>,
    window_end: Option<&str>,
) -> f64 {
    conn.query_row(
        // W4b-ii: cents-with-real-fallback shim (removed in 4e).
        "SELECT COALESCE(SUM(COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER))), 0)
         FROM shift_expenses
         WHERE staff_shift_id = ?1
           AND (?2 IS NULL OR created_at >= ?2)
           AND (?3 IS NULL OR created_at <= ?3)",
        params![shift_id, window_start, window_end],
        |row| row.get::<_, i64>(0).map(|c| Cents::new(c).to_f64_dp2()),
    )
    .unwrap_or(0.0)
}

fn compute_shift_expenses_total(conn: &rusqlite::Connection, shift_id: &str) -> f64 {
    compute_shift_expenses_total_in_window(conn, shift_id, None, None)
}

pub(crate) fn calculate_driver_return(
    opening_amount: f64,
    cash_collected: f64,
    expenses: f64,
    tips_received: f64,
) -> f64 {
    Cents::new(
        driver_handin_amounts(opening_amount, cash_collected, expenses, tips_received).total_cents,
    )
    .to_f64_dp2()
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct DriverHandinAmounts {
    opening_float_cents: i64,
    cash_from_orders_cents: i64,
    expenses_cents: i64,
    kept_tips_cents: i64,
    pub(crate) total_cents: i64,
}

fn driver_handin_amounts(opening: f64, cash: f64, expenses: f64, tips: f64) -> DriverHandinAmounts {
    let [opening, cash, expenses, tips] =
        [opening, cash, expenses, tips].map(Cents::round_half_even);
    DriverHandinAmounts {
        opening_float_cents: opening.as_i64(),
        cash_from_orders_cents: cash.as_i64(),
        expenses_cents: expenses.as_i64(),
        kept_tips_cents: tips.as_i64(),
        total_cents: (opening + cash - expenses - tips).as_i64(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct DriverHandin {
    pub(crate) staff_shift_id: String,
    currency: String,
    #[serde(flatten)]
    amounts: DriverHandinAmounts,
}

/// Use the same read-only inputs as driver CLOSE, including its expense window.
/// The shift summary also builds display detail and can backfill legacy earnings.
pub(crate) fn open_driver_handins(
    conn: &Connection,
    branch_id: &str,
    terminal_id: &str,
    now: &str,
) -> Result<Vec<DriverHandin>, String> {
    let mut stmt = conn.prepare(
        "SELECT id, check_in_time,
                COALESCE(opening_cash_amount_cents, CAST(ROUND(opening_cash_amount * 100) AS INTEGER), 0)
         FROM staff_shifts
         WHERE branch_id = ?1 AND terminal_id = ?2
           AND role_type = 'driver' AND status = 'active'
           AND NULLIF(TRIM(check_out_time), '') IS NULL",
    ).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![branch_id, terminal_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    let mut handins = Vec::new();
    for row in rows {
        let (staff_shift_id, check_in, opening_cents) = row.map_err(|e| e.to_string())?;
        let Some(currency) = shift_summary_currency(conn, &staff_shift_id)? else {
            continue;
        };
        let cash = compute_shift_cash_collected(conn, &staff_shift_id, "driver")?;
        let expenses = compute_shift_expenses_total_in_window(
            conn,
            &staff_shift_id,
            Some(&check_in),
            Some(now),
        );
        let tips = compute_driver_shift_kept_tips_in_window(
            conn,
            &staff_shift_id,
            Some(&check_in),
            Some(now),
        )?;
        handins.push(DriverHandin {
            staff_shift_id,
            currency,
            amounts: driver_handin_amounts(
                Cents::new(opening_cents).to_f64_dp2(),
                cash,
                expenses,
                tips.total,
            ),
        });
    }
    Ok(handins)
}

// Z-17/08 forensics, defect 3: the founder decided on 21/11/2026
// («Το κρατά από τα μετρητά»). Deduct cash, card and platform settlement tips
// from the cash the store driver hands in.
//
// Founder's rule (30/09/2026): a courier's settlement comes only from payment
// rows. An order whose money was set aside, given back or never recorded
// gives no tip from the drawer.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DriverKeptTipLine {
    pub order_id: String,
    pub order_number: String,
    pub source: String,
    pub payment_methods: Vec<String>,
    pub amount: f64,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct DriverKeptTips {
    pub total: f64,
    pub lines: Vec<DriverKeptTipLine>,
    #[serde(skip)]
    wire_lines: Vec<KeptTipLine>,
    // None means use the whole window, including snapshots from older tills.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checkout_earning_ids: Option<std::collections::BTreeSet<String>>,
    // An empty list is a frozen close. Missing lines use the older readers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checkout_deliveries: Option<Vec<DriverCheckoutDelivery>>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct DriverCheckoutDelivery {
    id: String,
    order_id: String,
    order_number: Option<String>,
    box_order_label: Option<String>,
    status: String,
    delivery_address: Option<String>,
    customer_name: Option<String>,
    customer_phone: Option<String>,
    total_amount_cents: Option<i64>,
    delivery_fee_cents: i64,
    tip_amount_cents: i64,
    total_earning_cents: i64,
    cash_collected_cents: i64,
    card_amount_cents: i64,
    original_cash_collected_cents: i64,
    cash_returned_to_cashier_cents: i64,
}

/// The money of a delivery that never passed through the driver's hands as
/// cash or as a card payment. Read from the order each time, live or closed:
/// it is not part of the frozen amounts.
#[derive(Clone, Copy, Debug, Default)]
struct DeliveryOtherMoney {
    /// The customer paid the delivery platform online.
    paid_online: bool,
    twint_cents: i64,
    /// Any other recorded payment, such as a gift card.
    other_cents: i64,
}

impl DriverCheckoutDelivery {
    /// What the platform took online for this delivery. Money the driver did
    /// collect is never counted as paid online as well.
    fn online_cents(&self, money: DeliveryOtherMoney) -> Option<i64> {
        (money.paid_online
            && self.original_cash_collected_cents <= 0
            && self.card_amount_cents <= 0)
            .then(|| self.total_amount_cents.unwrap_or(0).max(0))
    }

    /// When the customer paid the delivery platform online, the driver
    /// collected nothing for this order (founder, 23/11/2026: the checkout
    /// showed such an order as cash). The line then reads `online` and carries
    /// the order's total as `online_amount`, for the eye only: no return,
    /// drawer or tip amount is derived from either. An order paid with TWINT
    /// or another recorded payment reads `twint` or `other` for the same
    /// reason. The stored earning keeps its cash, card or mixed label. A
    /// delivery with nothing collected and no such payment, such as a
    /// cancelled one, keeps the historic `cash`.
    fn into_summary(self, money: DeliveryOtherMoney) -> Value {
        let amount = |cents| Cents::new(cents).to_f64_dp2();
        let online = self.online_cents(money);
        let payment_method = if self.original_cash_collected_cents > 0 && self.card_amount_cents > 0
        {
            "mixed"
        } else if self.card_amount_cents > 0 {
            "card"
        } else if online.is_some() {
            "online"
        } else if self.original_cash_collected_cents > 0 {
            "cash"
        } else if money.twint_cents > 0 {
            "twint"
        } else if money.other_cents > 0 {
            "other"
        } else {
            "cash"
        };
        let online_cents = online.unwrap_or(0);
        let cash = amount(self.cash_collected_cents);
        let mut detail = json!({
            "id": self.id,
            "order_id": self.order_id,
            "order_number": self.order_number,
            "status": &self.status,
            "order_status": &self.status,
            "delivery_address": self.delivery_address,
            "customer_name": self.customer_name,
            "customer_phone": self.customer_phone,
            "total_amount": self.total_amount_cents.map(amount),
            "delivery_fee": amount(self.delivery_fee_cents),
            "tip_amount": amount(self.tip_amount_cents),
            "total_earning": amount(self.total_earning_cents),
            "payment_method": payment_method,
            "cash_collected": cash,
            "card_amount": amount(self.card_amount_cents),
            "online_amount": amount(online_cents),
            "original_cash_collected": amount(self.original_cash_collected_cents),
            "cash_returned_to_cashier": amount(self.cash_returned_to_cashier_cents),
            "cash_to_return": cash,
        });
        if let Some(label) = self.box_order_label {
            detail["box_order_label"] = Value::String(label);
        }
        detail
    }
}

fn read_driver_checkout_deliveries(
    conn: &Connection,
    shift_id: &str,
    earning_ids: Option<&std::collections::BTreeSet<String>>,
) -> Result<Vec<DriverCheckoutDelivery>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT de.id, de.order_id,
                COALESCE(de.delivery_fee_cents, CAST(ROUND(de.delivery_fee * 100) AS INTEGER), 0),
                MAX(
                    COALESCE(de.tip_amount_cents, CAST(ROUND(de.tip_amount * 100) AS INTEGER), 0),
                    COALESCE(o.tip_amount_cents, CAST(ROUND(o.tip_amount * 100) AS INTEGER), 0)
                ),
                COALESCE(de.total_earning_cents, CAST(ROUND(de.total_earning * 100) AS INTEGER), 0)
                    + MAX(
                        COALESCE(o.tip_amount_cents, CAST(ROUND(o.tip_amount * 100) AS INTEGER), 0)
                            - COALESCE(de.tip_amount_cents, CAST(ROUND(de.tip_amount * 100) AS INTEGER), 0),
                        0
                    ),
                COALESCE(de.cash_collected_cents, CAST(ROUND(de.cash_collected * 100) AS INTEGER), 0),
                COALESCE(de.card_amount_cents, CAST(ROUND(de.card_amount * 100) AS INTEGER), 0),
                COALESCE(
                    NULLIF(TRIM(o.display_order_number), ''),
                    o.order_number
                ),
                o.delivery_address,
                COALESCE(o.total_amount_cents, CAST(ROUND(o.total_amount * 100) AS INTEGER)),
                o.status, o.customer_name, o.customer_phone, o.plugin, o.ghost_metadata, o.order_number
         FROM driver_earnings de
         LEFT JOIN orders o ON de.order_id = o.id
         WHERE de.staff_shift_id = ?1
           AND (o.id IS NULL OR COALESCE(o.is_ghost, 0) = 0)
           AND (o.id IS NULL OR o.order_type = 'delivery')
         ORDER BY de.created_at DESC",
        )
        .map_err(|e| format!("prepare driver earnings: {e}"))?;
    let mut deliveries: Vec<DriverCheckoutDelivery> = stmt
        .query_map([shift_id], |row| {
            let number: Option<String> = row.get(7)?;
            let box_order_label = crate::box_slip::checkout_number(
                row.get::<_, Option<String>>(13)?.as_deref(),
                number.as_deref(),
                row.get::<_, Option<String>>(14)?.as_deref(),
                row.get::<_, Option<String>>(15)?.as_deref(),
            );
            Ok(DriverCheckoutDelivery {
                id: row.get(0)?,
                order_id: row.get(1)?,
                order_number: box_order_label.clone().or(number),
                box_order_label,
                status: row.get::<_, Option<String>>(10)?.unwrap_or_default(),
                delivery_address: row.get(8)?,
                customer_name: row.get(11)?,
                customer_phone: row.get(12)?,
                total_amount_cents: row.get(9)?,
                delivery_fee_cents: row.get(2)?,
                tip_amount_cents: row.get(3)?,
                total_earning_cents: row.get(4)?,
                cash_collected_cents: row.get(5)?,
                card_amount_cents: row.get(6)?,
                original_cash_collected_cents: 0,
                cash_returned_to_cashier_cents: 0,
            })
        })
        .map_err(|e| format!("query driver earnings: {e}"))?
        .filter_map(Result::ok)
        .collect();
    if let Some(ids) = earning_ids {
        deliveries.retain(|delivery| ids.contains(&delivery.id));
    }
    for delivery in &mut deliveries {
        let (cash, card) = driver_earning_tender_cents(
            conn,
            &delivery.id,
            delivery.cash_collected_cents,
            delivery.card_amount_cents,
        )?;
        let returned =
            crate::staff_cash_returns::sum(conn, Some(&delivery.order_id), Some(shift_id))?;
        delivery.cash_collected_cents = (cash - returned).max(0);
        delivery.card_amount_cents = card;
        delivery.original_cash_collected_cents = cash;
        delivery.cash_returned_to_cashier_cents = returned;
    }
    Ok(deliveries)
}

/// The deliveries of a driver's checkout: the rows its close froze, else the
/// live ones.
fn take_driver_checkout_deliveries(
    conn: &Connection,
    shift_id: &str,
    kept_tips: &mut DriverKeptTips,
) -> Result<Vec<DriverCheckoutDelivery>, String> {
    match kept_tips.checkout_deliveries.take() {
        Some(deliveries) => Ok(deliveries),
        None => {
            read_driver_checkout_deliveries(conn, shift_id, kept_tips.checkout_earning_ids.as_ref())
        }
    }
}

fn read_delivery_other_money(
    conn: &Connection,
    order_id: &str,
) -> Result<DeliveryOtherMoney, String> {
    if matches!(
        crate::payments::platform_settlement_kind(conn, order_id),
        Some(crate::payments::PlatformSettlementKind::PrepaidOnline)
    ) {
        // The platform holds the whole order, so no other payment is read.
        return Ok(DeliveryOtherMoney {
            paid_online: true,
            ..DeliveryOtherMoney::default()
        });
    }
    let counted = crate::payments::counted_financial_payment_sql(conn, "op")?;
    let settlement = crate::payments::platform_settlement_row_sql("op");
    let (twint_cents, other_cents) = conn
        .query_row(
            &format!(
                "SELECT COALESCE(SUM(CASE WHEN method = 'twint' THEN cents ELSE 0 END), 0),
                        COALESCE(SUM(CASE WHEN method <> 'twint' THEN cents ELSE 0 END), 0)
                 FROM (
                    SELECT LOWER(TRIM(op.method)) AS method,
                        MAX(COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER), 0)
                            - (SELECT COALESCE(SUM(COALESCE(pa.amount_cents,
                                  CAST(ROUND(pa.amount * 100) AS INTEGER), 0)), 0)
                               FROM payment_adjustments pa
                               WHERE pa.payment_id = op.id AND pa.adjustment_type = 'refund'),
                            0) AS cents
                    FROM order_payments op
                    WHERE op.order_id = ?1 AND {counted} AND NOT {settlement}
                      AND LOWER(TRIM(op.method)) NOT IN ('cash', 'card')
                 )"
            ),
            [order_id],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .map_err(|e| format!("read the other payments of a delivery: {e}"))?;
    Ok(DeliveryOtherMoney {
        paid_online: false,
        twint_cents,
        other_cents,
    })
}

fn is_cancelled_or_refunded_status(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "cancelled" | "canceled" | "refunded"
    )
}

/// A driver's deliveries added up, before the amount to return is known.
#[derive(Default)]
struct DriverDeliveriesTally {
    collections: DriverCollections,
    cancelled_cash_orders: i64,
    cancelled_cash_cents: i64,
}

impl DriverDeliveriesTally {
    fn add(&mut self, delivery: &DriverCheckoutDelivery, money: DeliveryOtherMoney) {
        if is_cancelled_or_refunded_status(&delivery.status) {
            self.collections
                .add_cancelled(1, delivery.total_amount_cents.unwrap_or(0));
            if delivery.cash_collected_cents > 0 {
                self.cancelled_cash_orders += 1;
                self.cancelled_cash_cents += delivery.cash_collected_cents;
            }
            return;
        }
        let online = delivery.online_cents(money).unwrap_or(0);
        self.collections.deliveries += 1;
        self.collections
            .add("card", 1, delivery.card_amount_cents + online, online);
        self.collections
            .add("cash", 1, delivery.cash_collected_cents, 0);
        self.collections.add("twint", 1, money.twint_cents, 0);
        self.collections.add("other", 1, money.other_cents, 0);
    }

    // Closed delivery earnings stay frozen. A payment-only tally already reads the receipt.
    fn add_reviewed(&mut self, conn: &Connection, shift_id: &str) -> Result<(), String> {
        for (method, amount, _, _) in reviewed_collections(conn, shift_id)? {
            self.collections.add(&method, 0, amount, 0);
        }
        Ok(())
    }

    /// A shift with no delivery rows returns the cash its payments name
    /// (`compute_shift_cash_collected`), so the same payments show here.
    fn add_payments_without_deliveries(
        &mut self,
        conn: &Connection,
        shift_id: &str,
    ) -> Result<(), String> {
        let (orders, ..) = compute_shift_payment_totals(conn, shift_id, "driver")?;
        let counted = crate::payments::counted_completed_payment_sql("op");
        let mut statement = conn
            .prepare(&format!(
                "SELECT op.method, COUNT(DISTINCT o.id),
                        SUM(COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER), 0))
                 FROM order_payments op JOIN orders o ON o.id = op.order_id
                 WHERE COALESCE(op.staff_shift_id, o.staff_shift_id) = ?1
                   AND {counted} AND op.method IN ('cash', 'card')
                   AND COALESCE(o.is_ghost, 0) = 0
                   AND o.status NOT IN ('cancelled', 'canceled', 'refunded')
                   {}
                 GROUP BY op.method",
                role_order_type_filter_sql("driver", "o")
            ))
            .map_err(|e| format!("prepare driver payments: {e}"))?;
        let rows = statement
            .query_map([shift_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(|e| format!("query driver payments: {e}"))?;
        self.collections.deliveries += orders;
        for row in rows {
            let (method, orders, cents) = row.map_err(|e| format!("read driver payments: {e}"))?;
            self.collections.add(&method, orders, cents, 0);
        }
        Ok(())
    }

    /// Cash of a cancelled delivery can still be in the driver's hands. It is
    /// still part of the cash tender, but never a second, completed delivery.
    fn settle(
        mut self,
        opening: f64,
        expenses: f64,
        kept_tips: f64,
        amount_to_return: f64,
    ) -> DriverCollections {
        let cash = self.collections.tender_cents("cash") + self.cancelled_cash_cents;
        let returned =
            calculate_driver_return(opening, Cents::new(cash).to_f64_dp2(), expenses, kept_tips);
        if self.cancelled_cash_cents > 0
            && Cents::round_half_even(returned) == Cents::round_half_even(amount_to_return)
        {
            self.collections.add(
                "cash",
                self.cancelled_cash_orders,
                self.cancelled_cash_cents,
                0,
            );
        }
        self.collections
    }
}

/// What one driver's deliveries brought in, for their part of the Z: the same
/// reading as the checkout slip and screen ([`get_shift_summary`]).
pub(crate) fn driver_shift_collections(
    conn: &Connection,
    shift_id: &str,
    window_start: Option<&str>,
    window_end: Option<&str>,
    opening: f64,
    expenses: f64,
    amount_to_return: f64,
) -> Result<DriverCollections, String> {
    let mut kept_tips =
        compute_driver_shift_kept_tips_in_window(conn, shift_id, window_start, window_end)?;
    let deliveries = take_driver_checkout_deliveries(conn, shift_id, &mut kept_tips)?;
    let mut tally = DriverDeliveriesTally::default();
    if deliveries.is_empty() {
        tally.add_payments_without_deliveries(conn, shift_id)?;
    } else {
        tally.add_reviewed(conn, shift_id)?;
    }
    for delivery in &deliveries {
        tally.add(
            delivery,
            read_delivery_other_money(conn, &delivery.order_id)?,
        );
    }
    Ok(tally.settle(opening, expenses, kept_tips.total, amount_to_return))
}

pub(crate) fn driver_drawer_payout(expected_return: f64, kept_tips: f64) -> Option<f64> {
    (expected_return < 0.0 && kept_tips > 0.0).then_some(-expected_return)
}

pub(crate) fn compute_driver_shift_tip_total_in_window(
    conn: &rusqlite::Connection,
    shift_id: &str,
    window_start: Option<&str>,
    window_end: Option<&str>,
) -> Result<f64, String> {
    Ok(compute_driver_shift_kept_tips_in_window(conn, shift_id, window_start, window_end)?.total)
}

fn compute_driver_shift_kept_tips_in_window(
    conn: &rusqlite::Connection,
    shift_id: &str,
    window_start: Option<&str>,
    window_end: Option<&str>,
) -> Result<DriverKeptTips, String> {
    if let Some(saved) = crate::db::get_setting(conn, "shift_driver_kept_tips", shift_id) {
        return serde_json::from_str(&saved).map_err(|e| format!("read frozen driver tips: {e}"));
    }
    compute_live_driver_kept_tips_in_window(conn, shift_id, window_start, window_end, false)
}

fn compute_live_driver_kept_tips_in_window(
    conn: &Connection,
    shift_id: &str,
    window_start: Option<&str>,
    window_end: Option<&str>,
    include_wire: bool,
) -> Result<DriverKeptTips, String> {
    let closed: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM staff_shifts WHERE id = ?1
                AND (status = 'closed' OR check_out_time IS NOT NULL))",
            [shift_id],
            |row| row.get(0),
        )
        .map_err(|e| format!("read driver shift status: {e}"))?;
    if closed {
        return Ok(DriverKeptTips::default());
    }
    // Match the active population in compute_shift_cash_collected. When it
    // is empty, cash, tips and the delivery list use the whole shift.
    let mut earnings = conn
        .prepare(
            "SELECT id FROM driver_earnings WHERE staff_shift_id = ?1
               AND COALESCE(settled, 0) = 0 AND COALESCE(is_transferred, 0) = 0",
        )
        .map_err(|e| format!("prepare driver checkout earnings: {e}"))?;
    let earning_ids = earnings
        .query_map([shift_id], |row| row.get::<_, String>(0))
        .map_err(|e| format!("query driver checkout earnings: {e}"))?
        .collect::<Result<std::collections::BTreeSet<_>, _>>()
        .map_err(|e| format!("read driver checkout earnings: {e}"))?;
    let whole_shift = earning_ids.is_empty();
    let financial_expr = business_day::order_financial_timestamp_expr("o");
    let counted = crate::payments::counted_financial_payment_sql(conn, "op")?;
    let settlement = crate::payments::platform_settlement_row_sql("op");
    let payment_tip =
        "MAX(COALESCE(op.tip_amount_cents, CAST(ROUND(op.tip_amount * 100) AS INTEGER), 0), 0)";
    let card_methods = "('card', 'credit_card', 'debit_card')";
    let sql = format!(
        "WITH candidates AS (
            SELECT o.id, o.display_order_number, o.order_number, o.plugin, o.ghost_metadata,
                {financial_expr} AS financial_at,
                EXISTS (
                    SELECT 1 FROM order_payments history
                    WHERE history.order_id = o.id
                      AND COALESCE(history.tip_amount_cents,
                          CAST(ROUND(history.tip_amount * 100) AS INTEGER), 0) <> 0
                ) AS has_payment_tip,
                MAX(
                    COALESCE(o.tip_amount_cents, CAST(ROUND(o.tip_amount * 100) AS INTEGER), 0),
                    COALESCE(de.tip_amount_cents, CAST(ROUND(de.tip_amount * 100) AS INTEGER), 0)
                ) AS fallback_tip
            FROM orders o
            LEFT JOIN driver_earnings de ON de.order_id = o.id
            WHERE COALESCE(o.is_ghost, 0) = 0
              AND o.order_type = 'delivery'
              AND o.status NOT IN ('cancelled', 'canceled', 'refunded')
              AND (
                  (de.staff_shift_id = ?1
                    AND (?4 = 1 OR (COALESCE(de.settled, 0) = 0
                        AND COALESCE(de.is_transferred, 0) = 0)))
                  OR (de.id IS NULL AND o.staff_shift_id = ?1
                    AND (?2 IS NULL OR {financial_expr} >= ?2)
                    AND (?3 IS NULL OR {financial_expr} <= ?3))
              )
         ), receipts AS (
            SELECT c.*, {wire_payment_id} op.tip_recipient_staff_shift_id, {payment_tip} AS payment_tip,
                COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER), 0) -
                    (SELECT COALESCE(SUM(COALESCE(pa.amount_cents,
                        CAST(ROUND(pa.amount * 100) AS INTEGER))), 0)
                     FROM payment_adjustments pa
                     WHERE pa.payment_id = op.id AND pa.adjustment_type = 'refund') AS retained_cents,
                CASE
                    WHEN LOWER(TRIM(op.method)) = 'cash'
                         OR op.transaction_ref LIKE 'platform_settlement:cod:%' THEN 'cash'
                    WHEN LOWER(TRIM(op.method)) IN {card_methods} THEN 'card'
                    ELSE 'online'
                END AS tender
            FROM candidates c
            JOIN order_payments op ON op.order_id = c.id
            WHERE {counted}
              AND (LOWER(TRIM(op.method)) = 'cash' OR LOWER(TRIM(op.method)) IN {card_methods}
                   OR {settlement})
         )
         SELECT id, display_order_number, order_number, plugin, ghost_metadata,
            CASE WHEN has_payment_tip THEN SUM(CASE
                WHEN tip_recipient_staff_shift_id = ?1 THEN MIN(payment_tip, retained_cents)
                ELSE 0 END)
                ELSE fallback_tip
            END AS kept_cents,
            GROUP_CONCAT(DISTINCT CASE
                WHEN has_payment_tip AND
                     (tip_recipient_staff_shift_id IS NOT ?1 OR payment_tip = 0) THEN NULL
                ELSE tender
            END){wire_receipts}
         FROM receipts
         WHERE retained_cents > 0
         GROUP BY id
         HAVING kept_cents > 0
         ORDER BY financial_at, id",
        wire_payment_id = if include_wire { "op.id AS payment_id," } else { "" },
        wire_receipts = if include_wire {
            ", CASE WHEN has_payment_tip THEN JSON_GROUP_ARRAY(JSON_OBJECT(
                 'paymentId', payment_id, 'orderId', id, 'orderNumber', NULL, 'tableCode', NULL,
                 'method', CASE WHEN tender = 'online' THEN 'platform_settlement' ELSE tender END,
                 'cents', MIN(payment_tip, retained_cents)
             )) FILTER (WHERE tip_recipient_staff_shift_id = ?1 AND payment_tip > 0)
             ELSE NULL END"
        } else { "" },
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("prepare driver tips: {e}"))?;
    let rows = stmt
        .query_map(
            params![shift_id, window_start, window_end, whole_shift as i64],
            |row| {
                let order_id = row.get::<_, String>(0)?;
                let display = row.get::<_, Option<String>>(1)?;
                let raw = row.get::<_, Option<String>>(2)?;
                let plugin = row.get::<_, Option<String>>(3)?;
                let metadata = row.get::<_, Option<String>>(4)?;
                let box_number = crate::box_slip::checkout_number(
                    plugin.as_deref(),
                    display.as_deref(),
                    metadata.as_deref(),
                    raw.as_deref(),
                );
                let food_delivery = metadata
                    .clone()
                    .and_then(crate::payments::food_delivery_from_metadata);
                let platform = plugin
                    .as_deref()
                    .filter(|platform| crate::platforms::is_external_delivery_platform(platform))
                    .or_else(|| food_delivery.as_ref()?.get("platform")?.as_str())
                    .filter(|platform| crate::platforms::is_external_delivery_platform(platform))
                    .and_then(crate::platforms::normalize_platform_slug);
                if let Some(platform) = platform.as_deref() {
                    if !food_delivery.as_ref().is_some_and(|delivery| {
                        crate::payments::platform_uses_store_driver(platform, delivery)
                    }) {
                        return Ok(None);
                    }
                }
                let source = platform.as_deref().unwrap_or("phone");
                let order_number = box_number
                    .or_else(|| {
                        (source != "phone")
                            .then(|| {
                                crate::print::food_delivery_short_code(
                                    metadata.as_deref().unwrap_or_default(),
                                )
                            })
                            .flatten()
                    })
                    .or_else(|| display.filter(|number| !number.trim().is_empty()))
                    .or(raw)
                    .unwrap_or_else(|| "—".to_string());
                let cents = row.get::<_, i64>(5)?;
                let methods = row.get::<_, String>(6)?;
                let payment_methods = ["cash", "card", "online"]
                    .into_iter()
                    .filter(|method| methods.split(',').any(|value| value == *method))
                    .map(str::to_owned)
                    .collect();
                let wire_receipts: Option<String> = if include_wire { row.get(7)? } else { None };
                Ok(Some((
                    cents,
                    wire_receipts,
                    DriverKeptTipLine {
                        order_id,
                        order_number,
                        source: source.to_string(),
                        payment_methods,
                        amount: Cents::new(cents).to_f64_dp2(),
                    },
                )))
            },
        )
        .map_err(|e| format!("query driver tips: {e}"))?;
    let mut tips = DriverKeptTips {
        checkout_earning_ids: (!whole_shift).then_some(earning_ids),
        ..DriverKeptTips::default()
    };
    let mut cents = 0;
    for row in rows {
        if let Some((amount, receipts, line)) = row.map_err(|e| format!("read driver tip: {e}"))? {
            if include_wire {
                let mut wire_lines: Vec<KeptTipLine> = match receipts {
                    Some(raw) => serde_json::from_str(&raw)
                        .map_err(|error| format!("read driver tip snapshot lines: {error}"))?,
                    None => vec![KeptTipLine {
                        payment_id: None,
                        order_id: line.order_id.clone(),
                        order_number: None,
                        table_code: None,
                        method: "platform_settlement".to_string(),
                        cents: amount,
                    }],
                };
                for receipt in &mut wire_lines {
                    receipt.order_number = Some(line.order_number.clone());
                }
                tips.wire_lines.extend(wire_lines);
            }
            cents += amount;
            tips.lines.push(line);
        }
    }
    tips.total = Cents::new(cents).to_f64_dp2();
    Ok(tips)
}

pub(crate) fn load_frozen_waiter_kept_tips(
    conn: &Connection,
    shift_id: &str,
) -> Result<Option<KeptTipSnapshot>, String> {
    crate::db::get_setting(conn, WAITER_KEPT_TIPS, shift_id)
        .or_else(|| crate::db::get_setting(conn, WAITER_KEPT_TIP_TOTALS, shift_id))
        .map(|saved| {
            serde_json::from_str(&saved).map_err(|e| format!("read frozen waiter tips: {e}"))
        })
        .transpose()
}

fn read_waiter_kept_tips(conn: &Connection, shift_id: &str) -> Result<KeptTipSnapshot, String> {
    let counted = crate::payments::counted_financial_payment_sql(conn, "op")?;
    let sql = format!(
        "WITH tips AS (
             SELECT op.id AS payment_id, o.id AS order_id, op.remote_payment_id,
                 COALESCE(NULLIF(TRIM(o.display_order_number), ''), o.order_number) AS order_number,
                 NULLIF(TRIM(o.table_number), '') AS table_code,
                 LOWER(TRIM(op.method)) AS method, op.created_at,
                 MIN(COALESCE(op.tip_amount_cents, CAST(ROUND(op.tip_amount * 100) AS INTEGER), 0),
                     COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER), 0) -
                     (SELECT COALESCE(SUM(COALESCE(pa.amount_cents,
                         CAST(ROUND(pa.amount * 100) AS INTEGER))), 0)
                      FROM payment_adjustments pa
                      WHERE pa.payment_id = op.id AND pa.adjustment_type = 'refund')) AS cents
             FROM order_payments op JOIN orders o ON o.id = op.order_id
             WHERE op.tip_recipient_staff_shift_id = ?1 AND op.tip_recipient_role = 'waiter'
                 AND {counted} AND LOWER(TRIM(op.method)) IN ('cash', 'card')
                 AND COALESCE(o.is_ghost, 0) = 0 AND COALESCE(o.is_test, 0) = 0
                 AND o.status NOT IN ('cancelled', 'canceled', 'refunded')
         )
         SELECT payment_id, order_id, order_number, table_code, method, cents, remote_payment_id
         FROM tips WHERE cents > 0 ORDER BY created_at, payment_id"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("prepare waiter tips: {e}"))?;
    let rows = stmt
        .query_map([shift_id], |row| {
            // The server recognizes its own receipt ID or the originating till's ID.
            let remote_id: Option<String> = row.get(6)?;
            let payment_id = remote_id
                .and_then(|id| Uuid::parse_str(&id).ok())
                .map(|id| id.to_string())
                .or(row.get(0)?);
            Ok(KeptTipLine {
                payment_id,
                order_id: row.get(1)?,
                order_number: row.get(2)?,
                table_code: row.get(3)?,
                method: row.get(4)?,
                cents: row.get(5)?,
            })
        })
        .map_err(|e| format!("query waiter tips: {e}"))?;
    let lines = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("read waiter tips: {e}"))?;
    KeptTipSnapshot::try_new(KeptTipRole::Waiter, lines)
        .ok_or_else(|| "Waiter tip total exceeds the supported range".to_string())
}

fn waiter_cash_due(opening: f64, collected: f64, expenses: f64, tips: &mut KeptTipSnapshot) -> f64 {
    let released_due = opening + collected - expenses;
    if tips.total_cents == 0 {
        return released_due;
    }
    let due = Cents::round_half_even(released_due)
        .as_i64()
        .saturating_sub(tips.total_cents);
    tips.payout_cents = due.saturating_neg().max(0);
    Cents::new(due).to_f64_dp2()
}

fn role_order_type_filter_sql(role_type: &str, order_alias: &str) -> String {
    match role_type {
        "driver" => format!("AND COALESCE({order_alias}.order_type, 'dine-in') = 'delivery'"),
        "server" => format!("AND COALESCE({order_alias}.order_type, 'dine-in') != 'delivery'"),
        _ => String::new(),
    }
}

// The frozen close can contain receipts no longer present in the local ledger.
// Keep the last live figures separately so only independent changes enter the close.
#[derive(serde::Serialize, serde::Deserialize, PartialEq)]
struct ReviewedShiftLedger {
    orders: i64,
    sales: i64,
    cash: i64,
    card: i64,
    collections: Value,
}

impl ReviewedShiftLedger {
    fn read(conn: &Connection, shift: &str) -> Result<Self, String> {
        let (role, start, end): (String, String, String) = conn
            .query_row(
                "SELECT role_type,check_in_time,check_out_time FROM staff_shifts WHERE id=?1",
                [shift],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(|e| e.to_string())?;
        let (orders, cash, card, sales) =
            compute_shift_close_totals(conn, shift, &role, &start, &end)?;
        let collections = compute_shift_net_collections(conn, shift, &role, &start, &end)?
            .ok_or("Missing drawer collections")?;
        Ok(Self {
            orders,
            sales: Cents::round_half_even(sales).as_i64(),
            cash: Cents::round_half_even(cash).as_i64(),
            card: Cents::round_half_even(card).as_i64(),
            collections,
        })
    }

    fn save(&self, conn: &Connection, shift: &str) -> Result<(), String> {
        let value = serde_json::to_string(self).map_err(|e| e.to_string())?;
        crate::db::set_setting(conn, "shift_review_ledger", shift, &value)
    }
}

fn refresh_after_review(conn: &Connection, shift: &str, gift: bool) -> Result<bool, String> {
    let Some(saved) = crate::db::read_setting_strict(conn, "shift_review_ledger", shift)? else {
        return Ok(false);
    };
    let before: ReviewedShiftLedger = serde_json::from_str(&saved).map_err(|e| e.to_string())?;
    let now = ReviewedShiftLedger::read(conn, shift)?;
    if before == now {
        return Ok(true);
    }
    if let Some(mut block) = stored_net_collections(conn, shift)? {
        let mut changes = BTreeMap::<&str, (i64, i64)>::new();
        for (ledger, sign) in [(&before.collections, -1), (&now.collections, 1)] {
            for row in ledger["tenders"]
                .as_array()
                .ok_or("Missing shift tenders")?
            {
                let change = changes
                    .entry(row["tender"].as_str().ok_or("Missing tender")?)
                    .or_default();
                change.0 += sign * row["receivedCents"].as_i64().unwrap_or(0);
                change.1 += sign * row["refundedCents"].as_i64().unwrap_or(0);
            }
        }
        for (method, (received, refunded)) in changes {
            if received != 0 || refunded != 0 {
                adjust_collection(&mut block, method, received, refunded)?;
            }
        }
        let delta = |key: &str| {
            now.collections[key].as_i64().unwrap_or(0)
                - before.collections[key].as_i64().unwrap_or(0)
        };
        add_collection_cents(&mut block, "tips", delta("tipsCents"));
        for key in ["paymentCount", "refundCount"] {
            block[key] = json!(block[key].as_i64().unwrap_or(0) + delta(key));
        }
        crate::db::set_setting(conn, "shift_net_collections_v1", shift, &block.to_string())?;
    }
    // A gift close keeps its original sales snapshot and correction format.
    if !gift {
        conn.execute("UPDATE staff_shifts SET
            total_orders_count=COALESCE(total_orders_count,0)+?1,
            total_sales_amount_cents=COALESCE(total_sales_amount_cents,ROUND(total_sales_amount*100),0)+?2,
            total_sales_amount=(COALESCE(total_sales_amount_cents,ROUND(total_sales_amount*100),0)+?2)/100.0,
            total_cash_sales_cents=COALESCE(total_cash_sales_cents,ROUND(total_cash_sales*100),0)+?3,
            total_cash_sales=(COALESCE(total_cash_sales_cents,ROUND(total_cash_sales*100),0)+?3)/100.0,
            total_card_sales_cents=COALESCE(total_card_sales_cents,ROUND(total_card_sales*100),0)+?4,
            total_card_sales=(COALESCE(total_card_sales_cents,ROUND(total_card_sales*100),0)+?4)/100.0 WHERE id=?5",
            params![now.orders-before.orders, now.sales-before.sales, now.cash-before.cash, now.card-before.card, shift])
            .map_err(|e| e.to_string())?;
        conn.execute("UPDATE cash_drawer_sessions SET
            total_card_sales_cents=COALESCE(total_card_sales_cents,ROUND(total_card_sales*100),0)+?1,
            total_card_sales=(COALESCE(total_card_sales_cents,ROUND(total_card_sales*100),0)+?1)/100.0 WHERE staff_shift_id=?2",
            params![now.card-before.card, shift]).map_err(|e| e.to_string())?;
    }
    now.save(conn, shift)?;
    Ok(true)
}

fn reviewed_collections(
    conn: &Connection,
    shift_id: &str,
) -> Result<Vec<(String, i64, i64, i64)>, String> {
    let mut stmt=conn.prepare(
        "SELECT json_extract(setting_value,'$.tender'),SUM(json_extract(setting_value,'$.amount')),
                SUM(json_extract(setting_value,'$.tips')),SUM(json_extract(setting_value,'$.direction'))
         FROM local_settings WHERE setting_category='shift_review_collection'
           AND substr(setting_key,1,length(?1)+1)=?1 || ':' GROUP BY 1"
    ).map_err(|e|e.to_string())?;
    let rows = stmt
        .query_map([shift_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

fn add_collection_cents(value: &mut Value, key: &str, delta: i64) {
    let cents_key = format!("{key}Cents");
    let cents = value[cents_key.as_str()].as_i64().unwrap_or(0) + delta;
    value[cents_key] = json!(cents);
    value[key] = json!(Cents::new(cents).to_f64_dp2());
}

fn adjust_collection(
    block: &mut Value,
    method: &str,
    received: i64,
    refunded: i64,
) -> Result<(), String> {
    let tenders = block["tenders"]
        .as_array_mut()
        .ok_or("Missing shift tenders")?;
    let index = tenders
        .iter()
        .position(|row| row["tender"] == method)
        .unwrap_or_else(|| {
            tenders.push(json!({"tender":method}));
            tenders.len() - 1
        });
    let row = &mut tenders[index];
    add_collection_cents(row, "received", received);
    add_collection_cents(row, "refunded", refunded);
    add_collection_cents(row, "kept", received - refunded);
    add_collection_cents(block, "received", received);
    add_collection_cents(block, "refunded", refunded);
    add_collection_cents(block, "total", received - refunded);
    Ok(())
}

// The till adds the reviewed amounts only when reading the slip or day report.
// Rebuilding a queued close always reads the original block.
pub(crate) fn load_frozen_net_collections(
    conn: &Connection,
    shift_id: &str,
) -> Result<Option<Value>, String> {
    let Some(mut block) = stored_net_collections(conn, shift_id)? else {
        return Ok(None);
    };
    for (method, amount, tips, direction) in reviewed_collections(conn, shift_id)? {
        adjust_collection(&mut block, &method, amount, 0)?;
        add_collection_cents(&mut block, "tips", tips);
        block["paymentCount"] = json!(block["paymentCount"].as_i64().unwrap_or(0) + direction);
    }
    Ok(Some(block))
}

fn stored_net_collections(conn: &Connection, shift_id: &str) -> Result<Option<Value>, String> {
    crate::db::get_setting(conn, "shift_net_collections_v1", shift_id)
        .map(|saved| {
            serde_json::from_str(&saved).map_err(|e| format!("read frozen shift collections: {e}"))
        })
        .transpose()
}

/// What one shift received, gave back and kept, per payment method.
///
/// A driver's shift has no start bound. An order can be paid before the driver
/// checks in and handed to them afterwards, and its payment then names their
/// shift: that money is part of this shift (a driver who returned 16.10 of cash
/// had 10.00 here, 20/12/2026).
pub(crate) fn compute_shift_net_collections(
    conn: &Connection,
    shift_id: &str,
    role_type: &str,
    window_start: &str,
    window_end: &str,
) -> Result<Option<Value>, String> {
    let platform = crate::payments::platform_settlement_row_sql("op");
    let set_aside = crate::payment_review::set_aside_payment_sql("op");
    let role_filter = role_order_type_filter_sql(role_type, "o");
    // A receipt counts whatever happens to its order later: a cancelled order's
    // refund or void counts on the refunded side, so receipt and return net to zero.
    let received_sql = format!(
        "SELECT LOWER(TRIM(op.method)),
                COALESCE(op.amount_cents,CAST(ROUND(op.amount*100) AS INTEGER),0),
                COALESCE(op.tip_amount_cents,CAST(ROUND(op.tip_amount*100) AS INTEGER),0)
         FROM order_payments op JOIN orders o ON o.id=op.order_id
         JOIN staff_shifts ss ON ss.id=?1 AND ss.branch_id=o.branch_id
         WHERE COALESCE(NULLIF(TRIM(op.staff_shift_id),''),o.staff_shift_id)=?1
           AND (?4<>'driver' OR op.staff_shift_id=?1)
           AND op.status IN ('completed','refunded','partially_refunded','voided')
           AND NOT (COALESCE(op.payment_origin,'')='sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id,''))='')
           AND NOT {platform} AND NOT {set_aside}
           AND COALESCE(o.is_ghost,0)=0 AND COALESCE(o.is_test,0)=0 {role_filter}
           AND (?4='driver' OR julianday(COALESCE({DELIVERY_CASH_RETURNED_AT},op.created_at))>=julianday(?2))
           AND (julianday(COALESCE({DELIVERY_CASH_RETURNED_AT},op.created_at))<=julianday(?3)
                OR (op.staff_shift_id=?1 AND json_valid(op.metadata) AND json_extract(op.metadata,'$.support_actor') IS NOT NULL))"
    );
    let mut buckets = BTreeMap::<String, [i64; 2]>::new();
    let tender_key = |method: &str| match method {
        "cash" => "cash",
        "card" => "card",
        "twint" => "twint",
        _ => "other",
    };
    let mut payment_count = 0;
    let mut tips = 0;
    let mut stmt = conn
        .prepare(&received_sql)
        .map_err(|e| format!("prepare shift collections: {e}"))?;
    let rows = stmt
        .query_map(
            params![shift_id, window_start, window_end, role_type],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .map_err(|e| format!("read shift collections: {e}"))?;
    for row in rows {
        let (method, amount, tip) = row.map_err(|e| e.to_string())?;
        buckets.entry(tender_key(&method).to_string()).or_default()[0] += amount;
        tips += tip;
        payment_count += 1;
    }
    // Driver custody is separate unless a receipt names this driver's shift.
    if role_type == "driver" && payment_count == 0 {
        return Ok(None);
    }
    let refund_sql = format!(
        "SELECT LOWER(TRIM(COALESCE(NULLIF(TRIM(pa.refund_method),''),op.method,'other'))),
                COALESCE(pa.amount_cents,CAST(ROUND(pa.amount*100) AS INTEGER),0)
         FROM payment_adjustments pa JOIN orders o ON o.id=pa.order_id
         JOIN order_payments op ON op.id=pa.payment_id AND op.order_id=o.id
         JOIN staff_shifts ss ON ss.id=?1 AND ss.branch_id=o.branch_id
         WHERE COALESCE(NULLIF(TRIM(pa.staff_shift_id),''),NULLIF(TRIM(op.staff_shift_id),''),o.staff_shift_id)=?1
           AND pa.adjustment_type IN ('refund','void')
           AND (COALESCE(pa.imported_remote,0)=0 OR (pa.staff_shift_id=?1 AND pa.cash_handler='cashier_drawer'))
           AND NOT (COALESCE(op.payment_origin,'')='sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id,''))='')
           AND NOT {platform} AND NOT {set_aside}
           AND COALESCE(o.is_ghost,0)=0 AND COALESCE(o.is_test,0)=0 {role_filter}
           AND (?4='driver' OR julianday(pa.created_at)>=julianday(?2))
           AND (julianday(pa.created_at)<=julianday(?3)
                OR (pa.staff_shift_id=?1 AND pa.sync_state='applied'
                    AND (pa.adjustment_context='edit_settlement' OR pa.idempotency_key LIKE 'table-cancel:%')))"
    );
    let mut refund_count = 0;
    let mut stmt = conn
        .prepare(&refund_sql)
        .map_err(|e| format!("prepare shift returns: {e}"))?;
    let rows = stmt
        .query_map(
            params![shift_id, window_start, window_end, role_type],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .map_err(|e| format!("read shift returns: {e}"))?;
    for row in rows {
        let (method, amount) = row.map_err(|e| e.to_string())?;
        buckets.entry(tender_key(&method).to_string()).or_default()[1] += amount;
        refund_count += 1;
    }
    let mut received = 0;
    let mut refunded = 0;
    let tenders: Vec<Value> = ["cash", "card", "twint", "other"]
        .iter()
        .filter_map(|tender| {
            let [incoming, outgoing] = *buckets.get(*tender)?;
            received += incoming;
            refunded += outgoing;
            Some(json!({
                "tender":tender,
                "received":Cents::new(incoming).to_f64_dp2(),"receivedCents":incoming,
                "refunded":Cents::new(outgoing).to_f64_dp2(),"refundedCents":outgoing,
                "kept":Cents::new(incoming-outgoing).to_f64_dp2(),"keptCents":incoming-outgoing,
            }))
        })
        .collect();
    Ok(Some(json!({
        "version":1,"tenders":tenders,
        "received":Cents::new(received).to_f64_dp2(),"receivedCents":received,
        "refunded":Cents::new(refunded).to_f64_dp2(),"refundedCents":refunded,
        "total":Cents::new(received-refunded).to_f64_dp2(),"totalCents":received-refunded,
        "tips":Cents::new(tips).to_f64_dp2(),"tipsCents":tips,
        "paymentCount":payment_count,"refundCount":refund_count,
    })))
}

/// Collections are gross: refund payouts are deducted separately by the drawer.
/// Group before summing order totals so split payments never multiply a sale.
/// A driver's shift has no start bound, as in [`compute_shift_net_collections`].
fn compute_shift_close_totals(
    conn: &rusqlite::Connection,
    shift_id: &str,
    role_type: &str,
    window_start: &str,
    window_end: &str,
) -> Result<(i64, f64, f64, f64), String> {
    let financial_expr = business_day::order_financial_timestamp_expr("o");
    let sql = format!(
        "SELECT COUNT(*), COALESCE(SUM(cash), 0), COALESCE(SUM(card), 0), COALESCE(SUM(total), 0)
         FROM (
             SELECT o.id,
                 MAX(COALESCE(o.total_amount_cents, CAST(ROUND(o.total_amount * 100) AS INTEGER), 0)) AS total,
                 SUM(CASE WHEN op.method = 'cash' THEN COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER), 0) ELSE 0 END) AS cash,
                 SUM(CASE WHEN op.method = 'card' THEN COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER), 0) ELSE 0 END) AS card
             FROM orders o
             LEFT JOIN order_payments op ON op.order_id = o.id AND (op.status IN ('completed', 'refunded') AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = ''))
             WHERE COALESCE(op.staff_shift_id, o.staff_shift_id) = ?1
                 AND COALESCE(o.is_ghost, 0) = 0 AND COALESCE(o.is_test, 0) = 0
                 AND o.status NOT IN ('cancelled', 'canceled')
                 {}
                 AND ((op.id IS NOT NULL AND {}) OR
                      (op.id IS NULL AND (?2 IS NULL OR julianday({financial_expr})>=julianday(?2))
                        AND julianday({financial_expr})<=julianday(?3)))
             GROUP BY o.id
         )",
        role_order_type_filter_sql(role_type, "o"),
        shift_receipt_window()
    );
    conn.query_row(
        &sql,
        params![
            shift_id,
            (role_type != "driver").then_some(window_start),
            window_end
        ],
        |row| {
            Ok((
                row.get(0)?,
                Cents::new(row.get::<_, i64>(1)?).to_f64_dp2(),
                Cents::new(row.get::<_, i64>(2)?).to_f64_dp2(),
                Cents::new(row.get::<_, i64>(3)?).to_f64_dp2(),
            ))
        },
    )
    .map_err(|error| format!("query shift close totals: {error}"))
}

fn compute_shift_payment_totals_in_window(
    conn: &rusqlite::Connection,
    shift_id: &str,
    role_type: &str,
    window_start: Option<&str>,
    window_end: Option<&str>,
) -> Result<(i64, f64, f64, f64), String> {
    let financial_expr = business_day::order_financial_timestamp_expr("o");
    // A payment set aside as a possible duplicate is money nowhere: it never
    // adds the order to the count of the shift that took it (30/09/2026).
    let set_aside = crate::payment_review::set_aside_payment_sql("op");
    let sql = format!(
        "SELECT
            COUNT(DISTINCT o.id),
            COALESCE(SUM(CASE WHEN (op.status = 'completed' AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = '')) AND op.method = 'cash' THEN COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER), 0) ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN (op.status = 'completed' AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = '')) AND op.method = 'card' THEN COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER), 0) ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN (op.status = 'completed' AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = '')) THEN COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER), 0) ELSE 0 END), 0)
         FROM orders o
         LEFT JOIN order_payments op ON op.order_id = o.id AND NOT {set_aside}
         WHERE COALESCE(op.staff_shift_id, o.staff_shift_id) = ?1
           AND COALESCE(o.is_ghost, 0) = 0
           AND o.status NOT IN ('cancelled', 'canceled', 'refunded')
           {}
           AND ((op.id IS NOT NULL AND {}) OR
                (op.id IS NULL AND (?2 IS NULL OR julianday({financial_expr})>=julianday(?2))
                 AND (?3 IS NULL OR julianday({financial_expr})<=julianday(?3))))",
        role_order_type_filter_sql(role_type, "o"),
        shift_receipt_window()
    );
    conn.query_row(&sql, params![shift_id, window_start, window_end], |row| {
        Ok((
            row.get(0)?,
            Cents::new(row.get::<_, i64>(1)?).to_f64_dp2(),
            Cents::new(row.get::<_, i64>(2)?).to_f64_dp2(),
            Cents::new(row.get::<_, i64>(3)?).to_f64_dp2(),
        ))
    })
    .map_err(|e| format!("query shift payment totals: {e}"))
}

fn compute_shift_payment_totals(
    conn: &rusqlite::Connection,
    shift_id: &str,
    role_type: &str,
) -> Result<(i64, f64, f64, f64), String> {
    compute_shift_payment_totals_in_window(conn, shift_id, role_type, None, None)
}

/// Open courier previews and checkout read the current receipts. A mirrored
/// earning may arrive before its payment and retain a stale zero. Reading a
/// preview never settles the earning or rewrites a closed/transferred shift.
pub(crate) fn driver_earning_tender_cents(
    conn: &Connection,
    earning_id: &str,
    recorded_cash: i64,
    recorded_card: i64,
) -> Result<(i64, i64), String> {
    let live_order: Option<String> = conn
        .query_row(
            "SELECT de.order_id FROM driver_earnings de
             JOIN staff_shifts ss ON ss.id = de.staff_shift_id
             JOIN orders o ON o.id = de.order_id
             WHERE de.id = ?1 AND ss.status = 'active' AND ss.check_out_time IS NULL
               AND COALESCE(de.settled, 0) = 0 AND de.settled_at IS NULL AND COALESCE(de.is_transferred, 0) = 0
               AND ss.role_type = 'driver' AND ss.staff_id = de.driver_id
               AND ss.branch_id = de.branch_id AND o.branch_id = de.branch_id
               AND o.driver_id = de.driver_id AND o.order_type = 'delivery'
               AND COALESCE(o.is_ghost, 0) = 0",
            [earning_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("read current driver earning scope: {error}"))?;
    let Some(order_id) = live_order else {
        return Ok((recorded_cash, recorded_card));
    };
    let (_, cash, card, _) = crate::order_ownership::get_order_payment_totals(conn, &order_id)?;
    Ok((
        Cents::round_half_even(cash).as_i64(),
        Cents::round_half_even(card).as_i64(),
    ))
}

/// Receipts can arrive after a delivery is assigned. Only the background
/// observer repairs these snapshots. The payment and preview paths never
/// wait for this work, and checkout still freezes its own live totals.
pub(crate) fn repair_active_driver_earning_tenders(db: &DbState) -> Result<usize, String> {
    use crate::order_notice_recovery::observer_connection;
    use crate::support::critical_op;
    let gate = critical_op::global();
    if gate.active() || !db.db_path.is_file() {
        return Ok(0);
    }
    let pending = {
        let reader = observer_connection(&db.db_path, false)?;
        late_driver_receipts(&reader, None)?
    };
    if pending.is_empty() {
        return Ok(0);
    }

    let _binding = crate::repairs::acquire_terminal_binding_lease()?;
    let conn = observer_connection(&db.db_path, true)?;
    let mut repaired = 0;
    for (id, _) in pending {
        // Yield the writer between orders. A busy till or a failed enqueue
        // leaves the original snapshot intact for the next recovery pass.
        let Ok(permit) = gate.try_begin_support(true, None) else {
            break;
        };
        let tx = permit.begin_write_nowait(&conn)?;
        // Re-read identity, assignment, shift state and the ledger under the
        // writer reservation. The initial scan is only a hint.
        let Some((_, order)) = late_driver_receipts(&tx, Some(&id))?.pop() else {
            continue;
        };
        let now = Utc::now().to_rfc3339();
        if order_ownership::refresh_existing_driver_earning_payment_snapshot(&tx, &order, &now)?
            .as_deref()
            != Some(id.as_str())
        {
            continue;
        }
        let payload = order_ownership::build_driver_earning_sync_payload(&tx, &id)?;
        order_ownership::enqueue_or_refresh_driver_earning_sync_row(&tx, &id, &payload)?;
        tx.commit().map_err(|error| error.to_string())?;
        repaired += 1;
    }
    Ok(repaired)
}

fn late_driver_receipts(
    conn: &Connection,
    only: Option<&str>,
) -> Result<Vec<(String, String)>, String> {
    use crate::commands::settings::{
        TERMINAL_CONNECTION_REBIND_CANDIDATE_KEY, TERMINAL_CONNECTION_REBIND_PENDING_KEY,
    };
    let scope = crate::support::identity::local(conn)?;
    // Gross receipts only narrow the scan. The normal checkout reader below
    // owns refunds, platform money, collection attribution and currency rounding.
    let mut q = conn.prepare(&format!(
        "SELECT de.id, de.order_id,
                COALESCE(de.cash_collected_cents, CAST(ROUND(de.cash_collected*100) AS INTEGER), 0) AS saved_cash,
                COALESCE(de.card_amount_cents, CAST(ROUND(de.card_amount*100) AS INTEGER), 0) AS saved_card
         FROM staff_shifts s
         JOIN driver_earnings de ON de.staff_shift_id = s.id AND de.driver_id = s.staff_id
         JOIN orders o ON o.id = de.order_id AND o.driver_id = s.staff_id AND o.staff_shift_id = s.id
         WHERE (?1 IS NULL OR de.id = ?1)
           AND o.organization_id = ?2 AND o.branch_id = ?3 AND de.branch_id = ?3 AND s.branch_id = ?3
           AND s.terminal_id IN (?4, (SELECT NULLIF(TRIM(setting_value), '') FROM local_settings
                WHERE setting_category='terminal' AND setting_key='source_terminal_db_id'))
           AND NOT EXISTS (SELECT 1 FROM local_settings WHERE setting_category='sync'
                AND (setting_key=?5 OR (setting_key=?6 AND setting_value='1')))
           AND s.role_type='driver' AND s.status='active' AND s.check_out_time IS NULL
           AND COALESCE(de.settled,0)=0 AND de.settled_at IS NULL AND COALESCE(de.is_transferred,0)=0
           AND o.order_type='delivery' AND o.currency=s.currency AND de.currency=s.currency
           AND COALESCE(o.is_ghost,0)=0 AND COALESCE(o.is_test,0)=0
           AND o.status NOT IN ('cancelled','canceled','refunded','declined','rejected')
           AND saved_cash + saved_card < (
                SELECT SUM(COALESCE(p.amount_cents, CAST(ROUND(p.amount*100) AS INTEGER), 0))
                FROM order_payments p WHERE p.order_id=o.id AND p.status='completed'
                AND p.method IN ('cash','card') AND NOT {placeholder})",
        placeholder = crate::payments::placeholder_payment_sql("p"),
    )).map_err(|error| error.to_string())?;
    let rows = q
        .query_map(
            params![
                only,
                scope.organization_id,
                scope.branch_id,
                scope.terminal_id,
                TERMINAL_CONNECTION_REBIND_CANDIDATE_KEY,
                TERMINAL_CONNECTION_REBIND_PENDING_KEY
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )
        .map_err(|error| error.to_string())?;
    let mut pending = Vec::new();
    for row in rows {
        let (id, order, saved_cash, saved_card) = row.map_err(|error| error.to_string())?;
        let (cash, card) = driver_earning_tender_cents(conn, &id, saved_cash, saved_card)?;
        // A late receipt can add money. A missing mirror must never reduce it.
        if cash >= saved_cash && card >= saved_card && (cash, card) != (saved_cash, saved_card) {
            pending.push((id, order));
            if pending.len() == 8 {
                break;
            }
        }
    }
    Ok(pending)
}

/// Freeze the preview's receipt amounts only during an actual close, inside
/// its transaction. Subsequent closed-shift prints must retain those amounts.
fn freeze_driver_earning_tenders(
    conn: &Connection,
    shift_id: &str,
    now: &str,
) -> Result<(), String> {
    let mut stmt = conn.prepare(
        "SELECT id, COALESCE(cash_collected_cents,CAST(ROUND(cash_collected*100) AS INTEGER),0),
                    COALESCE(card_amount_cents,CAST(ROUND(card_amount*100) AS INTEGER),0)
         FROM driver_earnings WHERE staff_shift_id=?1
           AND COALESCE(settled,0)=0 AND COALESCE(is_transferred,0)=0"
    ).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([shift_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    for (id, saved_cash, saved_card) in rows {
        let (cash, card) = driver_earning_tender_cents(conn, &id, saved_cash, saved_card)?;
        if (cash, card) == (saved_cash, saved_card) {
            continue;
        }
        let method = if cash > 0 && card > 0 {
            "mixed"
        } else if card > 0 {
            "card"
        } else {
            "cash"
        };
        conn.execute(
            "UPDATE driver_earnings SET cash_collected=?1,cash_collected_cents=?2,
             card_amount=?3,card_amount_cents=?4,cash_to_return=?1,cash_to_return_cents=?2,
             payment_method=?5,updated_at=?6 WHERE id=?7",
            params![
                Cents::new(cash).to_f64_dp2(),
                cash,
                Cents::new(card).to_f64_dp2(),
                card,
                method,
                now,
                id
            ],
        )
        .map_err(|e| format!("freeze driver receipt totals: {e}"))?;
        let payload = crate::order_ownership::build_driver_earning_sync_payload(conn, &id)?;
        crate::order_ownership::enqueue_or_refresh_driver_earning_sync_row(conn, &id, &payload)?;
    }
    Ok(())
}

fn compute_driver_shift_earning_totals(
    conn: &Connection,
    shift_id: &str,
) -> Result<(i64, f64, f64, f64), String> {
    let mut stmt=conn.prepare("SELECT order_id,COALESCE(cash_collected_cents,CAST(ROUND(cash_collected*100) AS INTEGER),0),COALESCE(card_amount_cents,CAST(ROUND(card_amount*100) AS INTEGER),0),id FROM driver_earnings WHERE staff_shift_id=?1 AND COALESCE(settled,0)=0 AND COALESCE(is_transferred,0)=0").map_err(|e|e.to_string())?;
    let rows = stmt
        .query_map([shift_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    let (mut cash, mut card) = (0, 0);
    for (order, saved_cash, saved_card, earning_id) in &rows {
        let (original_cash, original_card) =
            driver_earning_tender_cents(conn, earning_id, *saved_cash, *saved_card)?;
        cash += (original_cash
            - crate::staff_cash_returns::sum(conn, Some(order), Some(shift_id))?)
        .max(0);
        card += original_card;
    }
    Ok((
        rows.len() as i64,
        Cents::new(cash).to_f64_dp2(),
        Cents::new(card).to_f64_dp2(),
        Cents::new(cash + card).to_f64_dp2(),
    ))
}

/// The completed cash and card money of one order, for a courier earning.
/// Founder's rule (30/09/2026): only payment rows count. An order with no row
/// used to be taken as its whole total in cash; it now carries nothing.
fn compute_shift_payment_totals_for_order(
    conn: &rusqlite::Connection,
    order_id: &str,
) -> Result<(i64, f64, f64, f64), String> {
    // The same courier money as assignment (`get_order_payment_totals`):
    // only a refund the courier handed back lowers the courier's cash, a
    // placeholder row is no money, and platform-held money is never the
    // courier's (item D9, round 2).
    let (_, cash, card, total) = crate::order_ownership::get_order_payment_totals(conn, order_id)?;
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM order_payments WHERE order_id = ?1",
            params![order_id],
            |row| row.get(0),
        )
        .map_err(|e| format!("query order payment totals: {e}"))?;
    Ok((count, cash, card, total))
}

fn compute_shift_cash_collected(
    conn: &rusqlite::Connection,
    shift_id: &str,
    role_type: &str,
) -> Result<f64, String> {
    if is_waiter_role(role_type) {
        return crate::staff_cash_returns::waiter_cash(conn, shift_id, None)
            .map(|cents| Cents::new(cents).to_f64_dp2());
    }
    if role_type == "driver" {
        let (earning_count, driver_cash_collected, _, _) =
            compute_driver_shift_earning_totals(conn, shift_id)?;
        if earning_count > 0 {
            return Ok(driver_cash_collected);
        }
    }

    let (_, cash_collected, _, _) = compute_shift_payment_totals(conn, shift_id, role_type)?;
    Ok(cash_collected)
}

fn resolve_cashier_drawer_for_staff_return(
    conn: &rusqlite::Connection,
    staff_shift_id: &str,
    branch_id: &str,
    terminal_id: &str,
) -> Result<Option<(String, String)>, String> {
    let assigned_cashier_shift_id: Option<String> = conn
        .query_row(
            "SELECT transferred_to_cashier_shift_id FROM staff_shifts WHERE id = ?1",
            params![staff_shift_id],
            |row| row.get(0),
        )
        .ok()
        .flatten();

    if let Some(cashier_shift_id) = assigned_cashier_shift_id {
        let assigned_drawer = conn
            .query_row(
                "SELECT id FROM cash_drawer_sessions
                 WHERE staff_shift_id = ?1
                   AND closed_at IS NULL
                 LIMIT 1",
                params![cashier_shift_id],
                |row| row.get::<_, String>(0),
            )
            .ok();

        if let Some(drawer_id) = assigned_drawer {
            return Ok(Some((cashier_shift_id, drawer_id)));
        }
    }

    find_active_cashier_assignment(conn, branch_id, terminal_id)
}

fn require_same_recorded_shift_currency(
    conn: &Connection,
    source: &str,
    target: &str,
) -> Result<(), String> {
    if recorded_operating_currency(conn, "staff_shifts", source)?
        != recorded_operating_currency(conn, "staff_shifts", target)?
    {
        return Err("SHIFT_CURRENCY_MISMATCH: cash cannot transfer between different or unknown shift currencies".to_string());
    }
    Ok(())
}

/// Transfer active driver/server shifts currently assigned to this cashier.
///
/// Marks each shift as transfer-pending and returns its opening cash total for
/// diagnostics. No drawer cash moves until the staff member actually returns.
fn transfer_active_cash_staff(
    conn: &rusqlite::Connection,
    branch_id: &str,
    terminal_id: &str,
    closing_cashier_shift_id: &str,
    now: &str,
) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(
            // W4b-ii: cents-with-real-fallback shim (removed in 4e).
            "SELECT id,
                    COALESCE(opening_cash_amount_cents, CAST(ROUND(opening_cash_amount * 100) AS INTEGER), 0)
             FROM staff_shifts
             WHERE role_type IN ('driver', 'server')
               AND status = 'active'
                AND COALESCE(is_transfer_pending, 0) = 0
               AND (
                    transferred_to_cashier_shift_id = ?1
                    OR (
                        transferred_to_cashier_shift_id IS NULL
                        AND branch_id = ?2
                        AND terminal_id = ?3
                    )
               )",
        )
        .map_err(|e| format!("prepare transfer staff query: {e}"))?;

    let drivers: Vec<(String, f64)> = stmt
        .query_map(
            params![closing_cashier_shift_id, branch_id, terminal_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    Cents::new(row.get::<_, i64>(1).unwrap_or(0)).to_f64_dp2(),
                ))
            },
        )
        .map_err(|e| format!("query active cash staff: {e}"))?
        .filter_map(|r| r.ok())
        .collect();

    // A new cashier must open in the current store unit. If it changed, an
    // inherited original wallet could no longer be claimed safely. Settle it
    // against this still-open original drawer before closing the cashier.
    if !drivers.is_empty() {
        let original = recorded_operating_currency(conn, "staff_shifts", closing_cashier_shift_id)?;
        let current = require_operating_currency(conn, branch_id).ok();
        if original.is_none() || original != current {
            return Err("SHIFT_CURRENCY_SETTLEMENT_REQUIRED: Settle active driver and server cash in the original currency before closing this cashier shift".to_string());
        }
    }

    let mut total_starting = 0.0;

    for (driver_shift_id, opening_cash) in &drivers {
        require_same_recorded_shift_currency(conn, driver_shift_id, closing_cashier_shift_id)?;
        // During transfer the driver's preview reads the saved amounts.
        freeze_driver_earning_tenders(conn, driver_shift_id, now)?;
        conn.execute(
            "UPDATE staff_shifts SET
                is_transfer_pending = 1,
                transferred_to_cashier_shift_id = NULL,
                updated_at = ?1
             WHERE id = ?2",
            params![now, driver_shift_id],
        )
        .map_err(|e| format!("mark staff transfer pending: {e}"))?;

        conn.execute(
            "UPDATE driver_earnings SET
                is_transferred = 1,
                updated_at = ?1
             WHERE staff_shift_id = ?2",
            params![now, driver_shift_id],
        )
        .map_err(|e| format!("mark driver earnings transferred: {e}"))?;

        // Wave 5 Session 6: transfer-pending staff_shifts update routes
        // through parity's module_type="shifts" endpoint.
        let mut sync_payload = serde_json::json!({
            "shiftId": driver_shift_id,
            "isTransferPending": true,
            "transferredToCashierShiftId": null,
        });
        append_recorded_operating_currency(
            conn,
            "staff_shifts",
            driver_shift_id,
            &mut sync_payload,
        )?;

        sync_queue::enqueue_payload_item(
            conn,
            "staff_shifts",
            driver_shift_id,
            "UPDATE",
            &sync_payload,
            Some(1),
            Some("shifts"),
            Some("manual"),
            Some(1),
        )
        .map_err(|e| format!("enqueue staff transfer sync: {e}"))?;

        total_starting += opening_cash;
        info!(
            driver_shift = %driver_shift_id,
            opening_cash = %opening_cash,
            "Driver marked as transfer pending"
        );
    }

    if !drivers.is_empty() {
        info!(
            count = drivers.len(),
            total_starting = %total_starting,
            "Transferred active cash-return staff to next cashier"
        );
    }

    let mut passed_on: Vec<_> = drivers.into_iter().map(|(id, _)| id).collect();
    passed_on.sort_unstable();
    Ok(passed_on)
}

/// Claim transfer-pending driver/server shifts for a new cashier.
///
/// The receiving cashier becomes responsible for the eventual return, but does not
/// inherit a new negative float because the money was already given by the previous cashier.
pub(crate) fn transferred_cash_staff_to_claim(
    conn: &Connection,
    branch_id: &str,
    terminal_id: &str,
) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id
             FROM staff_shifts
             WHERE branch_id = ?1
               AND role_type IN ('driver', 'server')
                AND status = 'active'
               AND is_transfer_pending = 1
             ORDER BY
               CASE WHEN terminal_id = ?2 THEN 0 ELSE 1 END,
               check_in_time ASC",
        )
        .map_err(|e| format!("prepare claim transferred staff query: {e}"))?;

    let drivers = stmt
        .query_map(params![branch_id, terminal_id], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|e| format!("query transferred staff: {e}"))?
        .filter_map(|r| r.ok())
        .collect();
    Ok(drivers)
}

fn claim_transferred_cash_staff(
    conn: &rusqlite::Connection,
    branch_id: &str,
    terminal_id: &str,
    new_cashier_shift_id: &str,
    now: &str,
    support_organization_id: Option<&str>,
) -> Result<usize, String> {
    let drivers = transferred_cash_staff_to_claim(conn, branch_id, terminal_id)?;
    for driver_shift_id in &drivers {
        require_same_recorded_shift_currency(conn, driver_shift_id, new_cashier_shift_id)?;
        conn.execute(
            "UPDATE staff_shifts SET
                transferred_to_cashier_shift_id = ?1,
                is_transfer_pending = 0,
                updated_at = ?2
             WHERE id = ?3",
            params![new_cashier_shift_id, now, driver_shift_id],
        )
        .map_err(|e| format!("claim transferred staff: {e}"))?;

        // Earnings move with the active driver wallet. The handoff temporarily
        // marks them transferred so the closing cashier no longer owns them;
        // claiming the driver must reactivate the same earnings for the
        // receiving cashier, otherwise the driver's expected return omits all
        // pre-handoff cash deliveries.
        conn.execute(
            "UPDATE driver_earnings SET
                is_transferred = 0,
                updated_at = ?1
             WHERE staff_shift_id = ?2
               AND COALESCE(settled, 0) = 0",
            params![now, driver_shift_id],
        )
        .map_err(|e| format!("reactivate claimed driver earnings: {e}"))?;

        // Wave 5 Session 6: claim-transferred staff_shifts update routes
        // through parity's module_type="shifts" endpoint.
        let mut sync_payload = serde_json::json!({
            "shiftId": driver_shift_id,
            "transferredToCashierShiftId": new_cashier_shift_id,
            "isTransferPending": false,
        });
        append_recorded_operating_currency(
            conn,
            "staff_shifts",
            driver_shift_id,
            &mut sync_payload,
        )?;

        sync_queue::enqueue_shift_payload(
            conn,
            driver_shift_id,
            "UPDATE",
            &sync_payload,
            support_organization_id,
        )
        .map_err(|e| format!("enqueue staff claim sync: {e}"))?;
        info!(
            staff_shift = %driver_shift_id,
            new_cashier = %new_cashier_shift_id,
            "Transferred staff claimed by new cashier"
        );
    }

    Ok(drivers.len())
}

pub(crate) fn build_cashier_staff_checkout_rows(
    conn: &rusqlite::Connection,
    cashier_shift_id: &str,
    branch_id: &str,
    terminal_id: &str,
    cashier_check_in_time: &str,
    cashier_check_out_time: Option<&str>,
) -> Result<Vec<Value>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT ss.id, ss.staff_id, ss.staff_name, ss.role_type, ss.status,
                    ss.opening_cash_amount, ss.check_in_time, ss.check_out_time
             FROM staff_shifts ss
             WHERE ss.role_type IN ('driver', 'server')
               AND ss.status IN ('active', 'closed')
               AND COALESCE(ss.is_transfer_pending, 0) = 0
               AND (
                    ss.transferred_to_cashier_shift_id = ?1
                    OR (
                        ss.transferred_to_cashier_shift_id IS NULL
                        AND ss.branch_id = ?2
                        AND ss.terminal_id = ?3
                        AND ss.check_in_time >= ?4
                        AND (?5 IS NULL OR ss.check_in_time <= ?5)
                    )
               )
             ORDER BY ss.check_in_time ASC",
        )
        .map_err(|e| format!("prepare cashier staff rows: {e}"))?;

    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        String,
        String,
        Option<String>,
        String,
        String,
        f64,
        String,
        Option<String>,
    )> = stmt
        .query_map(
            params![
                cashier_shift_id,
                branch_id,
                terminal_id,
                cashier_check_in_time,
                cashier_check_out_time
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, f64>(5).unwrap_or(0.0),
                    row.get::<_, String>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            },
        )
        .map_err(|e| format!("query cashier staff rows: {e}"))?
        .filter_map(|r| r.ok())
        .collect();

    let mut result = Vec::new();
    for (
        staff_shift_id,
        staff_id,
        staff_name,
        role_type,
        status,
        opening_cash_amount,
        check_in_time,
        check_out_time,
    ) in rows
    {
        let (order_count, cash_collected, card_amount, total_amount) = if role_type == "driver" {
            compute_driver_shift_earning_totals(conn, &staff_shift_id)?
        } else {
            compute_shift_payment_totals_in_window(
                conn,
                &staff_shift_id,
                &role_type,
                Some(check_in_time.as_str()),
                check_out_time.as_deref(),
            )?
        };
        let expenses = compute_shift_expenses_total_in_window(
            conn,
            &staff_shift_id,
            Some(check_in_time.as_str()),
            check_out_time.as_deref(),
        );
        let tips_received = if role_type == "driver" {
            compute_driver_shift_tip_total_in_window(
                conn,
                &staff_shift_id,
                Some(check_in_time.as_str()),
                check_out_time.as_deref(),
            )?
        } else {
            0.0
        };
        let amount_to_return = if role_type == "driver" {
            calculate_driver_return(opening_cash_amount, cash_collected, expenses, tips_received)
        } else {
            opening_cash_amount + cash_collected - expenses
        };
        let display_name = staff_name.clone().unwrap_or_else(|| staff_id.clone());

        result.push(serde_json::json!({
            "shift_id": staff_shift_id,
            "driver_id": staff_id,
            "driver_name": display_name,
            "staff_id": staff_id,
            "staff_name": staff_name,
            "role": role_type,
            "role_type": role_type,
            "status": status,
            "starting_amount": opening_cash_amount,
            "cash_collected": cash_collected,
            "card_amount": card_amount,
            "total_amount": total_amount,
            "order_count": order_count,
            "expenses": expenses,
            "tips_received": tips_received,
            "amount_to_return": amount_to_return,
            "check_in_time": check_in_time,
            "check_out_time": check_out_time,
        }));
    }

    Ok(result)
}

fn build_cashier_order_history(
    conn: &rusqlite::Connection,
    cashier_shift_id: &str,
    cashier_check_in_time: &str,
    cashier_check_out_time: Option<&str>,
) -> Result<Vec<Value>, String> {
    let order_financial_expr = business_day::order_financial_timestamp_expr("o");
    // W6: derive payment method from `order_payments` instead of the
    // dropped `orders.payment_method` column. Matches the semantic of
    // `payments::derive_payment_method` (multi-method = "split").
    // The cashier UI consumes this value directly as the
    // presentation label.
    // W4b-ii: cents-with-real-fallback shim (removed in 4e).
    // The staff-facing number first, as the order grid reads it (founder 01/11).
    let sql = format!(
        "SELECT
                o.id,
                COALESCE(NULLIF(TRIM(o.display_order_number), ''), o.order_number),
                o.created_at,
                COALESCE(o.order_type, 'dine-in'),
                o.table_number,
                o.customer_name,
                o.status,
                COALESCE(o.total_amount_cents, CAST(ROUND(o.total_amount * 100) AS INTEGER), 0),
                COALESCE((
                    SELECT CASE
                        WHEN COUNT(DISTINCT LOWER(TRIM(method))) > 1
                          THEN 'split'
                        ELSE LOWER(TRIM(MIN(method)))
                    END
                    FROM order_payments op2
                    WHERE op2.order_id = o.id
                      AND op2.status = 'completed'
                      AND TRIM(COALESCE(op2.method, '')) != ''
                ), 'pending'),
                COALESCE((
                    SELECT SUM(COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER)))
                    FROM order_payments op
                    WHERE op.order_id = o.id
                      AND (op.status = 'completed' AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = ''))
                      AND op.method = 'cash'
                ), 0),
                COALESCE((
                    SELECT SUM(COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER)))
                    FROM order_payments op
                    WHERE op.order_id = o.id
                      AND (op.status = 'completed' AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = ''))
                      AND op.method = 'card'
                ), 0)
         FROM orders o
         WHERE o.staff_shift_id = ?1
           AND COALESCE(o.is_ghost, 0) = 0
           AND (({order_financial_expr} >= ?2 AND (?3 IS NULL OR {order_financial_expr} <= ?3))
             OR EXISTS (SELECT 1 FROM order_payments op WHERE op.order_id=o.id
                AND julianday({DELIVERY_CASH_RETURNED_AT})>=julianday(?2)
                AND (?3 IS NULL OR julianday({DELIVERY_CASH_RETURNED_AT})<=julianday(?3))))
         ORDER BY {order_financial_expr} DESC, o.created_at DESC"
    );

    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("prepare cashier order history: {e}"))?;

    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        String,
        Option<String>,
        String,
        String,
        Option<String>,
        Option<String>,
        String,
        f64,
        String,
        f64,
        f64,
    )> = stmt
        .query_map(
            params![
                cashier_shift_id,
                cashier_check_in_time,
                cashier_check_out_time
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, String>(6)?,
                    Cents::new(row.get::<_, i64>(7).unwrap_or(0)).to_f64_dp2(),
                    row.get::<_, String>(8)?,
                    Cents::new(row.get::<_, i64>(9).unwrap_or(0)).to_f64_dp2(),
                    Cents::new(row.get::<_, i64>(10).unwrap_or(0)).to_f64_dp2(),
                ))
            },
        )
        .map_err(|e| format!("query cashier order history: {e}"))?
        .filter_map(|row| row.ok())
        .collect();

    Ok(rows
        .into_iter()
        .map(
            |(
                order_id,
                order_number,
                created_at,
                order_type,
                table_number,
                customer_name,
                status,
                total_amount,
                payment_method,
                cash_amount,
                card_amount,
            )| {
                serde_json::json!({
                    "order_id": order_id,
                    "order_number": order_number,
                    "created_at": created_at,
                    "order_type": order_type,
                    "table_number": table_number,
                    "customer_name": customer_name,
                    "status": status,
                    "total_amount": total_amount,
                    "payment_method": payment_method,
                    "cash_amount": cash_amount,
                    "card_amount": card_amount,
                })
            },
        )
        .collect())
}

fn build_inherited_cash_staff_rows(
    conn: &rusqlite::Connection,
    cashier_shift_id: &str,
    cashier_check_in_time: &str,
    role_type: &str,
) -> Result<Vec<Value>, String> {
    let mut stmt = conn
        .prepare(
            // W4b-ii: cents-with-real-fallback shim (removed in 4e).
            "SELECT ss.id, ss.staff_id, ss.staff_name,
                    COALESCE(ss.opening_cash_amount_cents, CAST(ROUND(ss.opening_cash_amount * 100) AS INTEGER), 0),
                    ss.check_in_time
             FROM staff_shifts ss
             WHERE ss.transferred_to_cashier_shift_id = ?1
               AND ss.role_type = ?2
               AND ss.status = 'active'
               AND ss.check_in_time < ?3
             ORDER BY ss.check_in_time ASC",
        )
        .map_err(|e| format!("prepare inherited staff rows: {e}"))?;

    let rows: Vec<(String, String, Option<String>, f64, String)> = stmt
        .query_map(
            params![cashier_shift_id, role_type, cashier_check_in_time],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    Cents::new(row.get::<_, i64>(3).unwrap_or(0)).to_f64_dp2(),
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .map_err(|e| format!("query inherited staff rows: {e}"))?
        .filter_map(|r| r.ok())
        .collect();

    let mut result = Vec::new();
    for (staff_shift_id, staff_id, staff_name, opening_amount, check_in_time) in rows {
        let (_, cash_collected, card_amount, total_amount) = if role_type == "driver" {
            compute_driver_shift_earning_totals(conn, &staff_shift_id)?
        } else {
            compute_shift_payment_totals_in_window(
                conn,
                &staff_shift_id,
                role_type,
                Some(check_in_time.as_str()),
                None,
            )?
        };
        let expenses = compute_shift_expenses_total_in_window(
            conn,
            &staff_shift_id,
            Some(check_in_time.as_str()),
            None,
        );
        let tips_received = if role_type == "driver" {
            compute_driver_shift_tip_total_in_window(
                conn,
                &staff_shift_id,
                Some(&check_in_time),
                None,
            )?
        } else {
            0.0
        };
        let net_cash_amount = if role_type == "driver" {
            calculate_driver_return(opening_amount, cash_collected, expenses, tips_received)
        } else {
            opening_amount + cash_collected - expenses
        };
        let display_name = staff_name.clone().unwrap_or_else(|| staff_id.clone());

        result.push(serde_json::json!({
            "shift_id": staff_shift_id,
            "driver_id": staff_id,
            "driver_name": display_name,
            "staff_id": staff_id,
            "staff_name": staff_name,
            "role_type": role_type,
            "starting_amount": opening_amount,
            "check_in_time": check_in_time,
            "cash_collected": cash_collected,
            "card_amount": card_amount,
            "total_amount": total_amount,
            "expenses": expenses,
            "tips_received": tips_received,
            "net_cash_amount": net_cash_amount,
        }));
    }

    Ok(result)
}

fn load_cashier_staff_payments(
    conn: &rusqlite::Connection,
    cashier_shift_id: &str,
) -> Result<Vec<Value>, String> {
    ensure_staff_payments_table(conn)?;

    let mut stmt = conn
        .prepare(
            "SELECT sp.id, sp.cashier_shift_id, sp.paid_to_staff_id, sp.amount, sp.payment_type,
                    sp.notes, sp.created_at, sp.updated_at,
                    (SELECT ss.staff_name
                     FROM staff_shifts ss
                     WHERE ss.staff_id = sp.paid_to_staff_id
                     ORDER BY ss.check_in_time DESC
                     LIMIT 1) AS staff_name,
                    (SELECT ss.role_type
                     FROM staff_shifts ss
                     WHERE ss.staff_id = sp.paid_to_staff_id
                     ORDER BY ss.check_in_time DESC
                     LIMIT 1) AS role_type,
                    (SELECT ss.check_in_time
                     FROM staff_shifts ss
                     WHERE ss.staff_id = sp.paid_to_staff_id
                     ORDER BY ss.check_in_time DESC
                     LIMIT 1) AS check_in_time,
                    (SELECT ss.check_out_time
                     FROM staff_shifts ss
                     WHERE ss.staff_id = sp.paid_to_staff_id
                     ORDER BY ss.check_in_time DESC
                     LIMIT 1) AS check_out_time, sp.currency
             FROM staff_payments sp
             WHERE sp.cashier_shift_id = ?1
             ORDER BY sp.created_at DESC",
        )
        .map_err(|e| format!("prepare staff payments: {e}"))?;

    let payments = stmt
        .query_map(params![cashier_shift_id], |row| {
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "cashier_shift_id": row.get::<_, String>(1)?,
                "staff_id": row.get::<_, String>(2)?,
                "paid_to_staff_id": row.get::<_, String>(2)?,
                "paid_by_cashier_shift_id": row.get::<_, String>(1)?,
                "staff_name": row.get::<_, Option<String>>(8)?,
                "role_type": row.get::<_, Option<String>>(9)?,
                "amount": row.get::<_, f64>(3)?,
                "payment_type": row.get::<_, String>(4)?,
                "notes": row.get::<_, Option<String>>(5)?,
                "description": row.get::<_, Option<String>>(5)?.unwrap_or_default(),
                "created_at": row.get::<_, String>(6)?,
                "updated_at": row.get::<_, String>(7)?,
                "check_in_time": row.get::<_, Option<String>>(10)?,
                "check_out_time": row.get::<_, Option<String>>(11)?,
                "currency": row.get::<_, Option<String>>(12)?,
            }))
        })
        .map_err(|e| format!("query staff payments: {e}"))?
        .filter_map(|r| r.ok())
        .collect::<Vec<Value>>();

    Ok(payments)
}

fn build_waiter_tables(conn: &rusqlite::Connection, shift_id: &str) -> Result<Vec<Value>, String> {
    // W6: derive payment_method per order from `order_payments` instead
    // of reading the dropped `orders.payment_method` column. The table-
    // level `payment_method` emitted below at the end of this function
    // is independently computed from cash+card sums and is unaffected.
    let mut stmt = conn
        .prepare(
            // W4b-ii: cents-with-real-fallback shim (removed in 4e).
            "SELECT o.id, COALESCE(NULLIF(TRIM(o.display_order_number), ''), o.order_number),
                    COALESCE(o.table_number, 'Mobile POS') AS table_number,
                    COALESCE(o.total_amount_cents, CAST(ROUND(o.total_amount * 100) AS INTEGER), 0),
                    COALESCE((
                        SELECT CASE
                            WHEN COUNT(DISTINCT LOWER(TRIM(method))) > 1
                              THEN 'split'
                            ELSE LOWER(TRIM(MIN(method)))
                        END
                        FROM order_payments op2
                        WHERE op2.order_id = o.id
                          AND (op2.status = 'completed' OR (o.status IN ('cancelled','canceled') AND op2.status='refunded'))
                          AND TRIM(COALESCE(op2.method, '')) != ''
                    ), 'pending'),
                    o.status,
                    COALESCE((
                        SELECT SUM(COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER)))
                        FROM order_payments op
                        WHERE op.order_id = o.id
                          AND (op.status = 'completed' AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = ''))
                          AND op.method = 'cash'
                    ), 0) AS cash_amount,
                    COALESCE((
                        SELECT SUM(COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER)))
                        FROM order_payments op
                        WHERE op.order_id = o.id
                          AND (op.status = 'completed' AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = ''))
                          AND op.method = 'card'
                    ), 0) AS card_amount
             FROM orders o
             WHERE o.staff_shift_id = ?1
               AND COALESCE(o.is_ghost, 0) = 0
               AND COALESCE(o.order_type, 'dine-in') != 'delivery'
             ORDER BY table_number ASC, o.created_at ASC",
        )
        .map_err(|e| format!("prepare waiter tables: {e}"))?;

    #[allow(clippy::type_complexity)]
    let orders: Vec<(
        String,
        Option<String>,
        String,
        f64,
        String,
        String,
        f64,
        f64,
    )> = stmt
        .query_map(params![shift_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
                Cents::new(row.get::<_, i64>(3).unwrap_or(0)).to_f64_dp2(),
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                Cents::new(row.get::<_, i64>(6).unwrap_or(0)).to_f64_dp2(),
                Cents::new(row.get::<_, i64>(7).unwrap_or(0)).to_f64_dp2(),
            ))
        })
        .map_err(|e| format!("query waiter tables: {e}"))?
        .filter_map(|r| r.ok())
        .collect();

    let mut tables: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for (
        order_id,
        order_number,
        table_number,
        total_amount,
        payment_method,
        status,
        _cash_amount,
        card_amount,
    ) in orders
    {
        let cash_amount = Cents::new(crate::staff_cash_returns::waiter_cash(
            conn,
            shift_id,
            Some(&order_id),
        )?)
        .to_f64_dp2();
        tables
            .entry(table_number.clone())
            .or_default()
            .push(serde_json::json!({
                "id": order_id,
                "order_id": order_id,
                "order_number": order_number,
                "total_amount": total_amount,
                "payment_method": payment_method,
                "status": status,
                "cash_amount": cash_amount,
                "card_amount": card_amount,
            }));
    }

    let mut result = Vec::new();
    for (table_number, orders) in tables {
        let order_count = orders.len() as i64;
        let total_amount: f64 = orders
            .iter()
            .filter(|order| !matches!(order["status"].as_str(), Some("cancelled" | "canceled")))
            .map(|order| order["total_amount"].as_f64().unwrap_or(0.0))
            .sum();
        let cash_amount: f64 = orders
            .iter()
            .map(|order| order["cash_amount"].as_f64().unwrap_or(0.0))
            .sum();
        let card_amount: f64 = orders
            .iter()
            .filter(|order| !matches!(order["status"].as_str(), Some("cancelled" | "canceled")))
            .map(|order| order["card_amount"].as_f64().unwrap_or(0.0))
            .sum();
        // W6: align the table-level method label with the new canonical
        // vocabulary — "split" for mixed cash+card (was "mixed" pre-W6).
        let payment_method = if cash_amount > 0.0 && card_amount > 0.0 {
            "split"
        } else if card_amount > 0.0 {
            "card"
        } else {
            "cash"
        };

        result.push(serde_json::json!({
            "table_number": table_number,
            "order_count": order_count,
            "total_amount": total_amount,
            "cash_amount": cash_amount,
            "card_amount": card_amount,
            "payment_method": payment_method,
            "orders": orders,
        }));
    }

    Ok(result)
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Execute a shift query and return the first row as JSON, or null if not found.
fn query_shift(
    conn: &rusqlite::Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Value, String> {
    let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
    let col_count = stmt.column_count();
    let col_names: Vec<String> = (0..col_count)
        .map(|i| stmt.column_name(i).unwrap_or("?").to_string())
        .collect();

    let result = stmt.query_row(params, |row| {
        let mut obj = serde_json::Map::new();
        for (i, name) in col_names.iter().enumerate() {
            let val = row_value_at(row, i);
            // Keep raw snake_case column names — frontend expects them
            obj.insert(name.clone(), val);
        }
        Ok(Value::Object(obj))
    });

    match result {
        Ok(shift) => Ok(shift),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(Value::Null),
        Err(e) => {
            warn!("shift query error: {e}");
            Err(format!("shift query: {e}"))
        }
    }
}

/// Extract a column value from a row using SQLite's actual stored type.
/// Uses `get_ref` to avoid i64/f64 coercion issues where REAL values
/// like 100.0 would be returned as integer 100.
fn row_value_at(row: &rusqlite::Row, idx: usize) -> Value {
    use rusqlite::types::ValueRef;
    match row.get_ref(idx) {
        Ok(ValueRef::Integer(v)) => Value::Number(serde_json::Number::from(v)),
        Ok(ValueRef::Real(v)) => serde_json::json!(v),
        Ok(ValueRef::Text(v)) => Value::String(String::from_utf8_lossy(v).into_owned()),
        Ok(ValueRef::Null) => Value::Null,
        Ok(ValueRef::Blob(_)) => Value::Null,
        Err(_) => Value::Null,
    }
}

fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(String::from)
}

fn sanitize_database_uuid(value: Option<String>) -> Option<String> {
    value.and_then(|raw| {
        let trimmed = raw.trim();
        if trimmed.is_empty() || Uuid::parse_str(trimmed).is_err() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn num_field(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(Value::as_f64)
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use rusqlite::{params, Connection};
    use serde_json::Value;

    mod box_tip_driver_scenarios {
        include!("box_tip_driver_scenarios.rs");
    }

    #[test]
    fn driver_collections_count_a_cancelled_delivery_once_even_with_retained_cash() {
        let mut tally = DriverDeliveriesTally::default();
        for (status, cents) in [("delivered", 1200), ("cancelled", 800)] {
            let delivery: DriverCheckoutDelivery = serde_json::from_value(serde_json::json!({
                "id": status, "order_id": status, "status": status, "total_amount_cents": cents,
                "delivery_fee_cents": 0, "tip_amount_cents": 0, "total_earning_cents": 0,
                "cash_collected_cents": cents, "card_amount_cents": 0,
                "original_cash_collected_cents": cents, "cash_returned_to_cashier_cents": 0
            }))
            .unwrap();
            tally.add(&delivery, DeliveryOtherMoney::default());
        }
        let summary = tally.settle(20.0, 0.0, 0.0, 40.0);
        assert_eq!(summary.deliveries, 1);
        assert_eq!(summary.cancelled.as_ref().unwrap().orders, 1);
        assert_eq!(summary.tender_cents("cash"), 2000);
        assert_eq!(summary.tenders[0].orders, 2);
    }

    const TEST_MANAGER_UUID: &str = "11111111-1111-4111-8111-111111111111";

    fn rule10_fixture() -> (DbState, String, String) {
        let (db, a, at) = cashier_cancellation_ledger_fixture();
        let b = "rule10-b".to_string();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute("INSERT INTO staff_shifts(id,staff_id,branch_id,terminal_id,role_type,status,check_in_time,opening_cash_amount,currency,created_at,updated_at) VALUES(?1,'b','cash-ledger-branch','cash-ledger-terminal','cashier','active',?2,0,'EUR',?2,?2)", params![b, at]).unwrap();
            conn.execute("INSERT INTO orders(id,branch_id,items,order_type,total_amount,total_amount_cents,status,payment_status,staff_shift_id,currency,created_at,updated_at) VALUES('rule10-order','cash-ledger-branch','[]','dine-in',100,10000,'completed','paid',?1,'EUR',?2,?2)", params![a, at]).unwrap();
            for (id, shift, method, cents) in [
                ("rule10-a", &a, "cash", 4000),
                ("rule10-b", &b, "card", 6000),
            ] {
                conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,staff_shift_id,currency,created_at,updated_at) VALUES(?1,'rule10-order',?2,?3,?4,'completed',?5,'EUR',?6,?6)", params![id,method,cents as f64 / 100.0,cents,shift,at]).unwrap();
            }
        }
        (db, a, b)
    }

    #[test]
    fn rule10_split_check_belongs_to_each_collector() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let (db, a, b) = rule10_fixture();
        for (shift, total, tender) in [(&a, 40.0, "cash"), (&b, 60.0, "card")] {
            let summary = get_shift_summary(&db, shift).unwrap();
            assert_eq!(summary["netCollections"]["total"], total);
            assert_eq!(summary["netCollections"]["tenders"][0]["tender"], tender);
            assert_eq!(summary["netCollections"]["paymentCount"], 1);
        }
    }

    #[test]
    fn rule10_refund_belongs_to_refunding_shift_on_its_own_time() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let (db, a, b) = rule10_fixture();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute("UPDATE orders SET created_at='2020-01-01T00:00:00Z',updated_at='2020-01-01T00:00:00Z'", []).unwrap();
            conn.execute("INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,amount_cents,reason,staff_shift_id,refund_method,created_at,updated_at) SELECT 'rule10-refund','rule10-a','rule10-order','refund',10,1000,'return',id,'cash',check_in_time,check_in_time FROM staff_shifts WHERE id=?1", [&b]).unwrap();
        }
        let summary = get_shift_summary(&db, &b).unwrap();
        assert_eq!(summary["netCollections"]["refunded"], 10.0);
        assert_eq!(summary["netCollections"]["total"], 50.0);
        assert_eq!(summary["netCollections"]["refundCount"], 1);
        assert_eq!(
            get_shift_summary(&db, &a).unwrap()["netCollections"]["total"],
            40.0
        );
    }

    /// Codex on #435: a receipt dropped out when its order was later cancelled,
    /// while its return still counted (received 0, refunded 10, total -10).
    #[test]
    fn rule10_cancelled_order_receipt_and_return_net_to_zero() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let (db, _, b) = rule10_fixture();
        {
            let conn = db.conn.lock().unwrap();
            let at: String = conn
                .query_row(
                    "SELECT check_in_time FROM staff_shifts WHERE id=?1",
                    [&b],
                    |row| row.get(0),
                )
                .unwrap();
            conn.execute("INSERT INTO orders(id,branch_id,items,order_type,total_amount,total_amount_cents,status,payment_status,staff_shift_id,currency,created_at,updated_at) VALUES('rule10-gone','cash-ledger-branch','[]','pickup',10,1000,'cancelled','refunded',?1,'EUR',?2,?2)", params![b, at]).unwrap();
            conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,staff_shift_id,currency,created_at,updated_at) VALUES('rule10-gone-cash','rule10-gone','cash',10,1000,'refunded',?1,'EUR',?2,?2)", params![b, at]).unwrap();
            conn.execute("INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,amount_cents,reason,staff_shift_id,refund_method,created_at,updated_at) VALUES('rule10-gone-refund','rule10-gone-cash','rule10-gone','refund',10,1000,'return',?1,'cash',?2,?2)", params![b, at]).unwrap();
        }
        let collections = &get_shift_summary(&db, &b).unwrap()["netCollections"];
        assert_eq!(collections["received"], 70.0);
        assert_eq!(collections["refunded"], 10.0);
        assert_eq!(collections["total"], 60.0);
        let cash = collections["tenders"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tender| tender["tender"] == "cash")
            .unwrap();
        assert_eq!(cash["kept"], 0.0);
    }

    #[test]
    fn rule10_tip_is_included_once_and_shown_apart() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let (db, a, _) = rule10_fixture();
        db.conn.lock().unwrap().execute("UPDATE order_payments SET amount=45,amount_cents=4500,tip_amount=5,tip_amount_cents=500 WHERE id='rule10-a'", []).unwrap();
        let summary = get_shift_summary(&db, &a).unwrap();
        assert_eq!(summary["netCollections"]["total"], 45.0);
        assert_eq!(summary["netCollections"]["tips"], 5.0);
        assert_eq!(summary["netCollections"]["tipsCents"], 500);
    }

    #[test]
    fn rule10_twint_and_other_remain_distinct() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let (db, a, b) = rule10_fixture();
        db.conn.lock().unwrap().execute("UPDATE order_payments SET method=CASE WHEN id='rule10-a' THEN 'twint' ELSE 'other' END", []).unwrap();
        for (shift, tender) in [(&a, "twint"), (&b, "other")] {
            let summary = get_shift_summary(&db, shift).unwrap();
            assert_eq!(summary["netCollections"]["tenders"][0]["tender"], tender);
        }
    }

    #[test]
    fn rule10_existing_sales_and_drawer_are_unchanged() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let (db, a, _) = rule10_fixture();
        let summary = get_shift_summary(&db, &a).unwrap();
        assert_eq!(summary["breakdown"]["overall"]["totalAmount"], 100.0);
        assert_eq!(summary["cashierCash"]["cashCollections"], 40.0);
        let closed =
            close_shift(&db, &serde_json::json!({"shiftId": a, "closingCash": 40})).unwrap();
        assert_eq!(closed["expected"], 40.0);
        let conn = db.conn.lock().unwrap();
        let existing: (i64, i64, i64, i64) = conn.query_row("SELECT total_sales_amount_cents,total_cash_sales_cents,total_card_sales_cents,expected_cash_amount_cents FROM staff_shifts WHERE id=?1", [&a], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
        assert_eq!(existing, (10000, 4000, 0, 4000));
    }

    #[test]
    fn rule10_close_freezes_collections_and_syncs_same_block() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let (db, a, _) = rule10_fixture();
        close_shift(&db, &serde_json::json!({"shiftId": a, "closingCash": 40})).unwrap();
        let frozen = get_shift_summary(&db, &a).unwrap()["netCollections"].clone();
        assert_eq!(frozen["total"], 40.0);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE order_payments SET amount=999,amount_cents=99900 WHERE id='rule10-a'",
                [],
            )
            .unwrap();
            let mut stmt = conn.prepare("SELECT data FROM parity_sync_queue WHERE record_id=?1 AND table_name='staff_shifts'").unwrap();
            let bodies = stmt.query_map([&a], |r| r.get::<_, String>(0)).unwrap();
            let close = bodies
                .map(|r| serde_json::from_str::<Value>(&r.unwrap()).unwrap())
                .find(|v| v["checkOutTime"].is_string())
                .unwrap();
            assert_eq!(close["netCollections"], frozen);
            let rebuilt: Value =
                serde_json::from_str(&build_shift_update_sync_payload_from_db(&conn, &a).unwrap())
                    .unwrap();
            assert_eq!(rebuilt["netCollections"], frozen);
        }
        assert_eq!(
            get_shift_summary(&db, &a).unwrap()["netCollections"],
            frozen
        );
    }

    #[test]
    fn rule10_legacy_closed_shift_does_not_gain_collections() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let (db, a, _) = rule10_fixture();
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE staff_shifts SET status='closed',check_out_time=check_in_time WHERE id=?1",
                [&a],
            )
            .unwrap();
        assert!(get_shift_summary(&db, &a)
            .unwrap()
            .get("netCollections")
            .is_none());
    }

    #[test]
    fn cancellation_waiter_history_retains_original_and_excludes_refunded_sale() {
        let conn = crate::manual_order_cancellation::tests::setup();
        crate::manual_order_cancellation::tests::staff_custody_fixture(&conn, "server");
        conn.execute(
            "UPDATE orders SET status='cancelled',updated_by='other-user'",
            [],
        )
        .unwrap();
        let rows = build_waiter_tables(&conn, "worker-shift").unwrap();
        assert_eq!(rows[0]["orders"][0]["status"], "cancelled");
        assert_eq!(rows[0]["total_amount"], 0.0);
        assert_eq!(
            rows[0]["cash_amount"], 4.5,
            "cancelled label alone cannot erase held money"
        );
        assert_eq!(rows[0]["card_amount"], 0.0);
    }
    #[test]
    fn test_shift_close_repair_bridge_reenters_tokio_runtime_without_panicking() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");

        let result =
            runtime.block_on(async { block_on_shift_close_repair_future(async { 42usize }) });

        assert_eq!(result, 42);
    }

    #[test]
    fn ordinary_cashier_and_driver_closes_stay_outside_the_gift_close() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "control-branch", "EUR");
        let open = |staff: &str, role: &str, cash: f64| -> String {
            open_shift(&db, &serde_json::json!({
                "staffId": staff, "branchId": "control-branch", "terminalId": "control-terminal",
                "roleType": role, "openingCash": cash,
            }))
            .unwrap()["shiftId"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let queued_closes = |shift_id: &str| -> Vec<Value> {
            let conn = db.conn.lock().unwrap();
            let mut stmt = conn.prepare("SELECT data FROM parity_sync_queue").unwrap();
            let rows = stmt.query_map([], |row| row.get::<_, String>(0)).unwrap();
            rows.map(|data| serde_json::from_str::<Value>(&data.unwrap()).unwrap())
                .filter(|body| body["shiftId"] == shift_id && body["checkOutTime"].is_string())
                .collect()
        };
        let cashier = open("control-cashier", "cashier", 100.0);
        let driver = open("control-driver", "driver", 20.0);

        // A gift preparation without a financial opening is refused unwritten.
        let refused = close_shift(
            &db,
            &serde_json::json!({
                "shiftId": cashier,
                "closingCash": 100.0,
                "giftClosing": {
                    "countedCents": 10_000,
                    "drawer": {
                        "version": 0, "acknowledgementId": null, "giftCashCents": 0,
                        "ordinaryExpectedCents": 10_000, "expectedCents": 10_000,
                    },
                    "approvedOrdinaryExpectedCents": 10_000,
                },
            }),
        )
        .unwrap();
        assert_eq!(refused["code"], "GIFT_CLOSING_NOT_APPLICABLE");
        assert!(queued_closes(&cashier).is_empty());

        // The ordinary input closes both roles as before: no gift result and
        // no closing key in the queued close.
        for (shift_id, closing_cash) in [(&driver, 20.0), (&cashier, 100.0)] {
            let mut payload = json!({"shiftId": shift_id, "closingCash": closing_cash});
            if shift_id == &driver {
                payload["expectedDriverKeptTips"] = json!(0.0);
                payload["expectedDriverPayout"] = json!(0.0);
            }
            let result = close_shift(&db, &payload).unwrap();
            assert_eq!(result["success"], true, "{result}");
            assert!(result.get("giftFinancialClosing").is_none());
            let queued = queued_closes(shift_id.as_str());
            assert!(!queued.is_empty());
            assert!(queued
                .iter()
                .all(|body| body.get("idempotencyKey").is_none()));
        }
        let conn = db.conn.lock().unwrap();
        let originals: i64 = conn
            .query_row("SELECT COUNT(*) FROM gift_financial_closings", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(originals, 0);
    }

    fn seed_operating_currency_for_test(db: &DbState, branch: &str, currency: &str) {
        let conn = db.conn.lock().unwrap();
        for (category, key, value) in [
            ("terminal", "branch_id", branch),
            ("restaurant", "store_currency_branch_id", branch),
            ("restaurant", "store_currency_available", "true"),
            ("restaurant", "store_currency_source", "branch_country"),
            ("restaurant", "currency", currency),
        ] {
            db::set_setting(&conn, category, key, value).unwrap();
        }
    }

    #[test]
    fn operating_currency_cashier_country_change_requires_original_staff_settlement() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "currency-branch", "CHF");
        let cashier = open_shift(&db, &serde_json::json!({"staffId":"cashier","branchId":"currency-branch","terminalId":"currency-terminal","roleType":"cashier","openingCash":100})).unwrap()["shiftId"].as_str().unwrap().to_string();
        let driver = open_shift(&db, &serde_json::json!({"staffId":"driver","branchId":"currency-branch","terminalId":"currency-terminal","roleType":"driver","openingCash":20})).unwrap()["shiftId"].as_str().unwrap().to_string();
        seed_operating_currency_for_test(&db, "currency-branch", "USD");
        assert!(close_shift(
            &db,
            &serde_json::json!({"shiftId":cashier,"closingCash":100})
        )
        .unwrap_err()
        .contains("SHIFT_CURRENCY_SETTLEMENT_REQUIRED"));
        {
            let conn = db.conn.lock().unwrap();
            assert_eq!(
                conn.query_row(
                    "SELECT status FROM staff_shifts WHERE id=?1",
                    [&cashier],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
                "active"
            );
            assert_eq!(
                conn.query_row(
                    "SELECT is_transfer_pending FROM staff_shifts WHERE id=?1",
                    [&driver],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
                0
            );
        }
        let returned =
            close_shift(&db, &serde_json::json!({"shiftId":driver,"closingCash":20,"expectedDriverKeptTips":0.0,"expectedDriverPayout":0.0})).unwrap();
        assert_eq!(returned["success"], true);
        assert_eq!(returned["currency"], "CHF");
        let closed = close_shift(
            &db,
            &serde_json::json!({"shiftId":cashier,"closingCash":100}),
        )
        .unwrap();
        assert_eq!(closed["success"], true);
        assert_eq!(closed["currency"], "CHF");
    }

    #[test]
    fn operating_currency_summary_keeps_original_and_marks_missing_or_mixed_children_unknown() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "currency-branch", "CHF");
        let response = open_shift(&db, &serde_json::json!({"staffId":"currency-cashier","branchId":"currency-branch","terminalId":"currency-terminal","roleType":"cashier","openingCash":30})).unwrap();
        let id = response["shiftId"].as_str().unwrap();
        seed_operating_currency_for_test(&db, "currency-branch", "USD");
        let summary = get_shift_summary(&db, id).unwrap();
        assert_eq!(summary["currency"], "CHF");
        assert_eq!(summary["shift"]["currency"], "CHF");
        assert_eq!(summary["cashDrawer"]["currency"], "CHF");
        let conn = db.conn.lock().unwrap();
        conn.execute("INSERT INTO shift_expenses(id,staff_shift_id,staff_id,branch_id,expense_type,amount,description,created_at,updated_at) VALUES('unknown-expense',?1,'currency-cashier','currency-branch','other',1,'Historical','now','now')",[id]).unwrap();
        assert_eq!(shift_summary_currency(&conn, id).unwrap(), None);
        conn.execute(
            "UPDATE shift_expenses SET currency='USD' WHERE id='unknown-expense'",
            [],
        )
        .unwrap();
        assert_eq!(shift_summary_currency(&conn, id).unwrap(), None);
    }

    #[test]
    fn operating_currency_cash_transfers_require_matching_original_evidence() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        for (id, unit) in [
            ("known-chf", Some("CHF")),
            ("other-chf", Some("CHF")),
            ("known-usd", Some("USD")),
            ("unknown", None),
            ("other-unknown", None),
        ] {
            conn.execute("INSERT INTO staff_shifts(id,staff_id,role_type,check_in_time,status,created_at,updated_at,currency) VALUES(?1,?1,'server','now','active','now','now',?2)",params![id,unit]).unwrap();
        }
        require_same_recorded_shift_currency(&conn, "known-chf", "other-chf").unwrap();
        require_same_recorded_shift_currency(&conn, "unknown", "other-unknown").unwrap();
        assert!(require_same_recorded_shift_currency(&conn, "known-chf", "known-usd").is_err());
        assert!(require_same_recorded_shift_currency(&conn, "known-chf", "unknown").is_err());
    }

    #[test]
    fn operating_currency_opening_is_durable_immutable_and_legacy_stays_unknown() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let payload = serde_json::json!({"staffId":"currency-cashier","branchId":"currency-branch","terminalId":"currency-terminal","roleType":"cashier","openingCash":30});
        assert!(super::open_shift(&db, &payload).is_err());
        seed_operating_currency_for_test(&db, "currency-branch", "CHF");
        let response = super::open_shift(&db, &payload).unwrap();
        let id = response["shiftId"].as_str().unwrap();
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            recorded_operating_currency(&conn, "staff_shifts", id)
                .unwrap()
                .as_deref(),
            Some("CHF")
        );
        let drawer = load_cash_drawer_snapshot_for_shift(&conn, id)
            .unwrap()
            .unwrap();
        assert_eq!(drawer["currency"], "CHF");
        let original: Value = conn.query_row("SELECT data FROM parity_sync_queue WHERE table_name='staff_shifts' AND record_id=?1", [id], |row| row.get::<_, String>(0)).map(|raw| serde_json::from_str(&raw).unwrap()).unwrap();
        assert_eq!(original["currency"], "CHF");
        assert!(conn
            .execute("UPDATE staff_shifts SET currency='USD' WHERE id=?1", [id])
            .is_err());
        conn.execute("INSERT INTO staff_shifts(id,staff_id,role_type,check_in_time,status,created_at,updated_at) VALUES('legacy-currency-shift','legacy-staff','cashier','now','closed','now','now')", []).unwrap();
        let mut legacy = serde_json::json!({"shiftId":"legacy-currency-shift"});
        append_recorded_operating_currency(
            &conn,
            "staff_shifts",
            "legacy-currency-shift",
            &mut legacy,
        )
        .unwrap();
        assert!(legacy.get("currency").is_none());
    }

    #[test]
    fn operating_currency_children_capture_original_and_changed_country_blocks_new_money() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "currency-branch", "CHF");
        let response = super::open_shift(&db, &serde_json::json!({"staffId":"currency-cashier","branchId":"currency-branch","terminalId":"currency-terminal","roleType":"cashier","openingCash":30})).unwrap();
        let id = response["shiftId"].as_str().unwrap();
        let expense = record_expense(
            &db,
            &serde_json::json!({"shiftId":id,"amount":2,"description":"Supplies"}),
        )
        .unwrap();
        let payment = record_staff_payment(
            &db,
            &serde_json::json!({"cashierShiftId":id,"paidToStaffId":"other-staff","amount":5}),
        )
        .unwrap();
        {
            let conn = db.conn.lock().unwrap();
            assert_eq!(
                recorded_operating_currency(
                    &conn,
                    "shift_expenses",
                    expense["expenseId"].as_str().unwrap()
                )
                .unwrap()
                .as_deref(),
                Some("CHF")
            );
            assert_eq!(
                recorded_operating_currency(
                    &conn,
                    "staff_payments",
                    payment["paymentId"].as_str().unwrap()
                )
                .unwrap()
                .as_deref(),
                Some("CHF")
            );
            let mut stmt = conn.prepare("SELECT data FROM parity_sync_queue WHERE table_name IN ('shift_expenses','staff_payments')").unwrap();
            for raw in stmt.query_map([], |row| row.get::<_, String>(0)).unwrap() {
                assert_eq!(
                    serde_json::from_str::<Value>(&raw.unwrap()).unwrap()["currency"],
                    "CHF"
                );
            }
        }
        seed_operating_currency_for_test(&db, "currency-branch", "USD");
        assert_eq!(
            record_expense(
                &db,
                &serde_json::json!({"shiftId":id,"amount":1,"description":"New expense"})
            )
            .unwrap_err(),
            "SHIFT_CURRENCY_MISMATCH"
        );
        assert_eq!(
            record_staff_payment(
                &db,
                &serde_json::json!({"cashierShiftId":id,"paidToStaffId":"other-staff","amount":1})
            )
            .unwrap_err(),
            "SHIFT_CURRENCY_MISMATCH"
        );
        let conn = db.conn.lock().unwrap();
        let original: Value =
            serde_json::from_str(&build_shift_update_sync_payload_from_db(&conn, id).unwrap())
                .unwrap();
        assert_eq!(original["currency"], "CHF");
        assert_eq!(original["cashDrawer"]["currency"], "CHF");
    }

    fn test_db() -> DbState {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )
        .expect("pragma setup");
        db::run_migrations_for_test(&conn);
        DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        }
    }

    #[test]
    fn test_get_active_for_branch_scopes_snapshot_and_preserves_terminal_rows() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            for (id, staff, branch, terminal, status, time) in [
                (
                    "older",
                    "staff-e",
                    "branch-a",
                    "main",
                    "active",
                    "2026-09-07T08:00:00Z",
                ),
                (
                    "newer",
                    "staff-a",
                    "branch-a",
                    "main",
                    "active",
                    "2026-09-07T09:00:00Z",
                ),
                (
                    "satellite",
                    "staff-b",
                    "branch-a",
                    "satellite",
                    "active",
                    "2026-09-07T10:00:00Z",
                ),
                (
                    "closed",
                    "staff-c",
                    "branch-a",
                    "main",
                    "closed",
                    "2026-09-07T11:00:00Z",
                ),
                (
                    "other-branch",
                    "staff-d",
                    "branch-b",
                    "other",
                    "active",
                    "2026-09-07T12:00:00Z",
                ),
            ] {
                conn.execute(
                    "INSERT INTO staff_shifts (id, staff_id, branch_id, terminal_id, role_type, status,
                        check_in_time, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 'driver', ?5, ?6, ?6, ?6)",
                    params![id, staff, branch, terminal, status, time],
                )
                .unwrap();
            }
        }
        let snapshot = get_active_for_branch(&db, "branch-a").unwrap();
        let rows = snapshot.as_array().unwrap();
        let ids: Vec<_> = rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["satellite", "newer", "older"]);
        assert_eq!(rows[0]["terminal_id"], "satellite");
        assert_eq!(
            get_active_for_branch(&db, "missing").unwrap(),
            serde_json::json!([])
        );
        assert!(get_active_for_branch(&db, " ").is_err());
    }

    #[test]
    fn shift_summary_attributes_tip_to_recipient_shift_not_payment_owner() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, staff_name, role_type, branch_id, terminal_id,
                 check_in_time, opening_cash_amount, opening_cash_amount_cents,
                 status, calculation_version, sync_status, created_at, updated_at
             ) VALUES (
                 'shift-waiter-tip', 'staff-waiter-tip', 'Alex Waiter', 'server',
                 'branch-tip', 'terminal-tip', '2026-07-23T08:00:00Z',
                 0.0, 0, 'active', 2, 'pending',
                 '2026-07-23T08:00:00Z', '2026-07-23T08:00:00Z'
             )",
            [],
        )
        .expect("insert waiter shift");
        conn.execute(
            "INSERT INTO orders (
                 id, order_number, items, order_type,
                 total_amount, total_amount_cents, tip_amount, tip_amount_cents,
                 status, payment_status, staff_shift_id, sync_status, created_at, updated_at
             ) VALUES (
                 'order-waiter-tip', 'TIP-42', '[]', 'dine-in',
                 12.0, 1200, 2.0, 200,
                 'completed', 'paid', 'shift-waiter-tip', 'pending',
                 '2026-07-23T09:00:00Z', '2026-07-23T09:00:00Z'
             )",
            [],
        )
        .expect("insert waiter order");
        conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents,
                 staff_id, staff_shift_id,
                 tip_amount, tip_amount_cents, tip_recipient_role,
                 tip_recipient_staff_id, tip_recipient_staff_shift_id,
                 status, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 'payment-waiter-tip', 'order-waiter-tip', 'card', 12.0, 1200,
                 'staff-cashier', 'shift-cashier-other',
                 2.0, 200, 'waiter',
                 'staff-waiter-tip', 'shift-waiter-tip',
                 'completed', 'pending', 'pending',
                 '2026-07-23T09:00:00Z', '2026-07-23T09:00:00Z'
             )",
            [],
        )
        .expect("insert waiter tip payment");
        drop(conn);

        let summary = get_shift_summary(&db, "shift-waiter-tip").expect("get shift summary");
        assert_eq!(
            summary.get("tipsReceived").and_then(Value::as_f64),
            Some(2.0)
        );
        let allocations = summary
            .get("tipAllocations")
            .and_then(Value::as_array)
            .expect("tip allocations");
        assert_eq!(allocations.len(), 1);
        assert_eq!(
            allocations[0].get("paymentId").and_then(Value::as_str),
            Some("payment-waiter-tip")
        );
        assert_eq!(
            allocations[0].get("recipientRole").and_then(Value::as_str),
            Some("waiter")
        );
    }

    fn load_latest_shift_sync_payload(db: &DbState, operation: &str, shift_id: &str) -> Value {
        // Wave 5 Session 6: shift producers now write to parity_sync_queue.
        // Parity stores `operation` uppercased ("INSERT"/"UPDATE"); legacy
        // tests used lowercase, so normalize the caller's input.
        let parity_op = operation.to_uppercase();
        let conn = db.conn.lock().unwrap();
        let payload: String = conn
            .query_row(
                "SELECT data
                 FROM parity_sync_queue
                 WHERE table_name = 'staff_shifts'
                   AND operation = ?1
                   AND record_id = ?2
                 ORDER BY created_at DESC
                 LIMIT 1",
                params![parity_op, shift_id],
                |row| row.get(0),
            )
            .expect("shift sync payload should exist");
        serde_json::from_str(&payload).expect("shift sync payload should be valid json")
    }

    fn set_business_day_start(db: &DbState, timestamp: &str) {
        let conn = db.conn.lock().unwrap();
        db::set_setting(&conn, "system", "last_z_report_timestamp", timestamp)
            .expect("set business day start");
    }

    #[test]
    fn test_driver_close_returns_cash_to_cashier() {
        let db = test_db();

        // Setup: Create active cashier shift + drawer, then an active driver shift
        {
            let conn = db.conn.lock().unwrap();

            // W4e Step 0: dual-populate every monetary column.
            // Cashier shift (500.0 → 50000)
            conn.execute(
                "INSERT INTO staff_shifts (id, staff_id, role_type, branch_id, terminal_id,
                    check_in_time, opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version, sync_status,
                    created_at, updated_at)
                 VALUES ('cashier-shift', 'cashier-1', 'cashier', 'branch-1', 'term-1',
                    datetime('now'), 500.0, 50000, 'active', 2, 'pending', datetime('now'), datetime('now'))",
                [],
            ).unwrap();

            // Cashier drawer (500.0 → 50000, 50.0 → 5000)
            conn.execute(
                "INSERT INTO cash_drawer_sessions (id, staff_shift_id, cashier_id, branch_id,
                    terminal_id, opening_amount, opening_amount_cents,
                    driver_cash_given, driver_cash_given_cents,
                    opened_at, created_at, updated_at)
                 VALUES ('drawer-1', 'cashier-shift', 'cashier-1', 'branch-1', 'term-1',
                    500.0, 50000, 50.0, 5000, datetime('now'), datetime('now'), datetime('now'))",
                [],
            )
            .unwrap();

            // Driver shift (opening_cash=50.0 → 5000, same branch)
            conn.execute(
                "INSERT INTO staff_shifts (id, staff_id, role_type, branch_id, terminal_id,
                    check_in_time, opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version, sync_status,
                    created_at, updated_at)
                 VALUES ('driver-shift', 'driver-1', 'driver', 'branch-1', 'term-1',
                    datetime('now'), 50.0, 5000, 'active', 2, 'pending', datetime('now'), datetime('now'))",
                [],
            ).unwrap();

            // Order (30.0 → 3000) with a 1.50 driver tip.
            conn.execute(
                "INSERT INTO orders (
                    id, items, order_type, total_amount, total_amount_cents,
                    tip_amount, tip_amount_cents, status, sync_status, created_at, updated_at
                 ) VALUES (
                    'ord-d1', '[]', 'delivery', 30.0, 3000,
                    1.5, 150, 'completed', 'pending', datetime('now'), datetime('now')
                 )",
                [],
            )
            .unwrap();

            // Driver earnings: cash_collected = 30 and tips = 1.50.
            conn.execute(
                "INSERT INTO driver_earnings (id, driver_id, staff_shift_id, order_id, branch_id,
                    tip_amount, tip_amount_cents, total_earning, total_earning_cents,
                    payment_method,
                    cash_collected, cash_collected_cents,
                    created_at, updated_at)
                 VALUES ('de-1', 'driver-1', 'driver-shift', 'ord-d1', 'branch-1',
                    1.5, 150, 1.5, 150, 'cash', 30.0, 3000, datetime('now'), datetime('now'))",
                [],
            )
            .unwrap();
            // The cash the driver collected, as its payment row (founder's
            // rule, 30/09/2026: a courier's settlement comes only from
            // payment rows; the tip is the driver's because this cash is).
            conn.execute(
                "INSERT INTO order_payments (id, order_id, method, amount, amount_cents,
                    status, staff_shift_id, created_at, updated_at)
                 VALUES ('pay-d1', 'ord-d1', 'cash', 30.0, 3000, 'completed', 'driver-shift',
                    datetime('now'), datetime('now'))",
                [],
            )
            .unwrap();
        }

        // The driver keeps the 1.50 tip:
        // expected return = 50 opening + 30 cash - 1.50 tips = 78.50.
        let payload = serde_json::json!({
            "shiftId": "driver-shift",
            "closingCash": 78.5,
            "expectedDriverKeptTips": 1.5, "expectedDriverPayout": 0.0,
        });
        let result = close_shift(&db, &payload).unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["expected"], 78.5);
        assert_eq!(result["variance"], 0.0);

        // Verify the cashier drawer records only the cash actually returned.
        let conn = db.conn.lock().unwrap();
        let returned: f64 = conn
            .query_row(
                "SELECT driver_cash_returned FROM cash_drawer_sessions WHERE id = 'drawer-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            returned, 78.5,
            "driver_cash_returned should exclude the tip kept by the driver"
        );
    }

    fn open_driver_with_tip(db: &DbState, float: f64, method: &str) -> String {
        let (_, shift_id) = box_tip_driver_scenarios::open_driver_till(db, float);
        box_tip_driver_scenarios::seed_phone_order(db, "ord-ct1", 1500, 100);
        let mut payload = json!({
            "orderId": "ord-ct1", "method": method, "amount": 15.0,
            "tipAmount": 1.0, "tipRecipientRole": "driver",
        });
        if method == "cash" {
            payload["cashReceived"] = json!(15.0);
            payload["changeGiven"] = json!(0.0);
        }
        crate::payments::record_payment(db, &payload).unwrap();
        box_tip_driver_scenarios::assign(db, "ord-ct1");
        shift_id
    }

    fn open_driver_with_card_tip(db: &DbState, float: f64) -> String {
        open_driver_with_tip(db, float, "card")
    }

    #[test]
    fn handin_amounts_round_the_four_terms_in_cents_and_keep_a_negative_total() {
        let amounts = driver_handin_amounts(0.0, 1.15, 0.40, 2.0);
        assert_eq!(
            amounts,
            DriverHandinAmounts {
                opening_float_cents: 0,
                cash_from_orders_cents: 115,
                expenses_cents: 40,
                kept_tips_cents: 200,
                total_cents: -125,
            }
        );
    }

    #[test]
    fn published_driver_handin_matches_summary_and_close_uses_its_expense_window() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let shift = open_driver_with_tip(&db, 20.0, "cash");
        let read_handin = || {
            let conn = db.conn.lock().unwrap();
            let (branch, terminal): (String, String) = conn
                .query_row(
                    "SELECT branch_id,terminal_id FROM staff_shifts WHERE id=?1",
                    [&shift],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            open_driver_handins(&conn, &branch, &terminal, &Utc::now().to_rfc3339())
                .unwrap()
                .into_iter()
                .find(|item| item.staff_shift_id == shift)
                .unwrap()
                .amounts
        };
        let expense =
            |id: &str, cents: i64, time: &str| {
                db.conn.lock().unwrap().execute(
                "INSERT INTO shift_expenses(id,staff_shift_id,staff_id,branch_id,expense_type,
                     amount,amount_cents,description,currency,created_at,updated_at)
                 SELECT ?1,id,staff_id,branch_id,'other',?2/100.0,?2,'test expense',currency,
                     COALESCE(?3,check_in_time),COALESCE(?3,check_in_time)
                 FROM staff_shifts WHERE id=?4",
                params![id, cents, (!time.is_empty()).then_some(time), shift],
            ).unwrap();
            };
        expense("inside", 250, "");
        let amounts = read_handin();
        assert_eq!(amounts, driver_handin_amounts(20.0, 15.0, 2.50, 1.0));
        let summary = get_shift_summary(&db, &shift).unwrap();
        assert_eq!(summary["amountToReturn"], 31.50);
        expense("before", 500, "2000-01-01T00:00:00Z");
        expense("after", 750, "2999-01-01T00:00:00Z");
        assert_eq!(
            get_shift_summary(&db, &shift).unwrap()["amountToReturn"],
            19.0
        );
        assert_eq!(read_handin(), amounts);
        let close = close_shift(
            &db,
            &json!({
                "shiftId": shift, "closingCash": 31.50,
                "expectedDriverKeptTips": 1.0, "expectedDriverPayout": 0.0,
            }),
        )
        .unwrap();
        assert_eq!(close["success"], true);
        assert_eq!(close["expected"], 31.50);
    }

    #[test]
    fn fix_win3_courier_tip_is_never_deducted() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let shift_id = open_driver_with_card_tip(&db, 20.0);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                r#"UPDATE orders SET plugin='BOX', ghost_metadata='{"food_delivery":{"box_daas":true,"delivery_provider":"vendor_delivery"}}'
                   WHERE id='ord-ct1'"#,
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE order_payments SET method='other', transaction_ref='platform_settlement:online:ct'
                 WHERE order_id='ord-ct1' AND tip_recipient_role='driver'",
                [],
            )
            .unwrap();
        }
        let summary = get_shift_summary(&db, &shift_id).unwrap();
        assert_eq!(summary["tipsReceived"], 0.0);
        assert_eq!(summary["amountToReturn"], 20.0);
    }

    #[test]
    fn fix_win4_earning_includes_prepayment_before_check_in() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let (_, shift_id) = box_tip_driver_scenarios::open_driver_till(&db, 20.0);
        box_tip_driver_scenarios::seed_phone_order(&db, "ord-ct1", 765, 75);
        let entered_at = (chrono::Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();
        {
            let conn = db.conn.lock().unwrap();
            // Historical attribution to this shift with no earning yet.
            conn.execute(
                r#"UPDATE orders SET plugin='box', order_number='#B449', staff_shift_id=?2,
                    ghost_metadata='{"food_delivery":{"box_daas":false,"prepaid":true}}',
                    created_at=?1, updated_at=?1 WHERE id='ord-ct1'"#,
                params![entered_at, shift_id],
            )
            .unwrap();
            assert!(crate::payments::auto_settle_platform_order(&conn, "ord-ct1").unwrap());
            conn.execute(
                "UPDATE order_payments SET created_at=?1, updated_at=?1 WHERE order_id='ord-ct1'",
                [&entered_at],
            )
            .unwrap();
        }
        let attributed_only = get_shift_summary(&db, &shift_id).unwrap();
        assert_eq!(attributed_only["tipsReceived"], 0.0);
        assert_eq!(attributed_only["amountToReturn"], 20.0);
        box_tip_driver_scenarios::assign(&db, "ord-ct1");
        let summary = get_shift_summary(&db, &shift_id).unwrap();
        assert_eq!(summary["tipsReceived"], 0.75);
        assert_eq!(summary["amountToReturn"], 19.25);
        let close = close_shift(&db, &json!({"shiftId": shift_id, "closingCash": 19.25, "expectedDriverKeptTips": 0.75, "expectedDriverPayout": 0.0})).unwrap();
        assert_eq!(close["expected"], 19.25);
    }

    #[test]
    fn fix_win5_payment_history_overrides_header_and_earning_tips() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let shift_id = open_driver_with_card_tip(&db, 20.0);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE orders SET tip_amount=2.0, tip_amount_cents=200 WHERE id='ord-ct1'",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO order_payments (id, order_id, method, amount, amount_cents,
                     status, currency, created_at, updated_at)
                 SELECT 'pay-ct2', order_id, 'card', 5.0, 500, 'completed', 'EUR', created_at, updated_at
                 FROM order_payments WHERE order_id='ord-ct1' AND tip_recipient_role='driver'",
                [],
            )
            .unwrap();
        }
        for (status, recipient) in [
            ("voided", shift_id.as_str()),
            ("refunded", shift_id.as_str()),
            ("completed", "cashier-shift"),
            ("completed", shift_id.as_str()),
        ] {
            db.conn.lock().unwrap().execute(
                "UPDATE order_payments SET status=?1, tip_recipient_staff_shift_id=?2 WHERE order_id='ord-ct1' AND tip_recipient_role='driver'",
                params![status, recipient],
            ).unwrap();
            let expected_tip = if status == "completed" && recipient == shift_id.as_str() {
                1.0
            } else {
                0.0
            };
            let summary = get_shift_summary(&db, &shift_id).unwrap();
            assert_eq!(
                summary["tipsReceived"], expected_tip,
                "{status} {recipient}"
            );
            assert_eq!(summary["amountToReturn"], 20.0 - expected_tip);
        }
        db.conn.lock().unwrap().execute(
            "INSERT INTO payment_adjustments (
                id, payment_id, order_id, adjustment_type, amount, amount_cents, reason, created_at, updated_at
             ) SELECT 'refund-ct1', id, order_id, 'refund', 14.75, 1475, 'returned',
                      created_at, updated_at
               FROM order_payments WHERE order_id='ord-ct1' AND tip_recipient_role='driver'", [],
        ).unwrap();
        let summary = get_shift_summary(&db, &shift_id).unwrap();
        assert_eq!(summary["tipsReceived"], 0.25);
        assert_eq!(summary["amountToReturn"], 19.75);
    }

    #[test]
    fn fix_win_handover_lists_only_tips_in_the_close_population() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let shift_id = open_driver_with_tip(&db, 20.0, "cash");
        // The tips follow the cash: with the only earning transferred or settled
        // the cash comes from the shift's payments, and so does its tip.
        for (transferred, settled, kept) in [(1, 0, 1.0), (0, 0, 1.0), (0, 1, 1.0)] {
            db.conn.lock().unwrap().execute(
                "UPDATE driver_earnings SET is_transferred=?1, settled=?2 WHERE order_id='ord-ct1'",
                params![transferred, settled],
            ).unwrap();
            let summary = get_shift_summary(&db, &shift_id).unwrap();
            let listed: f64 = summary["driverKeptTipLines"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|line| line["amount"].as_f64().unwrap())
                .sum();
            assert_eq!(listed, kept);
            assert_eq!(summary["tipsReceived"], kept);
            assert_eq!(summary["amountToReturn"], 35.0 - kept);
        }
        let close = close_shift(&db, &json!({"shiftId": shift_id, "closingCash": 34.0, "expectedDriverKeptTips": 1.0, "expectedDriverPayout": 0.0})).unwrap();
        assert_eq!(close["expected"], 34.0);
    }

    #[test]
    fn fix2_win_item3_caller_without_preview_keeps_the_signed_count_rule() {
        // Support's confirmed close of a stuck shift has no checkout preview and
        // sends neither figure: its signed count must match the payout, as before.
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let (_cashier, shift_id) = box_tip_driver_scenarios::open_driver_till(&db, 0.0);
        box_tip_driver_scenarios::seed_phone_order(&db, "support-card-tip", 1075, 75);
        crate::payments::record_payment(
            &db,
            &json!({
                "orderId": "support-card-tip", "method": "card", "amount": 10.75,
                "tipAmount": 0.75, "tipRecipientRole": "driver",
            }),
        )
        .unwrap();
        box_tip_driver_scenarios::assign(&db, "support-card-tip");
        let wrong = close_shift(&db, &json!({"shiftId": shift_id, "closingCash": -0.5})).unwrap();
        assert_eq!(wrong["code"], "DRIVER_CHECKOUT_CHANGED", "{wrong}");
        let closed = close_shift(&db, &json!({"shiftId": shift_id, "closingCash": -0.75})).unwrap();
        assert_eq!(closed["success"], true, "{closed}");
        assert_eq!(closed["closing"], -0.75);
        assert_eq!(closed["variance"], 0.0);
    }

    #[test]
    fn fix2_win_item3_caller_without_preview_and_a_zero_count_closes_with_the_live_payout() {
        // Pins Windows today: a caller without figures and a count of 0 is not
        // refused; the close takes the live payout (Android refuses this case:
        // its signed count 0 does not match the 0,75 payout). Decision pending.
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let (_cashier, shift_id) = box_tip_driver_scenarios::open_driver_till(&db, 0.0);
        box_tip_driver_scenarios::seed_phone_order(&db, "support-zero-tip", 1075, 75);
        crate::payments::record_payment(
            &db,
            &json!({
                "orderId": "support-zero-tip", "method": "card", "amount": 10.75,
                "tipAmount": 0.75, "tipRecipientRole": "driver",
            }),
        )
        .unwrap();
        box_tip_driver_scenarios::assign(&db, "support-zero-tip");
        let closed = close_shift(&db, &json!({"shiftId": shift_id, "closingCash": 0.0})).unwrap();
        assert_eq!(closed["success"], true, "{closed}");
        assert_eq!(closed["closing"], -0.75, "{closed}");
        assert_eq!(closed["variance"], 0.0, "{closed}");
    }

    #[test]
    fn fix2_win_item3_late_tip_requires_confirmation_before_drawer_payout() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let (cashier, shift_id) = box_tip_driver_scenarios::open_driver_till(&db, 0.0);
        let preview = get_shift_summary(&db, &shift_id).unwrap();
        assert_eq!(preview["amountToReturn"], 0.0);
        assert_eq!(preview["tipsReceived"], 0.0);
        box_tip_driver_scenarios::seed_phone_order(&db, "late-card-tip", 1075, 75);
        crate::payments::record_payment(
            &db,
            &json!({
                "orderId": "late-card-tip", "method": "card", "amount": 10.75,
                "tipAmount": 0.75, "tipRecipientRole": "driver",
            }),
        )
        .unwrap();
        box_tip_driver_scenarios::assign(&db, "late-card-tip");

        // The checkout screen now always sends both figures, zero included.
        let close = close_shift(
            &db,
            &json!({
                "shiftId": shift_id, "closingCash": 0.0,
                "expectedDriverKeptTips": 0.0, "expectedDriverPayout": 0.0,
            }),
        )
        .unwrap();
        assert_eq!(close["code"], "DRIVER_CHECKOUT_CHANGED");
        let live = &close["driverCheckout"];
        assert_eq!(live["amountToReturn"], -0.75);
        assert_eq!(live["tipsReceived"], 0.75);
        assert_eq!(live["driverDrawerPayout"], 0.75);
        assert_eq!(
            live["driverKeptTipLines"][0]["orderNumber"],
            "late-card-tip"
        );
        assert_eq!(live["driverKeptTipLines"][0]["amount"], 0.75);
        // The lines above the amount to return changed with it.
        assert_eq!(
            live["driverCollections"],
            get_shift_summary(&db, &shift_id).unwrap()["driverCollections"]
        );
        assert_eq!(
            live["driverCollections"]["tenders"],
            json!([{"tender": "card", "orders": 1, "amount": 10.75, "amountCents": 1075}])
        );
        let drawer = || {
            get_shift_summary(&db, &cashier).unwrap()["cashDrawer"]["driver_cash_returned"].clone()
        };
        assert_eq!(drawer(), 0.0);
        assert_eq!(
            get_shift_summary(&db, &shift_id).unwrap()["shift"]["status"],
            "active"
        );
        assert!(db::get_setting(
            &db.conn.lock().unwrap(),
            "shift_driver_kept_tips",
            &shift_id
        )
        .is_none());

        let confirmed = close_shift(&db, &json!({
            "shiftId": shift_id, "closingCash": -0.75,
            "expectedDriverKeptTips": live["tipsReceived"], "expectedDriverPayout": live["driverDrawerPayout"],
        })).unwrap();
        assert_eq!(confirmed["success"], true, "{confirmed}");
        assert_eq!(confirmed["expected"], -0.75);
        assert_eq!(confirmed["variance"], 0.0);
        assert_eq!(drawer(), -0.75);
    }

    #[test]
    fn fix2_win_item3_disappearing_tip_requires_confirmation_even_without_payout() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let shift_id = open_driver_with_card_tip(&db, 20.0);
        let preview = get_shift_summary(&db, &shift_id).unwrap();
        assert_eq!(preview["tipsReceived"], 1.0);
        assert_eq!(preview["amountToReturn"], 19.0);
        let id: String = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT id FROM order_payments WHERE order_id='ord-ct1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        crate::payments::void_payment(&db, &id, "fixture void", None, None).unwrap();
        let close = close_shift(
            &db,
            &json!({
                "shiftId": shift_id, "closingCash": 19.0,
                "expectedDriverKeptTips": 1.0, "expectedDriverPayout": 0.0,
            }),
        )
        .unwrap();
        assert_eq!(close["code"], "DRIVER_CHECKOUT_CHANGED");
        assert_eq!(
            close["driverCheckout"],
            json!({
                "tipsReceived": 0.0, "driverKeptTipLines": [], "driverDrawerPayout": 0.0,
                "amountToReturn": 20.0,
                "driverCollections": {
                    "version": 1, "deliveries": 1, "total": 0.0, "totalCents": 0, "tenders": [],
                },
            })
        );
        assert_eq!(
            get_shift_summary(&db, &shift_id).unwrap()["shift"]["status"],
            "active"
        );
    }

    #[test]
    fn fix2_win_item3_no_tips_closes_on_first_confirmation() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let (_, shift_id) = box_tip_driver_scenarios::open_driver_till(&db, 0.0);
        let close = close_shift(
            &db,
            &json!({
                "shiftId": shift_id, "closingCash": 0.0,
                "expectedDriverKeptTips": 0.0, "expectedDriverPayout": 0.0,
            }),
        )
        .unwrap();
        assert_eq!(close["success"], true, "{close}");
        assert_eq!(close["expected"], 0.0);
        assert_eq!(close["variance"], 0.0);
    }

    #[test]
    fn fix2_win_item3_payout_changes_even_when_kept_tips_stay_the_same() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let shift_id = open_driver_with_card_tip(&db, 1.0);
        let preview = get_shift_summary(&db, &shift_id).unwrap();
        assert_eq!(preview["tipsReceived"], 1.0);
        assert_eq!(preview["amountToReturn"], 0.0);
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE staff_shifts SET opening_cash_amount=0.25, opening_cash_amount_cents=25
             WHERE id=?1",
                [&shift_id],
            )
            .unwrap();
        let close = close_shift(
            &db,
            &json!({
                "shiftId": shift_id, "closingCash": 0.0,
                "expectedDriverKeptTips": 1.0, "expectedDriverPayout": 0.0,
            }),
        )
        .unwrap();
        assert_eq!(close["code"], "DRIVER_CHECKOUT_CHANGED");
        assert_eq!(close["driverCheckout"]["tipsReceived"], 1.0);
        assert_eq!(close["driverCheckout"]["driverDrawerPayout"], 0.75);
        assert_eq!(
            get_shift_summary(&db, &shift_id).unwrap()["shift"]["status"],
            "active"
        );
    }

    #[test]
    fn fix2_win_item3_accepts_a_changed_due_with_unchanged_tip_and_payout() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let shift_id = open_driver_with_card_tip(&db, 20.0);
        let preview = get_shift_summary(&db, &shift_id).unwrap();
        assert_eq!(preview["amountToReturn"], 19.0);
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE staff_shifts SET opening_cash_amount=21.0, opening_cash_amount_cents=2100
             WHERE id=?1",
                [&shift_id],
            )
            .unwrap();
        let close = close_shift(&db, &json!({
            "shiftId": shift_id, "closingCash": 19.0,
            "expectedDriverReturn": 19.0, "expectedDriverKeptTips": 1.0, "expectedDriverPayout": 0.0,
        })).unwrap();
        assert_eq!(close["success"], true, "{close}");
        assert_eq!(close["expected"], 20.0);
        assert_eq!(close["variance"], -1.0);
    }

    #[test]
    fn fix_win2_payout_without_receiving_drawer_rolls_back() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let shift_id = open_driver_with_card_tip(&db, 0.0);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute("UPDATE cash_drawer_sessions SET closed_at=opened_at", [])
                .unwrap();
            conn.execute(
                "UPDATE staff_shifts SET status='closed' WHERE role_type='cashier'",
                [],
            )
            .unwrap();
        }
        let close = close_shift(
            &db,
            &json!({
                "shiftId": shift_id, "closingCash": -1.0, "expectedDriverKeptTips": 1.0, "expectedDriverPayout": 1.0,
            }),
        );
        assert_eq!(
            close.unwrap_err(),
            "Cannot close driver shift with returned cash but no active cashier drawer"
        );
        let conn = db.conn.lock().unwrap();
        assert!(crate::db::get_setting(&conn, "shift_driver_kept_tips", &shift_id).is_none());
        let (status, count): (String, Option<i64>) = conn
            .query_row(
                "SELECT status, closing_cash_amount_cents FROM staff_shifts WHERE id=?1",
                [&shift_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "active");
        assert_eq!(count, None);
        let drawer_return: i64 = conn
            .query_row(
                "SELECT COALESCE(driver_cash_returned_cents, 0) FROM cash_drawer_sessions",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(drawer_return, 0);
    }

    #[test]
    fn fix_win2_void_changes_payout_and_requires_new_confirmation() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let shift_id = open_driver_with_card_tip(&db, 0.0);
        let summary = get_shift_summary(&db, &shift_id).unwrap();
        assert_eq!(summary["amountToReturn"], -1.0);
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE order_payments SET status='voided' WHERE order_id='ord-ct1' AND tip_recipient_role='driver'",
                [],
            )
            .unwrap();
        let close = close_shift(
            &db,
            &json!({
                "shiftId": shift_id, "closingCash": -1.0, "expectedDriverKeptTips": 1.0, "expectedDriverPayout": 1.0,
            }),
        )
        .unwrap();
        assert_eq!(close["success"], false);
        assert_eq!(close["driverCheckout"]["amountToReturn"], 0.0);
        assert_eq!(close["driverCheckout"]["tipsReceived"], 0.0);
        assert_eq!(
            get_shift_summary(&db, &shift_id).unwrap()["shift"]["status"],
            "active"
        );
        assert!(crate::db::get_setting(
            &db.conn.lock().unwrap(),
            "shift_driver_kept_tips",
            &shift_id
        )
        .is_none());
        let close = close_shift(
            &db,
            &json!({
                "shiftId": shift_id, "closingCash": 0.0, "expectedDriverKeptTips": 0.0, "expectedDriverPayout": 0.0,
            }),
        )
        .unwrap();
        assert_eq!(close["closing"], 0.0);
        assert_eq!(close["variance"], 0.0);
    }

    /// Z-17/08, defect 3: the founder decided on 21/11/2026
    /// («Το κρατά από τα μετρητά»). The driver keeps the card tip from the float.
    #[test]
    fn test_driver_card_tip_is_deducted_from_expected_cash_return() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let shift_id = open_driver_with_card_tip(&db, 20.0);
        let summary = get_shift_summary(&db, &shift_id).unwrap();
        assert_eq!(summary["tipsReceived"], 1.0);
        assert_eq!(summary["amountToReturn"], 19.0);

        let result = close_shift(&db, &json!({"shiftId": shift_id, "closingCash": 19.0, "expectedDriverKeptTips": 1.0, "expectedDriverPayout": 0.0})).unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["expected"], 19.0);
        assert_eq!(result["variance"], 0.0);
    }

    #[test]
    fn wt_close_driver_wire_write_failure_preserves_released_checkout() {
        let _fake = crate::tests::fake_keyring::install_empty();
        for action in [None, Some("ABORT"), Some("ROLLBACK")] {
            let db = test_db();
            let (_, shift_id) = box_tip_driver_scenarios::open_driver_till(&db, 20.0);
            let order_id = uuid::Uuid::new_v4().to_string();
            box_tip_driver_scenarios::seed_phone_order(&db, &order_id, 1500, 100);
            crate::payments::record_payment(
                &db,
                &json!({
                    "orderId": order_id, "method": "card", "amount": 15.0,
                    "tipAmount": 1.0, "tipRecipientRole": "driver",
                }),
            )
            .unwrap();
            box_tip_driver_scenarios::assign(&db, &order_id);
            if let Some(action) = action {
                db.conn
                    .lock()
                    .unwrap()
                    .execute_batch(&format!(
                        "CREATE TEMP TRIGGER fail_driver_wire BEFORE INSERT ON local_settings
                     WHEN NEW.setting_category='shift_driver_kept_tips_wire'
                     BEGIN SELECT RAISE({action}, 'cannot store driver sync snapshot'); END;"
                    ))
                    .unwrap();
            }

            let close = close_shift(
                &db,
                &json!({
                    "shiftId": shift_id, "closingCash": 19.0,
                    "expectedDriverKeptTips": 1.0, "expectedDriverPayout": 0.0,
                }),
            )
            .unwrap();
            assert_eq!(close["success"], true);
            assert_eq!(close["expected"], 19.0);
            assert_eq!(close["closing"], 19.0);
            assert_eq!(close["variance"], 0.0);
            let summary = get_shift_summary(&db, &shift_id).unwrap();
            assert_eq!(summary["shift"]["status"], "closed");
            assert_eq!(summary["tipsReceived"], 1.0);
            assert_eq!(summary["driverKeptTipLines"][0]["amount"], 1.0);
            let queued = load_latest_shift_sync_payload(&db, "UPDATE", &shift_id);
            assert_eq!(queued.get("keptTips").is_some(), action.is_none());
            let conn = db.conn.lock().unwrap();
            let frozen_wire =
                crate::db::get_setting(&conn, "shift_driver_kept_tips_wire", &shift_id);
            assert_eq!(frozen_wire.is_some(), action.is_none());
        }
    }

    #[test]
    fn negative_driver_return_records_drawer_payout_even_with_zero_counted_input() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let shift_id = open_driver_with_card_tip(&db, 0.0);
        let summary = get_shift_summary(&db, &shift_id).unwrap();
        assert_eq!(summary["tipsReceived"], 1.0);
        assert_eq!(summary["amountToReturn"], -1.0);

        let result = close_shift(&db, &json!({
            "shiftId": shift_id, "closingCash": 0.0, "expectedDriverKeptTips": 1.0, "expectedDriverPayout": 1.0,
        })).unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["expected"], -1.0);
        assert_eq!(result["variance"], 0.0);
        assert_eq!(result["closing"], -1.0);
        let summary = get_shift_summary(&db, &shift_id).unwrap();
        assert_eq!(summary["shift"]["closing_cash_amount"], -1.0);
        assert_eq!(summary["driverDrawerPayout"], 1.0);
    }

    #[test]
    fn driver_tips_require_retained_receipts_and_sum_only_credited_payment_tips() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let shift_id = open_driver_with_card_tip(&db, 20.0);
        let conn = db.conn.lock().unwrap();
        let at = chrono::Utc::now().to_rfc3339();
        for (id, method, status, origin, metadata) in [
            ("other", "other", "completed", "manual", None),
            ("voided", "cash", "voided", "manual", None),
            ("refund", "card", "refunded", "manual", None),
            ("net-zero", "cash", "completed", "manual", None),
            ("review", "cash", "duplicate_review", "manual", None),
            (
                "platform-held",
                "card",
                "duplicate_review",
                "manual",
                Some(r#"{"duplicate_review":{"reason":"platform_held"}}"#),
            ),
            (
                "placeholder",
                "cash",
                "completed",
                "sync_reconstructed",
                None,
            ),
            (
                "remote-return",
                "card",
                "completed",
                "manual",
                Some(r#"{"canonical_return_status":"refunded"}"#),
            ),
        ] {
            conn.execute(
                "INSERT INTO orders (id, items, order_type, total_amount, total_amount_cents,
                    tip_amount, tip_amount_cents, status, payment_status, staff_shift_id,
                    created_at, updated_at)
                 VALUES (?1, '[]', 'delivery', 10.0, 1000, 2.0, 200, 'delivered', 'paid',
                    ?2, ?3, ?3)",
                params![id, shift_id, at],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO order_payments (id, order_id, method, amount, amount_cents,
                    tip_amount, tip_amount_cents, status, payment_origin, metadata,
                    tip_recipient_staff_shift_id, currency, created_at, updated_at)
                 VALUES (?1, ?1, ?2, 10.0, 1000, 2.0, 200, ?3, ?4, ?5, ?6, 'EUR', ?7, ?7)",
                params![id, method, status, origin, metadata, shift_id, at],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO payment_adjustments (
                id, payment_id, order_id, adjustment_type, amount, amount_cents, reason, created_at, updated_at
             ) VALUES ('refund-net-zero', 'net-zero', 'net-zero', 'refund', 10.0, 1000, 'returned', ?1, ?1)",
            [&at],
        )
        .unwrap();
        for (id, credited_to) in [
            ("extra-credited", Some(shift_id.as_str())),
            ("uncredited", None),
        ] {
            conn.execute(
                "INSERT INTO order_payments (
                    id, order_id, method, amount, amount_cents, tip_amount, tip_amount_cents,
                    status, tip_recipient_staff_shift_id, currency, created_at, updated_at
                 ) VALUES (?1, 'ord-ct1', 'card', 2.0, 200, 0.25, 25, 'completed', ?2, 'EUR', ?3, ?3)",
                params![id, credited_to, at],
            )
            .unwrap();
        }
        assert_eq!(
            compute_driver_shift_tip_total_in_window(&conn, &shift_id, None, None).unwrap(),
            1.25
        );
    }

    /// A cancelled sale with no recorded return still represents held cash.
    /// Status is not evidence that the cashier physically returned the money.
    #[test]
    fn cancellation_cashier_retained_receipt_stays_in_drawer_until_return() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "b-cx", "EUR");
        let open = serde_json::json!({
            "staffId": "staff-cx", "branchId": "b-cx", "terminalId": "t-cx",
            "roleType": "cashier", "openingCash": 100.0,
        });
        let shift_id = open_shift(&db, &open).unwrap()["shiftId"]
            .as_str()
            .unwrap()
            .to_string();
        {
            let conn = db.conn.lock().unwrap();
            for (oid, pid, status, amount, cents) in [
                ("ord-cx-live", "pay-cx-live", "completed", 50.0, 5000),
                ("ord-cx-dead", "pay-cx-dead", "cancelled", 11.4, 1140),
            ] {
                conn.execute(
                    "INSERT INTO orders (currency, branch_id,
                        id, items, order_type, total_amount, total_amount_cents,
                        status, payment_status, staff_shift_id, sync_status, created_at, updated_at
                     ) VALUES ('EUR', 'b-cx', ?1, '[]', 'pickup', ?2, ?3, ?4, 'paid', ?5, 'pending', strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
                    params![oid, amount, cents, status, shift_id],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO order_payments (currency,
                        id, order_id, method, amount, amount_cents, staff_shift_id,
                        status, sync_status, sync_state, created_at, updated_at
                     ) VALUES ('EUR', ?1, ?2, 'cash', ?3, ?4, ?5, 'completed', 'pending', 'pending', strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
                    params![pid, oid, amount, cents, shift_id],
                )
                .unwrap();
            }
        }

        // Pin every fixture row inside the [check_in, close] window: the
        // fixtures were stamped by SQLite's clock while the window bounds come
        // from chrono's — a millisecond of skew between the two made this
        // test flaky.
        {
            let conn = db.conn.lock().unwrap();
            let check_in: String = conn
                .query_row(
                    "SELECT check_in_time FROM staff_shifts WHERE id = ?1",
                    params![shift_id],
                    |row| row.get(0),
                )
                .unwrap();
            for sql in [
                "UPDATE orders SET created_at = ?1, updated_at = ?1 WHERE id IN ('ord-cx-live', 'ord-cx-dead')",
                "UPDATE order_payments SET created_at = ?1, updated_at = ?1 WHERE id IN ('pay-cx-live', 'pay-cx-dead')",
            ] {
                conn.execute(sql, params![check_in]).unwrap();
            }
        }

        // Sale metrics exclude cancellation, while actual drawer cash remains.
        let close = serde_json::json!({ "shiftId": shift_id, "closingCash": 161.4 });
        let result = close_shift(&db, &close).unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["expected"], 161.4);
        assert_eq!(result["variance"], 0.0);
    }

    /// Z-17/08 forensics defect 1, both faces: a CARD refund must not lower
    /// cash expected, while a CASH refund handed from THIS cashier drawer for
    /// another shift's order (the live 0,09) must.
    #[test]
    fn test_refunds_count_cash_only_and_follow_the_paying_drawer() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "b-rf", "EUR");
        let open = serde_json::json!({
            "staffId": "staff-rf", "branchId": "b-rf", "terminalId": "t-rf",
            "roleType": "cashier", "openingCash": 100.0,
        });
        let shift_id = open_shift(&db, &open).unwrap()["shiftId"]
            .as_str()
            .unwrap()
            .to_string();
        {
            let conn = db.conn.lock().unwrap();
            // A cashier cash sale of 50 with a CARD refund of 5: the 5 went
            // back onto the card, the drawer still holds all 50.
            conn.execute(
                "INSERT INTO orders (currency, branch_id, id, items, order_type, total_amount, total_amount_cents,
                    status, payment_status, staff_shift_id, sync_status, created_at, updated_at) VALUES ('EUR', 'b-rf', 'ord-rf-card', '[]', 'pickup', 50.0, 5000, 'completed', 'paid', ?1,
                    'pending', strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
                params![shift_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO order_payments (currency, id, order_id, method, amount, amount_cents,
                    staff_shift_id, status, sync_status, sync_state, created_at, updated_at) VALUES ('EUR', 'pay-rf-card', 'ord-rf-card', 'cash', 50.0, 5000, ?1,
                    'completed', 'pending', 'pending', strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
                params![shift_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type,
                    amount, amount_cents, reason, sync_state, created_at, updated_at,
                    refund_method, cash_handler, adjustment_context)
                 VALUES ('adj-rf-card', 'pay-rf-card', 'ord-rf-card', 'refund',
                    5.0, 500, 'card refund', 'pending', strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now'),
                    'card', NULL, 'manual')",
                [],
            )
            .unwrap();
            // A DRIVER-shift order whose 0,09 cash refund the cashier drawer
            // paid out (cash_handler = 'cashier_drawer').
            conn.execute(
                "INSERT INTO staff_shifts (currency, id, staff_id, role_type, branch_id, terminal_id,
                    check_in_time, opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version, sync_status, created_at, updated_at) VALUES ('EUR', 'rf-driver', 'driver-rf', 'driver', 'b-rf', 't-rf',
                    strftime('%Y-%m-%dT%H:%M:%fZ','now'), 0.0, 0, 'active', 2, 'pending', strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO orders (currency, branch_id, id, items, order_type, total_amount, total_amount_cents,
                    status, payment_status, staff_shift_id, sync_status, created_at, updated_at) VALUES ('EUR', 'b-rf', 'ord-rf-drv', '[]', 'delivery', 41.34, 4134, 'completed', 'paid', 'rf-driver',
                    'pending', strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO order_payments (currency, id, order_id, method, amount, amount_cents,
                    staff_shift_id, status, sync_status, sync_state, created_at, updated_at) VALUES ('EUR', 'pay-rf-drv', 'ord-rf-drv', 'cash', 41.34, 4134, 'rf-driver',
                    'completed', 'pending', 'pending', strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type,
                    amount, amount_cents, reason, sync_state, created_at, updated_at,
                    refund_method, cash_handler, adjustment_context)
                 VALUES ('adj-rf-drv', 'pay-rf-drv', 'ord-rf-drv', 'refund',
                    0.09, 9, 'cash refund from cashier drawer', 'pending', strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now'),
                    'cash', 'cashier_drawer', 'manual')",
                [],
            )
            .unwrap();
        }

        db.conn.lock().unwrap().execute("UPDATE payment_adjustments SET staff_shift_id=?1 WHERE id IN ('adj-rf-card', 'adj-rf-drv')", [&shift_id]).unwrap();

        // Pin every fixture row inside the [check_in, close] window: the
        // fixtures were stamped by SQLite's clock while the window bounds come
        // from chrono's — a millisecond of skew between the two made this
        // test flaky.
        {
            let conn = db.conn.lock().unwrap();
            let check_in: String = conn
                .query_row(
                    "SELECT check_in_time FROM staff_shifts WHERE id = ?1",
                    params![shift_id],
                    |row| row.get(0),
                )
                .unwrap();
            for sql in [
                "UPDATE orders SET created_at = ?1, updated_at = ?1 WHERE id IN ('ord-rf-card', 'ord-rf-drv')",
                "UPDATE order_payments SET created_at = ?1, updated_at = ?1 WHERE id IN ('pay-rf-card', 'pay-rf-drv')",
                "UPDATE payment_adjustments SET created_at = ?1, updated_at = ?1 WHERE id IN ('adj-rf-card', 'adj-rf-drv')",
            ] {
                conn.execute(sql, params![check_in]).unwrap();
            }
        }

        // Expected = 100 opening + 50 cash sale − 0,09 cashier-drawer cash
        // refund. The 5,00 card refund must not appear anywhere in cash.
        let close = serde_json::json!({ "shiftId": shift_id, "closingCash": 149.91 });
        let result = close_shift(&db, &close).unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["expected"], 149.91);
        assert_eq!(result["variance"], 0.0);
        let conn = db.conn.lock().unwrap();
        let recalculated = recompute_closed_cashier_shift_financial_snapshot(
            &conn,
            &shift_id,
            &Utc::now().to_rfc3339(),
        )
        .unwrap();
        assert_eq!(
            recalculated,
            (149.91, 0.0),
            "staff payout correction must preserve card-refund and paying-drawer scope"
        );
    }

    /// Shared rules R2 and R5 (round 3, 01/10/2026) at the cashier's close:
    /// the drawer counts only the refunds it paid. A refund naming no tender
    /// on an `other` row is no drawer cash (it was read as cash), and a refund
    /// naming no handler on an order a courier earning carries is the
    /// courier's (the drawer counted it too, on an order attributed to the
    /// cashier's shift). A cash refund naming no handler on a counter order
    /// stays the drawer's.
    #[test]
    fn test_the_drawer_counts_only_the_refunds_it_paid() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "b-r3", "EUR");
        let open = serde_json::json!({
            "staffId": "staff-r3", "branchId": "b-r3", "terminalId": "t-r3",
            "roleType": "cashier", "openingCash": 100.0,
        });
        let shift_id = open_shift(&db, &open).unwrap()["shiftId"]
            .as_str()
            .unwrap()
            .to_string();
        {
            let conn = db.conn.lock().unwrap();
            for (order_id, order_type, payment_id, method) in [
                ("ord-r3-counter", "pickup", "pay-r3-counter", "cash"),
                ("ord-r3-other", "pickup", "pay-r3-other", "other"),
                ("ord-r3-courier", "delivery", "pay-r3-courier", "cash"),
            ] {
                conn.execute(
                    "INSERT INTO orders (currency, branch_id, id, items, order_type, total_amount, total_amount_cents,
                        status, payment_status, staff_shift_id, sync_status, created_at, updated_at) VALUES ('EUR', 'b-r3', ?1, '[]', ?2, 20.0, 2000, 'completed', 'paid', ?3, 'pending',
                        strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
                    params![order_id, order_type, shift_id],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO order_payments (currency, id, order_id, method, amount, amount_cents,
                        staff_shift_id, status, sync_status, sync_state, created_at, updated_at) VALUES ('EUR', ?1, ?2, ?3, 20.0, 2000, ?4, 'completed', 'pending', 'pending',
                        strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
                    params![payment_id, order_id, method, shift_id],
                )
                .unwrap();
                // A legacy refund: no tender, no handler.
                conn.execute(
                    "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type,
                        amount, amount_cents, reason, sync_state, created_at, updated_at,
                        refund_method, cash_handler, adjustment_context)
                     VALUES (?1, ?2, ?3, 'refund', 3.0, 300, 'legacy refund', 'pending',
                        strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now'),
                        NULL, NULL, 'manual')",
                    params![format!("adj-{payment_id}"), payment_id, order_id],
                )
                .unwrap();
            }
            // The `other` tender is a delivery platform's settlement of a
            // prepaid platform order (bank money, never drawer cash). The
            // till no longer refunds one (R1, round 3 review); this legacy
            // refund stands for one an earlier build wrote.
            conn.execute(
                "UPDATE orders SET plugin = 'efood', external_plugin_order_id = 'efood-r3',
                    ghost_metadata = '{\"food_delivery\":{\"prepaid\":true,\"payment_method\":\"online\"}}'
                 WHERE id = 'ord-r3-other'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE order_payments SET transaction_ref = 'platform_settlement:online:ord-r3-other'
                 WHERE id = 'pay-r3-other'",
                [],
            )
            .unwrap();
            // The courier's order carries a courier earning.
            conn.execute(
                "INSERT INTO driver_earnings (currency, id, driver_id, staff_shift_id, order_id, branch_id,
                    delivery_fee, tip_amount, total_earning, payment_method, cash_collected,
                    card_amount, cash_to_return, settled, created_at, updated_at) VALUES ('EUR', 'earning-r3', 'driver-r3', NULL, 'ord-r3-courier', 'b-r3',
                    0, 0, 0, 'cash', 17.0, 0, 17.0, 0,
                    strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
                [],
            )
            .unwrap();
            let check_in: String = conn
                .query_row(
                    "SELECT check_in_time FROM staff_shifts WHERE id = ?1",
                    params![shift_id],
                    |row| row.get(0),
                )
                .unwrap();
            for sql in [
                "UPDATE orders SET created_at = ?1, updated_at = ?1 WHERE id LIKE 'ord-r3-%'",
                "UPDATE order_payments SET created_at = ?1, updated_at = ?1 WHERE id LIKE 'pay-r3-%'",
                "UPDATE payment_adjustments SET created_at = ?1, updated_at = ?1 WHERE id LIKE 'adj-pay-r3-%'",
            ] {
                conn.execute(sql, params![check_in]).unwrap();
            }
        }

        // Expected = 100 opening + 40 cash sales (the counter and the
        // courier's order; the `other` row is no cash) − 3,00 (the counter
        // refund the drawer paid). The `other` refund is no cash, and the
        // courier handed the courier's order's 3,00 back.
        let summary = get_shift_summary(&db, &shift_id).unwrap();
        assert_eq!(summary["cashRefunds"], 3.0, "{summary}");
        let close = serde_json::json!({ "shiftId": shift_id, "closingCash": 137.0 });
        let result = close_shift(&db, &close).unwrap();
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(result["expected"], 137.0, "{result}");
        assert_eq!(result["variance"], 0.0);
    }

    /// Z-17/08 forensics defect 4: on clean nights the closing count carries
    /// to the next opening to the cent. When it does not, the opening must
    /// carry a continuity warning so the break surfaces immediately instead
    /// of as a phantom variance in the next Z.
    #[test]
    fn test_opening_that_breaks_the_closing_carry_gets_a_continuity_warning() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "b-cc", "EUR");
        let open1 = serde_json::json!({
            "staffId": "staff-cc1", "branchId": "b-cc", "terminalId": "t-cc",
            "roleType": "cashier", "openingCash": 132.67,
        });
        let first = open_shift(&db, &open1).unwrap();
        assert!(
            first.get("drawerContinuityWarning").is_none(),
            "a terminal with no drawer history opens without a warning"
        );
        let first_id = first["shiftId"].as_str().unwrap().to_string();
        close_shift(
            &db,
            &serde_json::json!({ "shiftId": first_id, "closingCash": 150.0 }),
        )
        .unwrap();

        // The founder's night: closed on a typed «150,00», opened on the real
        // 124,67 — the warning must name both numbers.
        let open2 = serde_json::json!({
            "staffId": "staff-cc2", "branchId": "b-cc", "terminalId": "t-cc",
            "roleType": "cashier", "openingCash": 124.67,
        });
        let second = open_shift(&db, &open2).unwrap();
        let warning = second
            .get("drawerContinuityWarning")
            .expect("a mismatched opening must carry the continuity warning");
        assert_eq!(warning["previousClosing"], 150.0);
        assert_eq!(warning["opening"], 124.67);
        let second_id = second["shiftId"].as_str().unwrap().to_string();
        close_shift(
            &db,
            &serde_json::json!({ "shiftId": second_id, "closingCash": 124.67 }),
        )
        .unwrap();

        // A faithful carry opens silently.
        let open3 = serde_json::json!({
            "staffId": "staff-cc3", "branchId": "b-cc", "terminalId": "t-cc",
            "roleType": "cashier", "openingCash": 124.67,
        });
        let third = open_shift(&db, &open3).unwrap();
        assert!(
            third.get("drawerContinuityWarning").is_none(),
            "an opening equal to the last closing carries no warning"
        );
    }

    fn cashier_cancellation_ledger_fixture() -> (DbState, String, String) {
        let db = test_db();
        seed_operating_currency_for_test(&db, "cash-ledger-branch", "EUR");
        let shift = open_shift(
            &db,
            &serde_json::json!({
                "staffId":"cash-ledger-staff", "branchId":"cash-ledger-branch",
                "terminalId":"cash-ledger-terminal", "roleType":"cashier", "openingCash":0
            }),
        )
        .unwrap()["shiftId"]
            .as_str()
            .unwrap()
            .to_string();
        let at = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT check_in_time FROM staff_shifts WHERE id=?1",
                [&shift],
                |row| row.get::<_, String>(0),
            )
            .unwrap();
        (db, shift, at)
    }

    fn cashier_cancellation_receipt(
        db: &DbState,
        id: &str,
        shift: Option<&str>,
        at: &str,
        method: &str,
        amount: f64,
        order_type: &str,
        refunded: bool,
        refund_shift: Option<&str>,
    ) {
        cashier_cancellation_receipt_with_currency(
            db,
            id,
            shift,
            at,
            method,
            amount,
            order_type,
            refunded,
            refund_shift,
            Some("EUR"),
            Some("EUR"),
        );
    }

    fn cashier_cancellation_receipt_with_currency(
        db: &DbState,
        id: &str,
        shift: Option<&str>,
        at: &str,
        method: &str,
        amount: f64,
        order_type: &str,
        refunded: bool,
        refund_shift: Option<&str>,
        order_currency: Option<&str>,
        payment_currency: Option<&str>,
    ) {
        let conn = db.conn.lock().unwrap();
        conn.execute("INSERT INTO orders(id,branch_id,items,order_type,total_amount,total_amount_cents,status,payment_status,staff_shift_id,currency,sync_status,created_at,updated_at)
            VALUES(?1,'cash-ledger-branch','[]',?2,?3,?4,?5,?6,?7,?9,'synced',?8,?8)",
            params![id,order_type,amount,Cents::round_half_even(amount).as_i64(),if refunded {"cancelled"} else {"completed"},if refunded {"refunded"} else {"paid"},shift,at,order_currency]).unwrap();
        conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,staff_shift_id,currency,payment_origin,sync_status,sync_state,created_at,updated_at)
            VALUES(?1,?1,?2,?3,?4,?5,?6,?8,'manual','synced','applied',?7,?7)",
            params![id,method,amount,Cents::round_half_even(amount).as_i64(),if refunded {"refunded"} else {"completed"},shift,at,payment_currency]).unwrap();
        if refunded {
            conn.execute("INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,amount_cents,reason,staff_shift_id,sync_state,created_at,updated_at,refund_method,cash_handler,adjustment_context)
                VALUES(?1,?1,?1,'refund',?2,?3,'customer return',?4,'applied',?5,?5,'cash','cashier_drawer','manual')",
                params![id,amount,Cents::round_half_even(amount).as_i64(),refund_shift,at]).unwrap();
        }
    }

    #[test]
    fn w6x_restored_cash_payout_uses_its_own_shift_and_time() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let c = db.conn.lock().unwrap();
        crate::db::set_setting(&c, "terminal", "terminal_id", "here").unwrap();
        let at = "2026-02-16T11:00:00Z";
        c.execute("INSERT INTO staff_shifts(id,staff_id,terminal_id,role_type,check_in_time,created_at,updated_at)
            VALUES('drawer','person','here','cashier',?1,?1,?1)", [at]).unwrap();
        c.execute("INSERT INTO orders(id,items,total_amount,created_at,updated_at) VALUES('sale','[]',12,?1,?1)", [at]).unwrap();
        c.execute("INSERT INTO order_payments(id,order_id,method,amount,currency,status,created_at,updated_at)
            VALUES('card','sale','card',12,'EUR','completed',?1,?1)", [at]).unwrap();
        for terminal in ["here", "away"] {
            let mut p = serde_json::json!({"adjustments":[{"id":terminal,"adjustment_type":"refund",
                "amount_cents":300,"currency":"EUR","refund_method":"cash","created_at":"2026-02-16T14:00:00Z"}]});
            crate::sync::import_canonical_payment_adjustments(&c, "sale", "card", &p).unwrap();
            let a = &mut p["adjustments"][0];
            a["client_occurred_at"] = "2026-02-16T12:00:00Z".into();
            a["terminal_id"] = terminal.into();
            a["staff_shift_id"] = "drawer".into();
            a["cash_handler"] = "cashier_drawer".into();
            for _ in 0..2 {
                crate::sync::import_canonical_payment_adjustments(&c, "sale", "card", &p).unwrap();
            }
        }
        let totals = cashier_cash_totals(&c, "drawer", at, Some("2026-02-16T13:00:00Z")).unwrap();
        assert_eq!(totals.refunds_cents, 300);
        assert_eq!(
            cashier_cash_totals(&c, "drawer", at, None)
                .unwrap()
                .refunds_cents,
            300
        );
    }

    #[test]
    fn cancellation_cashier_cash_return_preview_matches_close() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let (db, shift, at) = cashier_cancellation_ledger_fixture();
        cashier_cancellation_receipt(
            &db,
            "cash-return",
            Some(&shift),
            &at,
            "cash",
            21.0,
            "pickup",
            true,
            Some(&shift),
        );
        let summary = get_shift_summary(&db, &shift).unwrap();
        assert_eq!(summary["cashierCash"]["cashCollectionsCents"], 2100);
        assert_eq!(summary["cashierCash"]["cashRefundsCents"], 2100);
        assert_eq!(summary["breakdown"]["overall"]["totalAmount"], 0.0);
        let closed =
            close_shift(&db, &serde_json::json!({"shiftId":shift,"closingCash":0})).unwrap();
        assert_eq!(closed["success"], true, "{closed}");
        assert_eq!(closed["expected"], 0.0);
    }

    #[test]
    fn cancellation_cashier_card_to_cash_return_preserves_real_cash_outflow() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let (db, shift, at) = cashier_cancellation_ledger_fixture();
        cashier_cancellation_receipt(
            &db,
            "cash-part",
            Some(&shift),
            &at,
            "cash",
            15.0,
            "pickup",
            true,
            Some(&shift),
        );
        cashier_cancellation_receipt(
            &db,
            "card-part",
            Some(&shift),
            &at,
            "card",
            6.0,
            "pickup",
            true,
            Some(&shift),
        );
        let summary = get_shift_summary(&db, &shift).unwrap();
        assert_eq!(summary["cashierCash"]["cashCollections"], 15.0);
        assert_eq!(summary["cashierCash"]["cashRefunds"], 21.0);
        let closed =
            close_shift(&db, &serde_json::json!({"shiftId":shift,"closingCash":0})).unwrap();
        assert_eq!(closed["success"], true, "{closed}");
        assert_eq!(closed["expected"], -6.0);
        assert_eq!(closed["variance"], 6.0);
    }

    #[test]
    fn cancellation_cashier_delivery_collection_is_drawer_money() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let (db, shift, at) = cashier_cancellation_ledger_fixture();
        cashier_cancellation_receipt(
            &db,
            "delivery-cash",
            Some(&shift),
            &at,
            "cash",
            11.0,
            "delivery",
            false,
            None,
        );
        let summary = get_shift_summary(&db, &shift).unwrap();
        assert_eq!(summary["cashierCash"]["cashCollectionsCents"], 1100);
        assert_eq!(summary["breakdown"]["instore"]["cashTotal"], 0.0);
        let closed =
            close_shift(&db, &serde_json::json!({"shiftId":shift,"closingCash":11})).unwrap();
        assert_eq!(closed["success"], true, "{closed}");
        assert_eq!(closed["expected"], 11.0);
    }

    #[test]
    fn cancellation_cashier_refunds_use_recorded_paying_shift_not_collection_owner() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let (db, shift, at) = cashier_cancellation_ledger_fixture();
        let other=open_shift(&db,&serde_json::json!({"staffId":"other-cashier","branchId":"cash-ledger-branch","terminalId":"other-terminal","roleType":"cashier","openingCash":0})).unwrap()["shiftId"].as_str().unwrap().to_string();
        // Use this exact event inside both windows.
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE staff_shifts SET check_in_time=?1 WHERE id=?2",
                params![at, other],
            )
            .unwrap();
        cashier_cancellation_receipt(
            &db,
            "cross-shift-card",
            Some(&other),
            &at,
            "card",
            6.0,
            "pickup",
            true,
            Some(&shift),
        );
        cashier_cancellation_receipt(
            &db,
            "unknown-collection",
            None,
            &at,
            "cash",
            11.0,
            "delivery",
            true,
            Some(&shift),
        );
        let ours = get_shift_summary(&db, &shift).unwrap();
        let theirs = get_shift_summary(&db, &other).unwrap();
        assert_eq!(ours["cashierCash"]["cashCollectionsCents"], 0);
        assert_eq!(ours["cashierCash"]["cashRefundsCents"], 1700);
        assert_eq!(theirs["cashierCash"]["cashRefundsCents"], 0);
    }

    #[test]
    fn cancellation_cashier_currency_uses_money_not_legacy_sale_header() {
        let _fake = crate::tests::fake_keyring::install_empty();
        // Payment receipts have a required currency; legacy order headers may not.
        for receipt_currency in [Some("EUR"), Some("USD")] {
            let (db, shift, at) = cashier_cancellation_ledger_fixture();
            cashier_cancellation_receipt_with_currency(
                &db,
                "legacy-unit",
                Some(&shift),
                &at,
                "cash",
                11.0,
                "pickup",
                true,
                Some(&shift),
                None,
                receipt_currency,
            );
            let summary = get_shift_summary(&db, &shift).unwrap();
            assert_eq!(summary["currency"], Value::Null);
            assert_eq!(
                summary["cashierCash"]["currency"],
                if receipt_currency == Some("EUR") {
                    serde_json::json!("EUR")
                } else {
                    Value::Null
                }
            );
        }
    }

    #[test]
    fn cancellation_cashier_actual_mixed_receipts_and_returns_keep_six_euro_difference() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let (db, shift, at) = cashier_cancellation_ledger_fixture();
        for (id, method, amount, kind) in [
            ("old-cash", "cash", 15.0, "pickup"),
            ("old-card", "card", 6.0, "pickup"),
            ("delivery-18", "cash", 18.3, "delivery"),
            ("delivery-11", "cash", 11.0, "delivery"),
        ] {
            cashier_cancellation_receipt(
                &db,
                id,
                Some(&shift),
                &at,
                method,
                amount,
                kind,
                true,
                Some(&shift),
            );
        }
        let summary = get_shift_summary(&db, &shift).unwrap();
        assert_eq!(summary["cashierCash"]["cashCollectionsCents"], 4430);
        assert_eq!(summary["cashierCash"]["cashRefundsCents"], 5030);
        assert_eq!(summary["cashierCash"]["currency"], "EUR");
        let closed =
            close_shift(&db, &serde_json::json!({"shiftId":shift,"closingCash":0})).unwrap();
        assert_eq!(closed["success"], true, "{closed}");
        assert_eq!(closed["expected"], -6.0);
        assert_eq!(closed["variance"], 6.0);
    }

    #[test]
    fn cancellation_cashier_excludes_nonmoney_and_keeps_receipt_time_and_original_owner() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let (db, shift, at) = cashier_cancellation_ledger_fixture();
        for id in [
            "normal",
            "test",
            "ghost",
            "void",
            "unproven",
            "orphan",
            "legacy-owner",
            "legacy-courier",
        ] {
            cashier_cancellation_receipt(
                &db,
                id,
                if id == "orphan" { None } else { Some(&shift) },
                &at,
                "cash",
                1.0,
                "pickup",
                false,
                None,
            );
        }
        {
            let conn = db.conn.lock().unwrap();
            conn.execute("UPDATE orders SET is_test=1 WHERE id='test'", [])
                .unwrap();
            conn.execute("UPDATE orders SET is_ghost=1 WHERE id='ghost'", [])
                .unwrap();
            conn.execute(
                "UPDATE order_payments SET status='voided' WHERE id='void'",
                [],
            )
            .unwrap();
            conn.execute("UPDATE order_payments SET payment_origin='sync_reconstructed',remote_payment_id=NULL WHERE id='unproven'",[]).unwrap();
            conn.execute(
                "UPDATE order_payments SET staff_shift_id=NULL WHERE id='legacy-owner'",
                [],
            )
            .unwrap();
            conn.execute("UPDATE orders SET created_at='2000-01-01',updated_at='2000-01-01' WHERE id='normal'",[]).unwrap();
            conn.execute(
                "UPDATE order_payments SET staff_shift_id=NULL WHERE id='legacy-courier'",
                [],
            )
            .unwrap();
            conn.execute("INSERT INTO driver_earnings(id,driver_id,order_id,branch_id,delivery_fee,tip_amount,total_earning,payment_method,cash_collected,currency,created_at,updated_at) VALUES('legacy-earning','driver','legacy-courier','cash-ledger-branch',0,0,0,'cash',1,'EUR',?1,?1)",[&at]).unwrap();
        }
        let summary = get_shift_summary(&db, &shift).unwrap();
        assert_eq!(summary["cashierCash"]["cashCollectionsCents"], 200);
        assert_eq!(summary["cashierCash"]["cashRefundsCents"], 0);
    }

    #[test]
    fn cancellation_cashier_staff_handback_credit_is_not_a_second_collection() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let (db, shift, at) = cashier_cancellation_ledger_fixture();
        cashier_cancellation_receipt(
            &db,
            "staff-return",
            Some("original-driver"),
            &at,
            "cash",
            21.0,
            "delivery",
            true,
            Some(&shift),
        );
        {
            let conn = db.conn.lock().unwrap();
            conn.execute("INSERT INTO staff_shifts(id,staff_id,role_type,branch_id,check_in_time,check_out_time,status,currency,created_at,updated_at) VALUES('original-driver','driver','driver','cash-ledger-branch',?1,?1,'closed','EUR',?1,?1)",[&at]).unwrap();
            let drawer: String = conn
                .query_row(
                    "SELECT id FROM cash_drawer_sessions WHERE staff_shift_id=?1",
                    [&shift],
                    |r| r.get(0),
                )
                .unwrap();
            conn.execute("INSERT INTO staff_order_cash_returns(id,organization_id,branch_id,terminal_id,order_id,payment_id,source_staff_id,source_staff_shift_id,source_role,receiving_cashier_shift_id,receiving_drawer_id,amount_cents,currency,cancellation_event_id,actor_staff_id,reason,occurred_at,idempotency_key,payload_json)
                VALUES('handback','org','cash-ledger-branch','cash-ledger-terminal','staff-return','staff-return','driver','original-driver','driver',?1,?2,2100,'EUR','event','cashier','return',?3,'handback','{}')",params![shift,drawer,at]).unwrap();
            conn.execute("UPDATE cash_drawer_sessions SET driver_cash_returned=21,driver_cash_returned_cents=2100 WHERE id=?1",[drawer]).unwrap();
        }
        let summary = get_shift_summary(&db, &shift).unwrap();
        assert_eq!(summary["cashierCash"]["cashCollectionsCents"], 0);
        assert_eq!(summary["cashierCash"]["cashRefundsCents"], 2100);
        assert_eq!(summary["cashDrawer"]["driver_cash_returned"], 21.0);
        let closed =
            close_shift(&db, &serde_json::json!({"shiftId":shift,"closingCash":0})).unwrap();
        assert_eq!(closed["success"], true, "{closed}");
        assert_eq!(closed["expected"], 0.0);
    }

    /// Codex P1 on the cancelled-order exclusion: collect 11,40, cancel,
    /// hand the 11,40 back — physically net zero. Excluding only the sale
    /// while still subtracting the refund would report a false shortage.
    #[test]
    fn test_cancelled_then_refunded_order_nets_zero() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "b-cr", "EUR");
        let open = serde_json::json!({
            "staffId": "staff-cr", "branchId": "b-cr", "terminalId": "t-cr",
            "roleType": "cashier", "openingCash": 100.0,
        });
        let shift_id = open_shift(&db, &open).unwrap()["shiftId"]
            .as_str()
            .unwrap()
            .to_string();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO orders (currency, branch_id, id, items, order_type, total_amount, total_amount_cents,
                    status, payment_status, staff_shift_id, sync_status, created_at, updated_at) VALUES ('EUR', 'b-cr', 'ord-cr', '[]', 'pickup', 11.4, 1140, 'cancelled', 'paid', ?1,
                    'pending', strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
                params![shift_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO order_payments (currency, id, order_id, method, amount, amount_cents,
                    staff_shift_id, status, sync_status, sync_state, created_at, updated_at) VALUES ('EUR', 'pay-cr', 'ord-cr', 'cash', 11.4, 1140, ?1,
                    'completed', 'pending', 'pending', strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
                params![shift_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type,
                    amount, amount_cents, reason, sync_state, created_at, updated_at,
                    refund_method, cash_handler, adjustment_context)
                 VALUES ('adj-cr', 'pay-cr', 'ord-cr', 'refund',
                    11.4, 1140, 'cancelled and returned', 'pending',
                    strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now'),
                    'cash', 'cashier_drawer', 'manual')",
                [],
            )
            .unwrap();
        }

        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE payment_adjustments SET staff_shift_id=?1 WHERE id IN ('adj-cr')",
                [&shift_id],
            )
            .unwrap();

        // Pin every fixture row inside the [check_in, close] window: the
        // fixtures were stamped by SQLite's clock while the window bounds come
        // from chrono's — a millisecond of skew between the two made this
        // test flaky.
        {
            let conn = db.conn.lock().unwrap();
            let check_in: String = conn
                .query_row(
                    "SELECT check_in_time FROM staff_shifts WHERE id = ?1",
                    params![shift_id],
                    |row| row.get(0),
                )
                .unwrap();
            for sql in [
                "UPDATE orders SET created_at = ?1, updated_at = ?1 WHERE id = 'ord-cr'",
                "UPDATE order_payments SET created_at = ?1, updated_at = ?1 WHERE id = 'pay-cr'",
                "UPDATE payment_adjustments SET created_at = ?1, updated_at = ?1 WHERE id = 'adj-cr'",
            ] {
                conn.execute(sql, params![check_in]).unwrap();
            }
        }

        // Net zero: neither the excluded sale nor its mirror refund may move
        // the drawer expectation.
        let close = serde_json::json!({ "shiftId": shift_id, "closingCash": 100.0 });
        let result = close_shift(&db, &close).unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["expected"], 100.0);
        assert_eq!(result["variance"], 0.0);
    }

    /// Codex P2 on the continuity check: the stuck-shift recovery flow
    /// force-closes drawers with a synthetic closing of 0 and no count —
    /// that sentinel must not fuel a false "last closed with 0" alarm.
    #[test]
    fn test_recovery_sentinel_close_does_not_trigger_continuity_warning() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "b-rec", "EUR");
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO staff_shifts (currency, id, staff_id, role_type, branch_id, terminal_id,
                    check_in_time, opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version, sync_status, created_at, updated_at) VALUES ('EUR', 'shift-recovered', 'cashier-rec', 'cashier', 'b-rec', 't-rec',
                    strftime('%Y-%m-%dT%H:%M:%fZ','now','-1 hour'), 120.0, 12000, 'abandoned', 2, 'pending',
                    strftime('%Y-%m-%dT%H:%M:%fZ','now','-1 hour'), strftime('%Y-%m-%dT%H:%M:%fZ','now','-30 minutes'))",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cash_drawer_sessions (currency, id, staff_shift_id, cashier_id, branch_id, terminal_id,
                    opening_amount, opening_amount_cents, closing_amount, closing_amount_cents,
                    opened_at, closed_at, created_at, updated_at) VALUES ('EUR', 'drawer-recovered', 'shift-recovered', 'cashier-rec', 'b-rec', 't-rec',
                    120.0, 12000, 0.0, 0,
                    strftime('%Y-%m-%dT%H:%M:%fZ','now','-1 hour'),
                    strftime('%Y-%m-%dT%H:%M:%fZ','now','-30 minutes'),
                    strftime('%Y-%m-%dT%H:%M:%fZ','now','-1 hour'),
                    strftime('%Y-%m-%dT%H:%M:%fZ','now','-30 minutes'))",
                [],
            )
            .unwrap();
        }

        let open = serde_json::json!({
            "staffId": "staff-rec", "branchId": "b-rec", "terminalId": "t-rec",
            "roleType": "cashier", "openingCash": 120.0,
        });
        let result = open_shift(&db, &open).unwrap();
        assert!(
            result.get("drawerContinuityWarning").is_none(),
            "an unreconciled force-closed drawer must not fuel a continuity alarm"
        );
    }

    #[test]
    fn test_close_shift_persists_pending_z_report_context_when_last_shift_closes() {
        let db = test_db();

        {
            let conn = db.conn.lock().unwrap();
            // W4e Step 0: dual-populate (250.0 → 25000).
            conn.execute(
                "INSERT INTO staff_shifts (
                    id, staff_id, role_type, branch_id, terminal_id,
                    check_in_time, opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version, sync_status, created_at, updated_at
                 ) VALUES (
                    'cashier-pending-z', 'cashier-ctx', 'cashier', 'branch-ctx', 'term-ctx',
                    '2026-03-12T08:00:00Z', 250.0, 25000, 'active', 2, 'pending', '2026-03-12T08:00:00Z', '2026-03-12T08:00:00Z'
                 )",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cash_drawer_sessions (
                    id, staff_shift_id, cashier_id, branch_id, terminal_id,
                    opening_amount, opening_amount_cents, opened_at, created_at, updated_at
                 ) VALUES (
                    'drawer-pending-z', 'cashier-pending-z', 'cashier-ctx', 'branch-ctx', 'term-ctx',
                    250.0, 25000, '2026-03-12T08:00:00Z', '2026-03-12T08:00:00Z', '2026-03-12T08:00:00Z'
                 )",
                [],
            )
            .unwrap();
        }

        let result = close_shift(
            &db,
            &serde_json::json!({
                "shiftId": "cashier-pending-z",
                "closingCash": 250.0,
            }),
        )
        .expect("close shift should succeed");
        assert_eq!(result["success"], true);

        let stored_context = || {
            let conn = db.conn.lock().unwrap();
            let stored = db::get_setting(&conn, "system", "pending_z_report_context")
                .expect("pending z-report context should be stored");
            serde_json::from_str::<serde_json::Value>(&stored)
                .expect("pending z-report context should be valid json")
        };
        let parsed = stored_context();

        assert_eq!(parsed["branchId"], "branch-ctx");
        assert_eq!(parsed["periodStartAt"], "2026-03-12T08:00:00Z");
        // R5 (13/10/2026): dated by the day start, the first check-in.
        assert_eq!(parsed["dayStartAt"], "2026-03-12T08:00:00Z");
        assert_eq!(
            parsed["reportDate"],
            crate::business_day::local_report_date_from_timestamp("2026-03-12T08:00:00Z", None)
        );
        assert_eq!(parsed["frozen"], false);
        let first_cutoff = parsed["cutoffAt"]
            .as_str()
            .expect("cutoff is the last checkout")
            .to_string();

        // R2: the next last checkout of the same day moves the cutoff forward
        // (the stored context used to be returned unchanged).
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO staff_shifts (
                    id, staff_id, role_type, branch_id, terminal_id,
                    check_in_time, opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version, sync_status, created_at, updated_at
                 ) VALUES (
                    'cashier-pending-z-2', 'cashier-ctx-2', 'cashier', 'branch-ctx', 'term-ctx',
                    strftime('%Y-%m-%dT%H:%M:%fZ','now'), 100.0, 10000, 'active', 2, 'pending',
                    strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now')
                 )",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cash_drawer_sessions (
                    id, staff_shift_id, cashier_id, branch_id, terminal_id,
                    opening_amount, opening_amount_cents, opened_at, created_at, updated_at
                 ) VALUES (
                    'drawer-pending-z-2', 'cashier-pending-z-2', 'cashier-ctx-2', 'branch-ctx', 'term-ctx',
                    100.0, 10000, strftime('%Y-%m-%dT%H:%M:%fZ','now'),
                    strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now')
                 )",
                [],
            )
            .unwrap();
        }
        let second = close_shift(
            &db,
            &serde_json::json!({
                "shiftId": "cashier-pending-z-2",
                "closingCash": 100.0,
            }),
        )
        .expect("close second shift should succeed");
        assert_eq!(second["success"], true);

        let moved = stored_context();
        let moved_cutoff = moved["cutoffAt"].as_str().expect("moved cutoff");
        assert!(
            chrono::DateTime::parse_from_rfc3339(moved_cutoff).unwrap()
                > chrono::DateTime::parse_from_rfc3339(&first_cutoff).unwrap(),
            "the cutoff follows the latest checkout: {first_cutoff} -> {moved_cutoff}"
        );
        assert_eq!(moved["dayStartAt"], "2026-03-12T08:00:00Z");
    }

    #[test]
    fn test_cashier_close_returns_payment_blockers_for_unsettled_orders() {
        let db = test_db();

        {
            let conn = db.conn.lock().unwrap();
            // W4e Step 0: dual-populate (250.0/13.7 → 25000/1370).
            conn.execute(
                "INSERT INTO staff_shifts (
                    id, staff_id, role_type, branch_id, terminal_id,
                    check_in_time, opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version,
                    report_date, period_start_at, sync_status, created_at, updated_at
                 ) VALUES (
                    'cashier-blocked-close', 'cashier-ctx', 'cashier', 'branch-ctx', 'term-ctx',
                    '2026-03-12T08:00:00Z', 250.0, 25000, 'active', 2,
                    '2026-03-12', '2026-03-12T08:00:00Z', 'pending', '2026-03-12T08:00:00Z', '2026-03-12T08:00:00Z'
                 )",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cash_drawer_sessions (
                    id, staff_shift_id, cashier_id, branch_id, terminal_id,
                    opening_amount, opening_amount_cents, opened_at, created_at, updated_at
                 ) VALUES (
                    'drawer-blocked-close', 'cashier-blocked-close', 'cashier-ctx', 'branch-ctx', 'term-ctx',
                    250.0, 25000, '2026-03-12T08:00:00Z', '2026-03-12T08:00:00Z', '2026-03-12T08:00:00Z'
                 )",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO orders (
                    id, order_number, branch_id, staff_shift_id, items, total_amount, total_amount_cents, status,
                    payment_status, sync_status, created_at, updated_at
                 ) VALUES (
                    'order-blocked-close', 'ORD-blocked-close', 'branch-ctx', 'cashier-blocked-close', '[]', 13.7, 1370, 'completed',
                    'pending', 'pending', '2026-03-12T12:00:00Z', '2026-03-12T12:00:00Z'
                 )",
                [],
            )
            .unwrap();
        }

        let result = close_shift(
            &db,
            &serde_json::json!({
                "shiftId": "cashier-blocked-close",
                "closingCash": 250.0,
            }),
        )
        .expect("close shift should return a structured blocker payload");

        assert_eq!(result["success"], false);
        assert_eq!(result["errorCode"], "UNSETTLED_PAYMENT_BLOCKER");
        assert_eq!(result["blockers"][0]["orderNumber"], "ORD-blocked-close");
    }

    #[test]
    fn test_check_in_eligibility_requires_cashier_first_when_only_previous_day_cashier_exists() {
        let db = test_db();
        set_business_day_start(&db, "2026-03-22T08:00:00Z");

        {
            let conn = db.conn.lock().unwrap();
            // W4e Step 0: dual-populate (120.0 → 12000).
            conn.execute(
                "INSERT INTO staff_shifts (
                    id, staff_id, role_type, branch_id, terminal_id,
                    check_in_time, opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version, sync_status,
                    created_at, updated_at
                 ) VALUES (
                    'cashier-previous-day', 'cashier-1', 'cashier', 'branch-1', 'term-1',
                    '2026-03-21T12:00:00Z', 120.0, 12000, 'closed', 2, 'pending',
                    '2026-03-21T12:00:00Z', '2026-03-21T12:00:00Z'
                 )",
                [],
            )
            .unwrap();
        }

        let result = get_check_in_eligibility(&db, "branch-1", "term-1")
            .expect("check-in eligibility should resolve");

        assert_eq!(result["businessDayStartAt"], "2026-03-22T08:00:00Z");
        assert_eq!(result["hasCashierForBusinessDay"], false);
        assert_eq!(result["requiresCashierFirst"], true);
    }

    #[test]
    fn test_shift_open_blocks_non_cashier_before_first_cashier_of_business_day() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "branch-1", "EUR");
        set_business_day_start(&db, "2026-03-22T08:00:00Z");

        let result = open_shift(
            &db,
            &serde_json::json!({
                "staffId": "kitchen-1",
                "staffName": "Kitchen One",
                "branchId": "branch-1",
                "terminalId": "term-1",
                "roleType": "kitchen",
            }),
        );

        assert!(result.is_err(), "non-cashier shift should be blocked");
        assert_eq!(
            result.unwrap_err(),
            "The first check-in for this business day must be a cashier. Start a cashier shift first."
        );
    }

    #[test]
    fn test_shift_open_allows_cashier_as_first_shift_of_business_day() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "branch-1", "EUR");
        set_business_day_start(&db, "2026-03-22T08:00:00Z");

        let result = open_shift(
            &db,
            &serde_json::json!({
                "staffId": "cashier-1",
                "staffName": "Cashier One",
                "branchId": "branch-1",
                "terminalId": "term-1",
                "roleType": "cashier",
                "openingCash": 150.0,
            }),
        )
        .expect("cashier should be allowed as first shift");

        assert!(result["success"].as_bool().unwrap_or(true));
        let eligibility = get_check_in_eligibility(&db, "branch-1", "term-1")
            .expect("check-in eligibility should resolve after cashier opens");
        assert_eq!(eligibility["requiresCashierFirst"], false);
        assert_eq!(eligibility["hasCashierForBusinessDay"], true);
    }

    /// R5 (13/10/2026): a shift is dated by its POS day start, never by the
    /// last Z. A Z three days ago followed by today's first check-in dates
    /// both that cashier and a later waiter today (it used to file them under
    /// the last Z's date).
    #[test]
    fn test_shift_report_date_follows_pos_day_start_not_last_z() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "branch-1", "EUR");
        let last_z = (Utc::now() - chrono::Duration::days(3)).to_rfc3339();
        set_business_day_start(&db, &last_z);

        for (staff_id, role) in [("cashier-r5", "cashier"), ("waiter-r5", "waiter")] {
            open_shift(
                &db,
                &serde_json::json!({
                    "staffId": staff_id,
                    "staffName": staff_id,
                    "branchId": "branch-1",
                    "terminalId": "term-1",
                    "roleType": role,
                    "openingCash": if role == "cashier" { 100.0 } else { 0.0 },
                }),
            )
            .expect("shift should open");
        }

        let conn = db.conn.lock().unwrap();
        let cashier_check_in: String = conn
            .query_row(
                "SELECT check_in_time FROM staff_shifts WHERE staff_id = 'cashier-r5'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let expected = business_day::local_report_date_from_timestamp(&cashier_check_in, None);
        assert_ne!(
            expected,
            business_day::local_report_date_from_timestamp(&last_z, None)
        );
        for staff_id in ["cashier-r5", "waiter-r5"] {
            let report_date: String = conn
                .query_row(
                    "SELECT report_date FROM staff_shifts WHERE staff_id = ?1",
                    params![staff_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                report_date, expected,
                "{staff_id} is dated by the day start"
            );
        }
    }

    /// Item 3 (13/10/2026): only a check-in dates a shift. An order that
    /// synced in after the last Z must not date the next opening by that
    /// earlier day (Android parity).
    #[test]
    fn test_shift_report_date_ignores_an_order_synced_after_the_last_z() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "branch-1", "EUR");
        let last_z = (Utc::now() - chrono::Duration::days(2)).to_rfc3339();
        let synced_order_at =
            (Utc::now() - chrono::Duration::days(2) + chrono::Duration::minutes(15)).to_rfc3339();
        set_business_day_start(&db, &last_z);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO orders (id, order_number, items, total_amount, status, order_type,
                                     payment_status, branch_id, sync_status, created_at, updated_at)
                 VALUES ('ord-synced-late', '#1', '[]', 5.0, 'completed', 'pickup', 'paid',
                         'branch-1', 'synced', ?1, ?1)",
                params![synced_order_at],
            )
            .unwrap();
        }

        open_shift(
            &db,
            &serde_json::json!({
                "staffId": "cashier-morning",
                "staffName": "Morning",
                "branchId": "branch-1",
                "terminalId": "term-1",
                "roleType": "cashier",
                "openingCash": 100.0,
            }),
        )
        .expect("shift should open");

        let conn = db.conn.lock().unwrap();
        let (report_date, check_in): (String, String) = conn
            .query_row(
                "SELECT report_date, check_in_time FROM staff_shifts
                 WHERE staff_id = 'cashier-morning'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            report_date,
            business_day::local_report_date_from_timestamp(&check_in, None)
        );
        assert_ne!(
            report_date,
            business_day::local_report_date_from_timestamp(&synced_order_at, None),
            "the synced order does not open the staff's day"
        );
    }

    /// Item 1 (founder decision 13/10/2026), the whole scenario. A Z is issued
    /// and frozen at T1, its post-submission sync fails (offline), and the
    /// staff start the next day, which is allowed. Then:
    /// (ii) the next day starts at T1: cashier first, `is_day_start`, the
    ///      shift's period start and date come from T1, not the closed day;
    /// (i)  the issued Z still finalizes while that cashier is checked in;
    /// (iii) a refund recorded after T1 on an order of the closed window is
    ///      not deleted by the rollover: the order is kept whole.
    #[test]
    fn test_next_day_after_an_issued_z_starts_at_its_cutoff_and_the_z_still_finalizes() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "branch-1", "EUR");
        let base = Utc::now() - chrono::Duration::days(2);
        let at = |hours: i64| (base + chrono::Duration::hours(hours)).to_rfc3339();
        set_business_day_start(&db, &at(0));
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO staff_shifts (
                    id, staff_id, staff_name, branch_id, terminal_id, role_type,
                    check_in_time, check_out_time, opening_cash_amount, opening_cash_amount_cents,
                    closing_cash_amount, closing_cash_amount_cents,
                    status, calculation_version, sync_status, created_at, updated_at, currency
                 ) VALUES ('closed-day', 'cashier-closed', 'Closed Day', 'branch-1', 'term-1',
                           'cashier', ?1, ?2, 100.0, 10000, 130.0, 13000, 'closed', 2, 'synced',
                           ?1, ?2, 'EUR')",
                params![at(1), at(9)],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cash_drawer_sessions (
                    id, staff_shift_id, cashier_id, branch_id, terminal_id,
                    opening_amount, opening_amount_cents, closing_amount, closing_amount_cents,
                    opened_at, closed_at, reconciled, created_at, updated_at, currency
                 ) VALUES ('drawer-closed-day', 'closed-day', 'cashier-closed', 'branch-1', 'term-1',
                           100.0, 10000, 130.0, 13000, ?1, ?2, 1, ?1, ?2, 'EUR')",
                params![at(1), at(9)],
            )
            .unwrap();
            for (order_id, payment_id) in [
                ("ord-closed-1", "pay-closed-1"),
                ("ord-closed-2", "pay-closed-2"),
            ] {
                conn.execute(
                    "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                                         status, order_type, payment_status, staff_shift_id,
                                         branch_id, sync_status, created_at, updated_at, currency)
                     VALUES (?1, ?1, '[]', 15.0, 1500, 'completed', 'pickup', 'paid', 'closed-day',
                             'branch-1', 'synced', ?2, ?2, 'EUR')",
                    params![order_id, at(2)],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                                                 staff_shift_id, currency, created_at, updated_at)
                     VALUES (?1, ?2, 'cash', 15.0, 1500, 'completed', 'closed-day', 'EUR', ?3, ?3)",
                    params![payment_id, order_id, at(2)],
                )
                .unwrap();
            }
        }

        let payload = serde_json::json!({ "branchId": "branch-1" });
        let issued_at = base + chrono::Duration::hours(10);
        let issued = crate::zreport::prepare_z_report_submission_at(&db, &payload, issued_at)
            .expect("issue the Z");
        let cutoff = issued.rollover_timestamp.clone();
        assert_eq!(cutoff, issued_at.to_rfc3339());
        // The post-submission sync fails here: the day is not finalized.

        let status = crate::zreport::get_end_of_day_status(&db, &payload).expect("status");
        assert_eq!(status["status"], "pending_local_submit");
        assert_eq!(status["zIssued"], true);

        // (ii) The next day starts at the issued cutoff: cashier first...
        let kitchen_first = open_shift(
            &db,
            &serde_json::json!({
                "staffId": "kitchen-next",
                "branchId": "branch-1",
                "terminalId": "term-1",
                "roleType": "kitchen",
                "openingCash": 0.0,
            }),
        );
        assert!(
            kitchen_first
                .as_ref()
                .err()
                .is_some_and(|error| error.contains("must be a cashier")),
            "the next day needs its cashier first: {kitchen_first:?}"
        );
        let eligibility = get_check_in_eligibility(&db, "branch-1", "term-1").unwrap();
        assert_eq!(eligibility["businessDayStartAt"], cutoff.as_str());
        assert_eq!(eligibility["requiresCashierFirst"], true);

        open_shift(
            &db,
            &serde_json::json!({
                "staffId": "cashier-next",
                "staffName": "Next Cashier",
                "branchId": "branch-1",
                "terminalId": "term-1",
                "roleType": "cashier",
                "openingCash": 50.0,
            }),
        )
        .expect("the next day's cashier checks in");
        {
            let conn = db.conn.lock().unwrap();
            let (period_start_at, is_day_start, report_date, check_in): (
                String,
                bool,
                String,
                String,
            ) = conn
                .query_row(
                    "SELECT period_start_at, is_day_start, report_date, check_in_time
                     FROM staff_shifts WHERE staff_id = 'cashier-next'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap();
            assert_eq!(period_start_at, cutoff, "not the closed day's period start");
            assert!(
                is_day_start,
                "the first cashier after the issued Z starts the day"
            );
            assert_eq!(
                report_date,
                business_day::local_report_date_from_timestamp(&check_in, None)
            );

            // (iii) A refund recorded now, after the cutoff, on a closed-day order.
            conn.execute(
                "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type,
                                                  amount, amount_cents, reason, sync_state,
                                                  created_at, updated_at)
                 VALUES ('refund-after-cutoff', 'pay-closed-1', 'ord-closed-1', 'refund',
                         5.0, 500, 'next-day refund', 'applied', ?1, ?1)",
                params![Utc::now().to_rfc3339()],
            )
            .unwrap();
        }

        // (i) Finishing the issued Z is not held by the next day's cashier.
        let retry = crate::zreport::prepare_z_report_submission_at(&db, &payload, Utc::now())
            .expect("retry the issued Z while the next day runs");
        assert_eq!(retry.rollover_timestamp, cutoff, "the same frozen window");
        assert_eq!(retry.z_report_id, issued.z_report_id, "the same report");
        crate::zreport::finalize_prepared_z_report_submission(&db, &retry).expect("finalize");

        let conn = db.conn.lock().unwrap();
        let count = |sql: &str| -> i64 { conn.query_row(sql, [], |row| row.get(0)).unwrap() };
        assert_eq!(
            count("SELECT COUNT(*) FROM staff_shifts WHERE staff_id = 'cashier-next' AND status = 'active'"),
            1,
            "the next day's shift is untouched"
        );
        assert_eq!(
            count(
                "SELECT COUNT(*) FROM cash_drawer_sessions cds
                 JOIN staff_shifts ss ON ss.id = cds.staff_shift_id
                 WHERE ss.staff_id = 'cashier-next'"
            ),
            1,
            "and so is its drawer"
        );
        assert_eq!(
            count("SELECT COUNT(*) FROM staff_shifts WHERE id = 'closed-day'"),
            0
        );
        assert_eq!(
            count("SELECT COUNT(*) FROM cash_drawer_sessions WHERE id = 'drawer-closed-day'"),
            0
        );
        assert_eq!(
            count("SELECT COUNT(*) FROM orders WHERE id = 'ord-closed-2'"),
            0,
            "the closed day is cleared"
        );
        assert_eq!(
            count(
                "SELECT (SELECT COUNT(*) FROM orders WHERE id = 'ord-closed-1')
                      + (SELECT COUNT(*) FROM order_payments WHERE id = 'pay-closed-1')
                      + (SELECT COUNT(*) FROM payment_adjustments WHERE id = 'refund-after-cutoff')"
            ),
            3,
            "the refund recorded after the cutoff and its order are kept for the next Z"
        );
        assert_eq!(
            db::get_setting(&conn, "system", "last_z_report_timestamp").as_deref(),
            Some(cutoff.as_str())
        );
        assert_eq!(
            business_day::resolve_period_start(&conn, "branch-1", None),
            cutoff,
            "after the rollover the open day still starts at the issued cutoff"
        );
    }

    #[test]
    fn test_shift_open_allows_non_cashier_after_first_cashier_of_business_day() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "branch-1", "EUR");
        set_business_day_start(&db, "2026-03-22T08:00:00Z");

        open_shift(
            &db,
            &serde_json::json!({
                "staffId": "cashier-1",
                "staffName": "Cashier One",
                "branchId": "branch-1",
                "terminalId": "term-1",
                "roleType": "cashier",
                "openingCash": 200.0,
            }),
        )
        .expect("cashier should open first");

        let result = open_shift(
            &db,
            &serde_json::json!({
                "staffId": "kitchen-1",
                "staffName": "Kitchen One",
                "branchId": "branch-1",
                "terminalId": "term-1",
                "roleType": "kitchen",
            }),
        )
        .expect("non-cashier should open after cashier");

        assert!(result["shiftId"].as_str().is_some());
        assert_eq!(result["isDayStart"], false);
    }

    #[test]
    fn test_efood_day_start_bootstrap_without_previous_z_report() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "branch-1", "EUR");
        let first = open_shift(
            &db,
            &serde_json::json!({
                "staffId": "first", "branchId": "branch-1", "terminalId": "term-1",
                "roleType": "cashier", "openingCash": 0,
            }),
        )
        .unwrap();
        let id = first["shiftId"].as_str().unwrap();
        let payload = load_latest_shift_sync_payload(&db, "INSERT", id);
        let conn = db.conn.lock().unwrap();
        assert_eq!(payload["periodStartAt"], payload["checkInTime"]);
        assert!(efood_day_start_eligible(
            &conn, id, "branch-1", "term-1", &payload
        ));
    }

    #[test]
    fn test_efood_day_start_requires_first_live_cashier_in_current_z_period() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "branch-1", "EUR");
        set_business_day_start(&db, "2026-03-22T08:00:00Z");
        let first = open_shift(
            &db,
            &serde_json::json!({
                "staffId": "first", "branchId": "branch-1", "terminalId": "term-1",
                "roleType": "cashier", "openingCash": 0,
            }),
        )
        .unwrap();
        let first_id = first["shiftId"].as_str().unwrap();
        assert_eq!(first["isDayStart"], true);
        let payload = load_latest_shift_sync_payload(&db, "INSERT", first_id);
        assert_eq!(payload["isDayStart"], true);
        assert_eq!(payload["periodStartAt"], "2026-03-22T08:00:00Z");
        {
            let conn = db.conn.lock().unwrap();
            assert!(efood_day_start_eligible(
                &conn, first_id, "branch-1", "term-1", &payload
            ));
            assert!(!efood_day_start_eligible(
                &conn, first_id, "other", "term-1", &payload
            ));
            assert!(!efood_day_start_eligible(
                &conn, first_id, "branch-1", "other", &payload
            ));
            assert!(!efood_day_start_eligible(
                &conn,
                first_id,
                "branch-1",
                "term-1",
                &serde_json::json!({})
            ));
            conn.execute(
                "UPDATE staff_shifts SET status = 'closed' WHERE id = ?1",
                params![first_id],
            )
            .unwrap();
            assert!(!efood_day_start_eligible(
                &conn, first_id, "branch-1", "term-1", &payload
            ));
        }
        // Another shift (including an untrusted renderer flag) cannot reopen efood.
        let second = open_shift(
            &db,
            &serde_json::json!({
                "staffId": "second", "branchId": "branch-1", "terminalId": "term-1",
                "roleType": "cashier", "openingCash": 0, "isDayStart": true,
            }),
        )
        .unwrap();
        assert_eq!(second["isDayStart"], false);
        let second_id = second["shiftId"].as_str().unwrap();
        let mut forged = load_latest_shift_sync_payload(&db, "INSERT", second_id);
        forged["isDayStart"] = Value::Bool(true);
        let conn = db.conn.lock().unwrap();
        assert!(!efood_day_start_eligible(
            &conn, second_id, "branch-1", "term-1", &forged
        ));
        // An old queued open must stay ineligible after a Z rollover, even if
        // a stale local record is still active.
        conn.execute(
            "UPDATE staff_shifts SET status = 'active' WHERE id = ?1",
            params![first_id],
        )
        .unwrap();
        db::set_setting(
            &conn,
            "system",
            "last_z_report_timestamp",
            "2026-03-23T08:00:00Z",
        )
        .unwrap();
        assert!(!efood_day_start_eligible(
            &conn, first_id, "branch-1", "term-1", &payload
        ));
        conn.execute(
            "UPDATE staff_shifts SET status = 'closed', check_in_time = '2026-03-22T10:00:00Z'",
            [],
        )
        .unwrap();
        drop(conn);
        let next_day = open_shift(
            &db,
            &serde_json::json!({
                "staffId": "next-day", "branchId": "branch-1", "terminalId": "term-1",
                "roleType": "cashier", "openingCash": 0,
            }),
        )
        .unwrap();
        assert_eq!(next_day["isDayStart"], true);
        let next_id = next_day["shiftId"].as_str().unwrap();
        let next_payload = load_latest_shift_sync_payload(&db, "INSERT", next_id);
        assert_eq!(next_payload["periodStartAt"], "2026-03-23T08:00:00Z");
        let conn = db.conn.lock().unwrap();
        assert!(efood_day_start_eligible(
            &conn,
            next_id,
            "branch-1",
            "term-1",
            &next_payload
        ));
    }

    #[test]
    fn test_shift_open_sync_payload_includes_actual_check_in_and_cashier_context() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "branch-1", "EUR");

        {
            let conn = db.conn.lock().unwrap();
            // W4e Step 0: dual-populate (200.0/0.0 → 20000/0).
            conn.execute(
                "INSERT INTO staff_shifts (currency,
                    id, staff_id, staff_name, role_type, branch_id, terminal_id,
                    check_in_time, opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version, sync_status,
                    created_at, updated_at
                 ) VALUES ('EUR',
                    'cashier-sync-open', 'cashier-1', 'Cashier One', 'cashier', 'branch-1', 'term-1',
                    '2026-03-18T08:00:00Z', 200.0, 20000, 'active', 2, 'pending',
                    '2026-03-18T08:00:00Z', '2026-03-18T08:00:00Z'
                 )",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cash_drawer_sessions (currency,
                    id, staff_shift_id, cashier_id, branch_id, terminal_id,
                    opening_amount, opening_amount_cents,
                    driver_cash_given, driver_cash_given_cents,
                    opened_at, created_at, updated_at
                 ) VALUES ('EUR',
                    'drawer-sync-open', 'cashier-sync-open', 'cashier-1', 'branch-1', 'term-1',
                    200.0, 20000, 0.0, 0, '2026-03-18T08:00:00Z', '2026-03-18T08:00:00Z', '2026-03-18T08:00:00Z'
                 )",
                [],
            )
            .unwrap();
        }

        let result = open_shift(
            &db,
            &serde_json::json!({
                "staffId": "driver-1",
                "staffName": "Driver One",
                "branchId": "branch-1",
                "terminalId": "term-1",
                "roleType": "driver",
                "openingCash": 40.0,
            }),
        )
        .expect("driver shift should open");

        let driver_shift_id = result["shiftId"]
            .as_str()
            .expect("shiftId should be present")
            .to_string();

        let conn = db.conn.lock().unwrap();
        let (actual_check_in, actual_report_date, actual_period_start_at): (
            String,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT check_in_time, report_date, period_start_at
                 FROM staff_shifts
                 WHERE id = ?1",
                params![driver_shift_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        drop(conn);

        let payload = load_latest_shift_sync_payload(&db, "insert", &driver_shift_id);
        assert_eq!(payload["staffId"], "driver-1");
        assert_eq!(payload["staffName"], "Driver One");
        assert_eq!(payload["checkInTime"], actual_check_in);
        assert_eq!(payload["calculationVersion"], 2);
        assert_eq!(payload["responsibleCashierShiftId"], "cashier-sync-open");
        assert_eq!(payload["responsibleCashierDrawerId"], "drawer-sync-open");
        assert_eq!(
            payload["startingAmountSourceCashierShiftId"],
            "cashier-sync-open"
        );
        // Wave 4d wire-format cutover: the borrowed-starting-amount field is
        // emitted as integer cents (snake_case) on the outbound payload. 40
        // dollars → 4000 cents. Tests pre-dating the cutover asserted a
        // camelCase float; aligned here.
        assert_eq!(payload["borrowed_starting_amount_cents"], 4000);
        assert_eq!(payload["reportDate"], actual_report_date.unwrap());
        assert_eq!(payload["periodStartAt"], actual_period_start_at.unwrap());
    }

    /// A check-in whose PIN this till checked itself because the server could
    /// not be reached (founder decision 13/10/2026, Android parity): its
    /// queued open carries the `offline_check_in` marker the server re-checks,
    /// the cashier-first rule still holds, and every role opens (founder,
    /// 15/10/2026). An ordinary check-in is unchanged.
    #[test]
    fn an_offline_check_in_opens_every_role_with_the_marker_after_the_cashier() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "branch-1", "EUR");
        let offline = CheckInAdmission::Offline;
        let open = |staff: &str, role: &str, admission: &CheckInAdmission| {
            open_shift_with_admission(
                &db,
                &serde_json::json!({
                    "staffId": staff, "staffName": staff, "branchId": "branch-1",
                    "terminalId": "term-1", "roleType": role, "openingCash": 50.0,
                }),
                admission,
            )
        };

        for (staff, role) in [("driver-offline", "driver"), ("kitchen-offline", "kitchen")] {
            let first = open(staff, role, &offline).unwrap_err();
            assert!(first.contains("must be a cashier"), "{staff}: {first}");
        }

        let cashier =
            open("cashier-offline", "cashier", &offline).expect("an offline cashier opens the day");
        assert_eq!(cashier["offlineCheckIn"], true);
        // No gift cards here: no Ω7 review flag.
        assert!(cashier.get("ordinaryOpeningOffline").is_none());
        let shift_id = cashier["shiftId"].as_str().unwrap();
        assert_eq!(
            load_latest_shift_sync_payload(&db, "insert", shift_id)["offline_check_in"],
            true
        );
        assert!(load_latest_shift_sync_payload(&db, "insert", shift_id)
            .get("ordinary_opening_offline")
            .is_none());
        for (staff, role) in [
            ("driver-offline", "driver"),
            ("kitchen-offline", "kitchen"),
            ("server-offline", "server"),
            ("manager-offline", "manager"),
        ] {
            let opened = open(staff, role, &offline).unwrap_or_else(|error| {
                panic!("an offline {role} opens after the cashier: {error}")
            });
            assert_eq!(opened["offlineCheckIn"], true, "{role}");
            assert_eq!(
                load_latest_shift_sync_payload(&db, "insert", opened["shiftId"].as_str().unwrap())
                    ["offline_check_in"],
                true,
                "{role}"
            );
        }

        let ordinary = open("manager-online", "manager", &CheckInAdmission::Ordinary)
            .expect("an ordinary check-in opens");
        assert!(ordinary.get("offlineCheckIn").is_none());
        assert!(load_latest_shift_sync_payload(
            &db,
            "insert",
            ordinary["shiftId"].as_str().unwrap()
        )
        .get("offline_check_in")
        .is_none());
    }

    /// A test database whose cached module list says the store sells gift
    /// cards. The module cache is a file next to the database, so the caller
    /// removes the returned directory.
    fn gift_card_store_test_db(label: &str) -> (DbState, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("{label}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut db = test_db();
        db.db_path = dir.join("pos.db");
        seed_operating_currency_for_test(&db, "branch-1", "EUR");
        for (key, value) in [
            ("organization_id", "org-1"),
            ("branch_id", "branch-1"),
            ("terminal_id", "term-1"),
            ("admin_dashboard_url", "https://admin.test"),
        ] {
            assert!(crate::tests::fake_keyring::set(key, value));
        }
        crate::core_helpers::write_module_cache(
            &db,
            &serde_json::json!({ "storeScopeVersion": 3, "organizationId": "org-1",
                "branchId": "branch-1", "terminalId": "term-1", "adminDashboardUrl": "https://admin.test",
                "apiModules": [{ "module_id": "gift_cards" }] }),
        )
        .unwrap();
        (db, dir)
    }

    /// Ω7 (founder, 21/10/2026). In a gift-card store the cashier's drawer
    /// opening is the hosted original opening, which needs the server. Before,
    /// a cashier whose PIN this till checked offline was refused
    /// (`OFFLINE_CHECK_IN_GIFT_CARDS_NEED_SERVER`), and after a Z nobody could
    /// open the next day. Now the cashier opens an ordinary drawer, and the
    /// queued open carries `ordinary_opening_offline` next to
    /// `offline_check_in`, which the server flags `gift_card_ordinary_opening`.
    /// Other roles, and an ordinary check-in, carry no flag.
    #[test]
    fn an_offline_check_in_opens_a_gift_card_stores_cashier_drawer_flagged_for_review() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let (db, dir) = gift_card_store_test_db("offline-gift");
        let offline = CheckInAdmission::Offline;
        let payload = |staff: &str, role: &str| {
            serde_json::json!({
                "staffId": staff, "branchId": "branch-1", "terminalId": "term-1",
                "roleType": role, "openingCash": 50.0,
            })
        };

        let cashier = open_shift_with_admission(&db, &payload("gift-cashier", "cashier"), &offline);
        let manager = open_shift_with_admission(&db, &payload("gift-manager", "manager"), &offline);
        let online = open_shift_with_admission(
            &db,
            &payload("gift-online", "cashier"),
            &CheckInAdmission::Ordinary,
        );
        let _ = std::fs::remove_dir_all(&dir);

        let cashier = cashier.expect("an offline gift-card store cashier opens the day");
        assert_eq!(cashier["offlineCheckIn"], true);
        assert_eq!(cashier["ordinaryOpeningOffline"], true);
        let shift_id = cashier["shiftId"].as_str().unwrap();
        let queued = load_latest_shift_sync_payload(&db, "insert", shift_id);
        assert_eq!(queued["offline_check_in"], true);
        assert_eq!(queued["ordinary_opening_offline"], true);
        assert_eq!(queued["isDayStart"], true);
        let drawer_cents: i64 = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT opening_amount_cents FROM cash_drawer_sessions WHERE staff_shift_id = ?1",
                params![shift_id],
                |row| row.get(0),
            )
            .expect("an ordinary drawer");
        assert_eq!(drawer_cents, 5000);

        // A manager's opening is no hosted original opening.
        let manager = manager.expect("an offline manager opens after the cashier");
        assert_eq!(manager["offlineCheckIn"], true);
        assert!(manager.get("ordinaryOpeningOffline").is_none());
        assert!(load_latest_shift_sync_payload(
            &db,
            "insert",
            manager["shiftId"].as_str().unwrap()
        )
        .get("ordinary_opening_offline")
        .is_none());

        // A server-checked cashier's opening is decided as before.
        let online = online.expect("a server-checked cashier opens");
        assert!(online.get("ordinaryOpeningOffline").is_none());
        let online_queued =
            load_latest_shift_sync_payload(&db, "insert", online["shiftId"].as_str().unwrap());
        assert!(online_queued.get("offline_check_in").is_none());
        assert!(online_queued.get("ordinary_opening_offline").is_none());
    }

    /// Ω7: a cashier whose PIN the server checked, but whose store's gift-card
    /// status the renderer could no longer read, opens the same flagged
    /// ordinary drawer. The flag only asks for a review, so the renderer may
    /// ask for it; it never marks the opening as an offline check-in, and it
    /// does nothing on another role.
    #[test]
    fn a_server_checked_cashier_opening_takes_the_renderers_review_flag() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "branch-1", "EUR");
        let payload = |staff: &str, role: &str| {
            serde_json::json!({
                "staffId": staff, "branchId": "branch-1", "terminalId": "term-1",
                "roleType": role, "openingCash": 50.0, "ordinaryOpeningOffline": true,
            })
        };

        let cashier = open_shift_with_admission(
            &db,
            &payload("status-unread-cashier", "cashier"),
            &CheckInAdmission::Ordinary,
        )
        .expect("the cashier opens an ordinary drawer");
        assert_eq!(cashier["ordinaryOpeningOffline"], true);
        assert!(cashier.get("offlineCheckIn").is_none());
        let queued =
            load_latest_shift_sync_payload(&db, "insert", cashier["shiftId"].as_str().unwrap());
        assert_eq!(queued["ordinary_opening_offline"], true);
        assert!(queued.get("offline_check_in").is_none());

        let manager = open_shift_with_admission(
            &db,
            &payload("status-unread-manager", "manager"),
            &CheckInAdmission::Ordinary,
        )
        .expect("the manager opens");
        assert!(manager.get("ordinaryOpeningOffline").is_none());
        assert!(load_latest_shift_sync_payload(
            &db,
            "insert",
            manager["shiftId"].as_str().unwrap()
        )
        .get("ordinary_opening_offline")
        .is_none());
    }

    /// Ω7 keeps gift-card sales online-only: the ordinary drawer a gift-card
    /// store's cashier opened offline never takes a gift card on this till.
    /// A gift card is only ever debited by the server's atomic redemption
    /// (`commands/gift_cards.rs`), and a local payment refuses the method
    /// before anything is written.
    #[test]
    fn a_gift_card_sale_on_the_offline_ordinary_drawer_is_still_refused() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let (db, dir) = gift_card_store_test_db("offline-gift-sale");
        let opened = open_shift_with_admission(
            &db,
            &serde_json::json!({
                "staffId": "gift-sale-cashier", "branchId": "branch-1", "terminalId": "term-1",
                "roleType": "cashier", "openingCash": 50.0,
            }),
            &CheckInAdmission::Offline,
        );
        let _ = std::fs::remove_dir_all(&dir);
        let shift_id = opened.expect("the flagged ordinary drawer opens")["shiftId"]
            .as_str()
            .unwrap()
            .to_string();
        {
            let conn = db.conn.lock().unwrap();
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "INSERT INTO orders (currency, id, order_number, items, total_amount, total_amount_cents,
                    status, payment_status, order_type, staff_shift_id, branch_id, created_at, updated_at)
                 VALUES ('EUR', 'gift-sale-order', 'GIFT-1', '[]', 20.0, 2000,
                    'pending', 'pending', 'pickup', ?1, 'branch-1', ?2, ?2)",
                params![shift_id, now],
            )
            .unwrap();
        }

        let refused = crate::payments::record_payment(
            &db,
            &serde_json::json!({
                "orderId": "gift-sale-order", "method": "gift_card", "amount": 20.0,
                "staffShiftId": shift_id,
            }),
        )
        .expect_err("a gift card is never recorded on the till");
        assert!(refused == "PAYMENT_INVALID_REQUEST", "{refused}");
        let conn = db.conn.lock().unwrap();
        let payments: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM order_payments WHERE order_id = 'gift-sale-order'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let payment_status: String = conn
            .query_row(
                "SELECT payment_status FROM orders WHERE id = 'gift-sale-order'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(payments, 0);
        assert_eq!(payment_status, "pending");
    }

    /// A waiter phone never checks staff in without the server, in a
    /// gift-card store too: the Ω7 ordinary opening does not reach it.
    #[test]
    fn an_offline_check_in_on_a_waiter_phone_is_still_refused() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let (db, dir) = gift_card_store_test_db("offline-gift-waiter");
        db::set_setting(
            &db.conn.lock().unwrap(),
            "terminal",
            "terminal_type",
            "mobile_waiter",
        )
        .unwrap();
        let payload = |role: &str| {
            serde_json::json!({
                "staffId": "waiter-phone-staff", "branchId": "branch-1", "terminalId": "term-1",
                "roleType": role, "openingCash": 50.0,
            })
        };

        let refusals: Vec<String> = ["cashier", "server"]
            .into_iter()
            .map(|role| {
                open_shift_with_admission(&db, &payload(role), &CheckInAdmission::Offline)
                    .unwrap_err()
            })
            .collect();
        let _ = std::fs::remove_dir_all(&dir);
        for refusal in refusals {
            assert_eq!(
                refusal,
                crate::offline_check_in::OFFLINE_CHECK_IN_WAITER_TERMINAL
            );
        }
        let opened: i64 = db
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM staff_shifts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(opened, 0, "nothing opened");
    }

    #[test]
    fn workflow_audit_cashier_refund_and_split_payment_close_exactly_once() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "audit-branch", "EUR");
        let shift_id = open_shift(&db, &serde_json::json!({
            "staffId": "audit-cashier", "branchId": "audit-branch", "terminalId": "audit-terminal",
            "roleType": "cashier", "openingCash": 100.0,
        })).unwrap()["shiftId"].as_str().unwrap().to_string();
        {
            let conn = db.conn.lock().unwrap();
            let now = Utc::now().to_rfc3339();
            for (id, amount, kind) in [
                ("audit-edited", 4.0, "pickup"),
                ("audit-table", 30.0, "dine-in"),
            ] {
                conn.execute("INSERT INTO orders (currency, id, order_number, items, total_amount, total_amount_cents,
                    status, payment_status, order_type, staff_shift_id, branch_id, created_at, updated_at) VALUES ('EUR', ?1, ?1, '[]', ?2, ?3, 'completed', 'paid', ?4, ?5, 'audit-branch', ?6, ?6)",
                    params![id, amount, Cents::round_half_even(amount).as_i64(), kind, shift_id, now]).unwrap();
            }
            for (id, order, method, amount, status, tip) in [
                (
                    "audit-original",
                    "audit-edited",
                    "card",
                    4.0,
                    "completed",
                    0.0,
                ),
                ("audit-extra", "audit-edited", "cash", 4.0, "refunded", 0.0),
                (
                    "audit-table-cash",
                    "audit-table",
                    "cash",
                    15.0,
                    "completed",
                    0.0,
                ),
                (
                    "audit-table-card",
                    "audit-table",
                    "card",
                    17.0, // 15.00 merchandise principal plus the receipt's own 2.00 tip.
                    "completed",
                    2.0,
                ),
            ] {
                conn.execute(
                    "INSERT INTO order_payments (currency, id, order_id, method, amount, amount_cents,
                    status, staff_shift_id, tip_amount, tip_amount_cents, created_at, updated_at) VALUES ('EUR', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
                    params![
                        id,
                        order,
                        method,
                        amount,
                        Cents::round_half_even(amount).as_i64(),
                        status,
                        shift_id,
                        tip,
                        Cents::round_half_even(tip).as_i64(),
                        now
                    ],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type,
                amount, amount_cents, reason, refund_method, cash_handler, created_at, updated_at, staff_shift_id)
                VALUES ('audit-refund', 'audit-extra', 'audit-edited', 'refund', 4.0, 400,
                    'quantity reduced', 'cash', 'cashier_drawer', ?1, ?1, ?2)",
                params![now, shift_id],
            )
            .unwrap();
        }
        let summary = get_shift_summary(&db, &shift_id).unwrap();
        assert_eq!(summary["breakdown"]["instore"]["cashTotal"], 19.0);
        assert_eq!(summary["cashRefunds"], 4.0);
        assert_eq!(summary["breakdown"]["overall"]["totalAmount"], 34.0);
        assert_eq!(summary["breakdown"]["overall"]["totalCount"], 2);
        let result = close_shift(
            &db,
            &serde_json::json!({"shiftId": shift_id, "closingCash": 115.0}),
        )
        .unwrap();
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(result["expected"], 115.0);
        assert_eq!(result["variance"], 0.0);
        let conn = db.conn.lock().unwrap();
        let amounts: (i64, i64, i64) = conn
            .query_row(
                "SELECT total_sales_amount_cents, expected_cash_amount_cents,
            cash_variance_cents FROM staff_shifts WHERE id = ?1",
                params![shift_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(amounts, (3400, 11500, 0));
        let drawer: (i64, i64) = conn
            .query_row(
                "SELECT expected_amount_cents, variance_amount_cents
            FROM cash_drawer_sessions WHERE staff_shift_id = ?1",
                params![shift_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(drawer, (11500, 0));
        let recalculated = recompute_closed_cashier_shift_financial_snapshot(
            &conn,
            &shift_id,
            &Utc::now().to_rfc3339(),
        )
        .unwrap();
        assert_eq!(recalculated, (115.0, 0.0));
    }

    #[test]
    fn workflow_audit_waiter_alias_opens_canonical_server_shift() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "audit-branch", "EUR");
        open_shift(
            &db,
            &serde_json::json!({"staffId": "audit-cashier", "branchId": "audit-branch",
            "terminalId": "audit-terminal", "roleType": "cashier", "openingCash": 100.0}),
        )
        .unwrap();
        let result = open_shift(
            &db,
            &serde_json::json!({"staffId": "audit-waiter", "branchId": "audit-branch",
            "terminalId": "audit-terminal", "roleType": "waiter", "startingAmount": 5.0}),
        )
        .unwrap();
        let conn = db.conn.lock().unwrap();
        let (role, opening, cashier): (String, i64, Option<String>) = conn.query_row(
            "SELECT role_type, opening_cash_amount_cents, transferred_to_cashier_shift_id FROM staff_shifts WHERE id = ?1",
            params![result["shiftId"].as_str().unwrap()], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
        assert_eq!(role, "server");
        assert_eq!(opening, 500);
        assert!(cashier.is_some());
    }

    #[test]
    fn test_cashier_close_marks_drawer_reconciled_with_repair_cash() {
        let db = test_db();

        {
            let conn = db.conn.lock().unwrap();
            // W4e Step 0: dual-populate (100.0 → 10000).
            conn.execute(
                "INSERT INTO staff_shifts (
                    id, staff_id, role_type, branch_id, terminal_id,
                    check_in_time, opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version,
                    sync_status, created_at, updated_at
                 ) VALUES (
                    'cashier-reconcile', 'cashier-1', 'cashier', 'branch-1', 'term-1',
                    '2026-03-18T08:00:00Z', 100.0, 10000, 'active', 2, 'pending',
                    '2026-03-18T08:00:00Z', '2026-03-18T08:00:00Z'
                 )",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cash_drawer_sessions (
                    id, staff_shift_id, cashier_id, branch_id, terminal_id,
                    opening_amount, opening_amount_cents, opened_at, created_at, updated_at
                 ) VALUES (
                    'drawer-reconcile', 'cashier-reconcile', 'cashier-1', 'branch-1', 'term-1',
                    100.0, 10000, '2026-03-18T08:00:00Z', '2026-03-18T08:00:00Z', '2026-03-18T08:00:00Z'
                 )",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE staff_shifts
                    SET repair_cash_sales=209.56, repair_tender_sales=209.56,
                        repair_orders_count=1, repair_projection_version=1,
                        repair_projection_synced_at='2026-03-18T09:00:00Z'
                  WHERE id='cashier-reconcile'",
                [],
            )
            .unwrap();
        }

        let result = close_shift(
            &db,
            &serde_json::json!({
                "shiftId": "cashier-reconcile",
                "closingCash": 309.56,
                "closedBy": TEST_MANAGER_UUID,
            }),
        )
        .expect("close shift should reconcile drawer");
        assert_eq!(result["success"], true);

        let conn = db.conn.lock().unwrap();
        let cash: (i64, i64, i64) = conn
            .query_row(
                "SELECT total_cash_sales_cents, expected_amount_cents, variance_amount_cents
               FROM cash_drawer_sessions WHERE id='drawer-reconcile'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(cash, (20_956, 30_956, 0));
        let (reconciled, reconciled_at, reconciled_by, closed_at): (
            i64,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT reconciled, reconciled_at, reconciled_by, closed_at
                 FROM cash_drawer_sessions
                 WHERE id = 'drawer-reconcile'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();

        assert_eq!(reconciled, 1, "closed cashier drawer should be reconciled");
        assert_eq!(reconciled_by.as_deref(), Some(TEST_MANAGER_UUID));
        assert_eq!(
            reconciled_at, closed_at,
            "drawer reconciliation timestamp should match close timestamp"
        );
    }

    #[test]
    fn test_cashier_close_v2_deducts_all_staff_payouts_from_drawer() {
        let db = test_db();

        {
            let conn = db.conn.lock().unwrap();
            // W4e Step 0: dual-populate (100.0/23.0 → 10000/2300).
            conn.execute(
                "INSERT INTO staff_shifts (
                    id, staff_id, role_type, branch_id, terminal_id,
                    check_in_time, opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version,
                    sync_status, created_at, updated_at
                 ) VALUES (
                    'cashier-self-pay', 'cashier-1', 'cashier', 'branch-1', 'term-1',
                    '2026-03-18T08:00:00Z', 100.0, 10000, 'active', 2, 'pending',
                    '2026-03-18T08:00:00Z', '2026-03-18T08:00:00Z'
                 )",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cash_drawer_sessions (
                    id, staff_shift_id, cashier_id, branch_id, terminal_id,
                    opening_amount, opening_amount_cents,
                    total_staff_payments, total_staff_payments_cents,
                    opened_at, created_at, updated_at
                 ) VALUES (
                    'drawer-self-pay', 'cashier-self-pay', 'cashier-1', 'branch-1', 'term-1',
                    100.0, 10000, 23.0, 2300, '2026-03-18T08:00:00Z', '2026-03-18T08:00:00Z', '2026-03-18T08:00:00Z'
                 )",
                [],
            )
            .unwrap();
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS staff_payments (
                    id TEXT PRIMARY KEY,
                    cashier_shift_id TEXT NOT NULL,
                    paid_to_staff_id TEXT NOT NULL,
                    amount REAL NOT NULL,
                    payment_type TEXT NOT NULL DEFAULT 'wage',
                    notes TEXT,
                    created_at TEXT NOT NULL
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO staff_payments (
                    id, cashier_shift_id, paid_to_staff_id, amount, payment_type, created_at
                 ) VALUES (
                    'self-payment-1', 'cashier-self-pay', 'cashier-1', 15.0, 'wage', '2026-03-18T09:00:00Z'
                 )",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO staff_payments (
                    id, cashier_shift_id, paid_to_staff_id, amount, payment_type, created_at
                 ) VALUES (
                    'other-payment-1', 'cashier-self-pay', 'kitchen-1', 8.0, 'wage', '2026-03-18T09:15:00Z'
                 )",
                [],
            )
            .unwrap();
        }

        let result = close_shift(
            &db,
            &serde_json::json!({
                "shiftId": "cashier-self-pay",
                "closingCash": 77.0,
                "closedBy": TEST_MANAGER_UUID,
            }),
        )
        .expect("cashier close should deduct all recorded staff payouts");
        assert_eq!(result["success"], true);

        let conn = db.conn.lock().unwrap();
        let (expected_cash_amount, cash_variance, payment_amount, total_staff_payments): (
            f64,
            f64,
            Option<f64>,
            f64,
        ) = conn
            .query_row(
                "SELECT ss.expected_cash_amount, ss.cash_variance, ss.payment_amount, cds.total_staff_payments
                 FROM staff_shifts ss
                 LEFT JOIN cash_drawer_sessions cds ON cds.staff_shift_id = ss.id
                 WHERE ss.id = 'cashier-self-pay'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();

        assert!((expected_cash_amount - 77.0).abs() < f64::EPSILON);
        assert!(cash_variance.abs() < f64::EPSILON);
        assert_eq!(
            payment_amount, None,
            "cashier close should no longer persist a standalone cashier payout"
        );
        assert!((total_staff_payments - 23.0).abs() < f64::EPSILON);
    }

    #[test]
    fn cash_drawer_formula_ignores_legacy_staff_payment_expense_rows() {
        let db = test_db();

        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO staff_shifts (
                    id, staff_id, role_type, branch_id, terminal_id,
                    check_in_time, opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version,
                    sync_status, created_at, updated_at
                 ) VALUES (
                    'cashier-legacy-staff-expense', 'cashier-1', 'cashier', 'branch-1', 'term-1',
                    '2026-03-18T08:00:00Z', 100.0, 10000, 'active', 2, 'pending',
                    '2026-03-18T08:00:00Z', '2026-03-18T08:00:00Z'
                 )",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cash_drawer_sessions (
                    id, staff_shift_id, cashier_id, branch_id, terminal_id,
                    opening_amount, opening_amount_cents,
                    opened_at, created_at, updated_at
                 ) VALUES (
                    'drawer-legacy-staff-expense', 'cashier-legacy-staff-expense', 'cashier-1', 'branch-1', 'term-1',
                    100.0, 10000, '2026-03-18T08:00:00Z', '2026-03-18T08:00:00Z', '2026-03-18T08:00:00Z'
                 )",
                [],
            )
            .unwrap();
            conn.execute_batch("PRAGMA ignore_check_constraints = ON;")
                .unwrap();
            conn.execute(
                "INSERT INTO shift_expenses (
                    id, staff_shift_id, staff_id, branch_id, expense_type,
                    amount, amount_cents, description, sync_status, created_at, updated_at
                 ) VALUES (
                    'legacy-staff-payment-expense', 'cashier-legacy-staff-expense', 'cashier-1', 'branch-1',
                    'staff_payment', 23.0, 2300, 'legacy staff payout mirror', 'pending',
                    '2026-03-18T09:00:00Z', '2026-03-18T09:00:00Z'
                 )",
                [],
            )
            .unwrap();
            conn.execute_batch("PRAGMA ignore_check_constraints = OFF;")
                .unwrap();
            ensure_staff_payments_table(&conn).unwrap();
            conn.execute(
                "INSERT INTO staff_payments (
                    id, cashier_shift_id, paid_to_staff_id, amount, payment_type, created_at, updated_at
                 ) VALUES (
                    'canonical-staff-payment', 'cashier-legacy-staff-expense', 'kitchen-1',
                    23.0, 'wage', '2026-03-18T09:00:00Z', '2026-03-18T09:00:00Z'
                 )",
                [],
            )
            .unwrap();
        }

        let result = close_shift(
            &db,
            &serde_json::json!({
                "shiftId": "cashier-legacy-staff-expense",
                "closingCash": 77.0,
                "closedBy": TEST_MANAGER_UUID,
            }),
        )
        .expect("cashier close should ignore legacy staff_payment expense rows");
        assert_eq!(result["success"], true);

        let conn = db.conn.lock().unwrap();
        let (expected_cash_amount, cash_variance, drawer_expenses, drawer_staff_payments): (
            f64,
            f64,
            f64,
            f64,
        ) = conn
            .query_row(
                "SELECT ss.expected_cash_amount, ss.cash_variance, cds.total_expenses, cds.total_staff_payments
                 FROM staff_shifts ss
                 LEFT JOIN cash_drawer_sessions cds ON cds.staff_shift_id = ss.id
                 WHERE ss.id = 'cashier-legacy-staff-expense'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();

        assert!((expected_cash_amount - 77.0).abs() < f64::EPSILON);
        assert!(cash_variance.abs() < f64::EPSILON);
        assert!(drawer_expenses.abs() < f64::EPSILON);
        assert!((drawer_staff_payments - 23.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_non_financial_shift_ignores_cash_amounts_on_open_and_close() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "branch-1", "EUR");

        open_shift(
            &db,
            &serde_json::json!({
                "staffId": "cashier-bootstrap",
                "staffName": "Cashier Bootstrap",
                "branchId": "branch-1",
                "terminalId": "term-1",
                "roleType": "cashier",
                "openingCash": 100.0,
            }),
        )
        .expect("open bootstrap cashier shift");

        let open_result = open_shift(
            &db,
            &serde_json::json!({
                "staffId": "kitchen-1",
                "staffName": "Kitchen One",
                "branchId": "branch-1",
                "terminalId": "term-1",
                "roleType": "kitchen",
                "openingCash": 125.0,
            }),
        )
        .expect("open kitchen shift");
        let shift_id = open_result["shiftId"]
            .as_str()
            .expect("kitchen shift id")
            .to_string();

        close_shift(
            &db,
            &serde_json::json!({
                "shiftId": shift_id,
                "closingCash": 88.0,
                "paymentAmount": 20.0,
            }),
        )
        .expect("close kitchen shift");

        let conn = db.conn.lock().unwrap();
        let (opening, closing, expected, variance, payment_amount): (
            f64,
            Option<f64>,
            Option<f64>,
            Option<f64>,
            Option<f64>,
        ) = conn
            .query_row(
                "SELECT opening_cash_amount, closing_cash_amount, expected_cash_amount, cash_variance, payment_amount
                 FROM staff_shifts
                 WHERE id = ?1",
                params![shift_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .expect("load closed kitchen shift");
        let drawer_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM cash_drawer_sessions WHERE staff_shift_id = ?1",
                params![shift_id],
                |row| row.get(0),
            )
            .expect("count drawer rows");

        assert_eq!(opening, 0.0);
        assert_eq!(closing, Some(0.0));
        assert_eq!(expected, Some(0.0));
        assert_eq!(variance, Some(0.0));
        assert_eq!(payment_amount, None);
        assert_eq!(drawer_rows, 0);
    }

    #[test]
    fn test_cashier_close_sync_payload_includes_drawer_snapshot_and_reconciliation() {
        let db = test_db();

        {
            let conn = db.conn.lock().unwrap();
            // W4e Step 0: dual-populate (100.0 → 10000).
            conn.execute(
                "INSERT INTO staff_shifts (
                    id, staff_id, staff_name, role_type, branch_id, terminal_id,
                    check_in_time, opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version,
                    sync_status, created_at, updated_at
                 ) VALUES (
                    'cashier-sync-close', 'cashier-1', 'Cashier One', 'cashier', 'branch-1', 'term-1',
                    '2026-03-18T09:00:00Z', 100.0, 10000, 'active', 2, 'pending',
                    '2026-03-18T09:00:00Z', '2026-03-18T09:00:00Z'
                 )",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cash_drawer_sessions (
                    id, staff_shift_id, cashier_id, branch_id, terminal_id,
                    opening_amount, opening_amount_cents, opened_at, created_at, updated_at
                 ) VALUES (
                    'drawer-sync-close', 'cashier-sync-close', 'cashier-1', 'branch-1', 'term-1',
                    100.0, 10000, '2026-03-18T09:00:00Z', '2026-03-18T09:00:00Z', '2026-03-18T09:00:00Z'
                 )",
                [],
            )
            .unwrap();
        }

        close_shift(
            &db,
            &serde_json::json!({
                "shiftId": "cashier-sync-close",
                "closingCash": 100.0,
                "closedBy": TEST_MANAGER_UUID,
            }),
        )
        .expect("cashier close should succeed");

        let payload = load_latest_shift_sync_payload(&db, "update", "cashier-sync-close");
        let cash_drawer = &payload["cashDrawer"];

        assert_eq!(payload["staffId"], "cashier-1");
        assert_eq!(payload["staffName"], "Cashier One");
        assert_eq!(payload["checkInTime"], "2026-03-18T09:00:00Z");
        assert!(payload["checkOutTime"].as_str().is_some());
        assert_eq!(payload["totalOrdersCount"], 0);
        // close_shift's outer payload money fields are still camelCase f64;
        // the cashDrawer sub-object has been migrated to snake_case i64 cents
        // by Wave 4d. Tests now verify both conventions where they're each
        // the current canonical shape.
        assert_eq!(payload["totalSalesAmount"], 0.0);
        assert_eq!(payload["totalCashSales"], 0.0);
        assert_eq!(payload["totalCardSales"], 0.0);
        assert_eq!(cash_drawer["id"], "drawer-sync-close");
        assert_eq!(cash_drawer["opening_amount_cents"], 10000);
        assert_eq!(cash_drawer["closing_amount_cents"], 10000);
        assert_eq!(cash_drawer["expected_amount_cents"], 10000);
        assert_eq!(cash_drawer["variance_amount_cents"], 0);
        assert_eq!(cash_drawer["reconciled"], true);
        assert_eq!(cash_drawer["reconciledBy"], TEST_MANAGER_UUID);
        assert_eq!(cash_drawer["reconciledAt"], cash_drawer["closedAt"]);
    }

    #[test]
    fn test_cashier_close_drops_placeholder_closed_by_from_local_state_and_sync_payload() {
        let db = test_db();

        {
            let conn = db.conn.lock().unwrap();
            // W4e Step 0: dual-populate (100.0 → 10000).
            conn.execute(
                "INSERT INTO staff_shifts (
                    id, staff_id, staff_name, role_type, branch_id, terminal_id,
                    check_in_time, opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version,
                    sync_status, created_at, updated_at
                 ) VALUES (
                    'cashier-placeholder-close', 'cashier-1', 'Cashier One', 'cashier', 'branch-1', 'term-1',
                    '2026-03-18T09:00:00Z', 100.0, 10000, 'active', 2, 'pending',
                    '2026-03-18T09:00:00Z', '2026-03-18T09:00:00Z'
                 )",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cash_drawer_sessions (
                    id, staff_shift_id, cashier_id, branch_id, terminal_id,
                    opening_amount, opening_amount_cents, opened_at, created_at, updated_at
                 ) VALUES (
                    'drawer-placeholder-close', 'cashier-placeholder-close', 'cashier-1', 'branch-1', 'term-1',
                    100.0, 10000, '2026-03-18T09:00:00Z', '2026-03-18T09:00:00Z', '2026-03-18T09:00:00Z'
                 )",
                [],
            )
            .unwrap();
        }

        close_shift(
            &db,
            &serde_json::json!({
                "shiftId": "cashier-placeholder-close",
                "closingCash": 100.0,
                "closedBy": "admin-user",
            }),
        )
        .expect("cashier close should tolerate placeholder closedBy");

        let conn = db.conn.lock().unwrap();
        let (closed_by, reconciled_by): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT ss.closed_by, cds.reconciled_by
                 FROM staff_shifts ss
                 LEFT JOIN cash_drawer_sessions cds ON cds.staff_shift_id = ss.id
                 WHERE ss.id = 'cashier-placeholder-close'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(closed_by, None);
        assert_eq!(reconciled_by, None);
        drop(conn);

        let payload = load_latest_shift_sync_payload(&db, "update", "cashier-placeholder-close");
        assert!(payload["closedBy"].is_null());
        assert!(payload["cashDrawer"]["reconciledBy"].is_null());
    }

    #[test]
    fn test_driver_close_no_cashier_with_returned_cash_fails() {
        let db = test_db();

        // Setup: Driver shift with no active cashier
        {
            let conn = db.conn.lock().unwrap();
            // W4e Step 0: dual-populate (50.0 → 5000).
            conn.execute(
                "INSERT INTO staff_shifts (id, staff_id, role_type, branch_id, terminal_id,
                    check_in_time, opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version, sync_status,
                    created_at, updated_at)
                 VALUES ('driver-solo', 'driver-2', 'driver', 'branch-2', 'term-2',
                    datetime('now'), 50.0, 5000, 'active', 2, 'pending', datetime('now'), datetime('now'))",
                [],
            ).unwrap();
        }

        // Close should fail rather than silently losing the returned drawer target.
        let payload = serde_json::json!({
            "shiftId": "driver-solo",
            "closingCash": 50.0,
            "expectedDriverKeptTips": 0.0, "expectedDriverPayout": 0.0,
        });
        let result = close_shift(&db, &payload).unwrap_err();
        assert!(result.contains("no active cashier drawer"));
    }

    #[test]
    fn field_19_10_driver_float_stays_with_issuing_drawer_and_z() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = handover_test_db();
        let first = handover_open(&db, "Angeliki", "cashier", 15858, "2026-10-19T16:58:00Z");
        handover_cash_sale(
            &db,
            &first,
            "till-sale",
            9733,
            "2026-10-19T18:00:00Z",
            false,
        );
        let tasos = handover_open(&db, "Tasos", "driver", 2000, "2026-10-19T19:55:00Z");
        handover_cash_sale(&db, &tasos, "delivery", 4950, "2026-10-19T20:00:00Z", true);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO shift_expenses (currency, id, staff_shift_id, staff_id, branch_id,
                    expense_type, amount, amount_cents, description, created_at, updated_at)
                 VALUES ('EUR', 'driver-expense', ?1, 'Tasos', 'b1', 'other', 1.0, 100,
                    'Driver cash expense', '2026-10-19T20:30:00Z', '2026-10-19T20:30:00Z')",
                [&tasos],
            )
            .unwrap();
        }
        let first_close = handover_close(&db, &first, 23146, "2026-10-19T22:21:00Z");
        assert_eq!(first_close["expected"], 235.91);
        assert_eq!(
            Cents::round_half_even(first_close["variance"].as_f64().unwrap()).as_i64(),
            -445
        );
        assert_eq!(handover_drawer_movements(&db, &first), (2000, 0));
        let first_payload = load_latest_shift_sync_payload(&db, "update", &first);
        assert_eq!(first_payload["cashDrawer"]["driverCashGiven"], 20.0);

        let second = handover_open(&db, "Alexandra", "cashier", 23146, "2026-10-19T22:21:00Z");
        assert_eq!(handover_drawer_movements(&db, &second), (0, 0));
        let returned = handover_close(&db, &tasos, 6850, "2026-10-19T23:59:00Z");
        assert_eq!(returned["expected"], 68.5);
        assert_eq!(returned["variance"], 0.0);
        let gjergji = handover_open(&db, "Gjergji", "driver", 2000, "2026-10-20T00:44:00Z");
        handover_close(&db, &gjergji, 2000, "2026-10-20T06:02:00Z");
        assert_eq!(handover_drawer_movements(&db, &second), (2000, 8850));
        let second_close = handover_close(&db, &second, 30097, "2026-10-20T06:03:00Z");
        assert_eq!(second_close["expected"], 299.96);
        assert_eq!(
            Cents::round_half_even(second_close["variance"].as_f64().unwrap()).as_i64(),
            101
        );

        let z = crate::zreport::preview_z_report_for_date(
            &db,
            &serde_json::json!({
                "branchId": "b1", "terminalId": "t1", "date": "2026-10-19",
            }),
        )
        .unwrap();
        let report = &z["report"]["reportJson"];
        assert_eq!(report["cashDrawer"]["driverCashGiven"], 40.0);
        assert_eq!(report["cashDrawer"]["driverCashReturned"], 88.5);
        assert_eq!(report["cashDrawer"]["totalVariance"], -3.44);
        assert_eq!(z["report"]["cashVariance"], -3.44);
        let rows = report["drawers"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        let variances: Vec<i64> = rows
            .iter()
            .map(|row| Cents::round_half_even(row["variance"].as_f64().unwrap()).as_i64())
            .collect();
        assert_eq!(variances, vec![-445, 101]);
    }

    #[test]
    fn delivery_cash_pickup_after_drawer_transfer_counts_the_handback_once() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = handover_test_db();
        let first = handover_open(&db, "first", "cashier", 10000, "2026-10-19T08:00:00Z");
        let driver = handover_open(&db, "driver", "driver", 0, "2026-10-19T09:00:00Z");
        let sold = "2026-10-19T09:30:00Z";
        handover_cash_sale(&db, &driver, "delivery", 1500, sold, true);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch(
                "UPDATE orders SET staff_id='driver',driver_id='driver',terminal_id='t1' WHERE id='delivery';
                 UPDATE order_payments SET staff_id='driver' WHERE id='delivery';
                 UPDATE driver_earnings SET driver_id='driver' WHERE order_id='delivery';",
            )
            .unwrap();
        }
        let closed = handover_close(&db, &first, 10000, "2026-10-19T10:00:00Z");
        assert_eq!(closed["expected"], 100.0);
        let second = handover_open(&db, "second", "cashier", 10000, "2026-10-19T10:00:00Z");
        assert_eq!(
            get_shift_summary(&db, &driver).unwrap()["amountToReturn"],
            15.0
        );
        {
            let conn = db.conn.lock().unwrap();
            order_ownership::assign_order_to_cashier_pickup(
                &conn,
                "delivery",
                Some("t1"),
                "2026-10-19T10:30:00Z",
            )
            .unwrap();
            order_ownership::remove_driver_earning_for_order(&conn, "delivery").unwrap();
            let receipt: (String, String) = conn
                .query_row(
                    "SELECT staff_shift_id,created_at FROM order_payments WHERE id='delivery'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(receipt, (second.clone(), sold.to_string()));
        }
        let summary = get_shift_summary(&db, &second).unwrap();
        assert_eq!(summary["cashierCash"]["cashCollectionsCents"], 1500);
        assert_eq!(summary["netCollections"]["receivedCents"], 1500);
        assert_eq!(summary["breakdown"]["overall"]["cashTotal"], 15.0);
        assert_eq!(summary["cashierOrders"][0]["order_id"], "delivery");
        assert_eq!(
            handover_close(&db, &driver, 0, "2026-10-19T11:00:00Z")["expected"],
            0.0
        );
        assert_eq!(handover_drawer_movements(&db, &second), (0, 0));
        let closed = handover_close(&db, &second, 11500, "2026-10-19T12:00:00Z");
        assert_eq!(closed["expected"], 115.0);
        let z = crate::zreport::preview_z_report_for_date(&db, &json!({"branchId":"b1"})).unwrap();
        let drawer = &z["report"]["reportJson"]["cashDrawer"];
        assert_eq!(drawer["expected_cents"], 11500);
        assert_eq!(drawer["totalVariance"], 0.0);
    }

    #[test]
    fn driver_and_server_float_survive_double_cashier_handover() {
        let _fake = crate::tests::fake_keyring::install_empty();
        for role in ["driver", "server"] {
            let db = handover_test_db();
            let first = handover_open(&db, "first", "cashier", 10000, "2026-10-19T08:00:00Z");
            let staff = handover_open(&db, "cash-staff", role, 2000, "2026-10-19T09:00:00Z");
            let closed = handover_close(&db, &first, 8000, "2026-10-19T10:00:00Z");
            assert_eq!(closed["expected"], 80.0);
            assert_eq!(closed["variance"], 0.0);
            let second = handover_open(&db, "second", "cashier", 8000, "2026-10-19T10:00:00Z");
            let closed = handover_close(&db, &second, 8000, "2026-10-19T12:00:00Z");
            assert_eq!(closed["expected"], 80.0);
            assert_eq!(closed["variance"], 0.0);
            let third = handover_open(&db, "third", "cashier", 8000, "2026-10-19T12:00:00Z");
            // A correction of the already closed drawer must not add this
            // still-out wallet to its physical expected cash either.
            {
                let conn = db.conn.lock().unwrap();
                let corrected = recompute_closed_cashier_shift_financial_snapshot(
                    &conn,
                    &second,
                    "2026-10-19T12:01:00Z",
                )
                .unwrap();
                assert_eq!(corrected, (80.0, 0.0));
            }
            let returned = handover_close(&db, &staff, 2000, "2026-10-19T13:00:00Z");
            assert_eq!(returned["expected"], 20.0);
            handover_close(&db, &third, 10000, "2026-10-19T14:00:00Z");
            assert_eq!(handover_drawer_movements(&db, &first), (2000, 0));
            assert_eq!(handover_drawer_movements(&db, &second), (0, 0));
            assert_eq!(handover_drawer_movements(&db, &third), (0, 2000));
            let z = crate::zreport::preview_z_report_for_date(
                &db,
                &serde_json::json!({"branchId":"b1"}),
            )
            .unwrap();
            let drawer = &z["report"]["reportJson"]["cashDrawer"];
            assert_eq!(drawer["driverCashGiven"], 20.0);
            assert_eq!(drawer["driverCashReturned"], 20.0);
            assert_eq!(drawer["totalVariance"], 0.0);
        }
    }

    #[test]
    fn driver_and_server_same_cashier_return_keeps_float_baseline() {
        let _fake = crate::tests::fake_keyring::install_empty();
        for role in ["driver", "server"] {
            let db = handover_test_db();
            let cashier = handover_open(&db, "cashier", "cashier", 10000, "2026-10-19T08:00:00Z");
            let staff = handover_open(&db, "cash-staff", role, 2000, "2026-10-19T09:00:00Z");
            let returned = handover_close(&db, &staff, 2000, "2026-10-19T10:00:00Z");
            assert_eq!(returned["expected"], 20.0);
            assert_eq!(returned["variance"], 0.0);
            assert_eq!(handover_drawer_movements(&db, &cashier), (2000, 2000));
            let closed = handover_close(&db, &cashier, 10000, "2026-10-19T11:00:00Z");
            assert_eq!(closed["expected"], 100.0);
            assert_eq!(closed["variance"], 0.0);
            let z = crate::zreport::preview_z_report_for_date(
                &db,
                &serde_json::json!({"branchId":"b1"}),
            )
            .unwrap();
            assert_eq!(
                z["report"]["reportJson"]["cashDrawer"]["totalVariance"],
                0.0
            );
        }
    }

    fn handover_test_db() -> DbState {
        let db = test_db();
        seed_operating_currency_for_test(&db, "b1", "EUR");
        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(
                &conn,
                "system",
                "last_z_report_timestamp",
                "2026-10-19T00:00:00Z",
            )
            .unwrap();
        }
        db
    }

    fn handover_open(
        db: &DbState,
        staff: &str,
        role: &str,
        opening_cents: i64,
        at: &str,
    ) -> String {
        let opened = open_shift(
            db,
            &serde_json::json!({
                "staffId": staff, "branchId": "b1", "terminalId": "t1", "roleType": role,
                "openingCash": Cents::new(opening_cents).to_f64_dp2(),
            }),
        )
        .unwrap();
        let id = opened["shiftId"].as_str().unwrap().to_string();
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "UPDATE staff_shifts SET check_in_time=?1, created_at=?1 WHERE id=?2",
            params![at, id],
        )
        .unwrap();
        conn.execute(
            "UPDATE cash_drawer_sessions SET opened_at=?1, created_at=?1 WHERE staff_shift_id=?2",
            params![at, id],
        )
        .unwrap();
        id
    }

    fn handover_close(db: &DbState, id: &str, counted_cents: i64, at: &str) -> Value {
        let mut payload =
            json!({"shiftId": id, "closingCash": Cents::new(counted_cents).to_f64_dp2()});
        let role: String = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT role_type FROM staff_shifts WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        if role == "driver" {
            payload["expectedDriverKeptTips"] = json!(0.0);
            payload["expectedDriverPayout"] = json!(0.0);
        }
        let closed = close_shift(db, &payload).unwrap();
        assert_eq!(closed["success"], true, "{closed}");
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "UPDATE staff_shifts SET check_out_time=?1 WHERE id=?2",
            params![at, id],
        )
        .unwrap();
        conn.execute(
            "UPDATE cash_drawer_sessions SET closed_at=?1 WHERE staff_shift_id=?2",
            params![at, id],
        )
        .unwrap();
        closed
    }

    fn handover_drawer_movements(db: &DbState, id: &str) -> (i64, i64) {
        let conn = db.conn.lock().unwrap();
        let (given, given_cents, returned, returned_cents): (f64, i64, f64, i64) = conn
            .query_row(
                // A drawer with no movement keeps NULL cents; readers use the same fallback.
                "SELECT COALESCE(driver_cash_given, 0),
                COALESCE(driver_cash_given_cents, CAST(ROUND(COALESCE(driver_cash_given, 0) * 100) AS INTEGER)),
                COALESCE(driver_cash_returned, 0),
                COALESCE(driver_cash_returned_cents, CAST(ROUND(COALESCE(driver_cash_returned, 0) * 100) AS INTEGER))
                FROM cash_drawer_sessions WHERE staff_shift_id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(Cents::round_half_even(given).as_i64(), given_cents);
        assert_eq!(Cents::round_half_even(returned).as_i64(), returned_cents);
        (given_cents, returned_cents)
    }

    fn handover_cash_sale(db: &DbState, shift: &str, id: &str, cents: i64, at: &str, driver: bool) {
        let conn = db.conn.lock().unwrap();
        let amount = Cents::new(cents).to_f64_dp2();
        conn.execute(
            "INSERT INTO orders (currency, id, order_number, branch_id, items, total_amount,
                total_amount_cents, status, payment_status, order_type, staff_shift_id, created_at, updated_at)
             VALUES ('EUR', ?1, ?1, 'b1', '[]', ?2, ?3, 'completed', 'paid', ?4, ?5, ?6, ?6)",
            params![id,amount,cents,if driver {"delivery"} else {"pickup"},shift,at],
        ).unwrap();
        conn.execute(
            "INSERT INTO order_payments (currency, id, order_id, method, amount, amount_cents,
                status, staff_shift_id, created_at, updated_at)
             VALUES ('EUR', ?1, ?1, 'cash', ?2, ?3, 'completed', ?4, ?5, ?5)",
            params![id, amount, cents, shift, at],
        )
        .unwrap();
        if driver {
            conn.execute(
                "INSERT INTO driver_earnings (currency, id, driver_id, staff_shift_id, order_id, branch_id,
                    total_earning, total_earning_cents, payment_method, cash_collected, cash_collected_cents,
                    cash_to_return, cash_to_return_cents, settled, is_transferred, created_at, updated_at)
                 VALUES ('EUR', ?1, 'Tasos', ?2, ?1, 'b1', 0.0, 0, 'cash', ?3, ?4, ?3, ?4, 0, 0, ?5, ?5)",
                params![id,shift,amount,cents,at],
            ).unwrap();
        }
    }

    #[test]
    fn test_cashier_close_transfers_active_drivers() {
        // When a cashier closes, active drivers should be marked is_transfer_pending = 1
        // while driver_cash_given retains the float physically issued here.
        let db = test_db();
        seed_operating_currency_for_test(&db, "b1", "EUR");

        {
            let conn = db.conn.lock().unwrap();

            // W4e Step 0: dual-populate (500/75/50/25 → 50000/7500/5000/2500).
            // Cashier shift + drawer
            conn.execute(
                "INSERT INTO staff_shifts (currency, id, staff_id, role_type, branch_id, terminal_id,
                    check_in_time, opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version, sync_status,
                    created_at, updated_at) VALUES ('EUR', 'cashier-1', 'staff-c1', 'cashier', 'b1', 't1',
                    datetime('now'), 500.0, 50000, 'active', 2, 'pending', datetime('now'), datetime('now'))",
                [],
            ).unwrap();
            conn.execute(
                "INSERT INTO cash_drawer_sessions (currency, id, staff_shift_id, cashier_id, branch_id,
                    terminal_id, opening_amount, opening_amount_cents,
                    driver_cash_given, driver_cash_given_cents,
                    opened_at, created_at, updated_at) VALUES ('EUR', 'cd-1', 'cashier-1', 'staff-c1', 'b1', 't1',
                    500.0, 50000, 75.0, 7500, datetime('now'), datetime('now'), datetime('now'))",
                [],
            )
            .unwrap();

            // Active driver 1 (opening_cash = 50 → 5000)
            conn.execute(
                "INSERT INTO staff_shifts (currency, id, staff_id, role_type, branch_id, terminal_id,
                    check_in_time, opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version, sync_status,
                    created_at, updated_at) VALUES ('EUR', 'driver-a', 'staff-d1', 'driver', 'b1', 't1',
                    datetime('now'), 50.0, 5000, 'active', 2, 'pending', datetime('now'), datetime('now'))",
                [],
            ).unwrap();

            // Active driver 2 (opening_cash = 25 → 2500)
            conn.execute(
                "INSERT INTO staff_shifts (currency, id, staff_id, role_type, branch_id, terminal_id,
                    check_in_time, opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version, sync_status,
                    created_at, updated_at) VALUES ('EUR', 'driver-b', 'staff-d2', 'driver', 'b1', 't1',
                    datetime('now'), 25.0, 2500, 'active', 2, 'pending', datetime('now'), datetime('now'))",
                [],
            ).unwrap();
        }

        // Close the cashier shift
        let payload = serde_json::json!({
            "shiftId": "cashier-1",
            "closingCash": 500.0,
        });
        let result = close_shift(&db, &payload).unwrap();
        assert_eq!(result["success"], true);

        // Verify drivers are marked as transfer pending
        let conn = db.conn.lock().unwrap();
        let pending_a: i32 = conn
            .query_row(
                "SELECT is_transfer_pending FROM staff_shifts WHERE id = 'driver-a'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pending_a, 1, "driver-a should be transfer pending");

        let pending_b: i32 = conn
            .query_row(
                "SELECT is_transfer_pending FROM staff_shifts WHERE id = 'driver-b'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pending_b, 1, "driver-b should be transfer pending");

        // Both monetary mirrors retain the original 75.00 physical outflow.
        let (dcg, dcg_cents): (f64, i64) = conn
            .query_row(
                "SELECT driver_cash_given, driver_cash_given_cents FROM cash_drawer_sessions WHERE id = 'cd-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((dcg, dcg_cents), (75.0, 7500));
        assert_eq!(result["expected"], 425.0);
    }

    #[test]
    fn test_driver_close_sync_payload_includes_return_target_context() {
        let db = test_db();

        {
            let conn = db.conn.lock().unwrap();
            // W4e Step 0: dual-populate every monetary column (500/50/30 → 50000/5000/3000).
            conn.execute(
                "INSERT INTO staff_shifts (id, staff_id, role_type, branch_id, terminal_id,
                    check_in_time, opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version, sync_status,
                    created_at, updated_at)
                 VALUES ('cashier-sync-target', 'cashier-1', 'cashier', 'branch-1', 'term-1',
                    '2026-03-18T08:00:00Z', 500.0, 50000, 'active', 2, 'pending', '2026-03-18T08:00:00Z', '2026-03-18T08:00:00Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cash_drawer_sessions (id, staff_shift_id, cashier_id, branch_id,
                    terminal_id, opening_amount, opening_amount_cents,
                    driver_cash_given, driver_cash_given_cents,
                    opened_at, created_at, updated_at)
                 VALUES ('drawer-sync-target', 'cashier-sync-target', 'cashier-1', 'branch-1', 'term-1',
                    500.0, 50000, 50.0, 5000, '2026-03-18T08:00:00Z', '2026-03-18T08:00:00Z', '2026-03-18T08:00:00Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO staff_shifts (id, staff_id, staff_name, role_type, branch_id, terminal_id,
                    check_in_time, opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version, sync_status,
                    created_at, updated_at)
                 VALUES ('driver-sync-target', 'driver-1', 'Driver One', 'driver', 'branch-1', 'term-1',
                    '2026-03-18T09:00:00Z', 50.0, 5000, 'active', 2, 'pending', '2026-03-18T09:00:00Z', '2026-03-18T09:00:00Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status, created_at, updated_at)
                 VALUES ('ord-sync-target', '[]', 30.0, 3000, 'completed', 'pending', '2026-03-18T09:30:00Z', '2026-03-18T09:30:00Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO driver_earnings (id, driver_id, staff_shift_id, order_id, branch_id,
                    total_earning, total_earning_cents,
                    payment_method,
                    cash_collected, cash_collected_cents,
                    created_at, updated_at)
                 VALUES ('de-sync-target', 'driver-1', 'driver-sync-target', 'ord-sync-target', 'branch-1',
                    30.0, 3000, 'cash', 30.0, 3000, '2026-03-18T09:30:00Z', '2026-03-18T09:30:00Z')",
                [],
            )
            .unwrap();
        }

        close_shift(
            &db,
            &serde_json::json!({
                "shiftId": "driver-sync-target",
                "closingCash": 80.0,
                "expectedDriverKeptTips": 0.0, "expectedDriverPayout": 0.0,
            }),
        )
        .expect("driver close should succeed");

        let conn = db.conn.lock().unwrap();
        let (report_date, period_start_at): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT report_date, period_start_at
                 FROM staff_shifts
                 WHERE id = 'driver-sync-target'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        drop(conn);

        let payload = load_latest_shift_sync_payload(&db, "update", "driver-sync-target");
        assert_eq!(payload["staffId"], "driver-1");
        assert_eq!(payload["staffName"], "Driver One");
        assert_eq!(
            payload["returnedCashTargetCashierShiftId"],
            "cashier-sync-target"
        );
        assert_eq!(payload["returnedCashTargetDrawerId"], "drawer-sync-target");
        assert_eq!(payload["returnedCashAmount"], 80.0);
        assert_eq!(payload["resolvedCashierShiftId"], "cashier-sync-target");
        assert_eq!(payload["resolvedCashierDrawerId"], "drawer-sync-target");
        assert_eq!(payload["reportDate"], report_date.unwrap());
        assert_eq!(payload["periodStartAt"], period_start_at.unwrap());
    }

    #[test]
    fn test_new_cashier_inherits_transferred_drivers() {
        let _fake = crate::tests::fake_keyring::install_empty();
        // Full cycle: cashier1 -> driver -> close cashier1 -> cashier2 opens -> driver claimed by cashier2
        let db = test_db();
        seed_operating_currency_for_test(&db, "b1", "EUR");

        // Step 1: Open cashier1 shift
        let c1_payload = serde_json::json!({
            "staffId": "staff-c1",
            "branchId": "b1",
            "terminalId": "t1",
            "roleType": "cashier",
            "openingCash": 500.0,
        });
        let c1_result = open_shift(&db, &c1_payload).unwrap();
        let c1_shift_id = c1_result["shiftId"].as_str().unwrap().to_string();

        // Step 2: Open a driver shift (will deduct from cashier1)
        let d_payload = serde_json::json!({
            "staffId": "staff-d1",
            "branchId": "b1",
            "terminalId": "t1",
            "roleType": "driver",
            "openingCash": 60.0,
        });
        let d_result = open_shift(&db, &d_payload).unwrap();
        let driver_shift_id = d_result["shiftId"].as_str().unwrap().to_string();

        // This cash delivery happened before the cashier handoff. It must stay
        // part of the driver's wallet when the next cashier claims the shift.
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO orders (currency, branch_id,
                    id, order_number, items, total_amount, total_amount_cents,
                    status, order_type, payment_status, staff_shift_id,
                    sync_status, created_at, updated_at
                 ) VALUES ('EUR', 'b1',
                    'order-before-cashier-handoff', '#039', '[]', 7.20, 720,
                    'completed', 'delivery', 'paid', ?1,
                    'pending', datetime('now'), datetime('now')
                 )",
                params![driver_shift_id.as_str()],
            )
            .expect("insert delivery before cashier handoff");
            conn.execute(
                "INSERT INTO order_payments (
                    id, order_id, method, amount, amount_cents, status,
                    staff_shift_id, currency, sync_status, created_at, updated_at
                 ) VALUES (
                    'payment-before-cashier-handoff', 'order-before-cashier-handoff',
                    'cash', 7.20, 720, 'completed', ?1, 'EUR', 'pending',
                    datetime('now'), datetime('now')
                 )",
                params![driver_shift_id.as_str()],
            )
            .expect("insert payment before cashier handoff");
            conn.execute(
                "INSERT INTO driver_earnings (currency,
                    id, driver_id, staff_shift_id, order_id, branch_id,
                    total_earning, total_earning_cents, payment_method,
                    cash_collected, cash_collected_cents,
                    cash_to_return, cash_to_return_cents,
                    settled, is_transferred, created_at, updated_at
                 ) VALUES ('EUR',
                    'earning-before-cashier-handoff', 'staff-d1', ?1,
                    'order-before-cashier-handoff', 'b1',
                    0.0, 0, 'cash', 7.20, 720, 7.20, 720,
                    0, 0, datetime('now'), datetime('now')
                 )",
                params![driver_shift_id.as_str()],
            )
            .expect("insert driver earning before cashier handoff");
        }

        // Verify cashier1's drawer has driver_cash_given = 60
        {
            let conn = db.conn.lock().unwrap();
            let dcg: f64 = conn
                .query_row(
                    "SELECT driver_cash_given FROM cash_drawer_sessions WHERE staff_shift_id = ?1",
                    params![c1_shift_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(dcg, 60.0, "cashier1 driver_cash_given should be 60");
        }

        // Step 3: Close cashier1 (driver should be marked transfer pending)
        let close_c1 = serde_json::json!({
            "shiftId": c1_shift_id,
            "closingCash": 440.0,
        });
        close_shift(&db, &close_c1).unwrap();

        // Verify driver and the existing earning are transfer pending.
        {
            let conn = db.conn.lock().unwrap();
            let pending: i32 = conn
                .query_row(
                    "SELECT is_transfer_pending FROM staff_shifts WHERE id = ?1",
                    params![driver_shift_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                pending, 1,
                "driver should be transfer pending after cashier1 close"
            );
            let earning_transferred: i32 = conn
                .query_row(
                    "SELECT is_transferred FROM driver_earnings WHERE id = 'earning-before-cashier-handoff'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                earning_transferred, 1,
                "existing driver earnings should be transfer pending with the driver"
            );
        }

        // Step 4: Open cashier2 (should inherit the driver)
        let c2_payload = serde_json::json!({
            "staffId": "staff-c2",
            "branchId": "b1",
            "terminalId": "t1",
            "roleType": "cashier",
            "openingCash": 500.0,
        });
        let c2_result = open_shift(&db, &c2_payload).unwrap();
        let c2_shift_id = c2_result["shiftId"].as_str().unwrap().to_string();

        // Verify driver was claimed by cashier2
        {
            let conn = db.conn.lock().unwrap();
            let (transfer_id, pending): (Option<String>, i32) = conn
                .query_row(
                    "SELECT transferred_to_cashier_shift_id, is_transfer_pending FROM staff_shifts WHERE id = ?1",
                    params![driver_shift_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(
                transfer_id.as_deref(),
                Some(c2_shift_id.as_str()),
                "driver should be transferred to cashier2"
            );
            assert_eq!(pending, 0, "is_transfer_pending should be cleared");

            let earning_transferred: i32 = conn
                .query_row(
                    "SELECT is_transferred FROM driver_earnings WHERE id = 'earning-before-cashier-handoff'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                earning_transferred, 0,
                "claimed driver earnings must become active for the receiving cashier"
            );

            // Verify cashier2 does not inherit a new negative float.
            let dcg2: f64 = conn
                .query_row(
                    "SELECT driver_cash_given FROM cash_drawer_sessions WHERE staff_shift_id = ?1",
                    params![c2_shift_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                dcg2, 0.0,
                "cashier2 should not inherit driver_cash_given from the previous cashier"
            );
        }

        // The driver's 60.00 float plus the 7.20 cash delivery must reconcile.
        let close_driver = close_shift(
            &db,
            &serde_json::json!({
                "shiftId": driver_shift_id,
                "closingCash": 67.20,
                "expectedDriverKeptTips": 0.0, "expectedDriverPayout": 0.0,
            }),
        )
        .expect("close inherited driver shift");
        assert_eq!(close_driver["expected"], 67.20);
        assert_eq!(close_driver["variance"], 0.0);
    }

    fn driver_backfill_db() -> DbState {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            crate::commands::orders::driver_restore_tests::paid_delivery_order(&conn);
            conn.execute_batch(
                "UPDATE orders SET driver_id='driver-1',staff_shift_id='driver-shift';
                 UPDATE order_payments SET staff_shift_id='driver-shift';",
            )
            .unwrap();
        }
        db
    }

    #[test]
    fn box_slip_driver_checkout_uses_recorded_rider_number() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = driver_backfill_db();
        let id = crate::commands::orders::driver_restore_tests::ORDER;
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(r#"UPDATE orders SET plugin='box', order_number='BOX-1794948068572-2F43E65D',
                    external_plugin_order_id='A1EA2F43E65D', ghost_metadata='{"food_delivery":{"short_code":"B421"}}'
                    WHERE id=?1"#, [id]).unwrap();
        }
        let summary = get_shift_summary(&db, "driver-shift").unwrap();
        let delivery = &summary["driverDeliveries"][0];
        assert_eq!(delivery["order_number"], "#B421");
        assert_eq!(delivery["order_id"], id);
        assert_eq!(delivery["card_amount"], 10.75);
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE orders SET ghost_metadata=NULL, display_order_number='B420' WHERE id=?1",
                [id],
            )
            .unwrap();
        let old = get_shift_summary(&db, "driver-shift").unwrap();
        assert_eq!(old["driverDeliveries"][0]["order_number"], "#B420");
    }

    #[test]
    fn driver_backfill_queues_canonical_payload_once() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = driver_backfill_db();
        let first = get_shift_summary(&db, "driver-shift").unwrap();
        let second = get_shift_summary(&db, "driver-shift").unwrap();
        assert_eq!(first["driverDeliveries"], second["driverDeliveries"]);
        assert_eq!(first["driverDeliveries"].as_array().unwrap().len(), 1);
        let conn = db.conn.lock().unwrap();
        let earning_id: String = conn
            .query_row("SELECT id FROM driver_earnings", [], |row| row.get(0))
            .unwrap();
        let expected =
            order_ownership::build_driver_earning_sync_payload(&conn, &earning_id).unwrap();
        let rows: Vec<(String, String, String, String)> = conn
            .prepare("SELECT record_id,operation,module_type,data FROM parity_sync_queue WHERE table_name='driver_earnings'")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, earning_id);
        assert_eq!(rows[0].1, "INSERT");
        assert_eq!(rows[0].2, "financial");
        assert_eq!(serde_json::from_str::<Value>(&rows[0].3).unwrap(), expected);
        assert_eq!(expected["currency"], "EUR");
        assert_eq!(expected["tip_amount_cents"], 75);
        assert_eq!(expected["card_amount_cents"], 1075);
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM driver_earnings", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );

        let assignment_conn = crate::commands::orders::driver_restore_tests::test_conn();
        crate::commands::orders::driver_restore_tests::paid_delivery_order(&assignment_conn);
        crate::commands::orders::assign_driver_locally(
            &assignment_conn,
            crate::commands::orders::driver_restore_tests::ORDER,
            "driver-1",
            None,
            "2026-10-07T18:10:00Z",
        )
        .unwrap();
        let raw: String = assignment_conn
            .query_row(
                "SELECT data FROM parity_sync_queue WHERE table_name='driver_earnings'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let mut assigned: Value = serde_json::from_str(&raw).unwrap();
        let mut backfilled = expected;
        for key in ["id", "createdAt", "updatedAt"] {
            assigned.as_object_mut().unwrap().remove(key);
            backfilled.as_object_mut().unwrap().remove(key);
        }
        assert_eq!(backfilled, assigned);
    }

    #[test]
    fn driver_backfill_queue_failure_rolls_back_and_retries_on_next_summary() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = driver_backfill_db();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch(
                "CREATE TRIGGER fail_driver_backfill_queue BEFORE INSERT ON parity_sync_queue
                 WHEN NEW.table_name='driver_earnings'
                 BEGIN SELECT RAISE(ABORT, 'injected driver backfill queue failure'); END;",
            )
            .unwrap();
        }
        let summary =
            get_shift_summary(&db, "driver-shift").expect("backfill failure must not fail summary");
        assert!(summary["driverDeliveries"].as_array().unwrap().is_empty());
        {
            let conn = db.conn.lock().unwrap();
            assert!(conn.is_autocommit());
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM driver_earnings", [], |row| row
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |row| row
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
            conn.execute_batch("DROP TRIGGER fail_driver_backfill_queue")
                .unwrap();
        }
        let retried = get_shift_summary(&db, "driver-shift").unwrap();
        assert_eq!(retried["driverDeliveries"].as_array().unwrap().len(), 1);
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM driver_earnings", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM parity_sync_queue WHERE table_name='driver_earnings'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }

    #[test]
    fn driver_backfill_ignored_insert_never_queues_a_generated_id() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = driver_backfill_db();
        db.conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER ignore_driver_backfill BEFORE INSERT ON driver_earnings
             BEGIN SELECT RAISE(IGNORE); END;",
            )
            .unwrap();
        get_shift_summary(&db, "driver-shift").unwrap();
        let conn = db.conn.lock().unwrap();
        assert!(conn.is_autocommit());
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM driver_earnings", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn driver_backfill_preserves_outer_transaction_and_does_not_requeue_existing_rows() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = driver_backfill_db();
        db.conn
            .lock()
            .unwrap()
            .execute_batch("BEGIN IMMEDIATE")
            .unwrap();
        get_shift_summary(&db, "driver-shift").unwrap();
        {
            let conn = db.conn.lock().unwrap();
            assert!(!conn.is_autocommit());
            assert_eq!(
                conn.query_row(
                    "SELECT COUNT(*) FROM parity_sync_queue WHERE table_name='driver_earnings'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
                1
            );
            conn.execute_batch("ROLLBACK").unwrap();
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM driver_earnings", [], |row| row
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |row| row
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
        get_shift_summary(&db, "driver-shift").unwrap();
        // A missing supabase_id is not proof of an unsent earning: its write
        // on acknowledgement is best-effort, while the queue row is consumed.
        db.conn
            .lock()
            .unwrap()
            .execute_batch("DELETE FROM parity_sync_queue")
            .unwrap();
        get_shift_summary(&db, "driver-shift").unwrap();
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM driver_earnings WHERE supabase_id IS NULL",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn test_driver_summary_excludes_pickup_orders_from_driver_totals() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let now = "2026-03-05T10:00:00Z";

        // W4e Step 0: dual-populate every monetary column (20/30/50 → 2000/3000/5000).
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, role_type, branch_id, terminal_id,
                check_in_time, opening_cash_amount, opening_cash_amount_cents,
                status, calculation_version, sync_status,
                created_at, updated_at
            ) VALUES (
                'driver-shift', 'driver-1', 'Driver One', 'driver', 'branch-1', 'term-1',
                ?1, 20.0, 2000, 'active', 2, 'pending', ?1, ?1
            )",
            params![now],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO orders (
                id, order_number, display_order_number, items, total_amount, total_amount_cents, status, order_type,
                payment_status, staff_shift_id, tip_amount, tip_amount_cents,
                sync_status, created_at, updated_at
            ) VALUES (
                'order-delivery', 'ORD-INTERNAL-D1', '00005', '[]', 30.0, 3000, 'completed', 'delivery',
                'paid', 'driver-shift', 1.5, 150, 'pending', ?1, ?1
            )",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orders (
                id, order_number, items, total_amount, total_amount_cents, status, order_type,
                payment_status, staff_shift_id, sync_status, created_at, updated_at
            ) VALUES (
                'order-pickup', '#P1', '[]', 50.0, 5000, 'completed', 'pickup',
                'paid', 'driver-shift', 'pending', ?1, ?1
            )",
            params![now],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, status, staff_shift_id, currency, created_at, updated_at
            ) VALUES (
                'pay-delivery', 'order-delivery', 'cash', 30.0, 3000, 'completed', 'driver-shift', 'EUR', ?1, ?1
            )",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, status, staff_shift_id, currency, created_at, updated_at
            ) VALUES (
                'pay-pickup', 'order-pickup', 'cash', 50.0, 5000, 'completed', 'driver-shift', 'EUR', ?1, ?1
            )",
            params![now],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO driver_earnings (
                id, driver_id, staff_shift_id, order_id, branch_id,
                delivery_fee, delivery_fee_cents,
                tip_amount, tip_amount_cents,
                total_earning, total_earning_cents,
                payment_method,
                cash_collected, cash_collected_cents,
                card_amount, card_amount_cents,
                cash_to_return, cash_to_return_cents,
                settled, created_at, updated_at
            ) VALUES (
                'earning-1', 'driver-1', 'driver-shift', 'order-delivery', 'branch-1',
                0.0, 0, 0.0, 0, 0.0, 0, 'cash',
                30.0, 3000, 0.0, 0, 30.0, 3000, 0, ?1, ?1
            )",
            params![now],
        )
        .unwrap();
        conn.execute(
            r#"UPDATE orders SET plugin = 'efood',
                ghost_metadata = '{"food_delivery":{"delivery_provider":"vendor_delivery"}}'
               WHERE id = 'order-delivery'"#,
            [],
        )
        .unwrap();
        drop(conn);

        let summary = get_shift_summary(&db, "driver-shift").unwrap();

        assert_eq!(summary["breakdown"]["overall"]["totalAmount"], 30.0);
        assert_eq!(summary["breakdown"]["overall"]["totalCount"], 1);
        assert_eq!(summary["breakdown"]["delivery"]["cashTotal"], 30.0);
        assert_eq!(summary["breakdown"]["instore"]["cashTotal"], 0.0);
        assert_eq!(
            summary["driverDeliveries"]
                .as_array()
                .map(|rows| rows.len())
                .unwrap_or_default(),
            1
        );
        assert!(summary["driverDeliveries"][0]
            .get("box_order_label")
            .is_none());
        assert_eq!(summary["driverDeliveries"][0]["order_number"], "00005");
        assert_eq!(summary["driverDeliveries"][0]["tip_amount"], 1.5);
        assert_eq!(summary["driverDeliveries"][0]["total_earning"], 1.5);
        assert_eq!(summary["tipsReceived"], 1.5);
        assert_eq!(summary["amountToReturn"], 48.5);
    }

    #[test]
    fn test_cashier_summary_excludes_previous_terminal_staff_rows() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let cashier_in = "2026-03-05T10:00:00Z";

        // W4e Step 0: dual-populate (100/15/20 → 10000/1500/2000).
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, role_type, branch_id, terminal_id,
                check_in_time, opening_cash_amount, opening_cash_amount_cents,
                status, calculation_version, sync_status,
                created_at, updated_at
            ) VALUES (
                'cashier-shift', 'cashier-1', 'Cashier One', 'cashier', 'branch-1', 'term-1',
                ?1, 100.0, 10000, 'active', 2, 'pending', ?1, ?1
            )",
            params![cashier_in],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cash_drawer_sessions (
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents, opened_at, created_at, updated_at
            ) VALUES (
                'drawer-1', 'cashier-shift', 'cashier-1', 'branch-1', 'term-1',
                100.0, 10000, ?1, ?1, ?1
            )",
            params![cashier_in],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, role_type, branch_id, terminal_id,
                check_in_time, check_out_time, opening_cash_amount, opening_cash_amount_cents,
                status, calculation_version,
                sync_status, created_at, updated_at
            ) VALUES (
                'driver-old', 'driver-old', 'Old Driver', 'driver', 'branch-1', 'term-1',
                '2026-03-05T08:00:00Z', '2026-03-05T09:00:00Z', 15.0, 1500, 'closed', 2,
                'pending', '2026-03-05T08:00:00Z', '2026-03-05T09:00:00Z'
            )",
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, role_type, branch_id, terminal_id,
                check_in_time, opening_cash_amount, opening_cash_amount_cents,
                status, calculation_version, sync_status,
                created_at, updated_at
            ) VALUES (
                'driver-current', 'driver-current', 'Current Driver', 'driver', 'branch-1', 'term-1',
                '2026-03-05T10:30:00Z', 20.0, 2000, 'active', 2, 'pending',
                '2026-03-05T10:30:00Z', '2026-03-05T10:30:00Z'
            )",
            [],
        )
        .unwrap();

        for (order_id, shift_id, total_amount, created_at) in [
            ("order-old", "driver-old", 25.0, "2026-03-05T08:30:00Z"),
            (
                "order-current",
                "driver-current",
                40.0,
                "2026-03-05T10:45:00Z",
            ),
        ] {
            // W4e Step 0: dual-populate via Cents::round_half_even.
            let total_amount_cents = Cents::round_half_even(total_amount).as_i64();
            conn.execute(
                "INSERT INTO orders (
                    id, order_number, items, total_amount, total_amount_cents, status, order_type,
                    payment_status, staff_shift_id, sync_status, created_at, updated_at
                ) VALUES (?1, ?1, '[]', ?2, ?3, 'completed', 'delivery',
                    'paid', ?4, 'pending', ?5, ?5)",
                params![
                    order_id,
                    total_amount,
                    total_amount_cents,
                    shift_id,
                    created_at
                ],
            )
            .unwrap();

            conn.execute(
                "INSERT INTO order_payments (
                    id, order_id, method, amount, amount_cents, status, staff_shift_id, currency, created_at, updated_at
                ) VALUES (?1, ?2, 'cash', ?3, ?4, 'completed', ?5, 'EUR', ?6, ?6)",
                params![
                    format!("pay-{order_id}"),
                    order_id,
                    total_amount,
                    total_amount_cents,
                    shift_id,
                    created_at
                ],
            )
            .unwrap();

            conn.execute(
                "INSERT INTO driver_earnings (
                    id, driver_id, staff_shift_id, order_id, branch_id,
                    delivery_fee, delivery_fee_cents,
                    tip_amount, tip_amount_cents,
                    total_earning, total_earning_cents,
                    payment_method,
                    cash_collected, cash_collected_cents,
                    card_amount, card_amount_cents,
                    cash_to_return, cash_to_return_cents,
                    settled, created_at, updated_at
                ) VALUES (
                    ?1, ?2, ?3, ?4, 'branch-1',
                    0.0, 0, 0.0, 0, ?5, ?6, 'cash',
                    ?5, ?6, 0.0, 0, ?5, ?6, 0, ?7, ?7
                )",
                params![
                    format!("earning-{order_id}"),
                    shift_id,
                    shift_id,
                    order_id,
                    total_amount,
                    total_amount_cents,
                    created_at
                ],
            )
            .unwrap();
        }
        drop(conn);

        let summary = get_shift_summary(&db, "cashier-shift").unwrap();
        let rows = summary["driverDeliveries"]
            .as_array()
            .cloned()
            .unwrap_or_default();

        assert_eq!(
            rows.len(),
            1,
            "only current cashier-period staff should appear"
        );
        assert_eq!(rows[0]["driver_name"], "Current Driver");
        assert_eq!(rows[0]["starting_amount"], 20.0);
        assert_eq!(rows[0]["cash_collected"], 40.0);
    }

    #[test]
    fn test_cashier_summary_includes_filtered_cashier_orders() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let cashier_in = "2026-03-05T10:00:00Z";
        let cashier_out = "2026-03-05T11:00:00Z";

        // W4e Step 0: dual-populate (100.0 → 10000).
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, role_type, branch_id, terminal_id,
                check_in_time, check_out_time, opening_cash_amount, opening_cash_amount_cents,
                status, calculation_version,
                sync_status, created_at, updated_at
            ) VALUES (
                'cashier-orders', 'cashier-1', 'Cashier One', 'cashier', 'branch-1', 'term-1',
                ?1, ?2, 100.0, 10000, 'closed', 2, 'pending', ?1, ?2
            )",
            params![cashier_in, cashier_out],
        )
        .unwrap();

        // W6: `orders.payment_method` is gone in v55 — the stored-column
        // fixtures are irrelevant. The derived method is computed from
        // `order_payments` rows seeded below, so the cashier summary
        // correctly classifies "order-valid" (cash+card = split).
        for (order_id, order_number, total_amount, created_at, is_ghost) in [
            ("order-valid", "C-101", 40.0, "2026-03-05T10:30:00Z", 0),
            ("order-before", "C-099", 15.0, "2026-03-05T09:55:00Z", 0),
            ("order-after", "C-102", 22.0, "2026-03-05T11:15:00Z", 0),
            ("order-ghost", "C-103", 18.0, "2026-03-05T10:40:00Z", 1),
        ] {
            // W4e Step 0: dual-populate via Cents::round_half_even.
            let total_amount_cents = Cents::round_half_even(total_amount).as_i64();
            conn.execute(
                "INSERT INTO orders (
                    id, order_number, items, total_amount, total_amount_cents, status, order_type, payment_status,
                    staff_shift_id, customer_name, table_number, is_ghost,
                    sync_status, created_at, updated_at
                ) VALUES (
                    ?1, ?2, '[]', ?3, ?4, 'completed', 'dine-in', 'paid',
                    'cashier-orders', 'Alex', 'T1', ?5, 'pending', ?6, ?6
                )",
                params![order_id, order_number, total_amount, total_amount_cents, is_ghost, created_at],
            )
            .unwrap();
        }

        for (payment_id, order_id, method, amount, created_at) in [
            (
                "pay-valid-cash",
                "order-valid",
                "cash",
                30.0,
                "2026-03-05T10:30:00Z",
            ),
            (
                "pay-valid-card",
                "order-valid",
                "card",
                10.0,
                "2026-03-05T10:30:00Z",
            ),
            (
                "pay-before",
                "order-before",
                "cash",
                15.0,
                "2026-03-05T09:55:00Z",
            ),
            (
                "pay-after",
                "order-after",
                "card",
                22.0,
                "2026-03-05T11:15:00Z",
            ),
            (
                "pay-ghost",
                "order-ghost",
                "cash",
                18.0,
                "2026-03-05T10:40:00Z",
            ),
        ] {
            // W4e Step 0: dual-populate via Cents::round_half_even.
            let amount_cents = Cents::round_half_even(amount).as_i64();
            conn.execute(
                "INSERT INTO order_payments (
                    id, order_id, method, amount, amount_cents, status, staff_shift_id, currency, created_at, updated_at
                ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, 'completed', 'cashier-orders', 'EUR', ?6, ?6
                )",
                params![payment_id, order_id, method, amount, amount_cents, created_at],
            )
            .unwrap();
        }
        drop(conn);

        let summary = get_shift_summary(&db, "cashier-orders").unwrap();
        let orders = summary["cashierOrders"]
            .as_array()
            .cloned()
            .unwrap_or_default();

        assert_eq!(
            orders.len(),
            1,
            "only current-window non-ghost orders should appear"
        );
        assert_eq!(orders[0]["order_id"], "order-valid");
        assert_eq!(orders[0]["order_number"], "C-101");
        // W6: two completed methods (cash + card) → derive returns
        // "split" (canonical new vocabulary; was "mixed" pre-v55).
        assert_eq!(orders[0]["payment_method"], "split");
        assert_eq!(orders[0]["cash_amount"], 30.0);
        assert_eq!(orders[0]["card_amount"], 10.0);
        assert_eq!(orders[0]["customer_name"], "Alex");
        assert_eq!(orders[0]["table_number"], "T1");

        // Founder 01/11: the order history names an order as the order grid does, so the staff-facing
        // number (a waiter phone's M1-0042) comes before the stored one.
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE orders SET display_order_number = 'M1-0042' WHERE id = 'order-valid'",
                [],
            )
            .unwrap();
        let summary = get_shift_summary(&db, "cashier-orders").unwrap();
        assert_eq!(summary["cashierOrders"][0]["order_number"], "M1-0042");
    }

    #[test]
    fn test_cashier_summary_returns_empty_cashier_orders_for_quiet_shift() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let cashier_in = "2026-03-05T10:00:00Z";

        // W4e Step 0: dual-populate (50.0 → 5000).
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, role_type, branch_id, terminal_id,
                check_in_time, opening_cash_amount, opening_cash_amount_cents,
                status, calculation_version, sync_status,
                created_at, updated_at
            ) VALUES (
                'cashier-quiet', 'cashier-quiet', 'Quiet Cashier', 'cashier', 'branch-1', 'term-1',
                ?1, 50.0, 5000, 'active', 2, 'pending', ?1, ?1
            )",
            params![cashier_in],
        )
        .unwrap();
        drop(conn);

        let summary = get_shift_summary(&db, "cashier-quiet").unwrap();
        let orders = summary["cashierOrders"]
            .as_array()
            .cloned()
            .unwrap_or_default();

        assert!(
            orders.is_empty(),
            "quiet cashier shifts should expose an empty cashierOrders array"
        );
    }

    #[test]
    fn test_delete_expense_removes_local_row_recomputes_drawer_and_requeues_delete() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let created_at = "2026-03-26T10:00:00Z";

        // W4e Step 0: dual-populate (100/15/10/5 → 10000/1500/1000/500).
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, role_type, branch_id, terminal_id, check_in_time,
                opening_cash_amount, opening_cash_amount_cents,
                status, calculation_version, sync_status, created_at, updated_at
            ) VALUES (
                'cashier-delete', 'cashier-1', 'cashier', 'branch-1', 'term-1', ?1,
                100.0, 10000, 'active', 2, 'pending', ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cash_drawer_sessions (
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents,
                total_expenses, total_expenses_cents,
                opened_at, created_at, updated_at
            ) VALUES (
                'drawer-delete', 'cashier-delete', 'cashier-1', 'branch-1', 'term-1', 100.0, 10000,
                15.0, 1500, ?1, ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO shift_expenses (
                id, staff_shift_id, staff_id, branch_id, expense_type, amount, amount_cents, description,
                status, sync_status, created_at, updated_at
            ) VALUES (
                'expense-delete', 'cashier-delete', 'cashier-1', 'branch-1', 'other', 10.0, 1000, 'Wrong expense',
                'pending', 'pending', ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO shift_expenses (
                id, staff_shift_id, staff_id, branch_id, expense_type, amount, amount_cents, description,
                status, sync_status, created_at, updated_at
            ) VALUES (
                'expense-keep', 'cashier-delete', 'cashier-1', 'branch-1', 'supplies', 5.0, 500, 'Keep expense',
                'pending', 'pending', ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status
            ) VALUES (
                'shift_expense', 'expense-delete', 'insert',
                '{\"shiftId\":\"cashier-delete\",\"amount\":10}', 'expense-delete:insert', 'pending'
            )",
            [],
        )
        .unwrap();
        drop(conn);

        let result = delete_expense(
            &db,
            &serde_json::json!({
                "expenseId": "expense-delete",
                "shiftId": "cashier-delete",
            }),
        )
        .expect("expense delete should succeed");
        assert_eq!(result["success"], true);
        assert_eq!(result["expenseId"], "expense-delete");

        let conn = db.conn.lock().unwrap();
        let deleted_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM shift_expenses WHERE id = 'expense-delete'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let total_expenses: f64 = conn
            .query_row(
                "SELECT total_expenses FROM cash_drawer_sessions WHERE id = 'drawer-delete'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        // Wave 5 Session 6: the pending legacy-queue insert must be cleared
        // and the canonical delete now lives on parity_sync_queue, not the
        // legacy table. We assert both halves of that split-brain cleanup.
        let legacy_remaining: i64 = conn
            .query_row(
                "SELECT COUNT(*)
                 FROM sync_queue
                 WHERE entity_type = 'shift_expense' AND entity_id = 'expense-delete'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let parity_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*)
                 FROM parity_sync_queue
                 WHERE table_name = 'shift_expenses' AND record_id = 'expense-delete'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let (operation, status, data): (String, String, String) = conn
            .query_row(
                "SELECT operation, status, data
                 FROM parity_sync_queue
                 WHERE table_name = 'shift_expenses' AND record_id = 'expense-delete'
                 ORDER BY created_at DESC
                 LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        let payload: Value =
            serde_json::from_str(&data).expect("delete sync data should be valid json");

        assert_eq!(
            deleted_count, 0,
            "deleted expense row should be removed locally"
        );
        assert_eq!(
            total_expenses, 5.0,
            "drawer total_expenses should be recomputed from remaining expenses"
        );
        assert_eq!(
            legacy_remaining, 0,
            "pending legacy-queue insert for the deleted expense should be cleared"
        );
        assert_eq!(
            parity_rows, 1,
            "the canonical delete should land on parity_sync_queue"
        );
        assert_eq!(operation, "DELETE");
        assert_eq!(status, "pending");
        assert_eq!(payload["expenseId"], "expense-delete");
        assert_eq!(payload["shiftId"], "cashier-delete");
        assert_eq!(payload["staffShiftId"], "cashier-delete");
        assert_eq!(payload["branchId"], "branch-1");
        assert!(payload["deletedAt"].as_str().is_some());
    }

    #[test]
    fn test_delete_expense_keeps_synced_history_and_recomputes_remaining_total() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let created_at = "2026-03-26T10:00:00Z";

        // W4e Step 0: dual-populate (100/9/4/5 → 10000/900/400/500).
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, role_type, branch_id, terminal_id, check_in_time,
                opening_cash_amount, opening_cash_amount_cents,
                status, calculation_version, sync_status, created_at, updated_at
            ) VALUES (
                'cashier-delete-synced', 'cashier-1', 'cashier', 'branch-1', 'term-1', ?1,
                100.0, 10000, 'active', 2, 'synced', ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cash_drawer_sessions (
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents,
                total_expenses, total_expenses_cents,
                opened_at, created_at, updated_at
            ) VALUES (
                'drawer-delete-synced', 'cashier-delete-synced', 'cashier-1', 'branch-1', 'term-1', 100.0, 10000,
                9.0, 900, ?1, ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO shift_expenses (
                id, staff_shift_id, staff_id, branch_id, expense_type, amount, amount_cents, description,
                status, sync_status, created_at, updated_at
            ) VALUES (
                'expense-synced', 'cashier-delete-synced', 'cashier-1', 'branch-1', 'other', 4.0, 400, 'Synced expense',
                'pending', 'synced', ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO shift_expenses (
                id, staff_shift_id, staff_id, branch_id, expense_type, amount, amount_cents, description,
                status, sync_status, created_at, updated_at
            ) VALUES (
                'expense-stays', 'cashier-delete-synced', 'cashier-1', 'branch-1', 'supplies', 5.0, 500, 'Remaining expense',
                'pending', 'pending', ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status, synced_at
            ) VALUES (
                'shift_expense', 'expense-synced', 'insert',
                '{\"shiftId\":\"cashier-delete-synced\",\"amount\":4}', 'expense-synced:insert', 'synced', ?1
            )",
            params![created_at],
        )
        .unwrap();
        drop(conn);

        delete_expense(
            &db,
            &serde_json::json!({
                "expenseId": "expense-synced",
                "shiftId": "cashier-delete-synced",
            }),
        )
        .expect("synced expense delete should succeed");

        let conn = db.conn.lock().unwrap();
        let total_expenses: f64 = conn
            .query_row(
                "SELECT total_expenses
                 FROM cash_drawer_sessions
                 WHERE id = 'drawer-delete-synced'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        // Wave 5 Session 6: synced history rows stay on the legacy queue
        // (drain-only until Session 7 drops it) while the new delete is
        // enqueued on parity_sync_queue. Assert both sides so we catch either
        // a regression that drops legacy history OR one that misroutes the
        // new delete back to the legacy table.
        let legacy_rows: Vec<(String, String)> = conn
            .prepare(
                "SELECT operation, status
                 FROM sync_queue
                 WHERE entity_type = 'shift_expense' AND entity_id = 'expense-synced'
                 ORDER BY id ASC",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<(String, String)>, _>>()
            .unwrap();
        let parity_rows: Vec<(String, String)> = conn
            .prepare(
                "SELECT operation, status
                 FROM parity_sync_queue
                 WHERE table_name = 'shift_expenses' AND record_id = 'expense-synced'
                 ORDER BY created_at ASC",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<(String, String)>, _>>()
            .unwrap();

        assert_eq!(
            total_expenses, 5.0,
            "drawer total_expenses should match the remaining synced + unsynced local rows"
        );
        assert_eq!(
            legacy_rows,
            vec![("insert".to_string(), "synced".to_string())],
            "synced legacy history should remain untouched by the new delete"
        );
        assert_eq!(
            parity_rows,
            vec![("DELETE".to_string(), "pending".to_string())],
            "the canonical delete should land on parity_sync_queue"
        );
    }

    #[test]
    fn test_update_staff_payment_recomputes_active_drawer_total_and_requeues_sync() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let created_at = "2026-03-26T10:00:00Z";

        ensure_staff_payments_table(&conn).unwrap();
        // W4e Step 0: dual-populate (100/18 → 10000/1800). staff_payments
        // table is excluded from cents migration per migrate_v54 docstring.
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, role_type, branch_id, terminal_id, check_in_time,
                opening_cash_amount, opening_cash_amount_cents,
                status, calculation_version, sync_status, created_at, updated_at
            ) VALUES (
                'cashier-staff-update', 'cashier-1', 'cashier', 'branch-1', 'term-1', ?1,
                100.0, 10000, 'active', 2, 'pending', ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cash_drawer_sessions (
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents,
                total_staff_payments, total_staff_payments_cents,
                opened_at, created_at, updated_at
            ) VALUES (
                'drawer-staff-update', 'cashier-staff-update', 'cashier-1', 'branch-1', 'term-1',
                100.0, 10000, 18.0, 1800, ?1, ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO staff_payments (
                id, cashier_shift_id, paid_to_staff_id, amount, payment_type, notes, created_at, updated_at
            ) VALUES (
                'payment-update-target', 'cashier-staff-update', 'staff-1', 12.0, 'wage', 'initial', ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO staff_payments (
                id, cashier_shift_id, paid_to_staff_id, amount, payment_type, notes, created_at, updated_at
            ) VALUES (
                'payment-update-other', 'cashier-staff-update', 'staff-2', 6.0, 'tip', NULL, ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status
            ) VALUES (
                'staff_payment', 'payment-update-target', 'insert', '{}', 'staff-payment:update-target:insert', 'pending'
            )",
            [],
        )
        .unwrap();
        drop(conn);

        let result = update_staff_payment(
            &db,
            &serde_json::json!({
                "paymentId": "payment-update-target",
                "cashierShiftId": "cashier-staff-update",
                "paidToStaffId": "staff-3",
                "amount": 10.0,
                "paymentType": "bonus",
                "notes": "corrected amount",
            }),
        )
        .expect("staff payment update should succeed");
        assert_eq!(result["success"], true);

        let conn = db.conn.lock().unwrap();
        let (paid_to_staff_id, amount, payment_type, notes, updated_at): (
            String,
            f64,
            String,
            Option<String>,
            String,
        ) = conn
            .query_row(
                "SELECT paid_to_staff_id, amount, payment_type, notes, updated_at
                 FROM staff_payments
                 WHERE id = 'payment-update-target'",
                [],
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
            .unwrap();
        let total_staff_payments: f64 = conn
            .query_row(
                "SELECT total_staff_payments
                 FROM cash_drawer_sessions
                 WHERE id = 'drawer-staff-update'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        // Wave 5 Session 6: staff_payments mutations now write to parity.
        let queue_rows: Vec<(String, String)> = conn
            .prepare(
                "SELECT operation, status
                 FROM parity_sync_queue
                 WHERE table_name = 'staff_payments' AND record_id = 'payment-update-target'
                 ORDER BY created_at ASC",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<(String, String)>, _>>()
            .unwrap();

        assert_eq!(paid_to_staff_id, "staff-3");
        assert!((amount - 10.0).abs() < f64::EPSILON);
        assert_eq!(payment_type, "bonus");
        assert_eq!(notes.as_deref(), Some("corrected amount"));
        assert_ne!(updated_at, created_at);
        assert!(
            (total_staff_payments - 16.0).abs() < f64::EPSILON,
            "drawer total should be recomputed from all current staff_payments rows"
        );
        assert_eq!(
            queue_rows,
            vec![("UPDATE".to_string(), "pending".to_string())],
            "unfinished sync rows should be replaced by one canonical update row"
        );
    }

    #[test]
    fn test_delete_staff_payment_recomputes_active_drawer_total_and_requeues_delete() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let created_at = "2026-03-26T10:00:00Z";

        ensure_staff_payments_table(&conn).unwrap();
        // W4e Step 0: dual-populate (100/18 → 10000/1800).
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, role_type, branch_id, terminal_id, check_in_time,
                opening_cash_amount, opening_cash_amount_cents,
                status, calculation_version, sync_status, created_at, updated_at
            ) VALUES (
                'cashier-staff-delete', 'cashier-1', 'cashier', 'branch-1', 'term-1', ?1,
                100.0, 10000, 'active', 2, 'pending', ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cash_drawer_sessions (
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents,
                total_staff_payments, total_staff_payments_cents,
                opened_at, created_at, updated_at
            ) VALUES (
                'drawer-staff-delete', 'cashier-staff-delete', 'cashier-1', 'branch-1', 'term-1',
                100.0, 10000, 18.0, 1800, ?1, ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO staff_payments (
                id, cashier_shift_id, paid_to_staff_id, amount, payment_type, notes, created_at, updated_at
            ) VALUES (
                'payment-delete-target', 'cashier-staff-delete', 'staff-1', 12.0, 'wage', NULL, ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO staff_payments (
                id, cashier_shift_id, paid_to_staff_id, amount, payment_type, notes, created_at, updated_at
            ) VALUES (
                'payment-delete-other', 'cashier-staff-delete', 'staff-2', 6.0, 'tip', NULL, ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status
            ) VALUES (
                'staff_payment', 'payment-delete-target', 'insert', '{}', 'staff-payment:delete-target:insert', 'pending'
            )",
            [],
        )
        .unwrap();
        drop(conn);

        let result = delete_staff_payment(
            &db,
            &serde_json::json!({
                "paymentId": "payment-delete-target",
                "cashierShiftId": "cashier-staff-delete",
            }),
        )
        .expect("staff payment delete should succeed");
        assert_eq!(result["success"], true);

        let conn = db.conn.lock().unwrap();
        let deleted_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM staff_payments WHERE id = 'payment-delete-target'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let total_staff_payments: f64 = conn
            .query_row(
                "SELECT total_staff_payments
                 FROM cash_drawer_sessions
                 WHERE id = 'drawer-staff-delete'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        // Wave 5 Session 6: staff_payments delete now writes to parity.
        let queue_rows: Vec<(String, String)> = conn
            .prepare(
                "SELECT operation, status
                 FROM parity_sync_queue
                 WHERE table_name = 'staff_payments' AND record_id = 'payment-delete-target'
                 ORDER BY created_at ASC",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<(String, String)>, _>>()
            .unwrap();

        assert_eq!(deleted_count, 0);
        assert!(
            (total_staff_payments - 6.0).abs() < f64::EPSILON,
            "drawer total should be recomputed from remaining staff_payments rows"
        );
        assert_eq!(
            queue_rows,
            vec![("DELETE".to_string(), "pending".to_string())],
            "unfinished sync rows should be replaced by one canonical delete row"
        );
    }

    const GIFT_SHIFT: &str = "7a8b9c0d-1e2f-4a3b-8c4d-5e6f7a8b9c01";
    const GIFT_PAYMENT: &str = "7a8b9c0d-1e2f-4a3b-8c4d-5e6f7a8b9c0c";

    /// A captured gift close in its journal shape: the confirmed usable
    /// opening, the closed shift and drawer, one staff payment, the closing
    /// original (`closing_state`) bound to its one `parity_sync_queue` row,
    /// and a leftover legacy shift row.
    fn seed_gift_closed_shift(conn: &Connection, closing_state: &str) {
        const DRAWER: &str = "7a8b9c0d-1e2f-4a3b-8c4d-5e6f7a8b9c02";
        const OPENING_KEY: &str = "7a8b9c0d-1e2f-4a3b-8c4d-5e6f7a8b9c03";
        const CLOSING_KEY: &str = "7a8b9c0d-1e2f-4a3b-8c4d-5e6f7a8b9c04";
        const ORG: &str = "7a8b9c0d-1e2f-4a3b-8c4d-5e6f7a8b9c05";
        const BRANCH: &str = "7a8b9c0d-1e2f-4a3b-8c4d-5e6f7a8b9c06";
        const TERMINAL: &str = "7a8b9c0d-1e2f-4a3b-8c4d-5e6f7a8b9c07";
        const STAFF: &str = "7a8b9c0d-1e2f-4a3b-8c4d-5e6f7a8b9c08";
        const OWNER_DB: &str = "7a8b9c0d-1e2f-4a3b-8c4d-5e6f7a8b9c09";
        const SOURCE_DB: &str = "7a8b9c0d-1e2f-4a3b-8c4d-5e6f7a8b9c0a";
        const OPENING_QUEUE: &str = "7a8b9c0d-1e2f-4a3b-8c4d-5e6f7a8b9c0b";
        const OPENED_AT: &str = "2026-09-30T08:00:00.000Z";
        const CLOSED_AT: &str = "2026-09-30T18:00:00.000Z";

        for (category, key, value) in [
            ("terminal", "branch_id", BRANCH),
            ("restaurant", "store_currency_branch_id", BRANCH),
            ("restaurant", "store_currency_available", "true"),
            ("restaurant", "store_currency_source", "branch_country"),
            ("restaurant", "currency", "EUR"),
        ] {
            db::set_setting(conn, category, key, value).unwrap();
        }

        conn.execute(
            "INSERT INTO gift_financial_openings (
                opening_key, organization_id, branch_id, terminal_id, staff_id, staff_name,
                shift_id, drawer_id, opening_cents, currency, checked_in_at, business_date,
                period_start_at, is_day_start, calculation_version, queue_item_id, state,
                owner_terminal_db_id, source_terminal_db_id, server_usable, drawer_version,
                drawer_acknowledgement_id, drawer_gift_cash_cents, drawer_ordinary_expected_cents,
                drawer_expected_cents, confirmation_json, confirmed_at, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, 'Maria', ?6, ?7, 10000, 'EUR', ?8, '2026-09-30', ?8, 1, 2,
                      ?9, 'confirmed_usable', ?10, ?11, 1, 3, NULL, 2000, 5300, 7300,
                      '{\"fixture\":\"stored opening proof\"}', ?8, ?8, ?8)",
            params![
                OPENING_KEY,
                ORG,
                BRANCH,
                TERMINAL,
                STAFF,
                GIFT_SHIFT,
                DRAWER,
                OPENED_AT,
                OPENING_QUEUE,
                OWNER_DB,
                SOURCE_DB
            ],
        )
        .expect("seed the confirmed opening");
        conn.execute(
            "INSERT INTO staff_shifts (currency,
                id, staff_id, role_type, branch_id, terminal_id, check_in_time, check_out_time,
                opening_cash_amount, opening_cash_amount_cents,
                closing_cash_amount, closing_cash_amount_cents,
                expected_cash_amount, expected_cash_amount_cents,
                cash_variance, cash_variance_cents,
                status, calculation_version, sync_status, created_at, updated_at
            ) VALUES ('EUR', ?1, ?2, 'cashier', ?3, ?4, ?5, ?6, 100.0, 10000, 74.5, 7450, 73.0, 7300,
                      1.5, 150, 'closed', 2, 'pending', ?5, ?6)",
            params![GIFT_SHIFT, STAFF, BRANCH, TERMINAL, OPENED_AT, CLOSED_AT],
        )
        .expect("seed the closed gift shift");
        conn.execute(
            "INSERT INTO cash_drawer_sessions (currency,
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents, closing_amount, closing_amount_cents,
                expected_amount, expected_amount_cents, variance_amount, variance_amount_cents,
                total_staff_payments, total_staff_payments_cents,
                opened_at, closed_at, reconciled, created_at, updated_at
            ) VALUES ('EUR', ?1, ?2, ?3, ?4, ?5, 100.0, 10000, 74.5, 7450, 73.0, 7300, 1.5, 150,
                      20.0, 2000, ?6, ?7, 1, ?6, ?7)",
            params![DRAWER, GIFT_SHIFT, STAFF, BRANCH, TERMINAL, OPENED_AT, CLOSED_AT],
        )
        .expect("seed the closed gift drawer");
        conn.execute(
            "INSERT INTO staff_payments (currency,
                id, cashier_shift_id, paid_to_staff_id, amount, payment_type, notes,
                created_at, updated_at
            ) VALUES ('EUR', ?1, ?2, 'staff-1', 20.0, 'wage', NULL, ?3, ?3)",
            params![GIFT_PAYMENT, GIFT_SHIFT, OPENED_AT],
        )
        .expect("seed the staff payment");

        let body = serde_json::json!({
            "shiftId": GIFT_SHIFT,
            "closingCash": 74.5,
            "expectedCash": 73.0,
            "variance": 1.5,
            "idempotencyKey": CLOSING_KEY,
            "cashDrawer": {
                "total_cash_sales_cents": 0,
                "total_refunds_cents": 0,
                "driver_cash_returned_cents": 0,
            },
        });
        sync_queue::enqueue_payload_item(
            conn,
            "staff_shifts",
            GIFT_SHIFT,
            "UPDATE",
            &body,
            Some(1),
            Some("shifts"),
            Some("manual"),
            Some(1),
        )
        .expect("enqueue the closing original");
        let queue_item_id: String = conn
            .query_row(
                "SELECT id FROM parity_sync_queue WHERE record_id = ?1",
                params![GIFT_SHIFT],
                |row| row.get(0),
            )
            .expect("load the original queue id");
        let confirmed = closing_state == "confirmed";
        conn.execute(
            "INSERT INTO gift_financial_closings (
                closing_key, opening_key, queue_item_id, organization_id, branch_id, terminal_id,
                staff_id, shift_id, drawer_id, owner_terminal_db_id, source_terminal_db_id,
                currency, counted_cents, closed_at, drawer_version, drawer_acknowledgement_id,
                drawer_gift_cash_cents, drawer_ordinary_expected_cents, drawer_expected_cents,
                variance_cents, request_body_json, state, confirmation_json,
                canonical_closed_at, confirmed_at, adopted_at, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'EUR', 7450, ?12, 3, NULL,
                      2000, 5300, 7300, 150, ?13, ?14, ?15, ?16, ?16, ?16, ?12, ?12)",
            params![
                CLOSING_KEY,
                OPENING_KEY,
                queue_item_id,
                ORG,
                BRANCH,
                TERMINAL,
                STAFF,
                GIFT_SHIFT,
                DRAWER,
                OWNER_DB,
                SOURCE_DB,
                CLOSED_AT,
                body.to_string(),
                closing_state,
                confirmed.then_some("{\"fixture\":\"canonical closing proof\"}"),
                confirmed.then_some(CLOSED_AT),
            ],
        )
        .expect("seed the closing original");
        conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status
            ) VALUES ('shift', ?1, 'update', '{}', 'shift:gift-close:legacy', 'pending')",
            params![GIFT_SHIFT],
        )
        .expect("seed the leftover legacy shift row");
    }

    /// Staff payments, both mirrors, the closing journal and both queues.
    fn gift_closed_shift_fingerprint(conn: &Connection) -> String {
        conn.query_row(
            "SELECT json_array(
                (SELECT json_group_array(json_array(id, amount, paid_to_staff_id, updated_at))
                 FROM staff_payments),
                (SELECT json_array(expected_cash_amount, expected_cash_amount_cents,
                                   cash_variance, cash_variance_cents,
                                   closing_cash_amount_cents, sync_status, updated_at)
                 FROM staff_shifts WHERE id = ?1),
                (SELECT json_array(expected_amount, variance_amount, total_staff_payments,
                                   total_staff_payments_cents, updated_at)
                 FROM cash_drawer_sessions WHERE staff_shift_id = ?1),
                (SELECT json_group_array(json_array(id, table_name, record_id, operation, status))
                 FROM parity_sync_queue),
                (SELECT json_group_array(json_array(id, entity_id, status, payload, idempotency_key))
                 FROM sync_queue),
                (SELECT json_group_array(json_array(closing_key, state, counted_cents,
                                                    variance_cents, request_body_json,
                                                    queue_item_id))
                 FROM gift_financial_closings)
            )",
            params![GIFT_SHIFT],
            |row| row.get(0),
        )
        .expect("fingerprint the gift close")
    }

    #[test]
    fn reviewed_gift_close_matches_every_late_cash_message_and_keeps_the_count() {
        let run = |method: &str, review: bool| {
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            ensure_staff_payments_table(&conn).unwrap();
            seed_gift_closed_shift(&conn, "pending");
            conn.execute_batch("UPDATE staff_shifts SET total_orders_count=0,total_card_sales_cents=0,total_cash_sales_cents=0,total_sales_amount_cents=0;
            INSERT INTO orders(id,order_number,items,total_amount,total_amount_cents,status,payment_status,
                sync_status,branch_id,staff_shift_id,created_at,updated_at,currency)
            SELECT 'ord','R1','[]',6.9,690,'completed','pending','synced',branch_id,id,
                '2026-09-30T10:00:00Z','2026-09-30T10:00:00Z','EUR' FROM staff_shifts;
            INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,staff_shift_id,staff_id,created_at,updated_at,currency,metadata)
            SELECT 'extra','ord','card',7.4,740,'duplicate_review',id,staff_id,'2026-09-30T10:05:00Z',
                '2026-09-30T10:05:00Z','EUR',json_object('duplicate_review',json_object('reason','exceeds_amount_due')) FROM staff_shifts;").unwrap();
            crate::db::set_setting(
                &conn,
                "shift_net_collections_v1",
                GIFT_SHIFT,
                r#"{"version":1,"receivedCents":0,"totalCents":0,"tenders":[]}"#,
            )
            .unwrap();
            conn.execute("UPDATE order_payments SET method=?1", [method])
                .unwrap();
            if review {
                crate::payment_review::resolve_review(
                    &conn,
                    "extra",
                    Some("manager"),
                    "2026-09-30T19:00:00Z",
                    Some(690),
                )
                .unwrap();
                assert_eq!(
                    load_frozen_net_collections(&conn, GIFT_SHIFT)
                        .unwrap()
                        .unwrap()["receivedCents"],
                    690
                );
                let id: String = conn
                    .query_row(
                        "SELECT id FROM order_payments WHERE status='completed'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                crate::payment_review::set_aside_already_paid_payment(
                    &conn,
                    &id,
                    None,
                    "2026-09-30T19:01:00Z",
                )
                .unwrap();
                assert_eq!(
                    load_frozen_net_collections(&conn, GIFT_SHIFT)
                        .unwrap()
                        .unwrap()["receivedCents"],
                    0
                );
            } else {
                conn.execute_batch("UPDATE order_payments SET status='completed',amount=6.9,amount_cents=690,metadata=NULL").unwrap();
                refresh_drawer_after_receipt(&conn, GIFT_SHIFT, "2026-09-30T19:00:00Z").unwrap();
                conn.execute_batch("UPDATE order_payments SET status='duplicate_review'")
                    .unwrap();
                refresh_drawer_after_receipt(&conn, GIFT_SHIFT, "2026-09-30T19:01:00Z").unwrap();
            }
            let totals: (i64, i64, i64, i64) = conn
                .query_row(
                    "SELECT total_orders_count,total_sales_amount_cents,
            total_card_sales_cents,closing_cash_amount_cents FROM staff_shifts WHERE id=?1",
                    [GIFT_SHIFT],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert_eq!(totals, (0, 0, 0, 7450));
            let rows = conn
                .prepare("SELECT data FROM parity_sync_queue WHERE record_id=?1 ORDER BY rowid")
                .unwrap()
                .query_map([GIFT_SHIFT], |r| r.get::<_, String>(0))
                .unwrap()
                .map(|row| serde_json::from_str::<Value>(&row.unwrap()).unwrap())
                .collect::<Vec<_>>();
            rows
        };
        let late = run("cash", false);
        assert_eq!(late.len(), 3);
        assert_eq!(late[1]["expected_cash_cents"], 7990);
        assert_eq!(late[2]["expected_cash_cents"], 7300);
        assert_eq!(run("cash", true), late);
        assert_eq!(run("card", true), late[..1]);
    }

    #[test]
    fn gift_bound_closed_shift_staff_payment_corrections_roll_back() {
        for closing_state in ["pending", "confirmed"] {
            let db = test_db();
            let conn = db.conn.lock().unwrap();
            ensure_staff_payments_table(&conn).unwrap();
            seed_gift_closed_shift(&conn, closing_state);
            let before = gift_closed_shift_fingerprint(&conn);
            drop(conn);

            let payment = |amount: f64| {
                serde_json::json!({
                    "paymentId": GIFT_PAYMENT,
                    "cashierShiftId": GIFT_SHIFT,
                    "paidToStaffId": "staff-1",
                    "amount": amount,
                    "paymentType": "wage",
                })
            };
            for refusal in [
                record_staff_payment(&db, &payment(5.0)),
                update_staff_payment(&db, &payment(12.0)),
                delete_staff_payment(&db, &payment(20.0)),
            ] {
                let error = refusal.expect_err("a closed gift original refuses corrections");
                assert!(
                    error.starts_with(GIFT_BOUND_SHIFT_REWRITE_REFUSED),
                    "{closing_state}: {error}"
                );
            }

            let conn = db.conn.lock().unwrap();
            let written_at = "2026-09-30T19:00:00Z";
            assert!(recompute_closed_cashier_shift_financial_snapshot(
                &conn, GIFT_SHIFT, written_at
            )
            .unwrap_err()
            .starts_with(GIFT_BOUND_SHIFT_REWRITE_REFUSED));
            assert!(replace_unfinished_shift_sync_rows_with_current_snapshot(
                &conn, GIFT_SHIFT, written_at
            )
            .unwrap_err()
            .starts_with(GIFT_BOUND_SHIFT_REWRITE_REFUSED));
            assert_eq!(
                gift_closed_shift_fingerprint(&conn),
                before,
                "{closing_state}: payment, mirrors, journal and queues stay unchanged"
            );
        }
    }

    #[test]
    fn test_update_staff_payment_recomputes_closed_shift_expected_and_variance() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let created_at = "2026-03-26T10:00:00Z";

        ensure_staff_payments_table(&conn).unwrap();
        // W4e Step 0: dual-populate every monetary column (100/80/80/0/20 → 10000/8000/8000/0/2000).
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, role_type, branch_id, terminal_id, check_in_time, check_out_time,
                opening_cash_amount, opening_cash_amount_cents,
                closing_cash_amount, closing_cash_amount_cents,
                expected_cash_amount, expected_cash_amount_cents,
                cash_variance, cash_variance_cents,
                status, calculation_version, sync_status, created_at, updated_at
            ) VALUES (
                'cashier-staff-closed-update', 'cashier-1', 'cashier', 'branch-1', 'term-1', ?1, ?1,
                100.0, 10000, 80.0, 8000, 80.0, 8000, 0.0, 0, 'closed', 2, 'synced', ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cash_drawer_sessions (
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents,
                closing_amount, closing_amount_cents,
                expected_amount, expected_amount_cents,
                variance_amount, variance_amount_cents,
                total_staff_payments, total_staff_payments_cents,
                opened_at, closed_at, reconciled, created_at, updated_at
            ) VALUES (
                'drawer-staff-closed-update', 'cashier-staff-closed-update', 'cashier-1', 'branch-1', 'term-1',
                100.0, 10000, 80.0, 8000, 80.0, 8000, 0.0, 0, 20.0, 2000, ?1, ?1, 1, ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO staff_payments (
                id, cashier_shift_id, paid_to_staff_id, amount, payment_type, notes, created_at, updated_at
            ) VALUES (
                'payment-closed-update-target', 'cashier-staff-closed-update', 'staff-1', 20.0, 'wage', NULL, ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status
            ) VALUES (
                'shift', 'cashier-staff-closed-update', 'update', '{}', 'shift:closed-update:stale', 'pending'
            )",
            []
        )
        .unwrap();
        drop(conn);

        update_staff_payment(
            &db,
            &serde_json::json!({
                "paymentId": "payment-closed-update-target",
                "cashierShiftId": "cashier-staff-closed-update",
                "paidToStaffId": "staff-1",
                "amount": 12.0,
                "paymentType": "wage",
            }),
        )
        .expect("closed shift staff payment update should succeed");

        let conn = db.conn.lock().unwrap();
        let (shift_expected, shift_variance, drawer_expected, drawer_variance, drawer_total): (
            f64,
            f64,
            f64,
            f64,
            f64,
        ) = conn
            .query_row(
                "SELECT ss.expected_cash_amount, ss.cash_variance,
                        cds.expected_amount, cds.variance_amount, cds.total_staff_payments
                 FROM staff_shifts ss
                 JOIN cash_drawer_sessions cds ON cds.staff_shift_id = ss.id
                 WHERE ss.id = 'cashier-staff-closed-update'",
                [],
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
            .unwrap();
        // Wave 5 Session 6: shift correction writes to parity_sync_queue.
        // The staff_payment mutation also writes to parity but with a
        // different record_id (payment UUID), so this query — scoped to
        // record_id = shift id — sees only the shift-correction row.
        let queue_rows: Vec<(String, String, String)> = conn
            .prepare(
                "SELECT table_name, operation, status
                 FROM parity_sync_queue
                 WHERE record_id = 'cashier-staff-closed-update'
                 ORDER BY created_at ASC",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<Vec<(String, String, String)>, _>>()
            .unwrap();

        assert!((shift_expected - 88.0).abs() < f64::EPSILON);
        assert!((shift_variance - (-8.0)).abs() < f64::EPSILON);
        assert!((drawer_expected - 88.0).abs() < f64::EPSILON);
        assert!((drawer_variance - (-8.0)).abs() < f64::EPSILON);
        assert!((drawer_total - 12.0).abs() < f64::EPSILON);
        assert_eq!(
            queue_rows,
            vec![(
                "staff_shifts".to_string(),
                "UPDATE".to_string(),
                "pending".to_string()
            )],
            "closed shift corrections should replace unfinished shift sync rows with one fresh snapshot"
        );
    }

    #[test]
    fn test_delete_staff_payment_recomputes_closed_shift_expected_and_variance() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let created_at = "2026-03-26T10:00:00Z";

        ensure_staff_payments_table(&conn).unwrap();
        // W4e Step 0: dual-populate (100/80/80/0/20 → 10000/8000/8000/0/2000).
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, role_type, branch_id, terminal_id, check_in_time, check_out_time,
                opening_cash_amount, opening_cash_amount_cents,
                closing_cash_amount, closing_cash_amount_cents,
                expected_cash_amount, expected_cash_amount_cents,
                cash_variance, cash_variance_cents,
                status, calculation_version, sync_status, created_at, updated_at
            ) VALUES (
                'cashier-staff-closed-delete', 'cashier-1', 'cashier', 'branch-1', 'term-1', ?1, ?1,
                100.0, 10000, 80.0, 8000, 80.0, 8000, 0.0, 0, 'closed', 2, 'synced', ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cash_drawer_sessions (
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents,
                closing_amount, closing_amount_cents,
                expected_amount, expected_amount_cents,
                variance_amount, variance_amount_cents,
                total_staff_payments, total_staff_payments_cents,
                opened_at, closed_at, reconciled, created_at, updated_at
            ) VALUES (
                'drawer-staff-closed-delete', 'cashier-staff-closed-delete', 'cashier-1', 'branch-1', 'term-1',
                100.0, 10000, 80.0, 8000, 80.0, 8000, 0.0, 0, 20.0, 2000, ?1, ?1, 1, ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO staff_payments (
                id, cashier_shift_id, paid_to_staff_id, amount, payment_type, notes, created_at, updated_at
            ) VALUES (
                'payment-closed-delete-target', 'cashier-staff-closed-delete', 'staff-1', 8.0, 'tip', NULL, ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO staff_payments (
                id, cashier_shift_id, paid_to_staff_id, amount, payment_type, notes, created_at, updated_at
            ) VALUES (
                'payment-closed-delete-other', 'cashier-staff-closed-delete', 'staff-2', 12.0, 'wage', NULL, ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key, status
            ) VALUES (
                'shift', 'cashier-staff-closed-delete', 'update', '{}', 'shift:closed-delete:stale', 'pending'
            )",
            []
        )
        .unwrap();
        drop(conn);

        delete_staff_payment(
            &db,
            &serde_json::json!({
                "paymentId": "payment-closed-delete-target",
                "cashierShiftId": "cashier-staff-closed-delete",
            }),
        )
        .expect("closed shift staff payment delete should succeed");

        let conn = db.conn.lock().unwrap();
        let deleted_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM staff_payments WHERE id = 'payment-closed-delete-target'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let (shift_expected, shift_variance, drawer_expected, drawer_variance, drawer_total): (
            f64,
            f64,
            f64,
            f64,
            f64,
        ) = conn
            .query_row(
                "SELECT ss.expected_cash_amount, ss.cash_variance,
                        cds.expected_amount, cds.variance_amount, cds.total_staff_payments
                 FROM staff_shifts ss
                 JOIN cash_drawer_sessions cds ON cds.staff_shift_id = ss.id
                 WHERE ss.id = 'cashier-staff-closed-delete'",
                [],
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
            .unwrap();
        // Wave 5 Session 6: shift correction writes to parity_sync_queue.
        let queue_rows: Vec<(String, String, String)> = conn
            .prepare(
                "SELECT table_name, operation, status
                 FROM parity_sync_queue
                 WHERE record_id = 'cashier-staff-closed-delete'
                 ORDER BY created_at ASC",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<Vec<(String, String, String)>, _>>()
            .unwrap();

        assert_eq!(deleted_count, 0);
        assert!((shift_expected - 88.0).abs() < f64::EPSILON);
        assert!((shift_variance - (-8.0)).abs() < f64::EPSILON);
        assert!((drawer_expected - 88.0).abs() < f64::EPSILON);
        assert!((drawer_variance - (-8.0)).abs() < f64::EPSILON);
        assert!((drawer_total - 12.0).abs() < f64::EPSILON);
        assert_eq!(
            queue_rows,
            vec![(
                "staff_shifts".to_string(),
                "UPDATE".to_string(),
                "pending".to_string()
            )],
            "closed shift corrections should replace unfinished shift sync rows with one fresh snapshot"
        );
    }

    #[test]
    fn drawer_revision_survives_queue_removal_and_clock_rollback() {
        let db = crate::tests::harness::TestDb::open();
        let c = db.state.conn.lock().unwrap();
        let end = "2026-10-20T15:00:00Z";
        let first = drawer_revision(&c, "one", "2026-10-20T16:10:00.000000Z", end).unwrap();
        let next = drawer_revision(&c, "one", "2026-10-20T15:15:00.000000Z", end).unwrap();
        assert!(
            chrono::DateTime::parse_from_rfc3339(&next).unwrap()
                > chrono::DateTime::parse_from_rfc3339(&first).unwrap(),
            "{next} after {first}"
        );
    }

    #[test]
    fn test_get_shift_sync_state_returns_pending_queue_metadata_for_open_shift() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "branch-1", "EUR");
        let result = open_shift(
            &db,
            &serde_json::json!({
                "staffId": "cashier-sync-state",
                "staffName": "Cashier Sync State",
                "branchId": "branch-1",
                "terminalId": "term-1",
                "roleType": "cashier",
                "openingCash": 125.0,
            }),
        )
        .expect("shift should open");

        let shift_id = result["shiftId"]
            .as_str()
            .expect("shift id should be present")
            .to_string();
        let sync_state =
            get_shift_sync_state(&db, &shift_id).expect("shift sync state should resolve");

        assert_eq!(sync_state["shiftId"], shift_id);
        assert_eq!(sync_state["shiftSyncStatus"], "pending");
        assert_eq!(sync_state["queueStatus"], "pending");
        assert_eq!(sync_state["retryCount"], 0);
        assert!(sync_state["queueCreatedAt"].as_str().is_some());
        assert!(sync_state["queueUpdatedAt"].as_str().is_some());
    }

    #[test]
    fn test_get_shift_sync_state_returns_failed_queue_metadata() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let created_at = "2026-03-26T10:00:00Z";
        let failed_at = "2026-03-26T10:05:00Z";
        let next_retry_at = "2026-03-26T10:10:00Z";

        // W4e Step 0: dual-populate (100.0 → 10000).
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, role_type, branch_id, terminal_id, check_in_time,
                opening_cash_amount, opening_cash_amount_cents,
                status, calculation_version, sync_status, created_at, updated_at
            ) VALUES (
                'shift-sync-failed', 'cashier-1', 'cashier', 'branch-1', 'term-1', ?1,
                100.0, 10000, 'active', 2, 'failed', ?1, ?2
            )",
            params![created_at, failed_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, last_error, next_retry_at, created_at, updated_at
            ) VALUES (
                'shift', 'shift-sync-failed', 'insert', '{}', 'shift-sync-failed:open',
                'pending', 1, NULL, NULL, ?1, ?1
            )",
            params![created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_queue (
                entity_type, entity_id, operation, payload, idempotency_key,
                status, retry_count, last_error, next_retry_at, created_at, updated_at
            ) VALUES (
                'shift', 'shift-sync-failed', 'insert', '{}', 'shift-sync-failed:retry',
                'failed', 3, 'Validation failed: branch access denied', ?2, ?1, ?3
            )",
            params![created_at, next_retry_at, failed_at],
        )
        .unwrap();
        drop(conn);

        let sync_state = get_shift_sync_state(&db, "shift-sync-failed")
            .expect("shift sync state should resolve");

        assert_eq!(sync_state["shiftId"], "shift-sync-failed");
        assert_eq!(sync_state["shiftSyncStatus"], "failed");
        assert_eq!(sync_state["queueStatus"], "failed");
        assert_eq!(
            sync_state["lastError"],
            "Validation failed: branch access denied"
        );
        assert_eq!(sync_state["retryCount"], 3);
        assert_eq!(sync_state["nextRetryAt"], next_retry_at);
        assert_eq!(sync_state["queueCreatedAt"], created_at);
        assert_eq!(sync_state["queueUpdatedAt"], failed_at);
    }

    // =======================================================================
    // Wave 0 regression test for Critical C2 (cross-terminal shift open race).
    //
    // On HEAD, `open_shift` (shifts.rs ~line 186) runs the "does this staff
    // member already have an active shift?" SELECT *outside* the enclosing
    // `BEGIN IMMEDIATE` transaction that starts at line 205. Two terminals
    // opening a shift for the same staff member simultaneously can both pass
    // the pre-check, then both INSERT successfully — leaving TWO active
    // shifts where the invariant says there must be AT MOST ONE.
    //
    // This test replicates the buggy pattern directly with raw SQL against
    // a shared on-disk SQLite file (WAL mode permits concurrent writers).
    // Two threads race through a SELECT, sleep briefly, then INSERT.
    //
    // Wave 2a's C2 fix will either (a) move the SELECT inside `BEGIN
    // IMMEDIATE`, or (b) add a partial unique index via `migrate_v46`:
    //   CREATE UNIQUE INDEX idx_one_active_shift_per_staff
    //       ON staff_shifts(staff_id) WHERE status='active';
    // After either fix, this raw-SQL replica will still show the bug —
    // so at Wave 2a the test will be rewired to call the actual
    // `open_shift` entry-point so it picks up the fix.
    // =======================================================================

    #[test]
    fn concurrent_shift_open_rejects_second_starter() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        let db_path =
            std::env::temp_dir().join(format!("pos-shift-race-{}.db", uuid::Uuid::new_v4()));

        // Setup: fresh file-backed DB with migrations + WAL + foreign keys.
        {
            let conn = Connection::open(&db_path).expect("open db for setup");
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA foreign_keys = ON;
                 PRAGMA busy_timeout = 5000;
                 PRAGMA synchronous = NORMAL;",
            )
            .expect("pragma setup");
            db::run_migrations_for_test(&conn);
        }

        /// Mirrors the buggy pattern in shifts.rs::open_shift — pre-check
        /// SELECT runs outside the IMMEDIATE tx. Returns Ok(shift_id) on
        /// INSERT success, Err(msg) if pre-check or INSERT rejects.
        fn attempt_open_mirroring_bug(
            path: &std::path::Path,
            staff_id: &str,
        ) -> Result<String, String> {
            let conn = Connection::open(path).map_err(|e| format!("open: {e}"))?;
            conn.execute_batch("PRAGMA busy_timeout = 5000;")
                .map_err(|e| format!("pragma: {e}"))?;

            // Pre-check OUTSIDE transaction (mirrors the bug).
            let existing: Option<String> = conn
                .query_row(
                    "SELECT id FROM staff_shifts WHERE staff_id = ?1 AND status = 'active'",
                    params![staff_id],
                    |row| row.get(0),
                )
                .ok();
            if let Some(existing_id) = existing {
                return Err(format!("already active: {existing_id}"));
            }

            // Small window where the other thread's INSERT can slip in
            // after OUR pre-check but before OUR INSERT.
            thread::sleep(std::time::Duration::from_millis(15));

            conn.execute_batch("BEGIN IMMEDIATE")
                .map_err(|e| format!("begin: {e}"))?;
            let shift_id = uuid::Uuid::new_v4().to_string();
            let now = Utc::now().to_rfc3339();
            // W4e Step 0: dual-populate (0.0 → 0).
            let ins = conn.execute(
                "INSERT INTO staff_shifts (id, staff_id, role_type, branch_id, terminal_id,
                    check_in_time, opening_cash_amount, opening_cash_amount_cents,
                    status, calculation_version, sync_status,
                    created_at, updated_at)
                 VALUES (?1, ?2, 'cashier', 'branch-race', ?3, ?4, 0.0, 0, 'active', 2, 'pending', ?4, ?4)",
                params![shift_id, staff_id, format!("term-{shift_id}"), now],
            );
            match ins {
                Ok(_) => {
                    conn.execute_batch("COMMIT")
                        .map_err(|e| format!("commit: {e}"))?;
                    Ok(shift_id)
                }
                Err(e) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(format!("insert rejected: {e}"))
                }
            }
        }

        let staff_id = "staff-race-test";
        let barrier = Arc::new(Barrier::new(2));

        let (path_a, path_b) = (db_path.clone(), db_path.clone());
        let (bar_a, bar_b) = (Arc::clone(&barrier), Arc::clone(&barrier));

        let ta = thread::spawn(move || {
            bar_a.wait();
            attempt_open_mirroring_bug(&path_a, staff_id)
        });
        let tb = thread::spawn(move || {
            bar_b.wait();
            attempt_open_mirroring_bug(&path_b, staff_id)
        });

        let ra = ta.join().expect("t1 join");
        let rb = tb.join().expect("t2 join");

        // Count successful INSERTs before cleanup.
        let ok_count = [&ra, &rb].iter().filter(|r| r.is_ok()).count();

        // Also: query the DB for total active shifts.
        let active_count: i64 = {
            let conn = Connection::open(&db_path).expect("open for verify");
            conn.query_row(
                "SELECT COUNT(*) FROM staff_shifts WHERE staff_id = ?1 AND status = 'active'",
                params![staff_id],
                |row| row.get(0),
            )
            .expect("count active shifts")
        };

        // Best-effort cleanup (ignore failures on WAL sidecar files).
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
        let _ = std::fs::remove_file(db_path.with_extension("db-shm"));

        assert_eq!(
            ok_count, 1,
            "Expected exactly one concurrent shift-open to succeed, got {ok_count}. \
             Results: ra={ra:?} rb={rb:?}. Wave 2a C2 must close this race."
        );
        assert_eq!(
            active_count, 1,
            "Expected exactly one active shift in DB after the race, found {active_count}. \
             Cross-terminal exclusivity invariant violated (Wave 2a C2)."
        );
    }

    // ------------------------------------------------------------------
    // Wave 1 C15: keyring is authoritative for tenant identity
    // ------------------------------------------------------------------

    #[test]
    fn open_shift_accepts_renderer_identity_matching_keyring() {
        let _fake = crate::tests::fake_keyring::install_seeded([
            ("branch_id", "branch-seeded"),
            ("terminal_id", "terminal-seeded"),
        ]);
        let db = test_db();
        seed_operating_currency_for_test(&db, "branch-seeded", "EUR");

        let payload = serde_json::json!({
            "staffId": "staff-match",
            "branchId": "branch-seeded",
            "terminalId": "terminal-seeded",
            "roleType": "cashier",
            "openingCash": 100.0,
        });
        let result = open_shift(&db, &payload);
        assert!(
            result.is_ok(),
            "matching renderer identity must succeed: {result:?}"
        );
    }

    #[test]
    fn open_shift_rejects_renderer_branch_id_disagreeing_with_keyring() {
        let _fake = crate::tests::fake_keyring::install_seeded([
            ("branch_id", "branch-real"),
            ("terminal_id", "terminal-real"),
        ]);
        let db = test_db();

        let payload = serde_json::json!({
            "staffId": "staff-evil-branch",
            "branchId": "branch-evil",
            "terminalId": "terminal-real",
            "roleType": "cashier",
            "openingCash": 100.0,
        });
        let err = open_shift(&db, &payload).expect_err("tenant mismatch must reject");
        assert!(
            err.contains("Tenant mismatch") && err.contains("branchId"),
            "error message must flag the mismatched field; got: {err}"
        );

        // Nothing should have landed in staff_shifts.
        let conn = db.conn.lock().unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM staff_shifts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0, "rejected shift must not be persisted");
    }

    #[test]
    fn open_shift_rejects_renderer_terminal_id_disagreeing_with_keyring() {
        let _fake = crate::tests::fake_keyring::install_seeded([
            ("branch_id", "branch-real"),
            ("terminal_id", "terminal-real"),
        ]);
        let db = test_db();

        let payload = serde_json::json!({
            "staffId": "staff-evil-terminal",
            "branchId": "branch-real",
            "terminalId": "terminal-evil",
            "roleType": "cashier",
            "openingCash": 100.0,
        });
        let err = open_shift(&db, &payload).expect_err("tenant mismatch must reject");
        assert!(
            err.contains("Tenant mismatch") && err.contains("terminalId"),
            "error message must flag the mismatched field; got: {err}"
        );
    }

    #[test]
    fn open_shift_uses_keyring_when_renderer_omits_identity() {
        let _fake = crate::tests::fake_keyring::install_seeded([
            ("branch_id", "branch-from-keyring"),
            ("terminal_id", "terminal-from-keyring"),
        ]);
        let db = test_db();
        seed_operating_currency_for_test(&db, "branch-from-keyring", "EUR");

        // Renderer sends only staffId — everything else must fill from keyring.
        let payload = serde_json::json!({
            "staffId": "staff-keyring-only",
            "roleType": "cashier",
            "openingCash": 100.0,
        });
        let result = open_shift(&db, &payload).expect("shift should open using keyring");
        let shift_id = result["shiftId"]
            .as_str()
            .expect("response carries shiftId")
            .to_string();

        let conn = db.conn.lock().unwrap();
        let (branch, terminal): (String, String) = conn
            .query_row(
                "SELECT branch_id, terminal_id FROM staff_shifts WHERE id = ?1",
                params![shift_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(branch, "branch-from-keyring");
        assert_eq!(terminal, "terminal-from-keyring");
    }

    #[test]
    fn open_shift_falls_back_to_renderer_when_keyring_empty() {
        // Unprovisioned terminal: no keyring entries. Renderer value is used;
        // this preserves onboarding / legacy behaviour. Admin-API key gate
        // already prevents unprovisioned terminals from hitting real tenants.
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        seed_operating_currency_for_test(&db, "branch-renderer", "EUR");

        let payload = serde_json::json!({
            "staffId": "staff-onboarding",
            "branchId": "branch-renderer",
            "terminalId": "terminal-renderer",
            "roleType": "cashier",
            "openingCash": 100.0,
        });
        let result = open_shift(&db, &payload).expect("onboarding shift should open");
        let shift_id = result["shiftId"].as_str().unwrap().to_string();

        let conn = db.conn.lock().unwrap();
        let (branch, terminal): (String, String) = conn
            .query_row(
                "SELECT branch_id, terminal_id FROM staff_shifts WHERE id = ?1",
                params![shift_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(branch, "branch-renderer");
        assert_eq!(terminal, "terminal-renderer");
    }

    /// A card set aside on shift B (the order was already paid on shift A)
    /// is money nowhere: shift B's close totals neither count the order nor
    /// its money (fix review 30/09/2026).
    #[test]
    fn a_set_aside_payment_never_adds_the_order_to_the_shift_that_took_it() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                status, order_type, payment_status, staff_shift_id, sync_status,
                created_at, updated_at)
             VALUES ('ord-sa', 'A-0042', '[]', 13.0, 1300, 'completed', 'takeaway', 'paid',
                     'shift-a', 'synced', '2026-09-30T10:00:00Z', '2026-09-30T10:00:00Z')",
            [],
        )
        .unwrap();
        for (id, shift, created_at) in [
            ("pay-card", "shift-a", "2026-09-30T10:01:00Z"),
            ("pay-dup", "shift-b", "2026-09-30T10:05:00Z"),
        ] {
            conn.execute(
                "INSERT INTO order_payments (id, order_id, method, amount, amount_cents,
                    status, staff_shift_id, sync_status, created_at, updated_at)
                 VALUES (?1, 'ord-sa', 'card', 13.0, 1300, 'completed', ?2, 'synced', ?3, ?3)",
                params![id, shift, created_at],
            )
            .unwrap();
        }
        crate::payment_review::set_aside_already_paid_payment(
            &conn,
            "pay-dup",
            Some("srv-card"),
            "2026-09-30T10:06:00Z",
        )
        .unwrap();

        assert_eq!(
            compute_shift_payment_totals(&conn, "shift-b", "cashier").unwrap(),
            (0, 0.0, 0.0, 0.0),
            "shift B took money that is set aside, not a sale"
        );
        assert_eq!(
            compute_shift_payment_totals(&conn, "shift-a", "cashier").unwrap(),
            (1, 0.0, 13.0, 13.0)
        );
    }
}
