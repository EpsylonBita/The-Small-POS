//! Z-Report (end-of-day) generation for The Small POS.
//!
//! Produces a financial snapshot covering all closed shifts since the last
//! committed Z-Report.  Persists the snapshot locally in the `z_reports`
//! table and enqueues it for sync to the admin dashboard via
//! `/api/pos/z-report/submit`.
//!
//! Period-based filtering: all aggregate queries use `last_z_report_timestamp`
//! from `local_settings` (category='system') so that successive Z-Reports
//! never double-count orders or payments.

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::db::{self, DbState};
use crate::money::Cents;
use crate::{business_day, order_ownership, payment_integrity, storage, sync_queue};

// ---------------------------------------------------------------------------
// Period filtering (Gap 9)
// ---------------------------------------------------------------------------

/// Get the timestamp of the last committed Z-Report from local_settings.
/// Returns epoch "1970-01-01T00:00:00Z" if no Z-Report has ever been committed.
fn get_period_start(conn: &Connection) -> String {
    db::get_setting(conn, "system", "last_z_report_timestamp")
        .unwrap_or_else(|| business_day::EPOCH_RFC3339.to_string())
}

const PENDING_Z_REPORT_CONTEXT_KEY: &str = business_day::PENDING_Z_REPORT_CONTEXT_KEY;

/// `report_json` field carrying the POS day start the report date comes from
/// (founder rule R5, 13/10/2026). The admin derives its own date from
/// `periodStart` (the last Z); this field lets it date the day the same way.
const BUSINESS_DAY_START_REPORT_KEY: &str = "businessDayStartAt";
/// The stored Z's phone staff section (founder rule 13/10/2026): the phone
/// shifts of the unit that closed inside the window, from the server
/// (`unit_shift_readiness::phone_shifts_for_z_window`).
pub(crate) const PHONE_SHIFTS_REPORT_KEY: &str = "phoneShifts";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct RepairReportingProjection {
    pub source: String,
    pub staff_shift_id: String,
    pub projection_version: i64,
    pub projected_at: String,
    pub overall_tender: f64,
    pub overall_cash: f64,
    pub overall_card: f64,
    pub overall_orders_count: i64,
    pub repair_tender: f64,
    pub repair_cash: f64,
    pub repair_card: f64,
    pub repair_orders_count: i64,
}

/// Cache a server-authored projection over the canonical payment and
/// adjustment ledgers. This is a read mirror, never a local money ledger.
pub fn apply_repair_reporting_projection(
    db: &DbState,
    projection: &RepairReportingProjection,
) -> Result<Value, String> {
    if projection.source != "repair_canonical_tender_projection_v1"
        || Uuid::parse_str(&projection.staff_shift_id).is_err()
        || projection.projection_version <= 0
        || DateTime::parse_from_rfc3339(&projection.projected_at).is_err()
        || projection.overall_orders_count < 0
        || projection.repair_orders_count < 0
        || ![
            projection.overall_tender,
            projection.overall_cash,
            projection.overall_card,
            projection.repair_tender,
            projection.repair_cash,
            projection.repair_card,
        ]
        .iter()
        .all(|value| value.is_finite())
    {
        return Err("REPAIR_REPORTING_EVIDENCE_INVALID".to_string());
    }

    let conn = db.conn.lock().map_err(|error| error.to_string())?;
    let current = conn
        .query_row(
            "SELECT COALESCE(repair_projection_version, 0),
                    repair_projection_synced_at,
                    COALESCE(total_sales_amount, 0),
                    COALESCE(total_cash_sales, 0),
                    COALESCE(total_card_sales, 0),
                    COALESCE(total_orders_count, 0),
                    COALESCE(repair_tender_sales, 0),
                    COALESCE(repair_cash_sales, 0),
                    COALESCE(repair_card_sales, 0),
                    COALESCE(repair_orders_count, 0)
               FROM staff_shifts WHERE id = ?1",
            params![projection.staff_shift_id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, f64>(2)?,
                    row.get::<_, f64>(3)?,
                    row.get::<_, f64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, f64>(6)?,
                    row.get::<_, f64>(7)?,
                    row.get::<_, f64>(8)?,
                    row.get::<_, i64>(9)?,
                ))
            },
        )
        .optional()
        .map_err(|error| format!("read repair reporting projection: {error}"))?
        .ok_or_else(|| "REPAIR_REPORTING_SHIFT_NOT_FOUND".to_string())?;

    if current.0 > projection.projection_version {
        return Ok(serde_json::json!({ "applied": false, "stale": true }));
    }
    if current.0 == projection.projection_version {
        let same = current.1.as_deref() == Some(projection.projected_at.as_str())
            && (current.2 - projection.overall_tender).abs() <= 0.000001
            && (current.3 - projection.overall_cash).abs() <= 0.000001
            && (current.4 - projection.overall_card).abs() <= 0.000001
            && current.5 == projection.overall_orders_count
            && (current.6 - projection.repair_tender).abs() <= 0.000001
            && (current.7 - projection.repair_cash).abs() <= 0.000001
            && (current.8 - projection.repair_card).abs() <= 0.000001
            && current.9 == projection.repair_orders_count;
        if !same {
            return Err("REPAIR_REPORTING_EVIDENCE_COLLISION".to_string());
        }
        return Ok(serde_json::json!({ "applied": false, "wasReplay": true }));
    }

    conn.execute(
        "UPDATE staff_shifts
            SET total_sales_amount=?2, total_cash_sales=?3, total_card_sales=?4,
                total_orders_count=?5, repair_tender_sales=?6,
                repair_cash_sales=?7, repair_card_sales=?8,
                repair_orders_count=?9, repair_projection_version=?10,
                repair_projection_synced_at=?11, updated_at=?11
          WHERE id=?1 AND COALESCE(repair_projection_version, 0) < ?10",
        params![
            projection.staff_shift_id,
            projection.overall_tender,
            projection.overall_cash,
            projection.overall_card,
            projection.overall_orders_count,
            projection.repair_tender,
            projection.repair_cash,
            projection.repair_card,
            projection.repair_orders_count,
            projection.projection_version,
            projection.projected_at,
        ],
    )
    .map_err(|error| format!("apply repair reporting projection: {error}"))?;
    Ok(serde_json::json!({ "applied": true, "wasReplay": false }))
}

/// Mark the affected active shift as requiring a fresh server-authored
/// projection after the remote money transaction committed but its evidence
/// could not be cached locally. No monetary value is reconstructed here.
pub fn invalidate_repair_reporting_projection(
    db: &DbState,
    staff_shift_id: Option<&str>,
) -> Result<bool, String> {
    let conn = db
        .conn
        .lock()
        .map_err(|_| "repair reporting database unavailable".to_string())?;
    let updated = if let Some(shift_id) = staff_shift_id {
        if shift_id.trim().is_empty() || shift_id.len() > 128 {
            return Err("REPAIR_REPORTING_SHIFT_INVALID".to_string());
        }
        conn.execute(
            "UPDATE staff_shifts
                SET repair_projection_version = MAX(
                      COALESCE(repair_projection_version, 0), 1
                    ),
                    repair_projection_synced_at = NULL,
                    updated_at = datetime('now')
              WHERE id = ?1",
            [shift_id],
        )
    } else {
        conn.execute(
            "UPDATE staff_shifts
                SET repair_projection_version = MAX(
                      COALESCE(repair_projection_version, 0), 1
                    ),
                    repair_projection_synced_at = NULL,
                    updated_at = datetime('now')
              WHERE status IN ('active', 'open')",
            [],
        )
    }
    .map_err(|error| format!("invalidate repair reporting projection: {error}"))?;
    Ok(updated > 0)
}

/// Where a shift's repair VAT is kept (#180): one `local_settings` row per
/// shift, `{ "version", "byRate" }`, written only next to the tender
/// projection of the same version. No schema change: the Z reads it per shift.
pub(crate) const REPAIR_VAT_SETTING_CATEGORY: &str = "repair_vat_projection";
const REPAIR_VAT_MAX_MINOR: i64 = 999_999_999_999;

/// The server's repair VAT of one shift (`reporting_vat_projection`), read
/// leniently: a field the server adds later must never fail a payment.
#[derive(Clone, Debug, Deserialize)]
pub struct RepairVatProjection {
    pub source: String,
    pub staff_shift_id: String,
    pub projection_version: i64,
    pub by_rate: Vec<RepairVatRate>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RepairVatRate {
    pub vat_category_code: String,
    pub vat_rate_percent: Option<f64>,
    pub gross_minor: i64,
    pub vat_minor: i64,
}

/// A well-formed repair VAT projection for exactly this shift and version.
pub(crate) fn parse_repair_vat_projection(
    raw: &Value,
    staff_shift_id: &str,
    projection_version: i64,
) -> Option<RepairVatProjection> {
    let projection: RepairVatProjection = serde_json::from_value(raw.clone()).ok()?;
    let valid = projection.source == "repair_vat_by_rate_v1"
        && Uuid::parse_str(&projection.staff_shift_id).is_ok()
        && projection.staff_shift_id == staff_shift_id
        && projection.projection_version > 0
        && projection.projection_version == projection_version
        && projection.by_rate.len() <= 50
        && projection.by_rate.iter().all(|rate| {
            let code = rate.vat_category_code.trim();
            !code.is_empty()
                && code.len() <= 64
                && rate.vat_rate_percent.map_or(true, |value| {
                    value.is_finite() && (0.0..=100.0).contains(&value)
                })
                && rate.gross_minor.abs() <= REPAIR_VAT_MAX_MINOR
                && rate.vat_minor.abs() <= REPAIR_VAT_MAX_MINOR
        });
    valid.then_some(projection)
}

/// Apply the tender projection, then keep the shift's repair VAT of the same
/// version next to it (#180). The VAT never fails the call: the payment is
/// already committed, and a shift without VAT is only left out of the Z's VAT
/// table. `vat` null or absent (an older server, or one that could not compute
/// it exactly) stores nothing.
pub fn apply_repair_reporting_projection_with_vat(
    db: &DbState,
    projection: &RepairReportingProjection,
    vat: Option<&Value>,
) -> Result<Value, String> {
    let mut result = apply_repair_reporting_projection(db, projection)?;
    let vat_status = match vat.filter(|value| !value.is_null()) {
        None => "absent",
        Some(raw) => match parse_repair_vat_projection(
            raw,
            &projection.staff_shift_id,
            projection.projection_version,
        ) {
            None => "invalid",
            Some(parsed) => match store_repair_vat_projection(db, &parsed) {
                Ok(true) => "stored",
                Ok(false) => "skipped",
                Err(error) => {
                    warn!(error = %error, "repair VAT projection was not stored");
                    "failed"
                }
            },
        },
    };
    if let Some(object) = result.as_object_mut() {
        object.insert("vat".to_string(), Value::String(vat_status.to_string()));
    }
    Ok(result)
}

/// Store only while the shift's tender projection is at the same version.
fn store_repair_vat_projection(
    db: &DbState,
    projection: &RepairVatProjection,
) -> Result<bool, String> {
    let conn = db.conn.lock().map_err(|error| error.to_string())?;
    let current: Option<i64> = conn
        .query_row(
            "SELECT COALESCE(repair_projection_version, 0) FROM staff_shifts WHERE id = ?1",
            params![projection.staff_shift_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("read repair VAT shift: {error}"))?;
    if current != Some(projection.projection_version) {
        return Ok(false);
    }
    let by_rate: Vec<Value> = projection
        .by_rate
        .iter()
        .map(|rate| {
            serde_json::json!({
                "vatCategoryCode": rate.vat_category_code.trim(),
                "vatRatePercent": rate.vat_rate_percent,
                "grossCents": rate.gross_minor,
                "vatCents": rate.vat_minor,
            })
        })
        .collect();
    let value = serde_json::json!({
        "version": projection.projection_version,
        "byRate": by_rate,
    });
    db::set_setting(
        &conn,
        REPAIR_VAT_SETTING_CATEGORY,
        &projection.staff_shift_id,
        &value.to_string(),
    )?;
    Ok(true)
}

/// The repair VAT of the given shifts `(id, repair_projection_version,
/// repair_orders_count)`: each shift whose stored VAT is at its current
/// tender version, summed. A shift without it is left out, never counted as
/// zero. None when no shift has any.
fn load_repair_vat_sales(conn: &Connection, shifts: &[(String, i64, i64)]) -> Option<Value> {
    let mut orders = 0i64;
    let mut rows: Vec<Value> = vec![];
    let mut any = false;
    for (shift_id, version, shift_orders) in shifts {
        if *version <= 0 {
            continue;
        }
        let Some(stored) = db::get_setting(conn, REPAIR_VAT_SETTING_CATEGORY, shift_id)
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        else {
            continue;
        };
        if stored["version"].as_i64() != Some(*version) {
            continue;
        }
        let Some(by_rate) = stored["byRate"].as_array() else {
            continue;
        };
        any = true;
        orders += (*shift_orders).max(0);
        rows.extend(by_rate.iter().cloned());
    }
    any.then(|| serde_json::json!({ "orders": orders, "byRate": rows }))
}

/// The Z this terminal can close (founder rules 13/10/2026): offered as soon
/// as every shift has checked out after some activity since the last Z (R2),
/// dated by the POS day start (R5).
///
/// Until a Z submission issues it, `cutoff_at` is only the last checkout and
/// the window still ends at the Z moment (R4): readiness, the preview and
/// every gate read the live window. `frozen` is set once a submission froze
/// the window at its own moment and generated the report; from then on the
/// retry, the post-submission sync gate and the rollover all close exactly
/// `cutoff_at`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingZReportContext {
    branch_id: String,
    report_date: String,
    cutoff_at: String,
    period_start_at: String,
    /// The POS day start the report date comes from (absent on contexts
    /// stored before desktop 1.4.128).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    day_start_at: Option<String>,
    #[serde(default)]
    frozen: bool,
}

#[derive(Clone, Debug)]
struct EffectiveZReportWindow {
    report_date: String,
    period_start_at: String,
    cutoff_at: Option<String>,
    /// The POS day start (R5), reported as `businessDayStartAt`.
    day_start_at: Option<String>,
    /// A pending Z owns its business date: the date picker cannot replace it.
    pending: bool,
    /// The window of a Z already issued (generated, queued, not finalized):
    /// its cutoff is frozen and later check-ins belong to the next day.
    frozen: bool,
    lower_bound_mode: LowerBoundMode,
}

pub(crate) use payment_integrity::UnsettledPaymentBlocker;

#[derive(Default)]
struct RolloverProtection {
    shift_ids: HashSet<String>,
    shift_expense_ids: HashSet<String>,
    staff_payment_ids: HashSet<String>,
}

fn collect_rollover_protection(conn: &Connection) -> Result<RolloverProtection, String> {
    let mut protection = RolloverProtection::default();
    let mut stmt = conn
        .prepare(
            "SELECT entity_type, entity_id, COALESCE(payload, '')
             FROM sync_queue
             WHERE status != 'synced'
               AND entity_type IN ('shift', 'shift_expense', 'staff_payment', 'driver_earning', 'driver_earnings')",
        )
        .map_err(|e| format!("prepare rollover protection selector: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| format!("query rollover protection selector: {e}"))?;

    for row in rows {
        let (entity_type, entity_id, payload) =
            row.map_err(|e| format!("collect rollover protection selector: {e}"))?;

        match entity_type.as_str() {
            "shift" => {
                protection.shift_ids.insert(entity_id);
            }
            "shift_expense" => {
                protection.shift_expense_ids.insert(entity_id);
            }
            "staff_payment" => {
                protection.staff_payment_ids.insert(entity_id);
            }
            _ => {}
        }

        if let Some(dependency) =
            crate::sync::resolve_financial_parent_shift_dependency(conn, &entity_type, &payload)
        {
            protection.shift_ids.insert(dependency.parent_shift_id);
        }
    }

    // Offline week (invariant 1, founder 21/10/2026): a parity queue row of
    // any status keeps its shift, drawer, expense or staff payment, and the
    // shift an expense or staff payment hangs on. A row a manager set aside
    // keeps its status, so this covers it: it is never deleted.
    let parity_present = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table'
                            AND name = 'parity_sync_queue')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|e| format!("inspect parity queue for rollover protection: {e}"))?;
    if parity_present {
        let mut stmt = conn
            .prepare(
                "SELECT table_name, record_id FROM parity_sync_queue
                 WHERE table_name IN ('staff_shifts', 'cash_drawer_sessions',
                                      'shift_expenses', 'staff_payments')",
            )
            .map_err(|e| format!("prepare parity rollover protection: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| format!("query parity rollover protection: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("collect parity rollover protection: {e}"))?;
        for (table_name, record_id) in rows {
            let parent_shift_sql = match table_name.as_str() {
                "staff_shifts" => {
                    protection.shift_ids.insert(record_id);
                    continue;
                }
                "shift_expenses" => {
                    protection.shift_expense_ids.insert(record_id.clone());
                    "SELECT staff_shift_id FROM shift_expenses WHERE id = ?1"
                }
                "staff_payments" => {
                    protection.staff_payment_ids.insert(record_id.clone());
                    "SELECT cashier_shift_id FROM staff_payments WHERE id = ?1"
                }
                _ => "SELECT staff_shift_id FROM cash_drawer_sessions WHERE id = ?1",
            };
            // A schema without the column, or a record already gone, keeps
            // nothing more.
            if let Ok(Some(shift_id)) = conn
                .query_row(parent_shift_sql, params![record_id], |row| {
                    row.get::<_, Option<String>>(0)
                })
                .optional()
                .map(Option::flatten)
            {
                protection.shift_ids.insert(shift_id);
            }
        }
    }

    Ok(protection)
}

fn stage_rollover_protection(
    conn: &Connection,
    protection: &RolloverProtection,
) -> Result<(), String> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS temp_rollover_protected_shift_ids;
         CREATE TEMP TABLE temp_rollover_protected_shift_ids (
             id TEXT PRIMARY KEY
         );
         DROP TABLE IF EXISTS temp_rollover_protected_shift_expense_ids;
         CREATE TEMP TABLE temp_rollover_protected_shift_expense_ids (
             id TEXT PRIMARY KEY
         );
         DROP TABLE IF EXISTS temp_rollover_protected_staff_payment_ids;
         CREATE TEMP TABLE temp_rollover_protected_staff_payment_ids (
             id TEXT PRIMARY KEY
         );",
    )
    .map_err(|e| format!("prepare rollover protection temp tables: {e}"))?;

    for shift_id in &protection.shift_ids {
        conn.execute(
            "INSERT OR IGNORE INTO temp_rollover_protected_shift_ids (id) VALUES (?1)",
            params![shift_id],
        )
        .map_err(|e| format!("stage protected shift id: {e}"))?;
    }

    for expense_id in &protection.shift_expense_ids {
        conn.execute(
            "INSERT OR IGNORE INTO temp_rollover_protected_shift_expense_ids (id) VALUES (?1)",
            params![expense_id],
        )
        .map_err(|e| format!("stage protected shift expense id: {e}"))?;
    }

    for payment_id in &protection.staff_payment_ids {
        conn.execute(
            "INSERT OR IGNORE INTO temp_rollover_protected_staff_payment_ids (id) VALUES (?1)",
            params![payment_id],
        )
        .map_err(|e| format!("stage protected staff payment id: {e}"))?;
    }

    Ok(())
}

pub(crate) struct PreparedZReportSubmission {
    pub generated: Value,
    pub z_report_id: Option<String>,
    pub created_new_z_report: bool,
    pub report_date: String,
    pub rollover_timestamp: String,
    /// The frozen window's start (the last Z, or the inferred first activity):
    /// a local close records it (`z_reports.window_period_start`).
    pub period_start_at: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LowerBoundMode {
    Inclusive,
    Exclusive,
}

impl LowerBoundMode {
    fn sql_operator(self) -> &'static str {
        match self {
            Self::Inclusive => ">=",
            Self::Exclusive => ">",
        }
    }

    /// Compared as instants (`julianday`), like the rollover and the money
    /// gates: a string comparison ordered `...:00.5Z` after `...:00.9+00:00`
    /// and `2026-10-13 23:00:00` before `2026-10-13T03:45:00`.
    fn sql_predicate(self, expr: &str, parameter: &str) -> String {
        format!(
            "julianday({expr}) {} julianday({parameter})",
            self.sql_operator()
        )
    }
}

fn resolve_lower_bound_mode(conn: &Connection) -> LowerBoundMode {
    if business_day::stored_period_start(conn)
        .as_deref()
        .filter(|value| !business_day::is_epoch_timestamp(value))
        .is_some()
    {
        LowerBoundMode::Exclusive
    } else {
        // When there is no committed prior Z-report, period_start_at is inferred
        // from the earliest branch activity and must include that boundary row.
        LowerBoundMode::Inclusive
    }
}

/// The store-zone report date of a window (POS audit Π8).
fn report_date_for_business_window(
    conn: &Connection,
    period_start_at: &str,
    cutoff_at: &str,
) -> String {
    business_day::report_date_for_business_window(
        period_start_at,
        cutoff_at,
        crate::store_time::resolve_store_time_zone(conn),
    )
}

/// The start of the Z window still open locally (the last Z): the window of
/// an issued Z starts here too, never at its own cutoff.
fn resolve_period_start_at(conn: &Connection, branch_id: &str, cutoff_at: Option<&str>) -> String {
    business_day::resolve_window_period_start(conn, branch_id, cutoff_at)
}

fn sanitize_terminal_display_name(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("terminal-")
        || lower.starts_with("terminal_")
        || lower.starts_with("pos-terminal-")
        || lower.starts_with("pos_terminal_")
        || lower.starts_with("term-")
    {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn resolve_terminal_display_name(conn: &Connection, explicit: Option<&str>) -> Option<String> {
    explicit
        .and_then(sanitize_terminal_display_name)
        .or_else(|| {
            ["name", "display_name", "displayName"]
                .iter()
                .find_map(|key| db::get_setting(conn, "terminal", key))
                .and_then(|value| sanitize_terminal_display_name(&value))
        })
}

fn load_stored_pending_z_report_context(
    conn: &Connection,
    branch_id: &str,
) -> Option<PendingZReportContext> {
    let raw = db::get_setting(conn, "system", PENDING_Z_REPORT_CONTEXT_KEY)?;
    let parsed: PendingZReportContext = serde_json::from_str(&raw).ok()?;
    if parsed.branch_id == branch_id {
        Some(parsed)
    } else {
        None
    }
}

/// Any shift of this branch still checked in, of any role (founder rule R3).
/// A failed read counts as one: a Z is never offered on an unknown staff state.
fn any_active_shift(conn: &Connection, branch_id: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM staff_shifts
            WHERE status = 'active'
              AND (?1 = '' OR branch_id = ?1 OR branch_id IS NULL)
         )",
        params![branch_id],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(true)
}

/// A shift of this branch checked in after `cutoff_at`: the day went on after
/// the checkout a pending Z was computed from.
fn shift_checked_in_after(conn: &Connection, branch_id: &str, cutoff_at: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM staff_shifts
            WHERE (?1 = '' OR branch_id = ?1 OR branch_id IS NULL)
              AND julianday(check_in_time) > julianday(?2)
         )",
        params![branch_id, cutoff_at],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(true)
}

/// A local Z report already closes the window ending at `period_end`: a Z
/// prepared for it was persisted (and queued) before the day was finalized.
/// Only reports generated since the last Z can be that one. 1.4.127 deleted
/// the local report after a failed rollover but left its queued submission,
/// which still closes that window on the server once it is sent.
fn local_z_report_closes_window(conn: &Connection, branch_id: &str, period_end: &str) -> bool {
    let queued_submission = conn
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM parity_sync_queue
                WHERE table_name = 'z_reports'
                  AND julianday(CASE WHEN json_valid(data) THEN COALESCE(
                        json_extract(data, '$.report_data.period.end'),
                        json_extract(data, '$.report_data.periodEnd'),
                        json_extract(data, '$.report_data.period_end')) END) = julianday(?1)
             )",
            params![period_end],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(false);
    if queued_submission {
        return true;
    }
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM z_reports
            WHERE (?1 = '' OR branch_id = ?1 OR branch_id IS NULL)
              AND (?2 IS NULL OR julianday(generated_at) >= julianday(?2))
              AND julianday(CASE WHEN json_valid(report_json) THEN COALESCE(
                    json_extract(report_json, '$.period.end'),
                    json_extract(report_json, '$.periodEnd'),
                    json_extract(report_json, '$.period_end')) END) = julianday(?3)
         )",
        params![branch_id, business_day::last_z_anchor_utc(conn), period_end],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

/// The POS day start and the report date of a window (founder rule R5).
fn pos_day_report_date(
    conn: &Connection,
    branch_id: &str,
    period_start_at: &str,
    lower_bound_mode: LowerBoundMode,
    cutoff_at: Option<&str>,
    fallback_at: &str,
) -> (Option<String>, String) {
    let day_start_at = business_day::resolve_day_start_at(
        conn,
        branch_id,
        period_start_at,
        lower_bound_mode == LowerBoundMode::Inclusive,
        cutoff_at,
    );
    let report_date = business_day::report_date_for_pos_day(
        day_start_at.as_deref(),
        period_start_at,
        fallback_at,
        crate::store_time::resolve_store_time_zone(conn),
    );
    (day_start_at, report_date)
}

fn build_pending_z_report_context(
    conn: &Connection,
    branch_id: &str,
    cutoff_at: &str,
) -> PendingZReportContext {
    let period_start_at = resolve_period_start_at(conn, branch_id, Some(cutoff_at));
    let (day_start_at, report_date) = pos_day_report_date(
        conn,
        branch_id,
        &period_start_at,
        resolve_lower_bound_mode(conn),
        Some(cutoff_at),
        cutoff_at,
    );
    PendingZReportContext {
        branch_id: branch_id.to_string(),
        report_date,
        cutoff_at: cutoff_at.to_string(),
        period_start_at,
        day_start_at,
        frozen: false,
    }
}

/// The Z is offered as soon as every shift has checked out after activity
/// since the last Z (founder rules R2/R3, 13/10/2026), never later because
/// of a clock hour (R1). `cutoff_at` is the last checkout.
fn synthesize_pending_z_report_context(
    conn: &Connection,
    branch_id: &str,
) -> Option<PendingZReportContext> {
    if any_active_shift(conn, branch_id) {
        return None;
    }

    let latest_closed_at: Option<String> = conn
        .query_row(
            "SELECT COALESCE(check_out_time, check_in_time)
             FROM staff_shifts
             WHERE status = 'closed'
               AND (branch_id = ?1 OR branch_id IS NULL)
               AND julianday(COALESCE(check_out_time, check_in_time)) > julianday(?2)
             ORDER BY julianday(COALESCE(check_out_time, check_in_time)) DESC
             LIMIT 1",
            params![branch_id, get_period_start(conn)],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();

    latest_closed_at.map(|cutoff_at| build_pending_z_report_context(conn, branch_id, &cutoff_at))
}

/// A stored context whose Z was already issued: frozen by a submission, or
/// (contexts stored before 1.4.128) matched by a persisted local Z report.
fn pending_context_is_frozen(conn: &Connection, context: &PendingZReportContext) -> bool {
    context.frozen || local_z_report_closes_window(conn, &context.branch_id, &context.cutoff_at)
}

/// A later Z already closed the window that ends at `cutoff_at`.
fn later_z_closed_window(conn: &Connection, cutoff_at: &str) -> bool {
    business_day::stored_period_start(conn)
        .as_deref()
        .filter(|value| !business_day::is_epoch_timestamp(value))
        .map(|value| business_day::instant_at_or_after(value, cutoff_at))
        .unwrap_or(false)
}

/// POS audit K5: the single pending-Z slot holds the issued (frozen) Z of
/// another branch that no later Z has closed. Only possible when the terminal
/// moved to another branch while that Z was still pending.
fn other_branch_issued_z_context(
    conn: &Connection,
    branch_id: &str,
) -> Option<PendingZReportContext> {
    let raw = db::get_setting(conn, "system", PENDING_Z_REPORT_CONTEXT_KEY)?;
    let stored: PendingZReportContext = serde_json::from_str(&raw).ok()?;
    (stored.branch_id != branch_id
        && pending_context_is_frozen(conn, &stored)
        && !later_z_closed_window(conn, &stored.cutoff_at))
    .then_some(stored)
}

fn load_pending_z_report_context(
    conn: &Connection,
    branch_id: &str,
) -> Option<PendingZReportContext> {
    if let Some(mut stored) = load_stored_pending_z_report_context(conn, branch_id) {
        // A later Z already closed this window.
        if later_z_closed_window(conn, &stored.cutoff_at) {
            let _ = clear_pending_z_report_context(conn);
            return None;
        }

        // An issued Z keeps its window, date and cutoff until the rollover
        // finalizes it; a shift that checked in afterwards blocks the
        // finalization (R3) and belongs to the next day.
        if pending_context_is_frozen(conn, &stored) {
            let mut changed = !stored.frozen;
            stored.frozen = true;
            // Older contexts stored the epoch before any Z: the window starts
            // at the inferred earliest activity, as the issued report does.
            if business_day::is_epoch_timestamp(&stored.period_start_at) {
                stored.period_start_at =
                    resolve_period_start_at(conn, branch_id, Some(stored.cutoff_at.as_str()));
                changed = true;
            }
            if changed {
                let _ = persist_pending_z_report_context(conn, &stored);
            }
            return Some(stored);
        }

        // Not issued yet: it exists only while every shift is checked out.
        // A check-in after its cutoff reopened the day; the next checkout
        // computes the Z again (`ensure_pending_z_report_context_for_branch`).
        if any_active_shift(conn, branch_id)
            || shift_checked_in_after(conn, branch_id, &stored.cutoff_at)
        {
            let _ = clear_pending_z_report_context(conn);
            return synthesize_pending_z_report_context(conn, branch_id);
        }

        let normalized = build_pending_z_report_context(conn, branch_id, &stored.cutoff_at);
        if stored.period_start_at != normalized.period_start_at
            || stored.report_date != normalized.report_date
            || stored.day_start_at != normalized.day_start_at
        {
            stored = normalized;
            let _ = persist_pending_z_report_context(conn, &stored);
        }

        return Some(stored);
    }

    synthesize_pending_z_report_context(conn, branch_id)
}

fn persist_pending_z_report_context(
    conn: &Connection,
    context: &PendingZReportContext,
) -> Result<(), String> {
    let encoded = serde_json::to_string(context)
        .map_err(|e| format!("serialize pending z-report context: {e}"))?;
    db::set_setting(conn, "system", PENDING_Z_REPORT_CONTEXT_KEY, &encoded)
}

fn clear_pending_z_report_context(conn: &Connection) -> Result<(), String> {
    conn.execute(
        "DELETE FROM local_settings
         WHERE setting_category = 'system'
           AND setting_key = ?1",
        params![PENDING_Z_REPORT_CONTEXT_KEY],
    )
    .map_err(|e| format!("clear pending z-report context: {e}"))?;
    Ok(())
}

/// The last checkout of the branch (`shifts::close_shift`, no shift left
/// active) offers the Z at once (R2). Every later last checkout moves the
/// cutoff forward; only a Z already issued keeps its window.
pub(crate) fn ensure_pending_z_report_context_for_branch(
    conn: &Connection,
    branch_id: &str,
    cutoff_at: &str,
) -> Result<Option<Value>, String> {
    if branch_id.trim().is_empty() {
        return Ok(None);
    }

    if let Some(existing) = load_stored_pending_z_report_context(conn, branch_id) {
        if pending_context_is_frozen(conn, &existing) {
            return Ok(Some(serde_json::json!(existing)));
        }
    }

    // K5: never overwrite another branch's issued Z with this branch's offer.
    // This branch's Z is still offered, computed on demand
    // (`synthesize_pending_z_report_context`). A till moved to another branch
    // while a Z is pending is a known residual risk of the single slot; the
    // multi-slot pending-Z design (offline-week wave 2) is where it gets
    // solved.
    if let Some(other) = other_branch_issued_z_context(conn, branch_id) {
        warn!(
            branch_id = %branch_id,
            pending_branch_id = %other.branch_id,
            pending_report_date = %other.report_date,
            pending_cutoff_at = %other.cutoff_at,
            "Checkout left another branch's issued Z pending; this branch's Z offer is not stored"
        );
        return Ok(None);
    }

    let context = build_pending_z_report_context(conn, branch_id, cutoff_at);
    persist_pending_z_report_context(conn, &context)?;
    Ok(Some(serde_json::json!(context)))
}

/// The window the next Z closes. An issued Z closes its frozen window; until
/// then the window ends at the Z moment (R4), so it is live here.
fn resolve_current_z_report_window(conn: &Connection, branch_id: &str) -> EffectiveZReportWindow {
    let lower_bound_mode = resolve_lower_bound_mode(conn);

    if let Some(context) = load_pending_z_report_context(conn, branch_id) {
        return EffectiveZReportWindow {
            report_date: context.report_date,
            period_start_at: context.period_start_at,
            cutoff_at: context.frozen.then_some(context.cutoff_at),
            day_start_at: context.day_start_at,
            pending: true,
            frozen: context.frozen,
            lower_bound_mode,
        };
    }

    live_z_report_window(conn, branch_id, lower_bound_mode, &Utc::now().to_rfc3339())
}

fn live_z_report_window(
    conn: &Connection,
    branch_id: &str,
    lower_bound_mode: LowerBoundMode,
    fallback_now: &str,
) -> EffectiveZReportWindow {
    let period_start_at = resolve_period_start_at(conn, branch_id, None);
    let (day_start_at, report_date) = pos_day_report_date(
        conn,
        branch_id,
        &period_start_at,
        lower_bound_mode,
        None,
        fallback_now,
    );
    EffectiveZReportWindow {
        report_date,
        period_start_at,
        cutoff_at: None,
        day_start_at,
        pending: false,
        frozen: false,
        lower_bound_mode,
    }
}

/// The window a Z submission closes at `now` (R4): an issued Z keeps its
/// frozen cutoff, so a retry closes exactly what was generated and queued;
/// otherwise the window ends at this Z moment.
fn closing_z_report_window_at(
    conn: &Connection,
    branch_id: &str,
    now_rfc3339: &str,
) -> EffectiveZReportWindow {
    let mut window = resolve_current_z_report_window(conn, branch_id);
    if window.cutoff_at.is_none() {
        window.cutoff_at = Some(now_rfc3339.to_string());
    }
    window
}

/// The window a preview, the readiness or a gate reads. The requested `date`
/// never re-dates it (13/10/2026, Android parity): the live and the pending Z
/// are always dated by their POS day start. The date picker only selects a
/// stored historical Z to view or reprint
/// (`load_existing_local_z_report_response`).
fn resolve_effective_z_report_window(
    conn: &Connection,
    branch_id: &str,
    _payload: &Value,
) -> EffectiveZReportWindow {
    resolve_current_z_report_window(conn, branch_id)
}

fn canonicalize_report_json_report_date(report_json: &mut Value, report_date: &str) {
    if let Some(obj) = report_json.as_object_mut() {
        obj.insert("date".to_string(), Value::String(report_date.to_string()));
        obj.insert(
            "reportDate".to_string(),
            Value::String(report_date.to_string()),
        );
        obj.insert(
            "report_date".to_string(),
            Value::String(report_date.to_string()),
        );
    }
}

pub(crate) fn repair_retryable_z_report_business_dates(db: &DbState) -> Result<usize, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let store_zone = crate::store_time::resolve_store_time_zone(&conn);
    let now = Utc::now().to_rfc3339();
    let mut repaired = 0usize;

    // Wave 5 Session 6: z-report sync rows now live on parity_sync_queue.
    // The repair JOIN and subsequent UPDATE target parity columns
    // (`data` instead of `payload`, `attempts` instead of `retry_count`,
    // `error_message` instead of `last_error`, `last_attempt` instead of
    // `updated_at`). Parity uses 'processing' where legacy used 'in_progress'.
    let mut stmt = conn
        .prepare(
            "SELECT zr.id, zr.report_date, zr.report_json, sq.id, sq.status, COALESCE(sq.data, '')
             FROM z_reports zr
             JOIN parity_sync_queue sq
               ON sq.table_name = 'z_reports'
              AND sq.record_id = zr.id
             WHERE sq.status IN ('failed', 'pending', 'processing')
               AND COALESCE(zr.sync_state, '') != 'applied'
             ORDER BY zr.created_at ASC, zr.id ASC",
        )
        .map_err(|e| format!("prepare z-report business-date repair selector: {e}"))?;

    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
            ))
        })
        .map_err(|e| format!("query z-report business-date repair selector: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("collect z-report business-date repair selector: {e}"))?;

    for (
        z_report_id,
        stored_report_date,
        report_json_str,
        queue_id,
        queue_status,
        queue_payload_str,
    ) in rows
    {
        let mut report_json = serde_json::from_str::<Value>(&report_json_str)
            .unwrap_or_else(|_| serde_json::json!({}));
        let mut sync_payload_value = serde_json::from_str::<Value>(&queue_payload_str)
            .unwrap_or_else(|_| serde_json::json!({}));
        let (period_start, period_end) = extract_period_bounds_from_report_json(&report_json);
        let Some(period_start) = period_start else {
            continue;
        };
        let fallback_end = period_end.as_deref().unwrap_or(now.as_str());
        // A report generated since 1.4.128 carries its POS day start (R5) and
        // keeps that date; an older one is dated by its period start.
        let normalized_report_date = business_day::report_date_for_pos_day(
            str_field(&report_json, BUSINESS_DAY_START_REPORT_KEY).as_deref(),
            &period_start,
            fallback_end,
            store_zone,
        );

        if normalized_report_date == stored_report_date {
            continue;
        }

        canonicalize_report_json_report_date(&mut report_json, &normalized_report_date);
        if !sync_payload_value.is_object() {
            sync_payload_value = serde_json::json!({});
        }
        let terminal_id = str_field(&sync_payload_value, "terminal_id")
            .or_else(|| str_field(&sync_payload_value, "terminalId"))
            .or_else(|| storage::get_credential("terminal_id"))
            .unwrap_or_default();
        let branch_id = str_field(&sync_payload_value, "branch_id")
            .or_else(|| str_field(&sync_payload_value, "branchId"))
            .or_else(|| storage::get_credential("branch_id"))
            .unwrap_or_default();
        if let Some(sync_payload_obj) = sync_payload_value.as_object_mut() {
            sync_payload_obj.insert(
                "terminal_id".to_string(),
                Value::String(terminal_id.clone()),
            );
            sync_payload_obj.insert("branch_id".to_string(), Value::String(branch_id.clone()));
            sync_payload_obj.insert(
                "report_date".to_string(),
                Value::String(normalized_report_date.clone()),
            );
            sync_payload_obj.insert("report_data".to_string(), report_json.clone());
        }
        let sync_payload = sync_payload_value.to_string();

        conn.execute(
            "UPDATE z_reports
             SET report_date = ?2,
                 report_json = ?3,
                 sync_state = 'pending',
                 sync_retry_count = 0,
                 sync_last_error = NULL,
                 sync_next_retry_at = NULL,
                 updated_at = ?4
             WHERE id = ?1",
            params![
                z_report_id,
                normalized_report_date,
                report_json.to_string(),
                now
            ],
        )
        .map_err(|e| format!("update repaired z_report business date: {e}"))?;

        conn.execute(
            "UPDATE parity_sync_queue
             SET data = ?2,
                 status = 'pending',
                 attempts = 0,
                 error_message = NULL,
                 next_retry_at = NULL,
                 last_attempt = ?3
             WHERE id = ?1",
            params![queue_id, sync_payload, now],
        )
        .map_err(|e| format!("update repaired z-report parity queue data: {e}"))?;

        repaired += 1;
        info!(
            z_report_id = %z_report_id,
            previous_report_date = %stored_report_date,
            normalized_report_date = %normalized_report_date,
            previous_queue_status = %queue_status,
            "Repaired retryable z-report business-date mismatch"
        );
    }

    Ok(repaired)
}

fn load_unsettled_payment_blockers_for_window(
    conn: &Connection,
    branch_id: &str,
    window: &EffectiveZReportWindow,
) -> Result<Vec<UnsettledPaymentBlocker>, String> {
    let mut blockers = payment_integrity::load_branch_window_payment_blockers(
        conn,
        branch_id,
        window.period_start_at.as_str(),
        window.cutoff_at.as_deref(),
        window.lower_bound_mode == LowerBoundMode::Inclusive,
    )
    .map_err(|e| format!("load unsettled z-report payment blockers: {e}"))?;
    // Payments set aside as possible duplicates hold the day's close until a
    // manager decides (`payments_need_review`, Android 1.0.13 parity).
    blockers.extend(
        payment_integrity::load_payments_need_review_blockers(
            conn,
            branch_id,
            window.cutoff_at.as_deref(),
        )
        .map_err(|e| format!("load z-report payments needing review: {e}"))?,
    );
    // A card charged on this till whose payment could not be saved holds
    // every Z until it is saved or a manager records the money given back
    // (`payments_not_saved`, Android 1.0.13 parity).
    blockers.extend(
        payment_integrity::load_payments_not_saved_blockers(conn, branch_id)
            .map_err(|e| format!("load z-report charged payments not saved: {e}"))?,
    );
    Ok(blockers)
}

fn unsettled_payment_blocker_message(blockers: &[UnsettledPaymentBlocker]) -> Option<String> {
    payment_integrity::build_unsettled_payment_blocker_message("Cannot generate Z-report", blockers)
}

pub(crate) fn unsettled_payment_blockers(
    db: &DbState,
    payload: &Value,
) -> Result<Vec<UnsettledPaymentBlocker>, String> {
    let branch_id = str_field(payload, "branchId")
        .or_else(|| str_field(payload, "branch_id"))
        .unwrap_or_else(|| storage::get_credential("branch_id").unwrap_or_default());
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let _ = order_ownership::repair_historical_pickup_financial_attribution(
        &conn,
        branch_id.as_str(),
        &Utc::now().to_rfc3339(),
    )?;
    let window = resolve_effective_z_report_window(&conn, &branch_id, payload);
    load_unsettled_payment_blockers_for_window(&conn, &branch_id, &window)
}

/// The Z blocker for money this till recorded that has not reached the
/// server yet (sync blocker reason; the renderer localizes it).
pub(crate) const MONEY_NOT_SYNCED_REASON: &str = "money_not_synced";

/// Parity tables whose rows hold the Z: payments, refunds/voids, staff cash
/// handbacks, driver earnings, shift expenses and staff payments, and (plan
/// §3 #9, Android parity) the shifts and drawers. The server abandons a Main
/// shift whose close is still queued when the Z lands, so a queued shift row
/// of the window holds the Z like its money does.
const MONEY_PARITY_TABLES_SQL: &str = "('payments', 'order_payments', 'payment_adjustments', \
     'staff_order_cash_returns', 'driver_earnings', 'driver_earning', 'shift_expenses', \
     'staff_payments', 'staff_shifts', 'cash_drawer_sessions')";

/// A queue row (`alias.id`) a manager set aside (Ω4, founder 21/10/2026): it
/// keeps its own status and its record, and no Z gate counts it.
fn not_set_aside_predicate(conn: &Connection, alias: &str) -> Result<String, String> {
    let present = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table'
                            AND name = 'parity_sync_set_aside')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|e| format!("inspect parity_sync_set_aside: {e}"))?;
    Ok(if present {
        format!(
            "NOT EXISTS (SELECT 1 FROM parity_sync_set_aside set_aside
                         WHERE set_aside.queue_id = {alias}.id)"
        )
    } else {
        "1 = 1".to_string()
    })
}

/// Which orders the day rollover at `cutoff_param` (an SQL parameter holding
/// the Z cutoff) deletes, together with their payments, adjustments and
/// driver earnings: settled by the cutoff, as one instant comparison
/// (`julianday`, the same as the report window), never a live table tab nor
/// a repair settlement.
///
/// An order of the closed window that took money AFTER the cutoff is kept,
/// whole (founder decision 13/10/2026): staff may start the next day while an
/// issued Z still waits for its rollover, and a refund, payment or driver
/// earning recorded then is the next day's money. Deleting the order would
/// delete it with the closed day's rows.
fn rollover_order_predicate(conn: &Connection, cutoff_param: &str) -> Result<String, String> {
    let table_present = |table: &str| -> Result<bool, String> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            params![table],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|e| format!("inspect {table} for the rollover selector: {e}"))
    };
    let financial_expr = business_day::order_financial_timestamp_expr("o");
    let open_table_tab = business_day::open_unsettled_table_tab_expr("o");
    let mut later_money = Vec::new();
    if table_present("order_payments")? {
        later_money.push(format!(
            "EXISTS (SELECT 1 FROM order_payments op_later
                     WHERE op_later.order_id = o.id
                       AND julianday(op_later.created_at) > julianday({cutoff_param}))"
        ));
    }
    if table_present("payment_adjustments")? {
        let via_payment = if table_present("order_payments")? {
            "OR pa_later.payment_id IN (SELECT op_owner.id FROM order_payments op_owner
                                        WHERE op_owner.order_id = o.id)"
        } else {
            ""
        };
        later_money.push(format!(
            "EXISTS (SELECT 1 FROM payment_adjustments pa_later
                     WHERE COALESCE(pa_later.imported_remote, 0) = 0 AND (pa_later.order_id = o.id {via_payment})
                       AND julianday(pa_later.created_at) > julianday({cutoff_param}))"
        ));
    }
    if table_present("driver_earnings")? {
        later_money.push(format!(
            "EXISTS (SELECT 1 FROM driver_earnings de_later
                     WHERE de_later.order_id = o.id
                       AND julianday(de_later.created_at) > julianday({cutoff_param}))"
        ));
    }
    let keep_later_money = if later_money.is_empty() {
        String::new()
    } else {
        format!("AND NOT ({})", later_money.join(" OR "))
    };
    Ok(format!(
        "julianday({financial_expr}) <= julianday({cutoff_param})
           AND COALESCE(o.order_context, '') <> 'repair_settlement'
           AND NOT {open_table_tab}
           {keep_later_money}"
    ))
}

/// One unsent money row whose local record the Z at `cutoff_at` closes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UnsyncedMoneyRow {
    pub queue_id: String,
    pub table_name: String,
    pub record_id: String,
    pub operation: String,
    pub status: String,
    pub error_message: Option<String>,
    pub order_id: Option<String>,
    pub order_number: Option<String>,
}

/// Every money row still in the parity queue (pending, processing, failed or
/// a conflict: a synced row leaves the queue) whose local record belongs to
/// the business window a Z at `cutoff_at` closes: an order the rollover
/// deletes (the same selector as `finalize_end_of_day_counts`), or a shift
/// expense / staff payment it deletes by its own timestamp.
///
/// Incident 06/10/2026: a refund queued at 01:36 was still unsent when the Z
/// ran at 01:38; the rollover deleted the refund and its payment, and the
/// server never got the refund. Repair-owned rows are excluded (repair
/// settlement orders are never rolled over), and so are rows whose local
/// record is already gone: nothing is left for this Z to delete, and the
/// queue's own failed or conflict state shows them.
///
/// Offline week (founder 21/10/2026): a queued shift or drawer row of a
/// shift the Z closes counts too (plan §3 #9), and a row a manager set aside
/// (`parity_sync_set_aside`, Ω4) never does: it is listed on the Z as "not on
/// the server" instead, and its record is kept.
pub(crate) fn load_unsynced_money_for_cutoff(
    conn: &Connection,
    cutoff_at: &str,
) -> Result<Vec<UnsyncedMoneyRow>, String> {
    let table_present = |table: &str| -> Result<bool, String> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            params![table],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|e| format!("inspect {table} for unsent money: {e}"))
    };
    if !table_present("parity_sync_queue")? || !table_present("orders")? {
        return Ok(Vec::new());
    }
    let rollover_orders = rollover_order_predicate(conn, "?1")?;
    let columns = "live.id, live.table_name, live.record_id, live.operation, live.status, \
                   live.error_message";
    let mut branches = Vec::new();
    if table_present("order_payments")? {
        branches.push(format!(
            "SELECT {columns}, w.id, w.order_number, live.created_at
             FROM live
             JOIN order_payments op ON op.id = live.record_id
             JOIN window_orders w ON w.id = op.order_id
             WHERE live.table_name IN ('payments', 'order_payments')"
        ));
    }
    if table_present("payment_adjustments")? && table_present("order_payments")? {
        branches.push(format!(
            "SELECT {columns}, w.id, w.order_number, live.created_at
             FROM live
             JOIN payment_adjustments pa ON pa.id = live.record_id
             LEFT JOIN order_payments pop ON pop.id = pa.payment_id
             JOIN window_orders w ON w.id = COALESCE(NULLIF(pa.order_id, ''), pop.order_id)
             WHERE live.table_name = 'payment_adjustments'"
        ));
    }
    if table_present("driver_earnings")? {
        branches.push(format!(
            "SELECT {columns}, w.id, w.order_number, live.created_at
             FROM live
             JOIN driver_earnings de ON de.id = live.record_id
             JOIN window_orders w ON w.id = de.order_id
             WHERE live.table_name IN ('driver_earnings', 'driver_earning')"
        ));
    }
    if table_present("staff_order_cash_returns")? {
        branches.push(format!(
            "SELECT {columns}, w.id, w.order_number, live.created_at
             FROM live
             JOIN staff_order_cash_returns cash_return ON cash_return.id = live.record_id
             JOIN window_orders w ON w.id = cash_return.order_id
             WHERE live.table_name = 'staff_order_cash_returns'"
        ));
    }
    if table_present("shift_expenses")? {
        branches.push(format!(
            "SELECT {columns}, NULL, NULL, live.created_at
             FROM live
             JOIN shift_expenses se ON se.id = live.record_id
             WHERE live.table_name = 'shift_expenses'
               AND julianday(se.created_at) <= julianday(?1)"
        ));
    }
    if table_present("staff_payments")? {
        branches.push(format!(
            "SELECT {columns}, NULL, NULL, live.created_at
             FROM live
             JOIN staff_payments sp ON sp.id = live.record_id
             WHERE live.table_name = 'staff_payments'
               AND julianday(sp.created_at) <= julianday(?1)"
        ));
    }
    // Plan §3 #9: a queued shift or drawer row of a shift the Z closes (the
    // same timestamp the rollover deletes it by).
    if table_present("staff_shifts")? {
        branches.push(format!(
            "SELECT {columns}, NULL, NULL, live.created_at
             FROM live
             JOIN staff_shifts ss ON ss.id = live.record_id
             WHERE live.table_name = 'staff_shifts'
               AND julianday(COALESCE(ss.check_out_time, ss.check_in_time, ss.created_at))
                   <= julianday(?1)"
        ));
    }
    if table_present("cash_drawer_sessions")? {
        branches.push(format!(
            "SELECT {columns}, NULL, NULL, live.created_at
             FROM live
             JOIN cash_drawer_sessions cds ON cds.id = live.record_id
             WHERE live.table_name = 'cash_drawer_sessions'
               AND julianday(COALESCE(cds.closed_at, cds.opened_at, cds.created_at))
                   <= julianday(?1)"
        ));
    }
    if table_present("unresolved_remote_payments")? {
        // Incoming mirrors are not outgoing charges, but a retained financial
        // row belonging to this closing order still fences its Z/rollover.
        branches.push(
            "SELECT 'canonical-pull:' || r.id, 'payments', r.id, 'PULL', 'pending',
                    r.last_error, w.id, w.order_number, r.updated_at
             FROM unresolved_remote_payments r
             JOIN orders o ON (o.id = json_extract(r.payload,'$.order_id')
                            OR o.supabase_id = json_extract(r.payload,'$.order_id')
                            OR o.id = json_extract(r.payload,'$.metadata.local_order_id'))
             JOIN window_orders w ON w.id = o.id"
                .to_string(),
        );
    }
    if branches.is_empty() {
        return Ok(Vec::new());
    }
    let not_set_aside = not_set_aside_predicate(conn, "q")?;
    let sql = format!(
        "WITH window_orders AS (
             SELECT o.id AS id, NULLIF(TRIM(COALESCE(o.order_number, '')), '') AS order_number
             FROM orders o
             WHERE {rollover_orders}
         ),
         live AS (
             SELECT q.id, q.table_name, q.record_id, q.operation, q.status, q.error_message,
                    q.created_at
             FROM parity_sync_queue q
             WHERE q.table_name IN {MONEY_PARITY_TABLES_SQL}
               AND COALESCE(q.module_type, '') <> 'repairs'
               AND {not_set_aside}
         )
         {}
         ORDER BY 9, 1",
        branches.join("\n UNION ALL \n")
    );
    let mut statement = conn
        .prepare(&sql)
        .map_err(|e| format!("prepare unsent money selector: {e}"))?;
    let rows = statement
        .query_map(params![cutoff_at], |row| {
            Ok(UnsyncedMoneyRow {
                queue_id: row.get(0)?,
                table_name: row.get(1)?,
                record_id: row.get(2)?,
                operation: row.get(3)?,
                status: row.get(4)?,
                error_message: row.get(5)?,
                order_id: row.get(6)?,
                order_number: row.get(7)?,
            })
        })
        .map_err(|e| format!("query unsent money: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("read unsent money: {e}"))
}

/// The unsent money of the window the next Z closes on `branch_id` (its
/// frozen cutoff, or now for the live window). The pre-Z sync gate refuses
/// the close while this is not empty (`sync::capture_unsynced_sync_queue_snapshot`).
pub(crate) fn unsynced_money_in_closing_window(
    conn: &Connection,
    branch_id: &str,
) -> Result<Vec<UnsyncedMoneyRow>, String> {
    let window = resolve_current_z_report_window(conn, branch_id);
    let cutoff_at = window.cutoff_at.unwrap_or_else(|| Utc::now().to_rfc3339());
    load_unsynced_money_for_cutoff(conn, &cutoff_at)
}

/// The shifts that hold a Z back (`?1` branch, `?2` the issued cutoff or
/// NULL). `?1 = ''` is the house wildcard (business_day.rs, shifts.rs): an
/// unresolved branch must mean ALL rows, not only rows with a NULL branch; the
/// branch-blind rollover sweep can reach rows a stricter gate would miss. A
/// check-in time that cannot be read blocks (fail closed).
const ACTIVE_CLOSEOUT_SHIFT_PREDICATE: &str = "status = 'active'
               AND (?1 = '' OR branch_id = ?1 OR branch_id IS NULL)
               AND (?2 IS NULL
                    OR julianday(check_in_time) IS NULL
                    OR julianday(check_in_time) <= julianday(?2))";

/// Every shift still checked in blocks STARTING a Z, whatever its role and
/// whenever it started (founder rule R3, 13/10/2026). At Tomikro (13/10/2026)
/// a shift that checked in after a cutoff frozen at the last checkout was
/// exempt, so the Z closed the day while the 03:45 cashier stayed active, and
/// that shift and its drawer survived the Z. A shift is never closed for the
/// cashier: that would lose the counted close and the next opening float.
///
/// Finishing a Z already ISSUED (`issued_cutoff`: generated and queued at that
/// frozen moment, its local rollover still to run) is different: a shift that
/// checked in strictly after that cutoff belongs to the next day, which the
/// staff were allowed to start, and does not hold the issued Z back. Only a
/// shift that was in already by the cutoff does.
fn load_active_staff_closeout_blockers(
    conn: &Connection,
    branch_id: &str,
    issued_cutoff: Option<&str>,
) -> Result<Vec<Value>, String> {
    load_active_staff_closeout_blockers_with_policy(conn, branch_id, issued_cutoff, false)
}

fn load_active_staff_closeout_blockers_with_policy(
    conn: &Connection,
    branch_id: &str,
    issued_cutoff: Option<&str>,
    strict: bool,
) -> Result<Vec<Value>, String> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT
                 id,
                 staff_id,
                 COALESCE(NULLIF(TRIM(staff_name), ''), staff_id),
                 role_type,
                 terminal_id,
                 check_in_time
             FROM staff_shifts
             -- The same predicate as the submission gate in
             -- prepare_z_report_submission: these two must agree, or the
             -- readiness panel shows a clean day that the submit then rejects.
             WHERE {ACTIVE_CLOSEOUT_SHIFT_PREDICATE}
             ORDER BY COALESCE(check_in_time, created_at, updated_at) ASC, id ASC",
        ))
        .map_err(|e| format!("prepare active closeout staff blockers: {e}"))?;
    let rows = stmt
        .query_map(params![branch_id, issued_cutoff], |row| {
            Ok(serde_json::json!({
                "shiftId": row.get::<_, String>(0)?,
                "staffId": row.get::<_, String>(1)?,
                "staffName": row.get::<_, String>(2)?,
                "roleType": row.get::<_, String>(3)?,
                "terminalId": row.get::<_, Option<String>>(4)?,
                "checkInTime": row.get::<_, Option<String>>(5)?,
            }))
        })
        .map_err(|e| format!("query active closeout staff blockers: {e}"))?;
    if strict {
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| "unavailable".into())
    } else {
        Ok(rows.filter_map(Result::ok).collect())
    }
}

// ---------------------------------------------------------------------------
// Fiscal close-day scope and the last closeout attempt (29/09/2026)
// ---------------------------------------------------------------------------

/// The branch a closeout call is about: the payload's, else this terminal's.
pub(crate) fn resolve_closeout_branch_id(payload: &Value) -> String {
    str_field(payload, "branchId")
        .or_else(|| str_field(payload, "branch_id"))
        .unwrap_or_else(|| storage::get_credential("branch_id").unwrap_or_default())
}

/// The window the fiscal close-day guard checks: exactly the window the next
/// Z submission closes (`resolve_current_z_report_window`, live or frozen),
/// never a date the picker chose and never today's UTC date.
pub(crate) fn current_fiscal_close_scope(
    conn: &Connection,
    branch_id: &str,
) -> crate::fiscal::close_day_guard::FiscalCloseScope {
    let window = resolve_current_z_report_window(conn, branch_id);
    crate::fiscal::close_day_guard::FiscalCloseScope {
        branch_id: branch_id.to_string(),
        report_date: window.report_date,
        period_start_at: window.period_start_at,
        cutoff_at: window.cutoff_at,
        lower_bound_inclusive: window.lower_bound_mode == LowerBoundMode::Inclusive,
    }
}

/// The queued fiscal receipts of the window the next Z closes, and whether
/// they hold it (shown by the Z preview before the cashier confirms).
pub(crate) fn fiscal_queue_blockers_for_closeout(
    db: &DbState,
    payload: &Value,
) -> Result<crate::fiscal::close_day_guard::FiscalQueueBlockers, String> {
    let branch_id = resolve_closeout_branch_id(payload);
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let scope = current_fiscal_close_scope(&conn, &branch_id);
    crate::fiscal::close_day_guard::collect_fiscal_queue_blockers(&conn, &scope)
}

/// The typed refusal of a Z submission while the window's fiscal receipts
/// are still queued under an active (or unknown) plugin; `None` lets the
/// close continue.
pub(crate) fn fiscal_close_blocked_response(
    db: &DbState,
    payload: &Value,
) -> Result<Option<Value>, String> {
    let branch_id = resolve_closeout_branch_id(payload);
    if branch_id.trim().is_empty() {
        // Rows are matched by branch; without one there is nothing to hold.
        warn!("Z-report fiscal guard skipped: no branch for this terminal");
        return Ok(None);
    }
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let scope = current_fiscal_close_scope(&conn, &branch_id);
    match crate::fiscal::close_day_guard::ensure_no_queued_fiscal_for_window(&conn, &scope) {
        Ok(()) => Ok(None),
        Err(blocked) => Ok(Some(blocked.to_response())),
    }
}

/// Why a Z cannot close on this till without the server (founder decision
/// 21/10/2026, Ω3 α), or `None` when it may. A waiter phone never owns its Z
/// offline (it validates against the cloud). With an active fiscal plugin, or
/// a verdict this branch never had confirmed, the offline Z stays refused:
/// only the stored "inactive" answer (`fiscal::active_cache::closeout_verdict`,
/// no TTL) lets a store close the day locally.
pub(crate) fn local_close_refusal(
    db: &DbState,
    payload: &Value,
) -> Result<Option<&'static str>, String> {
    let branch_id = resolve_closeout_branch_id(payload);
    {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        if crate::offline_check_in::waiter_terminal(&conn) {
            return Ok(Some("waiter_terminal"));
        }
    }
    Ok(
        match crate::fiscal::active_cache::closeout_verdict(&branch_id) {
            crate::fiscal::active_cache::CacheVerdict::Inactive => None,
            crate::fiscal::active_cache::CacheVerdict::Active => Some("fiscal_plugin_active"),
            crate::fiscal::active_cache::CacheVerdict::Unknown => Some("fiscal_status_unknown"),
        },
    )
}

const LAST_CLOSEOUT_ATTEMPT_CATEGORY: &str = "diagnostics";
const LAST_CLOSEOUT_ATTEMPT_KEY: &str = "last_closeout_attempt";

/// How the last Z submission on this terminal ended, for support
/// (`closeout_readiness.json` → `lastCloseoutAttempt`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CloseoutAttempt {
    /// When the attempt ended (RFC 3339).
    pub at: String,
    /// The step it reached: `pre_z_sync`, `unit_shifts` (the phone shifts of
    /// the unit), `sync_blocked`, `payment_blockers`, `fiscal_guard`,
    /// `prepare`, `post_submission_sync`, `finalize` or `submitted`; a Z
    /// closed without the server: `local_close`, then `closed_local`.
    pub stage: String,
    /// `SUBMITTED`, `CLOSED_LOCAL`, the refusal's `errorCode`, or `ERROR`.
    pub code: String,
    /// Bounded, sanitized operational text; never customer data.
    pub message: Option<String>,
}

pub(crate) fn record_last_closeout_attempt(
    conn: &Connection,
    attempt: &CloseoutAttempt,
) -> Result<(), String> {
    let encoded = serde_json::to_string(attempt)
        .map_err(|e| format!("serialize last closeout attempt: {e}"))?;
    db::set_setting(
        conn,
        LAST_CLOSEOUT_ATTEMPT_CATEGORY,
        LAST_CLOSEOUT_ATTEMPT_KEY,
        &encoded,
    )
}

pub(crate) fn load_last_closeout_attempt(conn: &Connection) -> Option<CloseoutAttempt> {
    let raw = db::get_setting(
        conn,
        LAST_CLOSEOUT_ATTEMPT_CATEGORY,
        LAST_CLOSEOUT_ATTEMPT_KEY,
    )?;
    serde_json::from_str(&raw).ok()
}

/// Map a Z submission's result onto the attempt record: a typed refusal
/// keeps its `errorCode`, success is `SUBMITTED`, an error is `ERROR`.
pub(crate) fn closeout_attempt_from_result(
    stage: &str,
    result: &Result<Value, String>,
    at: &str,
) -> CloseoutAttempt {
    let bounded = |text: Option<String>| crate::print::safe_operational_error(text, 512);
    let (code, message) = match result {
        Ok(value) if value.get("success").and_then(Value::as_bool) == Some(false) => (
            value
                .get("errorCode")
                .and_then(Value::as_str)
                .filter(|code| !code.trim().is_empty())
                .unwrap_or("BLOCKED")
                .to_string(),
            bounded(
                value
                    .get("message")
                    .or_else(|| value.get("error"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
            ),
        ),
        // A Z closed on this till without the server (offline week, 21/10/2026).
        Ok(value) if value.get("localClose").and_then(Value::as_bool) == Some(true) => {
            ("CLOSED_LOCAL".to_string(), None)
        }
        Ok(_) => ("SUBMITTED".to_string(), None),
        Err(error) => ("ERROR".to_string(), bounded(Some(error.clone()))),
    };
    CloseoutAttempt {
        at: at.to_string(),
        stage: stage.to_string(),
        code,
        message,
    }
}

pub(crate) fn get_closeout_readiness_snapshot(
    db: &DbState,
    payload: &Value,
) -> Result<Value, String> {
    let branch_id = resolve_closeout_branch_id(payload);
    closeout_readiness_snapshot(db, payload, branch_id, false)
}

/// Query-only support variant. Identity was read from local non-secret mirrors;
/// never resolve it via a credential or use a credential-reading sync helper.
pub(crate) fn get_support_closeout_readiness_snapshot(
    db: &DbState,
    scope: &crate::support::guards::Scope,
) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|_| "unavailable")?;
    conn.execute_batch("PRAGMA query_only=ON; BEGIN DEFERRED")
        .map_err(|_| "unavailable")?;
    drop(conn);
    let result = (|| {
        let conn = db.conn.lock().map_err(|_| "unavailable")?;
        if crate::support::identity::local(&conn)? != *scope {
            return Err("unavailable".into());
        }
        drop(conn);
        closeout_readiness_snapshot(
            db,
            &serde_json::json!({"branchId":scope.branch_id}),
            scope.branch_id.clone(),
            true,
        )
    })();
    db.conn
        .lock()
        .map_err(|_| "unavailable")?
        .execute_batch("ROLLBACK")
        .map_err(|_| "unavailable")?;
    result
}

fn closeout_readiness_snapshot(
    db: &DbState,
    payload: &Value,
    branch_id: String,
    support: bool,
) -> Result<Value, String> {
    let (window, active_staff_blockers, payment_blockers, gift_close, last_z_report) = {
        let conn = db
            .lock_traced("z_report_readiness")
            .map_err(|e| e.to_string())?;
        let window = resolve_effective_z_report_window(&conn, &branch_id, payload);
        let cutoff = window.cutoff_at.as_deref().filter(|_| window.frozen);
        let active_staff_blockers = if support {
            load_active_staff_closeout_blockers_with_policy(&conn, &branch_id, cutoff, true)?
        } else {
            load_active_staff_closeout_blockers(&conn, &branch_id, cutoff)?
        };
        let payment_blockers =
            load_unsettled_payment_blockers_for_window(&conn, &branch_id, &window)?;
        let gift_close = load_gift_close_report_for_effective_window(&conn, &branch_id, &window)?;
        if support
            && gift_close
                .blockers
                .iter()
                .any(|b| b.code == GIFT_CLOSE_PROOF_UNAVAILABLE)
        {
            return Err("unavailable".into());
        }
        let last_z_report = conn
            .query_row(
                // W4b-iii: cents-with-real-fallback shim (removed in 4e).
                "SELECT id, shift_id, generated_at, sync_state,
                        COALESCE(gross_sales_cents, CAST(ROUND(gross_sales * 100) AS INTEGER), 0),
                        COALESCE(net_sales_cents, CAST(ROUND(net_sales * 100) AS INTEGER), 0)
                 FROM z_reports
                 ORDER BY generated_at DESC
                 LIMIT 1",
                [],
                |row| {
                    Ok(serde_json::json!({
                        "id": row.get::<_, String>(0)?,
                        "shiftId": row.get::<_, String>(1)?,
                        "generatedAt": row.get::<_, String>(2)?,
                        "syncState": row.get::<_, String>(3)?,
                        "totalGrossSales": Cents::new(row.get::<_, i64>(4)?).to_f64_dp2(),
                        "totalNetSales": Cents::new(row.get::<_, i64>(5)?).to_f64_dp2(),
                    }))
                },
            )
            .optional()
            .map_err(|e| format!("load latest z-report for closeout readiness: {e}"))?
            .unwrap_or(Value::Null);
        (
            window,
            active_staff_blockers,
            payment_blockers,
            gift_close,
            last_z_report,
        )
    };

    let (sync_snapshot, queued_closeouts, parity_pre_drain) = if support {
        let conn = db.conn.lock().map_err(|_| "unavailable")?;
        let snapshot = crate::sync::capture_support_sync_queue_snapshot(&conn, &branch_id)?;
        // Count closeouts, not the unrelated queues included in UNSYNCED_QUEUE.
        let queued = crate::sync::support_queued_closeout_count(&conn)?;
        (
            snapshot,
            Some(queued),
            Some(crate::sync_queue::closeout_blocking_row_evidence(&conn)?),
        )
    } else {
        (
            crate::sync::capture_unsynced_sync_queue_snapshot(db)?,
            None,
            None,
        )
    };
    let lower_bound_mode = match window.lower_bound_mode {
        LowerBoundMode::Inclusive => "inclusive",
        LowerBoundMode::Exclusive => "exclusive",
    };
    let payment_blocker_message = unsettled_payment_blocker_message(&payment_blockers);

    // The fiscal close-day guard's evidence (29/09/2026: a Z refused over
    // fiscal rows while the support bundle said nothing about them), and how
    // the last Z attempt ended. A read that fails says so; it never reads as
    // "nothing queued".
    let (fiscal_queue_blockers, last_closeout_attempt) = {
        let conn = db
            .lock_traced("z_report_readiness")
            .map_err(|e| e.to_string())?;
        let fiscal = if branch_id.trim().is_empty() {
            serde_json::json!({ "status": "not_collected", "reason": "branch unknown" })
        } else {
            let scope = current_fiscal_close_scope(&conn, &branch_id);
            let evidence = crate::fiscal::close_day_guard::fiscal_queue_evidence(&conn, &scope);
            if support && evidence.is_err() {
                return Err("unavailable".into());
            }
            evidence.unwrap_or_else(|error| {
                serde_json::json!({
                    "status": "unavailable",
                    "error": crate::print::safe_operational_error(Some(error), 512),
                })
            })
        };
        let attempt = if support {
            let raw: Option<String> = conn.query_row(
                "SELECT setting_value FROM local_settings WHERE setting_category=?1 AND setting_key=?2",
                params![LAST_CLOSEOUT_ATTEMPT_CATEGORY,LAST_CLOSEOUT_ATTEMPT_KEY], |r| r.get(0),
            ).optional().map_err(|_| "unavailable")?;
            raw.map(|raw| serde_json::from_str::<CloseoutAttempt>(&raw).map_err(|_| "unavailable"))
                .transpose()?
        } else {
            load_last_closeout_attempt(&conn)
        };
        let last_attempt = attempt
            .and_then(|attempt| serde_json::to_value(attempt).ok())
            .unwrap_or_else(|| {
                serde_json::json!({
                    "status": "not_collected",
                    "reason": "no closeout attempt recorded on this terminal",
                })
            });
        (fiscal, last_attempt)
    };

    let mut value = serde_json::json!({
        "branchId": if branch_id.trim().is_empty() { Value::Null } else { Value::String(branch_id) },
        "window": {
            "reportDate": window.report_date,
            "periodStartAt": window.period_start_at,
            "cutoffAt": window.cutoff_at,
            "dayStartAt": window.day_start_at,
            "lowerBoundMode": lower_bound_mode,
        },
        "activeStaffBlockers": {
            "count": active_staff_blockers.len(),
            "details": active_staff_blockers,
        },
        "unsettledPaymentBlockers": {
            "count": payment_blockers.len(),
            "message": payment_blocker_message,
            "details": payment_blockers,
        },
        "unsyncedSyncQueue": {
            "count": sync_snapshot.count,
            "blockersSummary": sync_snapshot.blockers_summary,
            "details": sync_snapshot.blocker_details,
        },
        "fiscalQueueBlockers": fiscal_queue_blockers,
        // Gift-bound drawer closes: adopted canonical proof, independent of the
        // generic queue count above. An adopted original's queue item is
        // consumed with its adoption; unrelated ordinary work stays counted.
        "giftCloseProof": gift_close.readiness_value(),
        "lastZReport": last_z_report,
        "lastCloseoutAttempt": last_closeout_attempt,
    });
    if let Some(count) = queued_closeouts {
        value["queuedCloseouts"] = serde_json::json!({"count":count});
    }
    if let Some(rows) = parity_pre_drain {
        value["parityPreDrain"] = rows;
    }
    Ok(value)
}

// ---------------------------------------------------------------------------
// Gift-bound drawer close: frozen report projection and finalization gate
// ---------------------------------------------------------------------------
//
// A cashier drawer opened through a persisted `gift_financial_openings` row is
// a gift-bound original (module entitlement is never consulted). Once closed,
// its only reportable figures are the adopted `gift_closing_v1` proof read
// through `gift_financial_closing::load_adopted`: canonical ordinary expected +
// gift liability cash = expected, the original count and the canonical
// variance. The journal's own `drawer` is the local preview and is not read.
// Gift liability cash is a drawer movement, never sales, tender, tax or fiscal
// revenue. A report is persisted, submitted or rolled over only when every
// closed original in its window and scope carries that proof; the projection
// is then frozen into the stored `report_json` once and never recomputed.

const GIFT_CLOSE_REPORT_KEY: &str = "giftFinancialClose";
const GIFT_CLOSE_REPORT_CONTRACT: &str = "gift_close_report_v1";
const GIFT_CLOSE_PROOF_REQUIRED: &str = "GIFT_CLOSE_PROOF_REQUIRED";
const GIFT_CLOSE_PROOF_PENDING: &str = "GIFT_CLOSE_PROOF_PENDING";
const GIFT_CLOSE_PROOF_UNAVAILABLE: &str = "GIFT_CLOSE_PROOF_UNAVAILABLE";
const GIFT_CLOSE_PROOF_MISMATCH: &str = "GIFT_CLOSE_PROOF_MISMATCH";
const GIFT_CLOSE_JOURNAL_MISSING: &str = "GIFT_CLOSE_JOURNAL_MISSING";
const GIFT_OPENING_UNCONFIRMED: &str = "GIFT_OPENING_UNCONFIRMED";
const GIFT_CLOSE_SNAPSHOT_STALE: &str = "GIFT_CLOSE_SNAPSHOT_STALE";

/// One closed gift-bound original with its adopted canonical close.
#[derive(Clone, Debug, PartialEq, Eq)]
struct GiftCloseReportRow {
    shift_id: String,
    drawer_id: String,
    staff_id: String,
    staff_name: Option<String>,
    terminal_id: String,
    currency: String,
    ordinary_expected_cents: i64,
    gift_cash_cents: i64,
    expected_cents: i64,
    counted_cents: i64,
    variance_cents: i64,
    /// Canonical ordinary expected minus the drawer's own local ordinary
    /// components (normally 0), so a listed drawer equation still sums to the
    /// canonical expected.
    ordinary_adjustment_cents: i64,
    drawer_version: i64,
    local_closed_at: String,
    canonical_closed_at: String,
    confirmed_at: String,
    adopted_at: String,
}

/// A closed gift-bound original without usable confirmed proof. It blocks
/// final persistence, submission and rollover.
#[derive(Clone, Debug, PartialEq, Eq)]
struct GiftCloseBlocker {
    code: &'static str,
    shift_id: String,
    drawer_id: String,
    staff_id: String,
    staff_name: Option<String>,
    pending_reason: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct GiftCloseReport {
    originals: Vec<GiftCloseReportRow>,
    blockers: Vec<GiftCloseBlocker>,
}

fn gift_cents_value(cents: i64) -> Value {
    serde_json::json!(Cents::new(cents).to_f64_dp2())
}

impl GiftCloseReportRow {
    fn to_value(&self) -> Value {
        serde_json::json!({
            "shiftId": self.shift_id,
            "drawerId": self.drawer_id,
            "staffId": self.staff_id,
            "staffName": self.staff_name,
            "terminalId": self.terminal_id,
            "currency": self.currency,
            "ordinaryExpected": gift_cents_value(self.ordinary_expected_cents),
            "ordinaryExpected_cents": self.ordinary_expected_cents,
            "giftLiabilityCash": gift_cents_value(self.gift_cash_cents),
            "giftLiabilityCash_cents": self.gift_cash_cents,
            "expected": gift_cents_value(self.expected_cents),
            "expected_cents": self.expected_cents,
            "counted": gift_cents_value(self.counted_cents),
            "counted_cents": self.counted_cents,
            "variance": gift_cents_value(self.variance_cents),
            "variance_cents": self.variance_cents,
            "ordinaryAdjustment_cents": self.ordinary_adjustment_cents,
            "drawerVersion": self.drawer_version,
            "provenance": {
                "contract": crate::gift_financial_closing::GIFT_CARD_CLOSING_CONTRACT,
                "status": "confirmed",
                "localClosedAt": self.local_closed_at,
                "canonicalClosedAt": self.canonical_closed_at,
                "confirmedAt": self.confirmed_at,
                "adoptedAt": self.adopted_at,
            },
        })
    }
}

impl GiftCloseBlocker {
    fn to_value(&self) -> Value {
        serde_json::json!({
            "code": self.code,
            "shiftId": self.shift_id,
            "drawerId": self.drawer_id,
            "staffId": self.staff_id,
            "staffName": self.staff_name,
            "pendingReason": self.pending_reason,
        })
    }
}

impl GiftCloseReport {
    fn is_empty(&self) -> bool {
        self.originals.is_empty() && self.blockers.is_empty()
    }

    fn is_ready(&self) -> bool {
        self.blockers.is_empty()
    }

    fn gift_cash_cents(&self) -> i64 {
        self.originals.iter().map(|row| row.gift_cash_cents).sum()
    }

    fn ordinary_adjustment_cents(&self) -> i64 {
        self.originals
            .iter()
            .map(|row| row.ordinary_adjustment_cents)
            .sum()
    }

    fn blocker_message(&self) -> Option<String> {
        if self.blockers.is_empty() {
            return None;
        }
        let details = self
            .blockers
            .iter()
            .map(|blocker| {
                format!(
                    "{} ({} for shift {})",
                    blocker
                        .staff_name
                        .as_deref()
                        .unwrap_or(blocker.staff_id.as_str()),
                    blocker.code,
                    blocker.shift_id
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!(
            "{GIFT_CLOSE_PROOF_REQUIRED}: Cannot generate Z-report: {} gift-bound drawer close(s) lack confirmed canonical proof: {details}",
            self.blockers.len()
        ))
    }

    /// Nonsecret readiness block for the closeout checklist and previews.
    fn readiness_value(&self) -> Value {
        serde_json::json!({
            "ready": self.is_ready(),
            "count": self.blockers.len(),
            "confirmedCount": self.originals.len(),
            "message": self.blocker_message(),
            "details": self.blockers.iter().map(GiftCloseBlocker::to_value).collect::<Vec<_>>(),
        })
    }

    /// The frozen `report_json` block, stored once with the report.
    fn projection_value(&self) -> Value {
        let gift = self.gift_cash_cents();
        let adjustment = self.ordinary_adjustment_cents();
        serde_json::json!({
            "contract": GIFT_CLOSE_REPORT_CONTRACT,
            "ready": self.is_ready(),
            "giftLiabilityCash": gift_cents_value(gift),
            "giftLiabilityCash_cents": gift,
            "ordinaryAdjustment": gift_cents_value(adjustment),
            "ordinaryAdjustment_cents": adjustment,
            "originals": self.originals.iter().map(GiftCloseReportRow::to_value).collect::<Vec<_>>(),
            "blockers": self.blockers.iter().map(GiftCloseBlocker::to_value).collect::<Vec<_>>(),
        })
    }

    /// Adds the separate gift liability row to a drawer equation whose
    /// `expected` already carries the canonical total.
    fn annotate_drawer(&self, drawer: &mut Value, expected_cents: i64) {
        let Some(obj) = drawer.as_object_mut() else {
            return;
        };
        let gift = self.gift_cash_cents();
        for (key, cents) in [
            ("ordinaryExpected", expected_cents - gift),
            ("giftLiabilityCash", gift),
            ("ordinaryAdjustment", self.ordinary_adjustment_cents()),
        ] {
            obj.insert(key.to_string(), gift_cents_value(cents));
            obj.insert(format!("{key}_cents"), serde_json::json!(cents));
        }
    }
}

/// The drawer's own ordinary cash equation in cents (never its stored
/// expected), the same components the date aggregate sums.
fn drawer_ordinary_components_cents_expr(alias: &str) -> String {
    let money = |column: &str| drawer_money_cents_expr(Some(alias), column);
    format!(
        "({} + {} - {} - {} - {} - {} - {} + {})",
        money("opening_amount"),
        money("total_cash_sales"),
        money("total_refunds"),
        money("total_expenses"),
        money("total_staff_payments"),
        money("cash_drops"),
        money("driver_cash_given"),
        money("driver_cash_returned"),
    )
}

struct GiftOpeningCandidate {
    opening_key: String,
    opening_state: String,
    organization_id: String,
    branch_id: String,
    terminal_id: String,
    staff_id: String,
    staff_name: Option<String>,
    shift_id: String,
    drawer_id: String,
    shift_status: Option<String>,
    drawer_present: bool,
    drawer_closed_at: Option<String>,
    drawer_closing_cents: Option<i64>,
    drawer_expected_cents: Option<i64>,
    drawer_ordinary_cents: Option<i64>,
    drawer_branch_id: Option<String>,
}

fn load_gift_opening_candidates(
    conn: &Connection,
    scope_sql: &str,
    scope_params: &[&dyn rusqlite::ToSql],
) -> Result<Vec<GiftOpeningCandidate>, String> {
    let ordinary_expr = drawer_ordinary_components_cents_expr("cds");
    let mut stmt = conn
        .prepare(&format!(
            "SELECT o.opening_key, o.state, o.organization_id, o.branch_id,
                    o.terminal_id, o.staff_id,
                    COALESCE(NULLIF(TRIM(ss.staff_name), ''), NULLIF(TRIM(o.staff_name), '')),
                    o.shift_id, o.drawer_id, ss.status, cds.id IS NOT NULL, cds.closed_at,
                    COALESCE(cds.closing_amount_cents, CAST(ROUND(cds.closing_amount * 100) AS INTEGER)),
                    COALESCE(cds.expected_amount_cents, CAST(ROUND(cds.expected_amount * 100) AS INTEGER)),
                    CASE WHEN cds.id IS NULL THEN NULL ELSE {ordinary_expr} END,
                    cds.branch_id
               FROM gift_financial_openings o
               LEFT JOIN staff_shifts ss ON ss.id = o.shift_id
               LEFT JOIN cash_drawer_sessions cds ON cds.id = o.drawer_id
              WHERE {scope_sql}
              ORDER BY COALESCE(cds.opened_at, ss.check_in_time, o.checked_in_at) ASC,
                       o.opening_key ASC"
        ))
        .map_err(|e| format!("prepare gift close report candidates: {e}"))?;
    let rows = stmt
        .query_map(scope_params, |row| {
            Ok(GiftOpeningCandidate {
                opening_key: row.get(0)?,
                opening_state: row.get(1)?,
                organization_id: row.get(2)?,
                branch_id: row.get(3)?,
                terminal_id: row.get(4)?,
                staff_id: row.get(5)?,
                staff_name: row.get(6)?,
                shift_id: row.get(7)?,
                drawer_id: row.get(8)?,
                shift_status: row.get(9)?,
                drawer_present: row.get::<_, i64>(10)? != 0,
                drawer_closed_at: row.get(11)?,
                drawer_closing_cents: row.get(12)?,
                drawer_expected_cents: row.get(13)?,
                drawer_ordinary_cents: row.get(14)?,
                drawer_branch_id: row.get(15)?,
            })
        })
        .map_err(|e| format!("query gift close report candidates: {e}"))?;
    // A gate must never silently drop an unreadable original.
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("read gift close report candidates: {e}"))
}

/// Gift-bound originals whose drawer (else shift, else opening) falls in the
/// report window and branch scope, with the same bounds as the drawer rows.
fn load_gift_close_report_for_window(
    conn: &Connection,
    branch_id: &str,
    period_start: &str,
    cutoff_at: Option<&str>,
    lower_bound_mode: LowerBoundMode,
) -> Result<GiftCloseReport, String> {
    let anchor = "COALESCE(cds.opened_at, ss.check_in_time, o.checked_in_at)";
    let scope_sql = format!(
        "{} AND (?2 IS NULL OR julianday({anchor}) <= julianday(?2))
         AND (?3 = '' OR lower(o.branch_id) = lower(?3) OR lower(cds.branch_id) = lower(?3))",
        lower_bound_mode.sql_predicate(anchor, "?1")
    );
    let candidates = load_gift_opening_candidates(
        conn,
        &scope_sql,
        params![period_start, cutoff_at, branch_id],
    )?;
    classify_gift_close_candidates(conn, candidates, branch_id)
}

fn load_gift_close_report_for_effective_window(
    conn: &Connection,
    branch_id: &str,
    window: &EffectiveZReportWindow,
) -> Result<GiftCloseReport, String> {
    load_gift_close_report_for_window(
        conn,
        branch_id,
        window.period_start_at.as_str(),
        window.cutoff_at.as_deref(),
        window.lower_bound_mode,
    )
}

fn load_gift_close_report_for_shift(
    conn: &Connection,
    shift_id: &str,
) -> Result<GiftCloseReport, String> {
    let candidates = load_gift_opening_candidates(conn, "o.shift_id = ?1", params![shift_id])?;
    classify_gift_close_candidates(conn, candidates, "")
}

fn same_gift_id(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

/// Every closed original needs its matching confirmed canonical close; the
/// sync queue is never evidence (a missing journal or an already consumed
/// queue item still blocks). Open drawers stay the active-staff gate's concern.
fn classify_gift_close_candidates(
    conn: &Connection,
    candidates: Vec<GiftOpeningCandidate>,
    scope_branch_id: &str,
) -> Result<GiftCloseReport, String> {
    use crate::gift_financial_closing::{self as closing, ClosingState};

    let mut report = GiftCloseReport::default();
    for candidate in candidates {
        let closed = candidate
            .shift_status
            .as_deref()
            .is_some_and(|status| status != "active")
            || candidate
                .drawer_closed_at
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty())
            || (candidate.shift_status.is_none() && !candidate.drawer_present);
        if !closed {
            continue;
        }
        let blocker = |code: &'static str, pending_reason: Option<String>| GiftCloseBlocker {
            code,
            shift_id: candidate.shift_id.clone(),
            drawer_id: candidate.drawer_id.clone(),
            staff_id: candidate.staff_id.clone(),
            staff_name: candidate.staff_name.clone(),
            pending_reason,
        };

        let Ok(original) = closing::load_original_for_opening(conn, &candidate.opening_key) else {
            report
                .blockers
                .push(blocker(GIFT_CLOSE_PROOF_UNAVAILABLE, None));
            continue;
        };
        let Some(original) = original else {
            let other_journals: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM gift_financial_closings
                      WHERE shift_id = ?1 OR drawer_id = ?2",
                    params![candidate.shift_id, candidate.drawer_id],
                    |row| row.get(0),
                )
                .map_err(|e| format!("read gift close journal scope: {e}"))?;
            let code = if other_journals > 0 {
                Some(GIFT_CLOSE_PROOF_MISMATCH)
            } else {
                match candidate.opening_state.as_str() {
                    "pending" => Some(GIFT_OPENING_UNCONFIRMED),
                    // Persisted opening identity also governs native close capture.
                    // Zero or unreadable gift cash cannot prove an ordinary close.
                    "confirmed_usable" | "confirmed_unusable" => Some(GIFT_CLOSE_JOURNAL_MISSING),
                    _ => Some(GIFT_CLOSE_PROOF_UNAVAILABLE),
                }
            };
            if let Some(code) = code {
                report.blockers.push(blocker(code, None));
            }
            continue;
        };

        let journal_in_scope = original.shift_id == candidate.shift_id
            && original.drawer_id == candidate.drawer_id
            && original.terminal_id == candidate.terminal_id
            && same_gift_id(&original.organization_id, &candidate.organization_id)
            && same_gift_id(&original.staff_id, &candidate.staff_id)
            && same_gift_id(&original.branch_id, &candidate.branch_id)
            && (scope_branch_id.is_empty() || same_gift_id(&original.branch_id, scope_branch_id));
        if !journal_in_scope {
            report
                .blockers
                .push(blocker(GIFT_CLOSE_PROOF_MISMATCH, None));
            continue;
        }
        if original.state == ClosingState::Pending {
            report.blockers.push(blocker(
                GIFT_CLOSE_PROOF_PENDING,
                original.pending_reason.clone(),
            ));
            continue;
        }
        let adopted = match closing::load_adopted(conn, &original.closing_key) {
            Ok(Some(adopted)) => adopted,
            Ok(None) | Err(_) => {
                report
                    .blockers
                    .push(blocker(GIFT_CLOSE_PROOF_UNAVAILABLE, None));
                continue;
            }
        };
        let proof = &adopted.proof;
        let proof_in_scope = same_gift_id(&proof.shift_id, &candidate.shift_id)
            && same_gift_id(&proof.drawer_id, &candidate.drawer_id)
            && same_gift_id(&proof.branch_id, &candidate.branch_id);
        // The adopted mirror must still hold the proof: an ordinary repair or
        // auto-close must never replace the gift original's count or expected.
        let mirror_holds_proof = candidate.drawer_closing_cents == Some(adopted.counted_cents())
            && candidate.drawer_expected_cents == Some(adopted.expected_cents())
            && candidate
                .drawer_branch_id
                .as_deref()
                .map_or(true, |branch| same_gift_id(branch, &candidate.branch_id));
        let Some(local_ordinary_cents) = candidate
            .drawer_ordinary_cents
            .filter(|_| proof_in_scope && mirror_holds_proof)
        else {
            report
                .blockers
                .push(blocker(GIFT_CLOSE_PROOF_MISMATCH, None));
            continue;
        };
        report.originals.push(GiftCloseReportRow {
            shift_id: candidate.shift_id.clone(),
            drawer_id: candidate.drawer_id.clone(),
            staff_id: candidate.staff_id.clone(),
            staff_name: candidate.staff_name.clone(),
            terminal_id: proof.terminal_id.clone(),
            currency: proof.currency.clone(),
            ordinary_expected_cents: proof.drawer.ordinary_expected_cents,
            gift_cash_cents: proof.drawer.gift_cash_cents,
            expected_cents: adopted.expected_cents(),
            counted_cents: adopted.counted_cents(),
            variance_cents: adopted.variance_cents(),
            ordinary_adjustment_cents: proof.drawer.ordinary_expected_cents - local_ordinary_cents,
            drawer_version: proof.drawer.version,
            local_closed_at: adopted.original.closed_at.clone(),
            canonical_closed_at: adopted.canonical_closed_at.clone(),
            confirmed_at: adopted.confirmed_at.clone(),
            adopted_at: adopted.adopted_at.clone(),
        });
    }
    Ok(report)
}

/// Refuses to reuse a stored report persisted before a gift-bound close in its
/// window was adopted; the stored report itself is never rewritten.
fn ensure_gift_close_snapshot_current(
    conn: &Connection,
    z_report_id: &str,
    current: &GiftCloseReport,
) -> Result<(), String> {
    if current.originals.is_empty() {
        return Ok(());
    }
    let stored: Option<String> = conn
        .query_row(
            "SELECT report_json FROM z_reports WHERE id = ?1",
            params![z_report_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|e| format!("load stored z-report gift close snapshot: {e}"))?
        .flatten();
    let frozen = stored
        .and_then(|json| serde_json::from_str::<Value>(&json).ok())
        .and_then(|json| json.get(GIFT_CLOSE_REPORT_KEY).cloned())
        .filter(|projection| {
            projection.get("contract").and_then(Value::as_str) == Some(GIFT_CLOSE_REPORT_CONTRACT)
                && projection.get("ready").and_then(Value::as_bool) == Some(true)
                && projection
                    .get("blockers")
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)
        });
    let frozen_rows = frozen
        .as_ref()
        .and_then(|projection| projection.get("originals"))
        .and_then(Value::as_array);
    // Presence of a drawer ID alone does not establish a final snapshot. Compare
    // immutable proof fields; staff names and the current ordinary-component
    // adjustment may change later without rewriting valid frozen history.
    const PROOF_FIELDS: &[&str] = &[
        "shiftId",
        "drawerId",
        "staffId",
        "terminalId",
        "currency",
        "drawerVersion",
        "ordinaryExpected",
        "ordinaryExpected_cents",
        "giftLiabilityCash",
        "giftLiabilityCash_cents",
        "expected",
        "expected_cents",
        "counted",
        "counted_cents",
        "variance",
        "variance_cents",
        "provenance",
    ];
    let missing = current
        .originals
        .iter()
        .filter(|row| {
            let expected = row.to_value();
            let Some(rows) = frozen_rows else { return true };
            let mut matching = rows.iter().filter(|stored| {
                stored.get("drawerId").and_then(Value::as_str) == Some(row.drawer_id.as_str())
            });
            let Some(stored) = matching.next() else {
                return true;
            };
            matching.next().is_some()
                || !PROOF_FIELDS
                    .iter()
                    .all(|key| stored.get(*key) == expected.get(*key))
        })
        .map(|row| row.shift_id.as_str())
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{GIFT_CLOSE_SNAPSHOT_STALE}: Cannot reuse Z-report {z_report_id}: it was stored before the confirmed gift-bound close of shift(s) {} was adopted",
        missing.join(", ")
    ))
}

fn extract_z_report_id(result: &Value) -> Option<String> {
    result
        .get("zReportId")
        .and_then(Value::as_str)
        .or_else(|| {
            result
                .get("report")
                .and_then(|report| report.get("id"))
                .and_then(Value::as_str)
        })
        .map(str::to_string)
}

fn z_report_result_is_existing(result: &Value) -> bool {
    result
        .get("existing")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn current_z_report_sync_state(conn: &Connection, z_report_id: &str) -> Option<String> {
    conn.query_row(
        "SELECT sync_state FROM z_reports WHERE id = ?1",
        params![z_report_id],
        |row| row.get(0),
    )
    .optional()
    .ok()
    .flatten()
}

fn discard_generated_z_report(conn: &Connection, z_report_id: &str) -> Result<(), String> {
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| format!("begin z-report discard transaction: {e}"))?;

    let result = (|| -> Result<(), String> {
        conn.execute(
            "DELETE FROM sync_queue WHERE entity_type = 'z_report' AND entity_id = ?1",
            params![z_report_id],
        )
        .map_err(|e| format!("delete z_report sync queue entry: {e}"))?;

        conn.execute("DELETE FROM z_reports WHERE id = ?1", params![z_report_id])
            .map_err(|e| format!("delete z_report row: {e}"))?;

        Ok(())
    })();

    match result {
        Ok(()) => conn
            .execute_batch("COMMIT")
            .map_err(|e| format!("commit z-report discard: {e}")),
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

pub(crate) fn discard_generated_z_report_by_id(
    db: &DbState,
    z_report_id: &str,
) -> Result<(), String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    discard_generated_z_report(&conn, z_report_id)
}

fn normalize_report_window_timestamp(value: &str) -> Option<String> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|parsed| {
            parsed
                .with_timezone(&Utc)
                .to_rfc3339_opts(SecondsFormat::Millis, true)
        })
}

fn report_window_timestamp_matches(left: Option<&str>, right: Option<&str>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => {
            normalize_report_window_timestamp(left) == normalize_report_window_timestamp(right)
        }
        (None, None) => true,
        _ => false,
    }
}

fn canonicalize_report_json_period(report_json: &mut Value, period_start: &str, period_end: &str) {
    if let Some(obj) = report_json.as_object_mut() {
        obj.insert(
            "period".to_string(),
            serde_json::json!({
                "start": period_start,
                "end": period_end,
            }),
        );
        obj.insert(
            "periodStart".to_string(),
            Value::String(period_start.to_string()),
        );
        obj.insert(
            "periodEnd".to_string(),
            Value::String(period_end.to_string()),
        );
    }
}

fn extract_period_bounds_from_report_json(report_json: &Value) -> (Option<String>, Option<String>) {
    (
        report_json
            .get("period")
            .and_then(|period| str_field(period, "start"))
            .or_else(|| str_field(report_json, "periodStart"))
            .or_else(|| str_field(report_json, "period_start")),
        report_json
            .get("period")
            .and_then(|period| str_field(period, "end"))
            .or_else(|| str_field(report_json, "periodEnd"))
            .or_else(|| str_field(report_json, "period_end")),
    )
}

fn load_matching_local_z_report_ids_for_window(
    conn: &Connection,
    branch_id: &str,
    report_date: &str,
    period_start: &str,
    period_end: &str,
) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, report_json
             FROM z_reports
             WHERE report_date = ?1
               AND (branch_id = ?2 OR branch_id IS NULL)
             ORDER BY generated_at DESC, created_at DESC, id DESC",
        )
        .map_err(|e| format!("prepare matching local z-report selector: {e}"))?;

    let rows = stmt
        .query_map(params![report_date, branch_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| format!("query matching local z-report selector: {e}"))?;

    let expected_start = Some(period_start);
    let expected_end = Some(period_end);
    let mut matching_ids = Vec::new();

    for row in rows {
        let (id, report_json_str) =
            row.map_err(|e| format!("collect matching local z-report selector: {e}"))?;
        let parsed = serde_json::from_str::<Value>(&report_json_str).unwrap_or_default();
        let (candidate_start, candidate_end) = extract_period_bounds_from_report_json(&parsed);
        if report_window_timestamp_matches(candidate_start.as_deref(), expected_start)
            && report_window_timestamp_matches(candidate_end.as_deref(), expected_end)
        {
            matching_ids.push(id);
        }
    }

    Ok(matching_ids)
}

fn load_latest_local_z_report_for_report_date(
    conn: &Connection,
    branch_id: &str,
    report_date: &str,
) -> Result<Option<Value>, String> {
    let existing_id: Option<String> = conn
        .query_row(
            "SELECT id
             FROM z_reports
             WHERE report_date = ?1
               AND (branch_id = ?2 OR branch_id IS NULL)
             ORDER BY generated_at DESC, created_at DESC, id DESC
             LIMIT 1",
            params![report_date, branch_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("load existing z-report by date: {e}"))?;

    existing_id
        .map(|id| get_z_report_by_id(conn, &id))
        .transpose()
}

fn existing_response_from_local_z_report(report: Value) -> Value {
    serde_json::json!({
        "success": true,
        "preview": false,
        "existing": true,
        "report": report,
    })
}

fn load_existing_local_z_report_response(
    db: &DbState,
    payload: &Value,
) -> Result<Option<Value>, String> {
    let requested_date = str_field(payload, "date");
    let Some(report_date) = requested_date else {
        return Ok(None);
    };

    let branch_id = str_field(payload, "branchId")
        .or_else(|| str_field(payload, "branch_id"))
        .unwrap_or_else(|| storage::get_credential("branch_id").unwrap_or_default());

    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let current_window = resolve_current_z_report_window(&conn, branch_id.as_str());

    // A business date is not a report identity: a store may close more than
    // once on the same date. Never let the historical date lookup replace a
    // live/frozen window with an earlier report from that date.
    if current_window.pending || current_window.report_date == report_date {
        return Ok(None);
    }

    load_latest_local_z_report_for_report_date(&conn, branch_id.as_str(), report_date.as_str())
        .map(|report| report.map(existing_response_from_local_z_report))
}

fn ensure_z_report_sync_queue_row(
    conn: &Connection,
    z_report_id: &str,
    sync_payload: &str,
    _now: &str,
) -> Result<(), String> {
    // Wave 5 Session 6: convert the legacy UPSERT pattern into a clear-and-
    // insert on parity_sync_queue. Admin-server dedup is driven by the
    // business key (`z_report_id` + `shift_id` inside report_data), so a
    // fresh parity row with the synthetic `entity:z_reports:{id}` key is
    // still exactly-once equivalent to the legacy `zreport:{id}` key.
    //
    // If the legacy queue already has a `synced` row for this z-report we
    // stay idempotent and do nothing — matches the original skip-on-synced
    // fast path. We also scan parity's `conflict` status because the admin
    // may have flagged a prior attempt.
    let legacy_synced: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sync_queue
             WHERE entity_type = 'z_report' AND entity_id = ?1
               AND status IN ('synced', 'applied')",
            params![z_report_id],
            |row| row.get(0),
        )
        .unwrap_or(0);
    if legacy_synced > 0 {
        return Ok(());
    }

    // Clear stale legacy rows so a drain doesn't race a resubmission with a
    // stale payload. Synced/applied rows are kept for audit history.
    conn.execute(
        "DELETE FROM sync_queue
         WHERE entity_type = 'z_report'
           AND entity_id = ?1
           AND status NOT IN ('synced', 'applied')",
        params![z_report_id],
    )
    .map_err(|e| format!("clear stale z-report legacy queue rows: {e}"))?;

    // Clear any lingering parity rows — the UPSERT semantic is "latest
    // payload wins" so the new row replaces prior unsynced attempts. For a
    // Z already stored that payload is its own row
    // (`stored_z_report_sync_payload`), never a rebuild of its window.
    sync_queue::clear_unsynced_items(conn, "z_reports", z_report_id)
        .map_err(|e| format!("clear stale z-report parity queue rows: {e}"))?;

    let sync_payload_value: Value = serde_json::from_str(sync_payload)
        .map_err(|e| format!("parse z-report sync payload: {e}"))?;

    sync_queue::enqueue_payload_item(
        conn,
        "z_reports",
        z_report_id,
        "INSERT",
        &sync_payload_value,
        Some(1),
        Some("z_report"),
        Some("manual"),
        Some(1),
    )
    .map_err(|e| format!("enqueue z-report sync: {e}"))?;

    Ok(())
}

/// The submission of a persisted Z: its row's terminal, branch, date and
/// `report_json` exactly as the till stored and printed it (founder rule
/// 14/10/2026: the server keeps the Z's real data). Once a row exists, every
/// (re)queue sends this, never a rebuild of its window.
fn stored_z_report_sync_payload(conn: &Connection, z_report_id: &str) -> Result<String, String> {
    let (terminal_id, branch_id, report_date, report_json): (String, String, String, String) = conn
        .query_row(
            "SELECT terminal_id, branch_id, report_date, report_json
             FROM z_reports WHERE id = ?1",
            params![z_report_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(|e| format!("load stored z-report {z_report_id} for its submission: {e}"))?;
    let report_data = serde_json::from_str::<Value>(&report_json)
        .map_err(|e| format!("parse stored z-report {z_report_id} report_json: {e}"))?;
    Ok(serde_json::json!({
        "terminal_id": terminal_id,
        "branch_id": branch_id,
        "report_date": report_date,
        "report_data": report_data,
    })
    .to_string())
}

/// Where a stored Z and a rebuild of its window disagree now, by z_reports
/// column (`total_orders`, then the money in half-even cents, stored -> now):
/// a payment synced late or an order edited inside the window after the Z.
/// Support evidence only; the stored Z stays what was printed and queued.
fn z_report_window_drift(
    conn: &Connection,
    z_report_id: &str,
    rebuilt: &BuiltDateZReport,
) -> Result<Vec<String>, String> {
    let rebuilt_money = [
        ("gross_sales", rebuilt.gross_sales),
        ("net_sales", rebuilt.net_sales),
        ("cash_sales", rebuilt.cash_sales),
        ("card_sales", rebuilt.card_sales),
        ("refunds_total", rebuilt.refunds_total),
        ("voids_total", rebuilt.voids_total),
        ("discounts_total", rebuilt.discounts_total),
        ("tips_total", rebuilt.tips_total),
        ("expenses_total", rebuilt.expenses_total),
        ("cash_variance", rebuilt.total_variance),
        ("opening_cash", rebuilt.total_opening),
        ("closing_cash", rebuilt.total_closing),
        ("expected_cash", rebuilt.total_expected),
    ];
    let (stored_orders, stored_money): (i64, Vec<f64>) = conn
        .query_row(
            "SELECT total_orders, gross_sales, net_sales, cash_sales, card_sales,
                    refunds_total, voids_total, discounts_total, tips_total,
                    expenses_total, cash_variance, opening_cash, closing_cash, expected_cash
             FROM z_reports WHERE id = ?1",
            params![z_report_id],
            |row| {
                let money = (1..=rebuilt_money.len())
                    .map(|index| row.get::<_, f64>(index))
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok((row.get(0)?, money))
            },
        )
        .map_err(|e| format!("load stored z-report {z_report_id} totals: {e}"))?;

    let mut drift = Vec::new();
    if stored_orders != rebuilt.total_orders {
        drift.push(format!(
            "total_orders {stored_orders}->{}",
            rebuilt.total_orders
        ));
    }
    for ((column, now), stored) in rebuilt_money.into_iter().zip(stored_money) {
        let stored = Cents::round_half_even(stored).as_i64();
        let now = Cents::round_half_even(now).as_i64();
        if stored != now {
            drift.push(format!("{column}_cents {stored}->{now}"));
        }
    }
    Ok(drift)
}

fn prune_duplicate_local_z_reports_for_window(
    conn: &Connection,
    branch_id: &str,
    report_date: &str,
    period_start: &str,
    period_end: &str,
    keep_id: &str,
) -> Result<usize, String> {
    let duplicate_ids = load_matching_local_z_report_ids_for_window(
        conn,
        branch_id,
        report_date,
        period_start,
        period_end,
    )?
    .into_iter()
    .filter(|candidate_id| candidate_id != keep_id)
    .collect::<Vec<_>>();

    let mut removed = 0usize;
    for duplicate_id in duplicate_ids {
        // Wave 5 Session 6: duplicate z-report cleanup must scrub both
        // queues. `sync_queue::clear_unsynced_items` only removes pending/
        // failed/conflict parity rows; since parity deletes rows on success
        // (no 'synced' status), that's equivalent to "all rows" here.
        conn.execute(
            "DELETE FROM sync_queue WHERE entity_type = 'z_report' AND entity_id = ?1",
            params![duplicate_id],
        )
        .map_err(|e| format!("delete duplicate z-report legacy sync queue row: {e}"))?;
        sync_queue::clear_unsynced_items(conn, "z_reports", &duplicate_id)
            .map_err(|e| format!("delete duplicate z-report parity sync queue row: {e}"))?;
        removed += conn
            .execute("DELETE FROM z_reports WHERE id = ?1", params![duplicate_id])
            .map_err(|e| format!("delete duplicate z-report row: {e}"))?;
    }

    Ok(removed)
}

fn preview_response_from_built_date_z_report(
    report: &BuiltDateZReport,
    preview_only: bool,
) -> Value {
    serde_json::json!({
        "success": true,
        "preview": preview_only,
        "existing": false,
        "report": {
            "currency": report.report_json.get("currency").cloned().unwrap_or(Value::Null),
            "shiftId": report.shift_id_for_db.clone().unwrap_or_default(),
            "shiftCount": report.shift_count,
            "branchId": report.branch_id,
            "terminalId": report.terminal_id,
            "terminalName": report.terminal_name,
            "reportDate": report.report_date,
            "generatedAt": report.generated_at,
            "grossSales": report.gross_sales,
            "netSales": report.net_sales,
            "totalOrders": report.total_orders,
            "cashSales": report.cash_sales,
            "cardSales": report.card_sales,
            "twintSales": report.twint_sales,
            "refundsTotal": report.refunds_total,
            "voidsTotal": report.voids_total,
            "discountsTotal": report.discounts_total,
            "tipsTotal": report.tips_total,
            "expensesTotal": report.expenses_total,
            "cashVariance": report.total_variance,
            "openingCash": report.total_opening,
            "closingCash": report.total_closing,
            "expectedCash": report.total_expected,
            "paymentsBreakdown": report.payments_breakdown,
            "reportJson": report.report_json,
            "syncState": if preview_only { "preview" } else { "pending" },
        },
        "giftCloseReadiness": report.gift_close.readiness_value(),
    })
}

fn role_order_type_filter_sql(role_type: &str, order_alias: &str) -> String {
    match role_type {
        "driver" => format!("AND COALESCE({order_alias}.order_type, 'dine-in') = 'delivery'"),
        "server" => format!("AND COALESCE({order_alias}.order_type, 'dine-in') != 'delivery'"),
        _ => String::new(),
    }
}

fn build_staff_cash_breakdown_row(
    conn: &Connection,
    staff_shift_id: &str,
    staff_name: Option<&str>,
    role_type: &str,
    opening_amount: f64,
) -> Result<Value, String> {
    // Whether the courier's money came from their earnings, which already
    // carry every cash refund the courier handed back (the write lowers the
    // earning, the recount reads it net: `order_ownership::courier_order_tender_cents`).
    let mut driver_totals_from_earnings = false;
    let (cash_collected, card_amount): (f64, f64) = if role_type == "driver" {
        // W4b-iii: cents-with-real-fallback shim (removed in 4e).
        let driver_totals = conn
            .query_row(
                "SELECT
                COALESCE(SUM(COALESCE(de.cash_collected_cents, CAST(ROUND(de.cash_collected * 100) AS INTEGER))), 0),
                COALESCE(SUM(COALESCE(de.card_amount_cents, CAST(ROUND(de.card_amount * 100) AS INTEGER))), 0)
             FROM driver_earnings de
             LEFT JOIN orders o ON o.id = de.order_id
             WHERE de.staff_shift_id = ?1
               AND (o.id IS NULL OR COALESCE(o.is_ghost, 0) = 0)
               AND (o.id IS NULL OR o.status NOT IN ('cancelled', 'canceled', 'refunded'))",
                params![staff_shift_id],
                |row| {
                    Ok((
                        Cents::new(row.get::<_, i64>(0)?).to_f64_dp2(),
                        Cents::new(row.get::<_, i64>(1)?).to_f64_dp2(),
                    ))
                },
            )
            .map_err(|e| format!("query driver cash breakdown totals: {e}"))?;

        if driver_totals.0 > 0.0 || driver_totals.1 > 0.0 {
            driver_totals_from_earnings = true;
            driver_totals
        } else {
            // W4b-iii: cents-with-real-fallback shim (removed in 4e).
            let sql = "SELECT
                    COALESCE(SUM(CASE WHEN (op.status = 'completed' AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = '')) AND op.method = 'cash' THEN COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER)) ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN (op.status = 'completed' AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = '')) AND op.method = 'card' THEN COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER)) ELSE 0 END), 0)
                 FROM orders o
                 LEFT JOIN order_payments op ON op.order_id = o.id
                 WHERE COALESCE(op.staff_shift_id, o.staff_shift_id) = ?1
                   AND COALESCE(o.is_ghost, 0) = 0
                   AND COALESCE(o.is_test, 0) = 0
                   AND COALESCE(o.order_context, '') <> 'repair_settlement'
                   AND o.status NOT IN ('cancelled', 'canceled')
                   AND COALESCE(o.order_type, 'dine-in') = 'delivery'";

            conn.query_row(sql, params![staff_shift_id], |row| {
                Ok((
                    Cents::new(row.get::<_, i64>(0)?).to_f64_dp2(),
                    Cents::new(row.get::<_, i64>(1)?).to_f64_dp2(),
                ))
            })
            .map_err(|e| format!("fallback driver cash breakdown totals: {e}"))?
        }
    } else {
        let sql = format!(
            "SELECT
                COALESCE(SUM(CASE WHEN (op.status = 'completed' AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = '')) AND op.method = 'cash' THEN op.amount ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN (op.status = 'completed' AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = '')) AND op.method = 'card' THEN op.amount ELSE 0 END), 0)
             FROM orders o
             LEFT JOIN order_payments op ON op.order_id = o.id
             WHERE COALESCE(op.staff_shift_id, o.staff_shift_id) = ?1
               AND COALESCE(o.is_ghost, 0) = 0
               AND COALESCE(o.is_test, 0) = 0
               AND COALESCE(o.order_context, '') <> 'repair_settlement'
               AND o.status NOT IN ('cancelled', 'canceled')
               {}",
            role_order_type_filter_sql(role_type, "o")
        );

        conn.query_row(&sql, params![staff_shift_id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .map_err(|e| format!("query staff cash breakdown totals: {e}"))?
    };

    // W4b-iii: cents-with-real-fallback shim (removed in 4e).
    let expenses: f64 = conn
        .query_row(
            "SELECT COALESCE(SUM(COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER))), 0)
             FROM shift_expenses WHERE staff_shift_id = ?1",
            params![staff_shift_id],
            |row| row.get::<_, i64>(0).map(|c| Cents::new(c).to_f64_dp2()),
        )
        .unwrap_or(0.0);

    // Wave 10 medium: cash refunds physically remove cash from the drawer
    // and must be deducted from the amount the staff returns at end of
    // shift. Card refunds don't touch the drawer, so we only sum
    // refund_method = 'cash'. Without this, a shift with a EUR 20 cash
    // refund had cashToReturn overstated by EUR 20 — the shift would
    // appear short by exactly the refund amount during reconciliation.
    // W4b-iii: cents-with-real-fallback shim (removed in 4e).
    //
    // Shared rule R2 (round 3, 01/10/2026): each cash refund is counted once,
    // by whoever handed it back. A drawer row (cashier, manager, server)
    // takes only the drawer's refunds (`refunds::refund_paid_by_drawer_sql`);
    // a courier row never takes one the drawer paid.
    let refund_is_cash = crate::refunds::refund_counts_as_cash_sql("pa", "op");
    let refund_paid_by_drawer = crate::refunds::refund_paid_by_drawer_sql("pa", "o");
    let handler_filter = if role_type == "driver" {
        format!("NOT {refund_paid_by_drawer}")
    } else {
        refund_paid_by_drawer
    };
    //
    // A courier row read from the courier's earnings takes none: the
    // earnings are already net of the refunds the courier handed back, so a
    // `driver_shift` refund booked under the driver's own shift came off
    // twice (round 3 review, 01/10/2026). The driver's own checkout
    // (`shifts::get_shift_summary` `amountToReturn`) reads the earnings the
    // same way and subtracts no refund either.
    let cash_refunds: f64 = if driver_totals_from_earnings {
        0.0
    } else {
        conn.query_row(
            &format!(
                "SELECT COALESCE(SUM(COALESCE(pa.amount_cents, CAST(ROUND(pa.amount * 100) AS INTEGER))), 0)
                 FROM payment_adjustments pa
                 LEFT JOIN order_payments op ON op.id = pa.payment_id
                 LEFT JOIN orders o ON o.id = pa.order_id
                 WHERE pa.staff_shift_id = ?1
                   AND pa.adjustment_type = 'refund'
                   AND {refund_is_cash}
                   AND {handler_filter}"
            ),
            params![staff_shift_id],
            |row| row.get::<_, i64>(0).map(|c| Cents::new(c).to_f64_dp2()),
        )
        .unwrap_or(0.0)
    };

    let (cash_to_return, kept_tips) = if role_type == "driver" {
        let (check_in, check_out, saved_expected): (String, Option<String>, Option<i64>) = conn
            .query_row(
                "SELECT check_in_time, check_out_time,
                        CASE WHEN status = 'closed' OR check_out_time IS NOT NULL THEN
                            COALESCE(expected_cash_amount_cents, CAST(ROUND(expected_cash_amount * 100) AS INTEGER))
                        END
                 FROM staff_shifts WHERE id = ?1",
                [staff_shift_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .map_err(|e| format!("load driver checkout window: {e}"))?;
        let tips = crate::shifts::compute_driver_shift_tip_total_in_window(
            conn,
            staff_shift_id,
            Some(&check_in),
            check_out.as_deref(),
        )?;
        let due = match saved_expected {
            Some(cents) => Cents::new(cents).to_f64_dp2(),
            None => crate::shifts::calculate_driver_return(
                opening_amount,
                cash_collected,
                expenses + cash_refunds,
                tips,
            ),
        };
        (due, tips)
    } else {
        (
            opening_amount + cash_collected - expenses - cash_refunds,
            0.0,
        )
    };

    let mut row = serde_json::json!({
        "roleType": role_type,
        "driverName": staff_name.unwrap_or_default(),
        "driverShiftId": staff_shift_id,
        "startingAmount": opening_amount,
        "cashCollected": cash_collected,
        "cardAmount": card_amount,
        "cashToReturn": cash_to_return,
        "cashRefunds": cash_refunds,
        "expenses": expenses,
    });
    if kept_tips > 0.0 {
        row["keptTips"] = serde_json::json!(kept_tips);
    }
    Ok(row)
}

fn shift_summary_row_to_cash_breakdown(row: &Value) -> Value {
    serde_json::json!({
        "roleType": row.get("role_type").and_then(Value::as_str).unwrap_or("driver"),
        "driverName": row.get("driver_name")
            .or_else(|| row.get("staff_name"))
            .and_then(Value::as_str)
            .unwrap_or_default(),
        "driverShiftId": row.get("shift_id").and_then(Value::as_str).unwrap_or_default(),
        "startingAmount": row.get("starting_amount").and_then(Value::as_f64).unwrap_or(0.0),
        "cashCollected": row.get("cash_collected").and_then(Value::as_f64).unwrap_or(0.0),
        "cardAmount": row.get("card_amount").and_then(Value::as_f64).unwrap_or(0.0),
        "cashToReturn": row.get("amount_to_return").and_then(Value::as_f64).unwrap_or(0.0),
        "expenses": row.get("expenses").and_then(Value::as_f64).unwrap_or(0.0),
    })
}

#[derive(Clone, Debug)]
struct ReportStaffShift {
    id: String,
    staff_id: String,
    staff_name: Option<String>,
    role_type: String,
    status: String,
    opening_cash: f64,
    closing_cash: Option<f64>,
    expected_cash: Option<f64>,
    cash_variance: Option<f64>,
    check_in_time: Option<String>,
    check_out_time: Option<String>,
}

#[derive(Clone)]
struct BuiltDateZReport {
    shift_id_for_db: Option<String>,
    shift_count: i64,
    branch_id: String,
    terminal_id: String,
    terminal_name: Option<String>,
    report_date: String,
    generated_at: String,
    gross_sales: f64,
    net_sales: f64,
    total_orders: i64,
    cash_sales: f64,
    card_sales: f64,
    twint_sales: f64,
    refunds_total: f64,
    voids_total: f64,
    discounts_total: f64,
    tips_total: f64,
    expenses_total: f64,
    total_variance: f64,
    total_opening: f64,
    total_closing: f64,
    total_expected: f64,
    payments_breakdown: Value,
    report_json: Value,
    gift_close: GiftCloseReport,
}

/// A report label is evidence about every amount in the snapshot, never a
/// preference. An absent/invalid contributor or mixed original units has no
/// single currency; even an empty report must not borrow today's store setting.
fn common_report_currency(values: impl IntoIterator<Item = Option<String>>) -> Option<String> {
    let mut currency: Option<String> = None;
    for value in values {
        let value = value.filter(|value| {
            value.len() == 3
                && value
                    .bytes()
                    .all(|character| character.is_ascii_uppercase())
        })?;
        if currency.as_ref().is_some_and(|known| known != &value) {
            return None;
        }
        currency = Some(value);
    }
    currency
}

fn report_shift_currency(conn: &Connection, shift_id: &str) -> Result<Option<String>, String> {
    let Some(currency) = crate::shifts::shift_summary_currency(conn, shift_id)? else {
        return Ok(None);
    };
    // Repair projections currently carry totals/version but no original unit.
    // A generic shift snapshot cannot prove the currency of that remote ledger.
    let uncertain: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM staff_shifts WHERE id=?1 AND
           (COALESCE(repair_orders_count,0)<>0 OR COALESCE(repair_tender_sales,0)<>0
            OR COALESCE(repair_cash_sales,0)<>0 OR COALESCE(repair_card_sales,0)<>0))
         OR EXISTS(SELECT 1 FROM payment_adjustments a
           LEFT JOIN order_payments p ON p.id=a.payment_id
           LEFT JOIN orders o ON o.id=p.order_id
           WHERE (a.staff_shift_id=?1 OR COALESCE(p.staff_shift_id,o.staff_shift_id)=?1)
             AND (p.currency IS NULL OR p.currency<>?2))",
            params![shift_id, currency],
            |row| row.get(0),
        )
        .map_err(|error| format!("read report shift currency evidence: {error}"))?;
    Ok((!uncertain).then_some(currency))
}

fn report_currency_from_staff(
    staff: &[Value],
    gift_close: &GiftCloseReport,
) -> Vec<Option<String>> {
    staff
        .iter()
        .map(|row| {
            row.get("currency")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .chain(
            gift_close
                .originals
                .iter()
                .map(|row| Some(row.currency.clone())),
        )
        .collect()
}

fn z_report_uncounted_movement_sql(row: &str, ids_key: &str) -> String {
    format!(
        "{row}.id NOT IN (
            SELECT counted.value FROM z_reports z,
              json_each(CASE WHEN json_valid(z.report_json) THEN z.report_json ELSE '{{}}' END,
                        '$.countedMovements.{ids_key}') counted
            WHERE (?3='' OR z.branch_id=?3)
              AND julianday(z.window_cutoff) <= julianday(?1)
              AND counted.type='text'
          )"
    )
}

fn z_report_older_movement_scope_sql(
    row: &str,
    ids_key: &str,
    lower_bound_mode: LowerBoundMode,
) -> String {
    let financial = business_day::order_financial_timestamp_expr("o");
    let movement_start = lower_bound_mode.sql_predicate(&format!("{row}.created_at"), "?1");
    let uncounted = z_report_uncounted_movement_sql(row, ids_key);
    // An order of the window keeps all its rows, including clock skew. The
    // frozen IDs distinguish those rows from money recorded after that Z.
    format!(
        "(julianday({financial}) <= julianday(?1)
          AND {movement_start}
          AND (?2 IS NULL OR julianday({row}.created_at) <= julianday(?2))
          AND (?3='' OR o.branch_id=?3 OR o.branch_id IS NULL)
          AND COALESCE(o.is_ghost,0)=0 AND COALESCE(o.is_test,0)=0
          AND COALESCE(o.order_context,'')<>'repair_settlement'
          AND {uncounted})"
    )
}

/// Date reports also include platform/unassigned orders and expenses/drawers
/// outside their staff list. Read the full scoped population, not the capped
/// order detail list, so an unseen legacy or mixed row cannot acquire a label.
fn report_window_currency(
    conn: &Connection,
    branch_id: &str,
    period_start: &str,
    cutoff_at: Option<&str>,
    lower_bound_mode: LowerBoundMode,
    mut values: Vec<Option<String>>,
) -> Result<Option<String>, String> {
    let financial = business_day::order_financial_timestamp_expr("o");
    let financial_start = lower_bound_mode.sql_predicate(&financial, "?1");
    let expense_start = lower_bound_mode.sql_predicate("created_at", "?1");
    let drawer_start = lower_bound_mode.sql_predicate("opened_at", "?1");
    let payout_start = lower_bound_mode.sql_predicate("sp.created_at", "?1");
    let older_payment = z_report_older_movement_scope_sql("p", "paymentIds", lower_bound_mode);
    let older_adjustment =
        z_report_older_movement_scope_sql("a", "adjustmentIds", lower_bound_mode);
    let history_terminal_id = db::get_setting(conn, "terminal", "terminal_id")
        .or_else(|| storage::get_credential("terminal_id"))
        .unwrap_or_default();
    let returned_history_payment = returned_reconstructed_history_sql("p", &history_terminal_id);
    let sql = format!(
        "WITH scoped_orders AS (
           SELECT o.id,o.currency FROM orders o WHERE {financial_start}
             AND (?2 IS NULL OR julianday({financial}) <= julianday(?2))
             AND (?3='' OR o.branch_id=?3 OR o.branch_id IS NULL)
             AND COALESCE(o.is_ghost,0)=0 AND COALESCE(o.is_test,0)=0
             AND COALESCE(o.order_context,'')<>'repair_settlement'
         )
         SELECT currency FROM scoped_orders
         UNION ALL SELECT p.currency FROM order_payments p JOIN scoped_orders o ON o.id=p.order_id
           WHERE p.status IN ('completed','refunded')
         UNION ALL SELECT p.currency FROM payment_adjustments a JOIN scoped_orders o ON o.id=a.order_id
           LEFT JOIN order_payments p ON p.id=a.payment_id
         UNION ALL SELECT p.currency FROM order_payments p JOIN orders o ON o.id=p.order_id
           WHERE {older_payment} AND p.status='completed'
             AND NOT (COALESCE(p.payment_origin,'')='sync_reconstructed' AND TRIM(COALESCE(p.remote_payment_id,''))='')
             AND NOT {returned_history_payment}
             AND (p.method<>'twint' OR p.currency='CHF')
             AND (p.method='twint' OR o.status NOT IN ('cancelled','canceled','refunded'))
         UNION ALL SELECT p.currency FROM payment_adjustments a JOIN orders o ON o.id=a.order_id
           LEFT JOIN order_payments p ON p.id=a.payment_id
           WHERE {older_adjustment} AND COALESCE(a.imported_remote,0)=0
             AND a.adjustment_type IN ('refund','void')
             AND o.status NOT IN ('cancelled','canceled','refunded')
         UNION ALL SELECT currency FROM shift_expenses WHERE {expense_start}
           AND (?2 IS NULL OR julianday(created_at) <= julianday(?2)) AND (?3='' OR branch_id=?3 OR branch_id IS NULL)
         UNION ALL SELECT currency FROM cash_drawer_sessions WHERE {drawer_start}
           AND (?2 IS NULL OR julianday(opened_at) <= julianday(?2)) AND (?3='' OR branch_id=?3 OR branch_id IS NULL)
         UNION ALL SELECT sp.currency FROM staff_payments sp LEFT JOIN staff_shifts ss ON ss.id=sp.cashier_shift_id
           WHERE {payout_start} AND (?2 IS NULL OR julianday(sp.created_at) <= julianday(?2))
             AND (?3='' OR ss.branch_id=?3 OR ss.branch_id IS NULL)"
    );
    let mut statement = conn
        .prepare(&sql)
        .map_err(|error| format!("prepare report currency: {error}"))?;
    let rows = statement
        .query_map(params![period_start, cutoff_at, branch_id], |row| {
            row.get::<_, Option<String>>(0)
        })
        .map_err(|error| format!("query report currency: {error}"))?;
    for row in rows {
        values.push(row.map_err(|error| format!("read report currency: {error}"))?);
    }
    Ok(common_report_currency(values))
}

/// Presentation evidence only: this remembered cache never admits a payment.
fn z_report_presentation_from_cache(
    modules: &Value,
    integrations: &Value,
    organization_id: &str,
    branch_id: &str,
    terminal_id: &str,
) -> Value {
    let scoped = !organization_id.is_empty()
        && !branch_id.is_empty()
        && !terminal_id.is_empty()
        && modules.get("organizationId").and_then(Value::as_str) == Some(organization_id)
        && modules.get("branchId").and_then(Value::as_str) == Some(branch_id)
        && modules.get("terminalId").and_then(Value::as_str) == Some(terminal_id);
    if !scoped {
        return serde_json::json!({});
    }
    let Some(enabled) = modules.get("apiModules").and_then(Value::as_array) else {
        return serde_json::json!({});
    };
    let has_module = |id: &str| {
        enabled
            .iter()
            .any(|m| m.get("module_id").and_then(Value::as_str) == Some(id))
    };
    // The printed Z leaves out dine-in without the tables module and delivery
    // without the delivery module (founder, 13/10/2026). Money is never hidden.
    let mut flags = serde_json::json!({
        "deliveryModuleEnabled": has_module("delivery"),
        "tablesModuleEnabled": has_module("tables"),
        "guestBillingModuleEnabled": has_module("guest_billing"),
        "roomsModuleEnabled": has_module("rooms"),
        "driveThroughModuleEnabled": has_module("drive_through"),
    });
    if !has_module("plugin_integrations") {
        flags["twintPluginEnabled"] = serde_json::json!(false);
    } else if integrations.get("success").and_then(Value::as_bool) == Some(true) {
        if let Some(plugins) = integrations.get("integrations").and_then(Value::as_array) {
            let twint_enabled = plugins.iter().any(|plugin| {
                plugin.get("plugin_id").and_then(Value::as_str) == Some("twint")
                    && plugin.get("branch_id").and_then(Value::as_str) == Some(branch_id)
                    && plugin.get("is_purchased").and_then(Value::as_bool) == Some(true)
                    && plugin.get("is_enabled").and_then(Value::as_bool) == Some(true)
                    && plugin
                        .pointer("/settings/target_terminal_id")
                        .map_or(true, |target| {
                            target.is_null() || target.as_str() == Some(terminal_id)
                        })
            });
            flags["twintPluginEnabled"] = serde_json::json!(twint_enabled);
        }
    }
    flags
}

fn load_z_report_presentation(db: &DbState, conn: &Connection, report_branch: &str) -> Value {
    let setting = |key: &str| {
        db::get_setting(conn, "terminal", key)
            .or_else(|| storage::get_credential(key))
            .unwrap_or_default()
    };
    let organization_id = setting("organization_id");
    let branch_id = setting("branch_id");
    // Managed API identity is canonical even when legacy display settings differ.
    let terminal_id = ["pos_api_key", "api_key"]
        .iter()
        .find_map(|key| crate::api::extract_terminal_id_from_connection_string(&setting(key)))
        .unwrap_or_else(|| setting("terminal_id"));
    if report_branch != branch_id {
        return serde_json::json!({});
    }
    let modules = crate::core_helpers::read_module_cache(db).unwrap_or(Value::Null);
    let integrations = db::get_setting(conn, "local", "admin_api_get::/api/pos/integrations")
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|cache| cache.get("data").cloned())
        .unwrap_or(Value::Null);
    z_report_presentation_from_cache(
        &modules,
        &integrations,
        &organization_id,
        &branch_id,
        &terminal_id,
    )
}

fn normalize_order_type(value: &str) -> String {
    match value {
        "dine_in" => "dine-in".to_string(),
        "takeaway" => "pickup".to_string(),
        other => other.to_string(),
    }
}

fn display_staff_name(shift: &ReportStaffShift) -> String {
    shift
        .staff_name
        .clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| shift.staff_id.clone())
}

fn ensure_staff_payments_table(conn: &Connection) {
    let _ = crate::shifts::ensure_staff_payments_table(conn);
}

fn drawer_money_cents_expr(alias: Option<&str>, column: &str) -> String {
    let column_ref = alias
        .map(|alias| format!("{alias}.{column}"))
        .unwrap_or_else(|| column.to_string());
    let cents_ref = alias
        .map(|alias| format!("{alias}.{column}_cents"))
        .unwrap_or_else(|| format!("{column}_cents"));
    format!("COALESCE({cents_ref}, CAST(ROUND({column_ref} * 100) AS INTEGER), 0)")
}

fn drawer_expected_cents_expr(alias: Option<&str>) -> String {
    let col = |name: &str| {
        alias
            .map(|alias| format!("{alias}.{name}"))
            .unwrap_or_else(|| name.to_string())
    };
    format!(
        "COALESCE(
            {expected_cents},
            CAST(ROUND({expected_amount} * 100) AS INTEGER),
            {opening}
              + {cash_sales}
              - {refunds}
              - {expenses}
              - {staff_payments}
              - {drops}
              - {driver_given}
              + {driver_returned}
        )",
        expected_cents = col("expected_amount_cents"),
        expected_amount = col("expected_amount"),
        opening = drawer_money_cents_expr(alias, "opening_amount"),
        cash_sales = drawer_money_cents_expr(alias, "total_cash_sales"),
        refunds = drawer_money_cents_expr(alias, "total_refunds"),
        expenses = drawer_money_cents_expr(alias, "total_expenses"),
        staff_payments = drawer_money_cents_expr(alias, "total_staff_payments"),
        drops = drawer_money_cents_expr(alias, "cash_drops"),
        driver_given = drawer_money_cents_expr(alias, "driver_cash_given"),
        driver_returned = drawer_money_cents_expr(alias, "driver_cash_returned"),
    )
}

fn load_staff_expense_items(conn: &Connection, shift_id: &str) -> Result<Vec<Value>, String> {
    let mut stmt = conn
        .prepare(
            // W4b-iii: cents-with-real-fallback shim (removed in 4e).
            "SELECT id, expense_type,
                    COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER), 0),
                    description, created_at
             FROM shift_expenses
             WHERE staff_shift_id = ?1
               AND (expense_type IS NULL OR expense_type != 'staff_payment')
             ORDER BY created_at ASC",
        )
        .map_err(|e| format!("prepare staff expense items: {e}"))?;

    let items = stmt
        .query_map(params![shift_id], |row| {
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "expenseType": row.get::<_, Option<String>>(1)?,
                "amount": Cents::new(row.get::<_, i64>(2)?).to_f64_dp2(),
                "description": row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                "createdAt": row.get::<_, Option<String>>(4)?,
            }))
        })
        .map_err(|e| format!("query staff expense items: {e}"))?
        .filter_map(|row| row.ok())
        .collect::<Vec<_>>();

    Ok(items)
}

fn load_staff_payment_items(
    conn: &Connection,
    shift: &ReportStaffShift,
) -> Result<Vec<Value>, String> {
    ensure_staff_payments_table(conn);

    if matches!(shift.role_type.as_str(), "cashier" | "manager") {
        let mut stmt = conn
            .prepare(
                "SELECT sp.id, sp.amount, sp.payment_type, sp.notes, sp.created_at,
                        (SELECT ss.staff_name
                         FROM staff_shifts ss
                         WHERE ss.staff_id = sp.paid_to_staff_id
                         ORDER BY ss.check_in_time DESC
                         LIMIT 1),
                        (SELECT ss.role_type
                         FROM staff_shifts ss
                         WHERE ss.staff_id = sp.paid_to_staff_id
                         ORDER BY ss.check_in_time DESC
                         LIMIT 1), sp.currency
                 FROM staff_payments sp
                 WHERE sp.cashier_shift_id = ?1
                 ORDER BY sp.created_at ASC",
            )
            .map_err(|e| format!("prepare cashier staff payments: {e}"))?;

        let payments = stmt
            .query_map(params![shift.id.as_str()], |row| {
                Ok(serde_json::json!({
                    "id": row.get::<_, String>(0)?,
                    "amount": row.get::<_, f64>(1)?,
                    "type": row.get::<_, Option<String>>(2)?,
                    "notes": row.get::<_, Option<String>>(3)?,
                    "createdAt": row.get::<_, Option<String>>(4)?,
                    "staffName": row.get::<_, Option<String>>(5)?,
                    "role": row.get::<_, Option<String>>(6)?,
                    "currency": row.get::<_, Option<String>>(7)?,
                }))
            })
            .map_err(|e| format!("query cashier staff payments: {e}"))?
            .filter_map(|row| row.ok())
            .collect::<Vec<_>>();

        return Ok(payments);
    }

    let mut stmt = conn
        .prepare(
            "SELECT sp.id, sp.amount, sp.payment_type, sp.notes, sp.created_at,
                    (SELECT ss.staff_name
                     FROM staff_shifts ss
                     WHERE ss.staff_id = sp.paid_to_staff_id
                     ORDER BY ss.check_in_time DESC
                     LIMIT 1),
                    (SELECT ss.role_type
                     FROM staff_shifts ss
                     WHERE ss.staff_id = sp.paid_to_staff_id
                     ORDER BY ss.check_in_time DESC
                     LIMIT 1), sp.currency
             FROM staff_payments sp
             WHERE sp.paid_to_staff_id = ?1
               AND (?2 IS NULL OR julianday(sp.created_at) >= julianday(?2))
               AND (?3 IS NULL OR julianday(sp.created_at) <= julianday(?3))
             ORDER BY sp.created_at ASC",
        )
        .map_err(|e| format!("prepare received staff payments: {e}"))?;

    let payments = stmt
        .query_map(
            params![
                shift.staff_id.as_str(),
                shift.check_in_time.as_deref(),
                shift.check_out_time.as_deref()
            ],
            |row| {
                Ok(serde_json::json!({
                    "id": row.get::<_, String>(0)?,
                    "amount": row.get::<_, f64>(1)?,
                    "type": row.get::<_, Option<String>>(2)?,
                    "notes": row.get::<_, Option<String>>(3)?,
                    "createdAt": row.get::<_, Option<String>>(4)?,
                    "staffName": row.get::<_, Option<String>>(5)?,
                    "role": row.get::<_, Option<String>>(6)?,
                    "currency": row.get::<_, Option<String>>(7)?,
                }))
            },
        )
        .map_err(|e| format!("query received staff payments: {e}"))?
        .filter_map(|row| row.ok())
        .collect::<Vec<_>>();

    Ok(payments)
}

fn load_staff_drawer_snapshot(conn: &Connection, shift_id: &str) -> Result<Option<Value>, String> {
    let expected_expr = drawer_expected_cents_expr(None);
    conn.query_row(
        &format!(
            // W4b-iii: cents-with-real-fallback shim on 10 monetary cols.
            "SELECT
                COALESCE(opening_amount_cents, CAST(ROUND(opening_amount * 100) AS INTEGER), 0),
                {expected_expr},
                COALESCE(closing_amount_cents, CAST(ROUND(closing_amount * 100) AS INTEGER)),
                COALESCE(variance_amount_cents, CAST(ROUND(variance_amount * 100) AS INTEGER)),
                COALESCE(total_cash_sales_cents, CAST(ROUND(total_cash_sales * 100) AS INTEGER), 0),
                COALESCE(total_card_sales_cents, CAST(ROUND(total_card_sales * 100) AS INTEGER), 0),
                COALESCE(cash_drops_cents, CAST(ROUND(cash_drops * 100) AS INTEGER), 0),
                COALESCE(driver_cash_returned_cents, CAST(ROUND(driver_cash_returned * 100) AS INTEGER), 0),
                COALESCE(driver_cash_given_cents, CAST(ROUND(driver_cash_given * 100) AS INTEGER), 0),
                COALESCE(total_staff_payments_cents, CAST(ROUND(total_staff_payments * 100) AS INTEGER), 0)
         FROM cash_drawer_sessions
         WHERE staff_shift_id = ?1"
        ),
        params![shift_id],
        |row| {
            Ok(serde_json::json!({
                "opening": Cents::new(row.get::<_, i64>(0).unwrap_or(0)).to_f64_dp2(),
                "expected": row.get::<_, Option<i64>>(1)?.map(|c| Cents::new(c).to_f64_dp2()),
                "closing": row.get::<_, Option<i64>>(2)?.map(|c| Cents::new(c).to_f64_dp2()),
                "variance": row.get::<_, Option<i64>>(3)?.map(|c| Cents::new(c).to_f64_dp2()),
                "cashSales": Cents::new(row.get::<_, i64>(4).unwrap_or(0)).to_f64_dp2(),
                "cardSales": Cents::new(row.get::<_, i64>(5).unwrap_or(0)).to_f64_dp2(),
                "drops": Cents::new(row.get::<_, i64>(6).unwrap_or(0)).to_f64_dp2(),
                "driverCashReturned": Cents::new(row.get::<_, i64>(7).unwrap_or(0)).to_f64_dp2(),
                "driverCashGiven": Cents::new(row.get::<_, i64>(8).unwrap_or(0)).to_f64_dp2(),
                "staffPayments": Cents::new(row.get::<_, i64>(9).unwrap_or(0)).to_f64_dp2(),
            }))
        },
    )
    .optional()
    .map_err(|e| format!("query staff drawer snapshot: {e}"))
}

fn load_drawer_rows_for_period(
    conn: &Connection,
    period_start: &str,
    cutoff_at: Option<&str>,
    lower_bound_mode: LowerBoundMode,
    branch_id: &str,
) -> Result<Vec<Value>, String> {
    let opened_at_predicate = lower_bound_mode.sql_predicate("cds.opened_at", "?1");
    let expected_expr = drawer_expected_cents_expr(Some("cds"));
    let mut stmt = conn
        .prepare(&format!(
            // W4b-iii: cents-with-real-fallback shim on 10 monetary cols.
            "SELECT cds.id, cds.staff_shift_id, ss.staff_name,
                    COALESCE(cds.opening_amount_cents, CAST(ROUND(cds.opening_amount * 100) AS INTEGER), 0),
                    {expected_expr},
                    COALESCE(cds.closing_amount_cents, CAST(ROUND(cds.closing_amount * 100) AS INTEGER)),
                    COALESCE(cds.variance_amount_cents, CAST(ROUND(cds.variance_amount * 100) AS INTEGER)),
                    COALESCE(cds.total_cash_sales_cents, CAST(ROUND(cds.total_cash_sales * 100) AS INTEGER), 0),
                    COALESCE(cds.total_card_sales_cents, CAST(ROUND(cds.total_card_sales * 100) AS INTEGER), 0),
                    COALESCE(cds.driver_cash_given_cents, CAST(ROUND(cds.driver_cash_given * 100) AS INTEGER), 0),
                    COALESCE(cds.driver_cash_returned_cents, CAST(ROUND(cds.driver_cash_returned * 100) AS INTEGER), 0),
                    COALESCE(cds.cash_drops_cents, CAST(ROUND(cds.cash_drops * 100) AS INTEGER), 0),
                    COALESCE(cds.total_staff_payments_cents, CAST(ROUND(cds.total_staff_payments * 100) AS INTEGER), 0),
                    cds.opened_at, cds.closed_at, cds.reconciled, cds.terminal_id, COALESCE(ss.repair_cash_sales, 0)
             FROM cash_drawer_sessions cds
             LEFT JOIN staff_shifts ss ON ss.id = cds.staff_shift_id
             WHERE {opened_at_predicate}
               AND (?2 IS NULL OR julianday(cds.opened_at) <= julianday(?2))
               AND (?3 = '' OR cds.branch_id = ?3 OR cds.branch_id IS NULL)
              ORDER BY cds.opened_at ASC"
        ))
        .map_err(|e| format!("prepare drawer rows for period: {e}"))?;

    let rows = stmt
        .query_map(params![period_start, cutoff_at, branch_id], |row| {
            let closed_at = row.get::<_, Option<String>>(14)?;
            let reconciled = row.get::<_, i64>(15).unwrap_or(0) != 0;
            let repair_cents = Cents::round_half_even(row.get::<_, f64>(17)?).as_i64();
            let open_repair_cents = if closed_at.is_none() && !reconciled { repair_cents } else { 0 };
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "staffShiftId": row.get::<_, String>(1)?,
                "staffName": row.get::<_, Option<String>>(2)?,
                "opening": Cents::new(row.get::<_, i64>(3).unwrap_or(0)).to_f64_dp2(),
                "expected": row.get::<_, Option<i64>>(4)?.map(|c| Cents::new(c + open_repair_cents).to_f64_dp2()),
                "closing": row.get::<_, Option<i64>>(5)?.map(|c| Cents::new(c).to_f64_dp2()),
                "variance": row.get::<_, Option<i64>>(6)?.map(|c| Cents::new(c).to_f64_dp2()),
                "cashSales": Cents::new(row.get::<_, i64>(7).unwrap_or(0) + open_repair_cents).to_f64_dp2(),
                "repairCash": Cents::new(repair_cents).to_f64_dp2(),
                "cardSales": Cents::new(row.get::<_, i64>(8).unwrap_or(0)).to_f64_dp2(),
                "driverCashGiven": Cents::new(row.get::<_, i64>(9).unwrap_or(0)).to_f64_dp2(),
                "driverCashReturned": Cents::new(row.get::<_, i64>(10).unwrap_or(0)).to_f64_dp2(),
                "drops": Cents::new(row.get::<_, i64>(11).unwrap_or(0)).to_f64_dp2(),
                "staffPayments": Cents::new(row.get::<_, i64>(12).unwrap_or(0)).to_f64_dp2(),
                "openedAt": row.get::<_, Option<String>>(13)?,
                "closedAt": closed_at,
                "reconciled": reconciled,
                "terminalId": row.get::<_, Option<String>>(16)?,
            }))
        })
        .map_err(|e| format!("query drawer rows for period: {e}"))?
        .filter_map(|row| row.ok())
        .collect::<Vec<_>>();

    Ok(rows)
}

fn money_in_drawer_from_rows(drawer_rows: &[Value]) -> f64 {
    let mut latest_by_terminal = HashMap::<String, f64>::new();
    for drawer in drawer_rows {
        let terminal_id = drawer
            .get("terminalId")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("__default_terminal__")
            .to_string();
        let amount = drawer
            .get("closing")
            .and_then(Value::as_f64)
            .unwrap_or_else(|| {
                drawer
                    .get("expected")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
                    + drawer
                        .get("variance")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0)
            });
        latest_by_terminal.insert(terminal_id, amount);
    }
    latest_by_terminal.values().sum()
}

fn opening_in_drawer_from_rows(drawer_rows: &[Value]) -> f64 {
    let mut first_by_terminal = HashMap::<String, f64>::new();
    for drawer in drawer_rows {
        let terminal_id = drawer
            .get("terminalId")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("__default_terminal__")
            .to_string();
        first_by_terminal
            .entry(terminal_id)
            .or_insert_with(|| drawer.get("opening").and_then(Value::as_f64).unwrap_or(0.0));
    }
    first_by_terminal.values().sum()
}

fn load_drawer_rows_for_shift(conn: &Connection, shift_id: &str) -> Result<Vec<Value>, String> {
    let expected_expr = drawer_expected_cents_expr(Some("cds"));
    let mut stmt = conn
        .prepare(&format!(
            // W4b-iii: cents-with-real-fallback shim on 10 monetary cols.
            "SELECT cds.id, cds.staff_shift_id, ss.staff_name,
                    COALESCE(cds.opening_amount_cents, CAST(ROUND(cds.opening_amount * 100) AS INTEGER), 0),
                    {expected_expr},
                    COALESCE(cds.closing_amount_cents, CAST(ROUND(cds.closing_amount * 100) AS INTEGER)),
                    COALESCE(cds.variance_amount_cents, CAST(ROUND(cds.variance_amount * 100) AS INTEGER)),
                    COALESCE(cds.total_cash_sales_cents, CAST(ROUND(cds.total_cash_sales * 100) AS INTEGER), 0),
                    COALESCE(cds.total_card_sales_cents, CAST(ROUND(cds.total_card_sales * 100) AS INTEGER), 0),
                    COALESCE(cds.driver_cash_given_cents, CAST(ROUND(cds.driver_cash_given * 100) AS INTEGER), 0),
                    COALESCE(cds.driver_cash_returned_cents, CAST(ROUND(cds.driver_cash_returned * 100) AS INTEGER), 0),
                    COALESCE(cds.cash_drops_cents, CAST(ROUND(cds.cash_drops * 100) AS INTEGER), 0),
                    COALESCE(cds.total_staff_payments_cents, CAST(ROUND(cds.total_staff_payments * 100) AS INTEGER), 0),
                    cds.opened_at, cds.closed_at, cds.reconciled
             FROM cash_drawer_sessions cds
             LEFT JOIN staff_shifts ss ON ss.id = cds.staff_shift_id
             WHERE cds.staff_shift_id = ?1
             ORDER BY cds.opened_at ASC"
        ))
        .map_err(|e| format!("prepare drawer rows for shift: {e}"))?;

    let rows = stmt
        .query_map(params![shift_id], |row| {
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "staffShiftId": row.get::<_, String>(1)?,
                "staffName": row.get::<_, Option<String>>(2)?,
                "opening": Cents::new(row.get::<_, i64>(3).unwrap_or(0)).to_f64_dp2(),
                "expected": row.get::<_, Option<i64>>(4)?.map(|c| Cents::new(c).to_f64_dp2()),
                "closing": row.get::<_, Option<i64>>(5)?.map(|c| Cents::new(c).to_f64_dp2()),
                "variance": row.get::<_, Option<i64>>(6)?.map(|c| Cents::new(c).to_f64_dp2()),
                "cashSales": Cents::new(row.get::<_, i64>(7).unwrap_or(0)).to_f64_dp2(),
                "cardSales": Cents::new(row.get::<_, i64>(8).unwrap_or(0)).to_f64_dp2(),
                "driverCashGiven": Cents::new(row.get::<_, i64>(9).unwrap_or(0)).to_f64_dp2(),
                "driverCashReturned": Cents::new(row.get::<_, i64>(10).unwrap_or(0)).to_f64_dp2(),
                "drops": Cents::new(row.get::<_, i64>(11).unwrap_or(0)).to_f64_dp2(),
                "staffPayments": Cents::new(row.get::<_, i64>(12).unwrap_or(0)).to_f64_dp2(),
                "openedAt": row.get::<_, Option<String>>(13)?,
                "closedAt": row.get::<_, Option<String>>(14)?,
                "reconciled": row.get::<_, i64>(15).unwrap_or(0) != 0,
            }))
        })
        .map_err(|e| format!("query drawer rows for shift: {e}"))?
        .filter_map(|row| row.ok())
        .collect::<Vec<_>>();

    Ok(rows)
}

fn load_sales_by_type_for_period(
    conn: &Connection,
    branch_id: &str,
    period_start: &str,
    cutoff_at: Option<&str>,
    lower_bound_mode: LowerBoundMode,
) -> Result<Value, String> {
    let financial_expr = business_day::order_financial_timestamp_expr("o");
    let financial_predicate = lower_bound_mode.sql_predicate(&financial_expr, "?1");
    let older_payment_scope =
        z_report_older_movement_scope_sql("op", "paymentIds", lower_bound_mode);
    let history_terminal = db::get_setting(conn, "terminal", "terminal_id")
        .or_else(|| storage::get_credential("terminal_id"))
        .unwrap_or_default();
    let returned_history_payment = returned_reconstructed_history_sql("op", &history_terminal);
    // W4b-iii: cents-with-real-fallback shim (removed in 4e).
    let sql = format!(
        "SELECT
            CASE
                WHEN COALESCE(o.order_type, 'dine-in') = 'delivery' THEN 'delivery'
                ELSE 'instore'
            END AS bucket,
            op.method,
            COUNT(DISTINCT o.id),
            COALESCE(SUM(COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER))), 0)
         FROM order_payments op
         JOIN orders o ON o.id = op.order_id
         WHERE (({financial_predicate}
           AND (?2 IS NULL OR julianday({financial_expr}) <= julianday(?2)))
           OR {older_payment_scope})
           AND (?3 = '' OR o.branch_id = ?3 OR o.branch_id IS NULL)
           AND NOT {returned_history_payment}
           AND (op.status = 'completed' AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = ''))
           AND COALESCE(o.is_ghost, 0) = 0
           AND COALESCE(o.is_test, 0) = 0
           AND COALESCE(o.order_context, '') <> 'repair_settlement'
           AND o.status NOT IN ('cancelled', 'canceled', 'refunded')
         GROUP BY bucket, op.method"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("prepare sales by type for period: {e}"))?;

    let mut instore_cash = (0_i64, 0.0_f64);
    let mut instore_card = (0_i64, 0.0_f64);
    let mut delivery_cash = (0_i64, 0.0_f64);
    let mut delivery_card = (0_i64, 0.0_f64);

    let rows = stmt
        .query_map(params![period_start, cutoff_at, branch_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                Cents::new(row.get::<_, i64>(3)?).to_f64_dp2(),
            ))
        })
        .map_err(|e| format!("query sales by type for period: {e}"))?;

    for row in rows.flatten() {
        let (bucket, method, count, total) = row;
        match (bucket.as_str(), method.as_str()) {
            ("delivery", "cash") => delivery_cash = (count, total),
            ("delivery", "card") => delivery_card = (count, total),
            ("instore", "cash") => instore_cash = (count, total),
            ("instore", "card") => instore_card = (count, total),
            _ => {}
        }
    }

    Ok(serde_json::json!({
        "instore": {
            "cash": { "count": instore_cash.0, "total": instore_cash.1 },
            "card": { "count": instore_card.0, "total": instore_card.1 },
        },
        "delivery": {
            "cash": { "count": delivery_cash.0, "total": delivery_cash.1 },
            "card": { "count": delivery_card.0, "total": delivery_card.1 },
        },
    }))
}

fn load_sales_by_type_for_shift(conn: &Connection, shift_id: &str) -> Result<Value, String> {
    let history_terminal = db::get_setting(conn, "terminal", "terminal_id")
        .or_else(|| storage::get_credential("terminal_id"))
        .unwrap_or_default();
    let returned_history_payment = returned_reconstructed_history_sql("op", &history_terminal);
    let mut stmt = conn
        .prepare(&format!(
            // W4b-iii: cents-with-real-fallback shim (removed in 4e).
            "SELECT
                CASE
                    WHEN COALESCE(o.order_type, 'dine-in') = 'delivery' THEN 'delivery'
                    ELSE 'instore'
                END AS bucket,
                op.method,
                COUNT(DISTINCT o.id),
                COALESCE(SUM(COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER))), 0)
             FROM order_payments op
             JOIN orders o ON o.id = op.order_id
             WHERE COALESCE(op.staff_shift_id, o.staff_shift_id) = ?1
               AND NOT {returned_history_payment}
               AND (op.status = 'completed' AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = ''))
               AND COALESCE(o.is_ghost, 0) = 0
               AND COALESCE(o.is_test, 0) = 0
               AND COALESCE(o.order_context, '') <> 'repair_settlement'
               AND o.status NOT IN ('cancelled', 'canceled')
             GROUP BY bucket, op.method",
        ))
        .map_err(|e| format!("prepare sales by type for shift: {e}"))?;

    let mut instore_cash = (0_i64, 0.0_f64);
    let mut instore_card = (0_i64, 0.0_f64);
    let mut delivery_cash = (0_i64, 0.0_f64);
    let mut delivery_card = (0_i64, 0.0_f64);

    let rows = stmt
        .query_map(params![shift_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                Cents::new(row.get::<_, i64>(3)?).to_f64_dp2(),
            ))
        })
        .map_err(|e| format!("query sales by type for shift: {e}"))?;

    for row in rows.flatten() {
        let (bucket, method, count, total) = row;
        match (bucket.as_str(), method.as_str()) {
            ("delivery", "cash") => delivery_cash = (count, total),
            ("delivery", "card") => delivery_card = (count, total),
            ("instore", "cash") => instore_cash = (count, total),
            ("instore", "card") => instore_card = (count, total),
            _ => {}
        }
    }

    Ok(serde_json::json!({
        "instore": {
            "cash": { "count": instore_cash.0, "total": instore_cash.1 },
            "card": { "count": instore_card.0, "total": instore_card.1 },
        },
        "delivery": {
            "cash": { "count": delivery_cash.0, "total": delivery_cash.1 },
            "card": { "count": delivery_card.0, "total": delivery_card.1 },
        },
    }))
}

fn load_non_driver_order_totals(
    conn: &Connection,
    shift: &ReportStaffShift,
) -> Result<(i64, f64, f64, f64), String> {
    let collector_terminal: Option<String> = conn
        .query_row(
            "SELECT terminal_id FROM staff_shifts WHERE id=?1",
            [&shift.id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| format!("read report collector terminal: {e}"))?
        .flatten();
    let terminal = collector_terminal.unwrap_or_default();
    let returned_history_order = returned_history_order_filter_sql(&terminal);
    let returned_history_payment = returned_reconstructed_history_sql("op", &terminal);
    let financial_expr = business_day::order_financial_timestamp_expr("o");
    let shift_start = shift
        .check_in_time
        .as_deref()
        .unwrap_or(business_day::EPOCH_RFC3339);
    // Gap review P0-03: per-staff totals must agree with the day-level
    // aggregates — a live never-settled tab's money was not collected on
    // this shift and must not appear in the staff section either.
    let staff_open_tab = business_day::open_unsettled_table_tab_expr("o");
    // A payment set aside as a possible duplicate is money nowhere, so it
    // never puts an order in the section of the shift that took it (fix
    // review 30/09/2026): the order is attributed as if it did not exist.
    let set_aside = crate::payment_review::set_aside_payment_sql("op");
    // W4b-iii: cents-with-real-fallback shim (removed in 4e).
    let order_scope_sql = format!(
        "SELECT COUNT(*), COALESCE(SUM(order_total_cents), 0)
         FROM (
            SELECT o.id, MAX(COALESCE(o.total_amount_cents, CAST(ROUND(o.total_amount * 100) AS INTEGER), 0)) AS order_total_cents
            FROM orders o
            LEFT JOIN order_payments op ON op.order_id = o.id AND NOT {set_aside}
            WHERE COALESCE(op.staff_shift_id, o.staff_shift_id) = ?1
              AND julianday({financial_expr}) >= julianday(?2)
              AND (?3 IS NULL OR julianday({financial_expr}) <= julianday(?3))
              AND COALESCE(o.is_ghost, 0) = 0
              AND COALESCE(o.is_test, 0) = 0
              AND COALESCE(o.order_context, '') <> 'repair_settlement'
              AND o.status NOT IN ('cancelled', 'canceled', 'refunded')
              AND NOT {staff_open_tab}
              AND {returned_history_order}
              {}
              AND NOT EXISTS (
                    SELECT 1 FROM driver_earnings de WHERE de.order_id = o.id
              )
            GROUP BY o.id
         )",
        role_order_type_filter_sql(&shift.role_type, "o")
    );

    let (order_count, total_amount): (i64, f64) = conn
        .query_row(
            &order_scope_sql,
            params![
                shift.id.as_str(),
                shift_start,
                shift.check_out_time.as_deref()
            ],
            |row| Ok((row.get(0)?, Cents::new(row.get::<_, i64>(1)?).to_f64_dp2())),
        )
        .map_err(|e| format!("query non-driver order totals: {e}"))?;

    // W4b-iii: cents-with-real-fallback shim (removed in 4e).
    let payment_sql = format!(
        "SELECT
            COALESCE(SUM(CASE WHEN (op.status = 'completed' AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = '')) AND op.method = 'cash' THEN COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER)) ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN (op.status = 'completed' AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = '')) AND op.method = 'card' THEN COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER)) ELSE 0 END), 0)
         FROM orders o
         LEFT JOIN order_payments op ON op.order_id = o.id
         WHERE COALESCE(op.staff_shift_id, o.staff_shift_id) = ?1
           AND julianday({financial_expr}) >= julianday(?2)
           AND (?3 IS NULL OR julianday({financial_expr}) <= julianday(?3))
           AND NOT {returned_history_payment}
           AND {returned_history_order}
           AND COALESCE(o.is_ghost, 0) = 0
           AND COALESCE(o.is_test, 0) = 0
           AND COALESCE(o.order_context, '') <> 'repair_settlement'
           AND o.status NOT IN ('cancelled', 'canceled', 'refunded')
           {}
           AND NOT EXISTS (
                SELECT 1 FROM driver_earnings de WHERE de.order_id = o.id
           )",
        role_order_type_filter_sql(&shift.role_type, "o")
    );

    let (cash_amount, card_amount): (f64, f64) = conn
        .query_row(
            &payment_sql,
            params![
                shift.id.as_str(),
                shift_start,
                shift.check_out_time.as_deref()
            ],
            |row| {
                Ok((
                    Cents::new(row.get::<_, i64>(0)?).to_f64_dp2(),
                    Cents::new(row.get::<_, i64>(1)?).to_f64_dp2(),
                ))
            },
        )
        .map_err(|e| format!("query non-driver payment totals: {e}"))?;

    Ok((order_count, cash_amount, card_amount, total_amount))
}

#[allow(clippy::type_complexity)]
fn load_driver_order_totals(
    conn: &Connection,
    shift_id: &str,
) -> Result<(i64, i64, i64, f64, f64, f64, f64, f64), String> {
    // W4b-iii: cents-with-real-fallback shim on 4 monetary SUM cols.
    conn.query_row(
        "SELECT
            COALESCE(SUM(CASE
                WHEN o.id IS NULL OR o.status NOT IN ('cancelled', 'canceled', 'refunded') THEN 1
                ELSE 0
            END), 0),
            COALESCE(SUM(CASE
                WHEN o.id IS NULL OR o.status IN ('completed', 'delivered') THEN 1
                ELSE 0
            END), 0),
            COALESCE(SUM(CASE
                WHEN o.id IS NOT NULL AND o.status IN ('cancelled', 'canceled', 'refunded') THEN 1
                ELSE 0
            END), 0),
            COALESCE(SUM(CASE
                WHEN o.id IS NULL OR o.status NOT IN ('cancelled', 'canceled', 'refunded')
                    THEN COALESCE(de.total_earning_cents, CAST(ROUND(de.total_earning * 100) AS INTEGER))
                        + MAX(
                            COALESCE(o.tip_amount_cents, CAST(ROUND(o.tip_amount * 100) AS INTEGER), 0)
                                - COALESCE(de.tip_amount_cents, CAST(ROUND(de.tip_amount * 100) AS INTEGER), 0),
                            0
                        )
                ELSE 0
            END), 0),
            COALESCE(SUM(CASE
                WHEN o.id IS NULL OR o.status NOT IN ('cancelled', 'canceled', 'refunded')
                    THEN MAX(
                        COALESCE(de.tip_amount_cents, CAST(ROUND(de.tip_amount * 100) AS INTEGER), 0),
                        COALESCE(o.tip_amount_cents, CAST(ROUND(o.tip_amount * 100) AS INTEGER), 0)
                    )
                ELSE 0
            END), 0),
            COALESCE(SUM(CASE
                WHEN o.id IS NULL OR o.status NOT IN ('cancelled', 'canceled', 'refunded')
                    THEN COALESCE(de.cash_collected_cents, CAST(ROUND(de.cash_collected * 100) AS INTEGER))
                ELSE 0
            END), 0),
            COALESCE(SUM(CASE
                WHEN o.id IS NULL OR o.status NOT IN ('cancelled', 'canceled', 'refunded')
                    THEN COALESCE(de.card_amount_cents, CAST(ROUND(de.card_amount * 100) AS INTEGER))
                ELSE 0
            END), 0),
            COALESCE(SUM(CASE
                WHEN o.id IS NULL OR o.status NOT IN ('cancelled', 'canceled', 'refunded')
                    THEN COALESCE(o.total_amount_cents,
                                  CAST(ROUND(o.total_amount * 100) AS INTEGER),
                                  CAST(ROUND((de.cash_collected + de.card_amount) * 100) AS INTEGER))
                ELSE 0
            END), 0)
         FROM driver_earnings de
         LEFT JOIN orders o ON o.id = de.order_id
         WHERE de.staff_shift_id = ?1
           AND (o.id IS NULL OR COALESCE(o.is_ghost, 0) = 0)",
        params![shift_id],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                Cents::new(row.get::<_, i64>(3)?).to_f64_dp2(),
                Cents::new(row.get::<_, i64>(4)?).to_f64_dp2(),
                Cents::new(row.get::<_, i64>(5)?).to_f64_dp2(),
                Cents::new(row.get::<_, i64>(6)?).to_f64_dp2(),
                Cents::new(row.get::<_, i64>(7)?).to_f64_dp2(),
            ))
        },
    )
    .map_err(|e| format!("query driver order totals: {e}"))
}

fn load_non_driver_order_details(
    conn: &Connection,
    shift: &ReportStaffShift,
) -> Result<(Vec<Value>, bool), String> {
    let financial_expr = business_day::order_financial_timestamp_expr("o2");
    let shift_start = shift
        .check_in_time
        .as_deref()
        .unwrap_or(business_day::EPOCH_RFC3339);
    // W6: `orders.payment_method` was dropped in migration v55. Derive
    // the method inline from `order_payments` using the same semantic as
    // `payments::derive_payment_method` — multi-method = "split"; one
    // method = that method; no rows = "pending". Inline as
    // a subquery (not a Rust post-process) because this query already
    // joins across order and payment tables and we want to keep the
    // classification deterministic per SELECT pass.
    // A set-aside payment never lists the order under the shift that took it.
    let set_aside = crate::payment_review::set_aside_payment_sql("op");
    let detail_sql = format!(
        "SELECT o.id,
                COALESCE(NULLIF(TRIM(o.order_number), ''), o.id),
                COALESCE(o.order_type, 'dine-in'),
                o.table_number,
                o.delivery_address,
                COALESCE(o.total_amount, 0),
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
                ), 'pending') AS payment_method,
                o.payment_status,
                o.status,
                o.created_at
         FROM orders o
         WHERE o.id IN (
            SELECT DISTINCT o2.id
            FROM orders o2
            LEFT JOIN order_payments op ON op.order_id = o2.id AND NOT {set_aside}
            WHERE COALESCE(op.staff_shift_id, o2.staff_shift_id) = ?1
              AND julianday({financial_expr}) >= julianday(?2)
              AND (?3 IS NULL OR julianday({financial_expr}) <= julianday(?3))
              AND COALESCE(o2.is_ghost, 0) = 0
              {}
              AND NOT EXISTS (
                    SELECT 1 FROM driver_earnings de WHERE de.order_id = o2.id
              )
         )
         ORDER BY o.created_at ASC
         LIMIT 1001",
        role_order_type_filter_sql(&shift.role_type, "o2")
    );

    let mut rows = conn
        .prepare(&detail_sql)
        .map_err(|e| format!("prepare non-driver order details: {e}"))?
        .query_map(
            params![
                shift.id.as_str(),
                shift_start,
                shift.check_out_time.as_deref()
            ],
            |row| {
                let raw_order_type = row.get::<_, String>(2)?;
                Ok(serde_json::json!({
                    "id": row.get::<_, String>(0)?,
                    "orderNumber": row.get::<_, String>(1)?,
                    "orderType": normalize_order_type(&raw_order_type),
                    "tableNumber": row.get::<_, Option<String>>(3)?,
                    "deliveryAddress": row.get::<_, Option<String>>(4)?,
                    "amount": row.get::<_, f64>(5)?,
                    "paymentMethod": row.get::<_, Option<String>>(6)?,
                    "paymentStatus": row.get::<_, Option<String>>(7)?,
                    "status": row.get::<_, String>(8)?,
                    "createdAt": row.get::<_, String>(9)?,
                }))
            },
        )
        .map_err(|e| format!("query non-driver order details: {e}"))?
        .filter_map(|row| row.ok())
        .collect::<Vec<_>>();

    let truncated = rows.len() > 1000;
    if truncated {
        rows.truncate(1000);
    }

    Ok((rows, truncated))
}

fn load_driver_order_details(
    conn: &Connection,
    shift_id: &str,
) -> Result<(Vec<Value>, bool), String> {
    let mut rows = conn
        .prepare(
            "SELECT de.id,
                    COALESCE(o.id, de.order_id),
                    COALESCE(NULLIF(TRIM(o.order_number), ''), de.order_id),
                    COALESCE(o.order_type, 'delivery'),
                    o.delivery_address,
                    COALESCE(o.total_amount, de.cash_collected + de.card_amount),
                    de.payment_method,
                    COALESCE(o.payment_status, 'paid'),
                    COALESCE(o.status, 'completed'),
                    COALESCE(o.created_at, de.created_at)
             FROM driver_earnings de
             LEFT JOIN orders o ON o.id = de.order_id
             WHERE de.staff_shift_id = ?1
               AND (o.id IS NULL OR COALESCE(o.is_ghost, 0) = 0)
             ORDER BY COALESCE(o.created_at, de.created_at) ASC
             LIMIT 1001",
        )
        .map_err(|e| format!("prepare driver order details: {e}"))?
        .query_map(params![shift_id], |row| {
            let raw_order_type = row.get::<_, String>(3)?;
            Ok(serde_json::json!({
                "id": row.get::<_, String>(1)?,
                "orderNumber": row.get::<_, String>(2)?,
                "orderType": normalize_order_type(&raw_order_type),
                "deliveryAddress": row.get::<_, Option<String>>(4)?,
                "amount": row.get::<_, f64>(5)?,
                "paymentMethod": row.get::<_, Option<String>>(6)?,
                "paymentStatus": row.get::<_, Option<String>>(7)?,
                "status": row.get::<_, String>(8)?,
                "createdAt": row.get::<_, String>(9)?,
            }))
        })
        .map_err(|e| format!("query driver order details: {e}"))?
        .filter_map(|row| row.ok())
        .collect::<Vec<_>>();

    let truncated = rows.len() > 1000;
    if truncated {
        rows.truncate(1000);
    }

    Ok((rows, truncated))
}

/// Day-level order list for the Z modal's Orders tab (founder, 06/09/2026:
/// the tab listed only the staff shifts' orders, so every platform order was
/// missing from the list, the badge and the CSV).
///
/// Every order the day COUNTS — store and platform alike — in chronological
/// order, selected with exactly the predicate behind `sales.totalOrders`
/// (same window, branch wildcard, ghost/test/repair exclusions, cancelled
/// excluded, open unsettled table tabs excluded), so
/// `dayOrders.len() + sales.repairOrders == daySummary.totalOrders`.
///
/// Platform orders are the ones `staffReports[].ordersDetails` can never
/// hold: they carry no staff shift (ingested without a cashier assignment,
/// settled with a NULL-shift `other` payment), so the per-shift lists skip
/// them. Their tender is labelled like `paymentsBreakdown`
/// (`platform_online` / `platform_cod`), never the bare `other`, and the row
/// names its platform (`orders.plugin`) and whether the platform's own rider
/// carried it. Store orders keep their staff attribution (driver shift first,
/// then the settling payment's shift, then the order's own). Capped like the
/// per-shift lists: 1000 rows + `dayOrdersTruncated`.
fn load_day_order_details(
    conn: &Connection,
    branch_id: &str,
    period_start: &str,
    cutoff_at: Option<&str>,
    lower_bound_mode: LowerBoundMode,
) -> Result<(Vec<Value>, bool), String> {
    let financial_expr = business_day::order_financial_timestamp_expr("o");
    let financial_predicate = lower_bound_mode.sql_predicate(&financial_expr, "?1");
    // Same population as the turnover aggregate and the closeout gate, so the
    // Orders tab lists exactly the orders the totals were built from.
    let last_z_anchor = business_day::last_z_anchor_utc(conn);
    let reportable_order = business_day::z_report_reportable_order_expr("o", "?4");
    // `plugin` names an order SOURCE, and only a marketplace we can NAME is a
    // platform: `pos`/`kiosk`/`web`/`android-ios` are our own channels and must
    // read as platform-less here, or the modal's «Platforms» filter (which
    // keys on a non-null `platform`) sweeps the whole till in. A slug we do
    // not recognise is platform-less too — it is reported by
    // `integrity.unclassifiedPlatforms` instead of being guessed into a
    // marketplace it may have nothing to do with.
    let external_platform_label = crate::platforms::external_marketplace_label_sql_expr("o.plugin");
    // instr() instead of LIKE for the fleet marker: it contains `_`, which
    // LIKE treats as a single-character wildcard.
    let sql = format!(
        "SELECT x.*,
                (SELECT ss.staff_name FROM staff_shifts ss WHERE ss.id = x.staff_shift_id) AS staff_name,
                (SELECT original.currency FROM orders original WHERE original.id=x.id) AS currency
         FROM (
            SELECT o.id AS id,
                   COALESCE(NULLIF(TRIM(o.order_number), ''), o.id) AS order_number,
                   COALESCE(o.order_type, 'dine-in') AS order_type,
                   o.table_number AS table_number,
                   o.delivery_address AS delivery_address,
                   COALESCE(o.total_amount_cents, CAST(ROUND(o.total_amount * 100) AS INTEGER), 0) AS amount_cents,
                   COALESCE((
                       SELECT CASE
                           WHEN COUNT(DISTINCT LOWER(TRIM(op2.method))) > 1 THEN 'split'
                           WHEN LOWER(TRIM(MIN(op2.method))) = 'other'
                                AND MAX(CASE WHEN COALESCE(op2.transaction_ref, '') LIKE 'platform_settlement:online:%' THEN 1 ELSE 0 END) = 1
                             THEN 'platform_online'
                           WHEN LOWER(TRIM(MIN(op2.method))) = 'other'
                                AND MAX(CASE WHEN COALESCE(op2.transaction_ref, '') LIKE 'platform_settlement:cod:%' THEN 1 ELSE 0 END) = 1
                             THEN 'platform_cod'
                           ELSE LOWER(TRIM(MIN(op2.method)))
                       END
                       FROM order_payments op2
                       WHERE op2.order_id = o.id
                         AND op2.status = 'completed'
                         AND TRIM(COALESCE(op2.method, '')) != ''
                   ), 'pending') AS payment_method,
                   o.payment_status AS payment_status,
                   o.status AS status,
                   o.created_at AS created_at,
                   NULLIF({external_platform_label}, '') AS platform,
                   CASE WHEN instr(COALESCE(o.ghost_metadata, ''),
                                   '\"delivery_provider\":\"platform_delivery\"') > 0
                        THEN 1 ELSE 0 END AS platform_fleet,
                   COALESCE(
                       (SELECT de.staff_shift_id FROM driver_earnings de
                         WHERE de.order_id = o.id AND de.staff_shift_id IS NOT NULL
                         ORDER BY de.created_at DESC LIMIT 1),
                       (SELECT op3.staff_shift_id FROM order_payments op3
                         WHERE op3.order_id = o.id AND op3.status = 'completed'
                           AND op3.staff_shift_id IS NOT NULL
                         ORDER BY op3.created_at ASC LIMIT 1),
                       o.staff_shift_id
                   ) AS staff_shift_id
            FROM orders o
            WHERE {financial_predicate}
              AND (?2 IS NULL OR julianday({financial_expr}) <= julianday(?2))
              AND (?3 = '' OR o.branch_id = ?3 OR o.branch_id IS NULL)
              AND COALESCE(o.is_ghost, 0) = 0
              AND COALESCE(o.is_test, 0) = 0
              AND COALESCE(o.order_context, '') <> 'repair_settlement'
              AND o.status NOT IN ('cancelled', 'canceled')
              AND {reportable_order}
         ) x
         ORDER BY x.created_at ASC, x.id ASC
         LIMIT 1001"
    );

    let mut rows = conn
        .prepare(&sql)
        .map_err(|e| format!("prepare day order details: {e}"))?
        .query_map(
            params![period_start, cutoff_at, branch_id, last_z_anchor],
            |row| {
                let raw_order_type = row.get::<_, String>(2)?;
                Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "orderNumber": row.get::<_, String>(1)?,
                "orderType": normalize_order_type(&raw_order_type),
                "tableNumber": row.get::<_, Option<String>>(3)?,
                "deliveryAddress": row.get::<_, Option<String>>(4)?,
                "amount": Cents::new(row.get::<_, i64>(5)?).to_f64_dp2(),
                "paymentMethod": row.get::<_, Option<String>>(6)?,
                "paymentStatus": row.get::<_, Option<String>>(7)?,
                // Nullable in the local schema; a NULL must not drop the row
                // (the list promises the aggregate's count).
                "status": row.get::<_, Option<String>>(8)?.unwrap_or_default(),
                "createdAt": row.get::<_, Option<String>>(9)?.unwrap_or_default(),
                "platform": row.get::<_, Option<String>>(10)?,
                "platformFleet": row.get::<_, i64>(11)? == 1,
                "staffShiftId": row.get::<_, Option<String>>(12)?,
                "staffName": row.get::<_, Option<String>>(13)?,
                "currency": row.get::<_, Option<String>>(14)?,
                }))
            },
        )
        .map_err(|e| format!("query day order details: {e}"))?
        .filter_map(|row| row.ok())
        .collect::<Vec<_>>();

    let truncated = rows.len() > 1000;
    if truncated {
        rows.truncate(1000);
    }

    Ok((rows, truncated))
}

fn load_driver_unsettled_counts_for_period(
    conn: &Connection,
    period_start: &str,
    cutoff_at: Option<&str>,
    lower_bound_mode: LowerBoundMode,
) -> Result<HashMap<String, i64>, String> {
    let created_at_predicate = lower_bound_mode.sql_predicate("de.created_at", "?1");
    let mut stmt = conn
        .prepare(&format!(
            "SELECT de.driver_id, COUNT(*)
             FROM driver_earnings de
             JOIN staff_shifts ss ON ss.id = de.staff_shift_id
             LEFT JOIN orders o ON o.id = de.order_id
             WHERE {created_at_predicate}
               AND (?2 IS NULL OR julianday(de.created_at) <= julianday(?2))
               AND ss.status = 'active' AND ss.check_out_time IS NULL
               AND COALESCE(de.settled, 0) = 0
               AND (o.id IS NULL OR COALESCE(o.is_ghost, 0) = 0)
               AND (o.id IS NULL OR o.status NOT IN ('cancelled', 'canceled', 'refunded'))
             GROUP BY de.driver_id"
        ))
        .map_err(|e| format!("prepare driver unsettled counts for period: {e}"))?;

    let rows = stmt
        .query_map(params![period_start, cutoff_at], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(|e| format!("query driver unsettled counts for period: {e}"))?;

    let mut unsettled = HashMap::new();
    for row in rows.flatten() {
        unsettled.insert(row.0, row.1);
    }
    Ok(unsettled)
}

fn load_driver_unsettled_counts_for_shift(
    conn: &Connection,
    shift: &ReportStaffShift,
) -> Result<HashMap<String, i64>, String> {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*)
             FROM driver_earnings de
             JOIN staff_shifts ss ON ss.id = de.staff_shift_id
             LEFT JOIN orders o ON o.id = de.order_id
             WHERE de.staff_shift_id = ?1
               AND ss.status = 'active' AND ss.check_out_time IS NULL
               AND COALESCE(de.settled, 0) = 0
               AND (o.id IS NULL OR COALESCE(o.is_ghost, 0) = 0)
               AND (o.id IS NULL OR o.status NOT IN ('cancelled', 'canceled', 'refunded'))",
            params![shift.id.as_str()],
            |row| row.get(0),
        )
        .unwrap_or(0);

    let mut unsettled = HashMap::new();
    unsettled.insert(shift.staff_id.clone(), count);
    Ok(unsettled)
}

fn build_staff_report(
    conn: &Connection,
    shift: &ReportStaffShift,
    cash_breakdown_lookup: &HashMap<String, Value>,
    period_start: &str,
    period_end: &str,
) -> Result<Value, String> {
    let waiter_tips = if crate::shifts::is_waiter_role(&shift.role_type) {
        crate::shifts::load_frozen_waiter_kept_tips(conn, &shift.id)?
    } else {
        None
    };
    let display_name = display_staff_name(shift);
    let expense_items = load_staff_expense_items(conn, &shift.id)?;
    let expenses_total = expense_items
        .iter()
        .map(|item| item.get("amount").and_then(Value::as_f64).unwrap_or(0.0))
        .sum::<f64>();
    let payment_items = load_staff_payment_items(conn, shift)?;
    let staff_payments_total = payment_items
        .iter()
        .map(|item| item.get("amount").and_then(Value::as_f64).unwrap_or(0.0))
        .sum::<f64>();
    let drawer_snapshot = load_staff_drawer_snapshot(conn, &shift.id)?;
    let cash_breakdown_row = cash_breakdown_lookup.get(&shift.id);

    let (
        mut orders_value,
        orders_details,
        orders_truncated,
        driver_value,
        returned_to_drawer_amount,
        drawer_value,
    ) = if shift.role_type == "driver" {
        let (details, truncated) = load_driver_order_details(conn, &shift.id)?;
        let (
            deliveries,
            completed_deliveries,
            cancelled_deliveries,
            earnings,
            tips,
            cash_collected,
            card_amount,
            total_amount,
        ) = load_driver_order_totals(conn, &shift.id)?;
        let fallback;
        let breakdown = match cash_breakdown_row {
            Some(row) => row,
            None => {
                fallback = build_staff_cash_breakdown_row(
                    conn,
                    &shift.id,
                    shift.staff_name.as_deref(),
                    "driver",
                    shift.opening_cash,
                )?;
                &fallback
            }
        };
        let closed = shift.status == "closed" || shift.check_out_time.is_some();
        let cash_to_return = shift
            .expected_cash
            .filter(|_| closed)
            .or_else(|| breakdown["cashToReturn"].as_f64())
            .unwrap_or_default();
        let kept_tips = breakdown["keptTips"].as_f64().unwrap_or_default();
        let returned = if closed {
            shift.closing_cash.unwrap_or_default()
        } else {
            cash_to_return
        };
        let mut driver = serde_json::json!({
            "deliveries": deliveries,
            "completedDeliveries": completed_deliveries,
            "cancelledDeliveries": cancelled_deliveries,
            "earnings": earnings,
            "tips": tips,
            "cashCollected": cash_collected,
            "cardAmount": card_amount,
            "cashToReturn": cash_to_return,
        });
        if kept_tips > 0.0 {
            driver["keptTips"] = serde_json::json!(kept_tips);
            if let Some(payout) = shift
                .closing_cash
                .filter(|_| closed)
                .and_then(|actual| crate::shifts::driver_drawer_payout(actual, kept_tips))
            {
                driver["drawerPayout"] = serde_json::json!(payout);
            }
        }

        let mut drawer_value = drawer_snapshot.unwrap_or_else(|| {
            serde_json::json!({
                "opening": shift.opening_cash,
                "expected": shift.expected_cash.unwrap_or(cash_to_return),
                "closing": shift.closing_cash,
                "variance": shift.cash_variance,
                "cashSales": cash_collected,
                "cardSales": card_amount,
                "drops": 0.0,
                "driverCashReturned": returned,
                "driverCashGiven": 0.0,
            })
        });
        if closed {
            drawer_value["expected"] = serde_json::json!(cash_to_return);
            drawer_value["closing"] = serde_json::json!(shift.closing_cash);
            drawer_value["variance"] = serde_json::json!(shift.cash_variance);
            drawer_value["driverCashReturned"] = serde_json::json!(returned);
        }

        (
            serde_json::json!({
                "count": deliveries,
                "cashAmount": cash_collected,
                "cardAmount": card_amount,
                "totalAmount": total_amount,
            }),
            details,
            truncated,
            Some(driver),
            returned,
            drawer_value,
        )
    } else {
        let (details, truncated) = load_non_driver_order_details(conn, shift)?;
        let (order_count, cash_amount, card_amount, total_amount) =
            load_non_driver_order_totals(conn, shift)?;
        let returned_to_drawer_amount = drawer_snapshot
            .as_ref()
            .and_then(|drawer| drawer.get("expected"))
            .and_then(Value::as_f64)
            .or_else(|| {
                cash_breakdown_row
                    .and_then(|row| row.get("cashToReturn"))
                    .and_then(Value::as_f64)
            })
            .or(shift.expected_cash)
            .unwrap_or(shift.opening_cash + cash_amount - expenses_total);
        let returned_to_drawer_amount = if waiter_tips
            .as_ref()
            .is_some_and(|tips| tips.total_cents > 0 || tips.payout_cents > 0)
        {
            shift.closing_cash.unwrap_or(returned_to_drawer_amount)
        } else {
            returned_to_drawer_amount
        };

        let drawer_value = drawer_snapshot.unwrap_or_else(|| {
            serde_json::json!({
                "opening": shift.opening_cash,
                "expected": shift.expected_cash.unwrap_or(returned_to_drawer_amount),
                "closing": shift.closing_cash,
                "variance": shift.cash_variance,
                "cashSales": cash_amount,
                "cardSales": card_amount,
                "drops": 0.0,
                "driverCashReturned": 0.0,
                "driverCashGiven": 0.0,
            })
        });

        (
            serde_json::json!({
                "count": order_count,
                "cashAmount": cash_amount,
                "cardAmount": card_amount,
                "totalAmount": total_amount,
            }),
            details,
            truncated,
            None,
            returned_to_drawer_amount,
            drawer_value,
        )
    };

    let twint_cents: i64 = conn.query_row(
        &format!("SELECT COALESCE(SUM(COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER))),0)
         FROM order_payments op JOIN orders o ON o.id = op.order_id
         WHERE op.staff_shift_id = ?1 AND op.method = 'twint' AND op.status = 'completed'
           AND op.currency = 'CHF'
           AND NOT (COALESCE(op.payment_origin,'') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id,'')) = '')
           AND COALESCE(o.is_ghost,0) = 0 AND COALESCE(o.is_test,0) = 0
           AND COALESCE(o.order_context,'') <> 'repair_settlement'
           AND julianday({financial_expr}) >= julianday(?2) AND (?3 IS NULL OR julianday({financial_expr}) <= julianday(?3))", financial_expr = business_day::order_financial_timestamp_expr("o")),
        params![shift.id,shift.check_in_time.as_deref().unwrap_or(business_day::EPOCH_RFC3339),shift.check_out_time.as_deref()], |row| row.get(0),
    ).map_err(|e| format!("load staff TWINT payments: {e}"))?;
    orders_value["twintAmount"] = serde_json::json!(Cents::new(twint_cents).to_f64_dp2());

    let mut report = serde_json::json!({
        "staffShiftId": shift.id,
        "currency": common_report_currency(std::iter::once(report_shift_currency(conn, &shift.id)?)
            .chain(payment_items.iter().map(|row|row.get("currency").and_then(Value::as_str).map(str::to_owned)))),
        "staffId": shift.staff_id,
        "staffName": display_name,
        "role": shift.role_type,
        "checkIn": shift.check_in_time,
        "checkOut": shift.check_out_time,
        "shiftStatus": shift.status,
        "orders": orders_value,
        "ordersDetails": orders_details,
        "ordersTruncated": orders_truncated,
        "payments": {
            "staffPayments": staff_payments_total,
            "list": payment_items,
        },
        "expenses": {
            "total": expenses_total,
            "items": expense_items,
        },
        "driver": driver_value,
        "drawer": drawer_value,
        "returnedToDrawerAmount": returned_to_drawer_amount,
    });
    if let Some(tips) = waiter_tips {
        report["keptTips"] = serde_json::json!(tips);
    }
    let frozen = if shift.status == "closed" || shift.check_out_time.is_some() {
        crate::shifts::load_frozen_net_collections(conn, &shift.id)?
    } else {
        None
    };
    let collections = match frozen {
        Some(block) => Some(block),
        None => {
            // Intersect instants, because shift and Z offsets can differ.
            let (start, end): (String, String) = conn
                .query_row(
                    "SELECT CASE WHEN julianday(?1)>julianday(?2) THEN ?1 ELSE ?2 END,
                        CASE WHEN julianday(?3)<julianday(?4) THEN ?3 ELSE ?4 END",
                    params![
                        shift
                            .check_in_time
                            .as_deref()
                            .unwrap_or(business_day::EPOCH_RFC3339),
                        period_start,
                        shift.check_out_time.as_deref().unwrap_or(period_end),
                        period_end
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(|e| format!("read staff collections window: {e}"))?;
            crate::shifts::compute_shift_net_collections(
                conn,
                &shift.id,
                &shift.role_type,
                &start,
                &end,
            )?
        }
    };
    if let Some(block) = collections {
        report["netCollections"] = block;
    }
    Ok(report)
}

fn build_driver_summary(staff_reports: &[Value], unsettled_counts: &HashMap<String, i64>) -> Value {
    #[derive(Default)]
    struct DriverAggregate {
        name: String,
        deliveries: i64,
        completed_deliveries: i64,
        cancelled_deliveries: i64,
        earnings: f64,
        tips: f64,
        cash_collected: f64,
        card_amount: f64,
        cash_to_return: f64,
        unsettled_count: i64,
    }

    let mut drivers: HashMap<String, DriverAggregate> = HashMap::new();

    for staff in staff_reports {
        if staff.get("role").and_then(Value::as_str) != Some("driver") {
            continue;
        }
        let Some(staff_id) = staff.get("staffId").and_then(Value::as_str) else {
            continue;
        };
        let Some(driver) = staff.get("driver") else {
            continue;
        };

        let entry = drivers.entry(staff_id.to_string()).or_default();
        if entry.name.is_empty() {
            entry.name = staff
                .get("staffName")
                .and_then(Value::as_str)
                .unwrap_or(staff_id)
                .to_string();
            entry.unsettled_count = *unsettled_counts.get(staff_id).unwrap_or(&0);
        }

        entry.deliveries += driver
            .get("deliveries")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        entry.completed_deliveries += driver
            .get("completedDeliveries")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        entry.cancelled_deliveries += driver
            .get("cancelledDeliveries")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        entry.earnings += driver
            .get("earnings")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        entry.tips += driver.get("tips").and_then(Value::as_f64).unwrap_or(0.0);
        entry.cash_collected += driver
            .get("cashCollected")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        entry.card_amount += driver
            .get("cardAmount")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        entry.cash_to_return += driver
            .get("cashToReturn")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
    }

    let mut total_deliveries = 0_i64;
    let mut completed_deliveries = 0_i64;
    let mut cancelled_deliveries = 0_i64;
    let mut total_earnings = 0.0_f64;
    let mut total_tips = 0.0_f64;
    let mut total_cash_collected = 0.0_f64;
    let mut total_card_amount = 0.0_f64;
    let mut total_cash_to_return = 0.0_f64;
    let mut unsettled_total = 0_i64;

    let breakdown = drivers
        .into_iter()
        .map(|(driver_id, aggregate)| {
            total_deliveries += aggregate.deliveries;
            completed_deliveries += aggregate.completed_deliveries;
            cancelled_deliveries += aggregate.cancelled_deliveries;
            total_earnings += aggregate.earnings;
            total_tips += aggregate.tips;
            total_cash_collected += aggregate.cash_collected;
            total_card_amount += aggregate.card_amount;
            total_cash_to_return += aggregate.cash_to_return;
            unsettled_total += aggregate.unsettled_count;

            serde_json::json!({
                "driverId": driver_id,
                "name": aggregate.name,
                "deliveries": aggregate.deliveries,
                "earnings": aggregate.earnings,
                "tips": aggregate.tips,
                "unsettled": aggregate.unsettled_count > 0,
                "cashCollected": aggregate.cash_collected,
                "cardAmount": aggregate.card_amount,
                "cashToReturn": aggregate.cash_to_return,
            })
        })
        .collect::<Vec<_>>();

    serde_json::json!({
        "totalDeliveries": total_deliveries,
        "completedDeliveries": completed_deliveries,
        "cancelledDeliveries": cancelled_deliveries,
        "totalEarnings": total_earnings,
        "totalTips": total_tips,
        "unsettledCount": unsettled_total,
        "cashCollectedTotal": total_cash_collected,
        "cardAmountTotal": total_card_amount,
        "cashToReturnTotal": total_cash_to_return,
        "breakdown": breakdown,
    })
}

// ---------------------------------------------------------------------------
// Generate Z-report (single shift — legacy path)
// ---------------------------------------------------------------------------

/// Load the server-authored repair tender projection for a reporting window.
/// A non-zero/versioned row without sync evidence is deliberately fatal: the
/// desktop must never reconstruct repair money from local repair commands.
fn load_server_repair_projection(
    conn: &rusqlite::Connection,
    branch_id: &str,
    period_start: &str,
    period_end: &str,
) -> Result<Value, String> {
    let invalid_evidence: i64 = conn
        .query_row(
            "SELECT COUNT(*)
               FROM staff_shifts
              WHERE branch_id = ?1
                AND julianday(check_in_time) >= julianday(?2)
                AND julianday(check_in_time) <= julianday(?3)
                AND (
                  COALESCE(repair_projection_version, 0) > 0
                  OR ABS(COALESCE(repair_tender_sales, 0)) > 0.000001
                  OR ABS(COALESCE(repair_cash_sales, 0)) > 0.000001
                  OR ABS(COALESCE(repair_card_sales, 0)) > 0.000001
                  OR COALESCE(repair_orders_count, 0) <> 0
                )
                AND (
                  COALESCE(repair_projection_version, 0) <= 0
                  OR repair_projection_synced_at IS NULL
                  OR trim(repair_projection_synced_at) = ''
                )",
            params![branch_id, period_start, period_end],
            |row| row.get(0),
        )
        .map_err(|error| format!("load repair reporting evidence: {error}"))?;
    if invalid_evidence > 0 {
        return Err("REPAIR_REPORTING_EVIDENCE_REQUIRED".to_string());
    }

    let (orders, total, cash, card): (i64, f64, f64, f64) = conn
        .query_row(
            "SELECT
                COALESCE(SUM(repair_orders_count), 0),
                COALESCE(SUM(repair_tender_sales), 0),
                COALESCE(SUM(repair_cash_sales), 0),
                COALESCE(SUM(repair_card_sales), 0)
               FROM staff_shifts
              WHERE branch_id = ?1
                AND julianday(check_in_time) >= julianday(?2)
                AND julianday(check_in_time) <= julianday(?3)
                AND COALESCE(repair_projection_version, 0) > 0",
            params![branch_id, period_start, period_end],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(|error| format!("load server repair projection: {error}"))?;
    // #180: the repair VAT of the same shifts, each at its own tender version.
    let mut statement = conn
        .prepare(
            "SELECT id, COALESCE(repair_projection_version, 0), COALESCE(repair_orders_count, 0)
               FROM staff_shifts
              WHERE branch_id = ?1
                AND julianday(check_in_time) >= julianday(?2)
                AND julianday(check_in_time) <= julianday(?3)
                AND COALESCE(repair_projection_version, 0) > 0",
        )
        .map_err(|error| format!("prepare repair VAT shifts: {error}"))?;
    let shifts = statement
        .query_map(params![branch_id, period_start, period_end], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(|error| format!("query repair VAT shifts: {error}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("read repair VAT shifts: {error}"))?;
    Ok(serde_json::json!({
        "repairOrders": orders,
        "repairSales": total,
        "repairCashSales": cash,
        "repairCardSales": card,
        "repairOtherSales": total - cash - card,
        "repairVat": load_repair_vat_sales(conn, &shifts),
    }))
}

/// Line discounts in the Z (founder, 28/11/2026: «Ναι να μετρούν και αυτές
/// στο Ζ»). Mirror of shared/reports/z-line-discounts.ts, pinned by
/// `shared/reports/__fixtures__/z-line-discount-vectors.json`.
///
/// A line the staff sold below its own price (the table check's «Έκπτωση»,
/// a cart line discount, a lower price set by hand) is stored as a price
/// override: `original_unit_price` kept, lower `unit_price`/`total_price`,
/// `is_price_overridden` true, and the order's own `discount_amount` 0. Each
/// overridden, non-voided line whose unit price is below its original adds
/// `original_unit_price × quantity − total_price`, never below zero (a price
/// raised by hand, or a scale/barcode line priced by its label, is no
/// discount).
/// The Z adds the sum to its discounts AND its gross, so net sales, sales
/// after discounts, VAT and every tender stay as they were.
fn z_line_discount_cents(items: &Value) -> i64 {
    let parsed;
    let lines = match items {
        Value::String(raw) => {
            parsed = match serde_json::from_str::<Value>(raw) {
                Ok(value) => value,
                Err(_) => return 0,
            };
            &parsed
        }
        other => other,
    };
    lines
        .as_array()
        .map(|lines| lines.iter().map(z_line_discount_cents_of_line).sum())
        .unwrap_or(0)
}

fn z_line_discount_cents_of_line(line: &Value) -> i64 {
    let Some(line) = line.as_object() else {
        return 0;
    };
    let pick = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| line.get(*key).filter(|value| !value.is_null()))
    };
    let flag = |value: Option<&Value>| match value {
        Some(Value::Bool(set)) => *set,
        Some(Value::Number(number)) => number.as_f64() == Some(1.0),
        Some(Value::String(text)) => text == "true",
        _ => false,
    };
    let num = |value: Option<&Value>| -> Option<f64> {
        match value {
            Some(Value::Number(number)) => number.as_f64(),
            Some(Value::String(text)) if !text.trim().is_empty() => text.trim().parse::<f64>().ok(),
            _ => None,
        }
        .filter(|number| number.is_finite())
    };
    if !flag(pick(&["is_price_overridden", "isPriceOverridden"]))
        || flag(pick(&["is_voided", "isVoided"]))
    {
        return 0;
    }
    let Some(original) = num(pick(&["original_unit_price", "originalUnitPrice"])) else {
        return 0;
    };
    let quantity = num(pick(&["quantity"])).unwrap_or(1.0);
    if quantity <= 0.0 {
        return 0;
    }
    let unit = num(pick(&["unit_price", "unitPrice", "price"]));
    // A line whose own price is not below its original carries no discount,
    // whatever its total: an Android scale/barcode line keeps the override
    // flag with unit = original and the label's total, and a rounded
    // unit × quantity can exceed that total by a cent.
    if unit.is_some_and(|unit| unit >= original) {
        return 0;
    }
    let line_total = match num(pick(&["total_price", "totalPrice"])) {
        Some(total) => total,
        None => match unit {
            Some(unit) => unit * quantity,
            None => return 0,
        },
    };
    let cents = (original * quantity * 100.0).round() as i64 - (line_total * 100.0).round() as i64;
    cents.max(0)
}

/// The line discounts of precisely the orders `orders_from` counts, in cents.
fn load_line_discount_cents<P: rusqlite::Params>(
    conn: &Connection,
    orders_from: &str,
    params: P,
) -> Result<i64, String> {
    let mut stmt = conn
        .prepare(&format!("SELECT o.items {orders_from}"))
        .map_err(|e| format!("prepare Z line discounts: {e}"))?;
    let rows = stmt
        .query_map(params, |row| {
            Ok(row.get::<_, Option<String>>(0).ok().flatten())
        })
        .map_err(|e| format!("query Z line discounts: {e}"))?;
    let mut total = 0i64;
    for items in rows {
        if let Some(raw) = items.map_err(|e| format!("read Z line discounts: {e}"))? {
            total += z_line_discount_cents(&Value::String(raw));
        }
    }
    Ok(total)
}

/// The order columns the Z's VAT reads, in the order [`read_order_vat_rows`]
/// reads them: the order's stored (computed) VAT, its cents column first.
const ORDER_VAT_COLUMNS: &str = "SELECT o.tax_amount_cents, COALESCE(o.tax_amount, 0), o.order_type, o.plugin, COALESCE(o.total_amount_cents, CAST(ROUND(o.total_amount * 100) AS INTEGER), 0), COALESCE(o.tip_amount_cents, CAST(ROUND(o.tip_amount * 100) AS INTEGER), 0), o.tax_breakdown, o.order_context, o.items";

/// Read the VAT total and table together over precisely the same counted orders.
fn order_vat_cents(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<(i64, Value), String> {
    let breakdown = build_z_vat_breakdown(&read_order_vat_rows(conn, sql, params)?);
    Ok((breakdown["vatCents"].as_i64().unwrap_or(0), breakdown))
}

fn read_order_vat_rows(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<Value>, String> {
    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| format!("prepare order VAT query: {e}"))?;
    let rows = stmt.query_map(params, |row| {
        let vat = row.get::<_, Option<i64>>(0)?.map(|v| v.max(0)).unwrap_or_else(|| crate::fiscal::receipt_vat::resolve_z_order_vat_cents(row.get::<_, f64>(1).ok()));
        let breakdown = row.get::<_, Option<String>>(6)?.and_then(|v| serde_json::from_str::<Value>(&v).ok()).filter(Value::is_array);
        let order_context = row.get::<_, Option<String>>(7)?;
        let transfer_cents = if order_context.as_deref() == Some("folio_settlement") {
            let items = row.get::<_, Option<String>>(8)?.unwrap_or_else(|| "[]".into());
            let lines = serde_json::from_str::<Vec<Value>>(&items)
                .map_err(|err| rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::new(err)))?;
            lines.iter().filter(|line| line["folio_line_kind"] == "transfer").map(folio_line_cents).sum()
        } else {
            0
        };
        Ok(serde_json::json!({"vatCents":vat, "orderType":row.get::<_, Option<String>>(2)?, "platform":row.get::<_, Option<String>>(3)?, "totalCents":row.get::<_, i64>(4)? - transfer_cents, "tipCents":row.get::<_, i64>(5)?, "taxBreakdown":breakdown}))
    }).map_err(|e| format!("query order VAT: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("read order VAT: {e}"))
}

/// Mirror shared/reports/z-vat-breakdown.ts. Stored VAT wins; missing rates stay unknown.
fn build_z_vat_breakdown(orders: &[Value]) -> Value {
    #[derive(Clone)]
    struct Bucket {
        code: String,
        rate: Option<f64>,
        gross: i64,
        vat: i64,
    }
    fn cents(v: &Value) -> i64 {
        let n = v
            .as_f64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
            .unwrap_or(0.0);
        crate::fiscal::greece_vat::js_round(n * 100.0) as i64
    }
    fn largest(b: &[Bucket], vat: bool) -> usize {
        let mut best = 0;
        for i in 1..b.len() {
            if (if vat { b[i].vat } else { b[i].gross }).abs()
                > (if vat { b[best].vat } else { b[best].gross }).abs()
            {
                best = i;
            }
        }
        best
    }
    let mut rates: Vec<Bucket> = vec![];
    let mut channels: Vec<(&str, i64, i64, i64)> = vec![];
    let mut vat_total = 0;
    let mut tips_total = 0;
    for order in orders {
        let whole = |key: &str| {
            crate::fiscal::greece_vat::js_round(order[key].as_f64().unwrap_or(0.0)) as i64
        };
        let total = whole("totalCents");
        let tip = whole("tipCents").max(0);
        let vat = whole("vatCents");
        let mut stored: Vec<Bucket> = order["taxBreakdown"]
            .as_array()
            .map(|entries| {
                entries
                    .iter()
                    .map(|e| {
                        let code = e["vatCategoryCode"]
                            .as_str()
                            .map(str::trim)
                            .filter(|c| !c.is_empty())
                            .unwrap_or("unknown")
                            .to_string();
                        let rate = if code == "unknown" {
                            None
                        } else {
                            e["vatRate"].as_f64().filter(|v| v.is_finite())
                        };
                        Bucket {
                            code,
                            rate,
                            gross: cents(&e["grossAmount"]),
                            vat: cents(&e["vatAmount"]),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut left = tip;
        for b in &mut stored {
            if left <= 0 {
                break;
            }
            if b.code.ends_with("_out_of_scope") && b.vat == 0 {
                let taken = left.min(b.gross.max(0));
                b.gross -= taken;
                left -= taken;
            }
        }
        let outside = if stored.is_empty() { tip } else { tip - left };
        let gross = (total - outside).max(0);
        let mut buckets: Vec<Bucket> = stored
            .into_iter()
            .filter(|b| b.gross != 0 || b.vat != 0)
            .collect();
        if buckets.is_empty() {
            buckets.push(Bucket {
                code: "unknown".into(),
                rate: None,
                gross,
                vat,
            });
        } else {
            let diff = vat - buckets.iter().map(|b| b.vat).sum::<i64>();
            if diff != 0 {
                let i = largest(&buckets, buckets.iter().any(|b| b.vat != 0));
                buckets[i].vat += diff;
            }
            let diff = gross - buckets.iter().map(|b| b.gross).sum::<i64>();
            if diff != 0 {
                let i = largest(&buckets, false);
                buckets[i].gross += diff;
            }
        }
        vat_total += vat;
        tips_total += outside;
        let channel = crate::fiscal::greece_vat::normalize_vat_sale_channel(
            order["orderType"].as_str(),
            order["platform"].as_str(),
        )
        .unwrap_or("other");
        if let Some(c) = channels.iter_mut().find(|c| c.0 == channel) {
            c.1 += 1;
            c.2 += gross;
            c.3 += vat;
        } else {
            channels.push((channel, 1, gross, vat));
        }
        for b in buckets {
            if let Some(r) = rates
                .iter_mut()
                .find(|r| r.code == b.code && r.rate == b.rate)
            {
                r.gross += b.gross;
                r.vat += b.vat;
            } else {
                rates.push(b);
            }
        }
    }
    rates.retain(|r| r.gross != 0 || r.vat != 0);
    rates.sort_by(|a, b| {
        a.rate
            .is_none()
            .cmp(&b.rate.is_none())
            .then_with(|| b.rate.unwrap_or(0.0).total_cmp(&a.rate.unwrap_or(0.0)))
            .then(a.code.cmp(&b.code))
    });
    let by_rate:Vec<Value> = rates.into_iter().map(|r| {
        let rate = r.rate.map(|v| if v.fract() == 0.0 { serde_json::json!(v as i64) } else { serde_json::json!(v) });
        serde_json::json!({"vatCategoryCode":r.code,"vatRatePercent":rate,"grossCents":r.gross,"netCents":r.gross-r.vat,"vatCents":r.vat})
    }).collect();
    let by_channel:Vec<Value> = ["dine_in","takeaway","own_delivery","platform","other"].iter().filter_map(|key| channels.iter().find(|c| c.0 == *key)).map(|c| serde_json::json!({"channel":c.0,"orders":c.1,"grossCents":c.2,"netCents":c.2-c.3,"vatCents":c.3})).collect();
    serde_json::json!({"version":1,"vatCents":vat_total,"tipsCents":tips_total,"byRate":by_rate,"byChannel":by_channel})
}

/// Mirror shared/reports/z-vat-breakdown.ts `mergeRepairVatIntoZBreakdown`
/// (#180), pinned by `shared/reports/__fixtures__/z-vat-repair-merge-vectors.json`.
/// Repair money reaches the Z as the server's per-shift tender projection and
/// its VAT as the per-shift VAT projection over the same payments and refunds.
/// Rows are signed and never clamped: a refund-only shift lowers the tables.
/// #180: the Z's VAT plus exactly the repair VAT the merge added, so a Z
/// without kept repair VAT keeps its VAT to the cent (as Android).
fn with_repair_vat_cents(order_tax_total_cents: i64, before: &Value, after: &Value) -> i64 {
    let vat = |table: &Value| table["vatCents"].as_i64().unwrap_or(0);
    order_tax_total_cents + vat(after) - vat(before)
}

fn merge_repair_vat_into_z_breakdown(table: &Value, repair: Option<&Value>) -> Value {
    struct Row {
        code: String,
        rate: Option<f64>,
        gross: i64,
        vat: i64,
    }
    fn whole(value: &Value) -> i64 {
        value
            .as_f64()
            .filter(|n| n.is_finite())
            .map(|n| crate::fiscal::greece_vat::js_round(n) as i64)
            .unwrap_or(0)
    }
    let Some(repair) = repair.filter(|value| value.is_object()) else {
        return table.clone();
    };
    let entries = repair["byRate"].as_array().cloned().unwrap_or_default();
    let repair_orders = whole(&repair["orders"]);
    if repair_orders == 0 && entries.is_empty() {
        return table.clone();
    }
    let mut rates: Vec<Row> = table["byRate"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|row| Row {
                    code: row["vatCategoryCode"]
                        .as_str()
                        .unwrap_or("unknown")
                        .to_string(),
                    rate: row["vatRatePercent"].as_f64(),
                    gross: whole(&row["grossCents"]),
                    vat: whole(&row["vatCents"]),
                })
                .collect()
        })
        .unwrap_or_default();
    let (mut gross, mut vat) = (0i64, 0i64);
    for entry in &entries {
        let code = entry["vatCategoryCode"]
            .as_str()
            .map(str::trim)
            .filter(|code| !code.is_empty())
            .unwrap_or("unknown")
            .to_string();
        let rate = if code == "unknown" {
            None
        } else {
            entry["vatRatePercent"].as_f64().filter(|v| v.is_finite())
        };
        let (row_gross, row_vat) = (whole(&entry["grossCents"]), whole(&entry["vatCents"]));
        if let Some(row) = rates
            .iter_mut()
            .find(|row| row.code == code && row.rate == rate)
        {
            row.gross += row_gross;
            row.vat += row_vat;
        } else {
            rates.push(Row {
                code,
                rate,
                gross: row_gross,
                vat: row_vat,
            });
        }
        gross += row_gross;
        vat += row_vat;
    }
    rates.retain(|row| row.gross != 0 || row.vat != 0);
    rates.sort_by(|a, b| {
        a.rate
            .is_none()
            .cmp(&b.rate.is_none())
            .then_with(|| b.rate.unwrap_or(0.0).total_cmp(&a.rate.unwrap_or(0.0)))
            .then(a.code.cmp(&b.code))
    });
    let mut channels: Vec<(String, i64, i64, i64)> = table["byChannel"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|row| {
                    (
                        row["channel"].as_str().unwrap_or("other").to_string(),
                        whole(&row["orders"]),
                        whole(&row["grossCents"]),
                        whole(&row["vatCents"]),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    if !channels.iter().any(|row| row.0 == "other") {
        channels.push(("other".to_string(), 0, 0, 0));
    }
    if let Some(other) = channels.iter_mut().find(|row| row.0 == "other") {
        other.1 += repair_orders.max(0);
        other.2 += gross;
        other.3 += vat;
    }
    let by_rate: Vec<Value> = rates
        .into_iter()
        .map(|r| {
            let rate = r.rate.map(|v| {
                if v.fract() == 0.0 {
                    serde_json::json!(v as i64)
                } else {
                    serde_json::json!(v)
                }
            });
            serde_json::json!({"vatCategoryCode":r.code,"vatRatePercent":rate,"grossCents":r.gross,"netCents":r.gross-r.vat,"vatCents":r.vat})
        })
        .collect();
    let by_channel: Vec<Value> = ["dine_in", "takeaway", "own_delivery", "platform", "other"]
        .iter()
        .filter_map(|key| channels.iter().find(|c| c.0 == *key))
        .filter(|c| c.1 != 0 || c.2 != 0 || c.3 != 0)
        .map(|c| serde_json::json!({"channel":c.0,"orders":c.1,"grossCents":c.2,"netCents":c.2-c.3,"vatCents":c.3}))
        .collect();
    serde_json::json!({
        "version": 1,
        "vatCents": whole(&table["vatCents"]) + vat,
        "tipsCents": whole(&table["tipsCents"]),
        "byRate": by_rate,
        "byChannel": by_channel,
    })
}

fn folio_line_cents(line: &Value) -> i64 {
    let amount = line
        .get("total_price")
        .or_else(|| line.get("line_total_gross"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    Cents::round_half_even(amount).as_i64()
}

/// Folio transfers were recognised by their source order.
fn hotel_report_totals(
    conn: &Connection,
    from: &str,
    params: impl rusqlite::Params,
) -> Result<Value, String> {
    let mut statement=conn.prepare(&format!("SELECT COALESCE(o.order_context,''),COALESCE(o.items,'[]'),COALESCE(o.folio_charged,0),COALESCE(o.total_amount_cents,CAST(ROUND(o.total_amount*100) AS INTEGER)),o.id {from}")).map_err(|e|e.to_string())?;
    let rows = statement
        .query_map(params, |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    let (mut transfers, mut tax, mut charged, mut count, mut transfer_refunds, mut transfer_voids) =
        (0i64, 0i64, 0i64, 0i64, 0i64, 0i64);
    for row in rows {
        let (context, items, folio_charged, total, id) = row.map_err(|e| e.to_string())?;
        if context == "folio_settlement" {
            let lines: Vec<Value> = serde_json::from_str(&items)
                .map_err(|e| format!("Invalid folio settlement lines: {e}"))?;
            let mut order_transfers = 0i64;
            for line in lines {
                let cents = folio_line_cents(&line);
                if line.get("folio_line_kind").and_then(Value::as_str) == Some("transfer") {
                    order_transfers += cents;
                } else if line
                    .pointer("/customizations/folio/charge_type")
                    .and_then(Value::as_str)
                    == Some("accommodation_tax")
                {
                    tax += cents;
                }
            }
            transfers += order_transfers;
            if total > 0 && order_transfers > 0 {
                let mut payments=conn.prepare("SELECT COALESCE(op.amount_cents,CAST(ROUND(op.amount*100) AS INTEGER)),COALESCE(op.status,''),
                  COALESCE((SELECT SUM(COALESCE(pa.amount_cents,CAST(ROUND(pa.amount*100) AS INTEGER))) FROM payment_adjustments pa WHERE pa.payment_id=op.id AND pa.adjustment_type='refund'),0),
                  COALESCE((SELECT SUM(COALESCE(pa.amount_cents,CAST(ROUND(pa.amount*100) AS INTEGER))) FROM payment_adjustments pa WHERE pa.payment_id=op.id AND pa.adjustment_type='void'),0)
                  FROM order_payments op WHERE op.order_id=?1").map_err(|e|e.to_string())?;
                let receipts = payments
                    .query_map([id], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, i64>(3)?,
                        ))
                    })
                    .map_err(|e| e.to_string())?;
                let (mut refunds, mut voids) = (0i64, 0i64);
                for receipt in receipts {
                    let (amount, status, returned, voided) = receipt.map_err(|e| e.to_string())?;
                    let mut refund = returned.max(0).min(amount.max(0));
                    let mut void = voided.max(0).min((amount - refund).max(0));
                    if status == "refunded" {
                        refund = amount - void;
                    }
                    if status == "voided" {
                        void = amount - refund;
                    }
                    refunds += refund;
                    voids += void;
                }
                let share = |amount: i64| {
                    ((amount as i128 * order_transfers as i128 + total as i128 / 2) / total as i128)
                        as i64
                };
                let returned = share(refunds);
                transfer_refunds += returned;
                transfer_voids += share(refunds + voids) - returned;
            }
        } else if folio_charged {
            charged += total;
            count += 1;
        }
    }
    let collected = transfers - transfer_refunds - transfer_voids;
    Ok(
        serde_json::json!({"transferGross_cents":transfers,"transferGross":Cents::new(transfers).to_f64_dp2(),
       "transferRefundsTotal_cents":transfer_refunds,"transferRefundsTotal":Cents::new(transfer_refunds).to_f64_dp2(),
       "transferVoidsTotal_cents":transfer_voids,"transferVoidsTotal":Cents::new(transfer_voids).to_f64_dp2(),
       "roomChargesCollected_cents":collected,"roomChargesCollected":Cents::new(collected).to_f64_dp2(),
       "accommodationTax_cents":tax,"accommodationTax":Cents::new(tax).to_f64_dp2(),
       "chargedToRoom_cents":charged,"chargedToRoom":Cents::new(charged).to_f64_dp2(),"chargedToRoomCount":count}),
    )
}

/// Generate a Z-report for a closed shift.
///
/// Aggregates orders, payments, adjustments, and expenses for the given shift,
/// persists the snapshot in `z_reports`, and enqueues a sync entry.
///
/// **Idempotent:** If a z_report already exists for this shift, returns the
/// existing one without creating a duplicate.
/// Per order type, the part of each gift card row's proven return cumulative
/// that no local refund adjustment records: an earlier original-card return
/// another terminal made, which settlement coverage already counts through
/// `payments::effective_reversed_cents`. Each row goes through the shared
/// checked reader, so an unreadable or foreign proof fails the report instead
/// of reading as 0; a shift without gift card rows reads no journal. Rows with
/// a void adjustment are excluded because order-type NET never subtracts voids.
fn shift_unrecorded_gift_returns_by_order_type(
    conn: &Connection,
    shift_id: &str,
    open_tab_expr: &str,
) -> Result<HashMap<String, i64>, String> {
    let sql = format!(
        // W4b-iii: cents-with-real-fallback shim (removed in 4e).
        "SELECT COALESCE(o.order_type, 'dine-in'), op.id, op.order_id,
                COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER), 0),
                COALESCE((
                    SELECT SUM(COALESCE(pa.amount_cents, CAST(ROUND(pa.amount * 100) AS INTEGER)))
                    FROM payment_adjustments pa
                    WHERE pa.payment_id = op.id AND pa.adjustment_type = 'refund'
                ), 0)
         FROM orders o
         JOIN order_payments op ON op.order_id = o.id AND op.method = 'gift_card'
         WHERE o.staff_shift_id = ?1
           AND COALESCE(o.is_ghost, 0) = 0
           AND COALESCE(o.is_test, 0) = 0
           AND COALESCE(o.order_context, '') <> 'repair_settlement'
           AND o.status NOT IN ('cancelled', 'canceled')
           AND NOT {open_tab_expr}
           AND NOT EXISTS (
               SELECT 1 FROM payment_adjustments pv
               WHERE pv.payment_id = op.id AND pv.adjustment_type = 'void'
           )"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("prepare gift return floor query: {e}"))?;
    let rows = stmt
        .query_map(params![shift_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })
        .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        .map_err(|e| format!("query gift return floor: {e}"))?;
    let mut unrecorded = HashMap::new();
    for (order_type, payment_id, order_id, gross_cents, refunded_cents) in rows {
        let floor = crate::commands::gift_card_returns::proven_return_floor_cents(
            conn,
            &payment_id,
            &order_id,
            gross_cents,
        )?;
        *unrecorded.entry(order_type).or_insert(0) += (floor - refunded_cents).max(0);
    }
    Ok(unrecorded)
}

/// The order line's name for a staff member: `metadata.staff_name`, else the
/// line's own `staff_name` / `staffName` (walk-in and appointment lines).
fn staff_name_from_order_lines(items_json: Option<&str>, staff_id: &str) -> Option<String> {
    let lines: Value = serde_json::from_str(items_json?).ok()?;
    lines.as_array()?.iter().find_map(|line| {
        let names_staff = [
            line.get("staff_id"),
            line.get("staffId"),
            line.pointer("/metadata/staff_id"),
        ]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|value| value.trim() == staff_id);
        if !names_staff {
            return None;
        }
        [
            line.pointer("/metadata/staff_name"),
            line.get("staff_name"),
            line.get("staffName"),
        ]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|name| !name.is_empty())
        .map(ToString::to_string)
    })
}

/// A staff member's name when no order line carries it: the branch staff
/// list this till cached (the stylist picker's source), then their latest shift.
fn staff_name_from_staff_list(
    conn: &Connection,
    staff_id: &str,
    branch_id: Option<&str>,
) -> Option<String> {
    let cached: Option<String> = conn
        .query_row(
            "SELECT TRIM(json_extract(member.value, '$.name'))
             FROM branch_ops_cache cache,
                  json_each(CASE WHEN json_valid(cache.payload_json) THEN cache.payload_json ELSE '{}' END, '$.staff') member
             WHERE cache.cache_key = 'staff_schedule'
               AND cache.branch_id = ?2
               AND json_extract(member.value, '$.id') = ?1
               AND TRIM(COALESCE(json_extract(member.value, '$.name'), '')) <> ''
             ORDER BY cache.synced_at DESC
             LIMIT 1",
            params![staff_id, branch_id],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
    cached.or_else(|| {
        conn.query_row(
            "SELECT TRIM(staff_name) FROM staff_shifts
             WHERE staff_id = ?1 AND branch_id = ?2 AND TRIM(COALESCE(staff_name, '')) <> ''
             ORDER BY check_in_time DESC
             LIMIT 1",
            params![staff_id, branch_id],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten()
    })
}

/// Tips that went to a stylist of the order (`tip_recipient_role = 'staff'`,
/// salon 21/10/2026), per staff member, over the Z's own order population.
/// Only completed payments count: a voided, refunded or set-aside payment
/// (and an unbacked reconstructed one) never does. The shape is shared with
/// Android: `staffTips: [{ staffId, staffName, amount }]`, amounts summed in
/// cents, entries above zero only, sorted by name (case-insensitive) then id.
/// A stylist without a shift appears here and not in any shift summary.
fn load_staff_tips<P: rusqlite::Params>(
    conn: &Connection,
    orders_from: &str,
    params: P,
) -> Result<Vec<Value>, String> {
    let sql = format!(
        "SELECT TRIM(op.tip_recipient_staff_id),
                COALESCE(op.tip_amount_cents, CAST(ROUND(op.tip_amount * 100) AS INTEGER), 0),
                reported.items, reported.branch_id
         FROM order_payments op
         JOIN (SELECT o.id AS id, o.items AS items, o.branch_id AS branch_id {orders_from}) reported
           ON reported.id = op.order_id
         WHERE op.tip_recipient_role = 'staff'
           AND TRIM(COALESCE(op.tip_recipient_staff_id, '')) <> ''
           AND op.status = 'completed'
           AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed'
                    AND TRIM(COALESCE(op.remote_payment_id, '')) = '')
         ORDER BY op.created_at, op.id"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("prepare staff tips: {e}"))?;
    let rows = stmt
        .query_map(params, |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(|e| format!("query staff tips: {e}"))?;
    let mut by_staff: Vec<(String, i64, Option<String>, Option<String>)> = Vec::new();
    for row in rows {
        let (staff_id, cents, items, branch_id) =
            row.map_err(|e| format!("read staff tip: {e}"))?;
        let line_name = staff_name_from_order_lines(items.as_deref(), &staff_id);
        match by_staff.iter_mut().find(|entry| entry.0 == staff_id) {
            Some(entry) => {
                entry.1 += cents;
                if entry.2.is_none() {
                    entry.2 = line_name;
                }
            }
            None => by_staff.push((staff_id, cents, line_name, branch_id)),
        }
    }
    let mut tips: Vec<(String, String, i64)> = by_staff
        .into_iter()
        .filter(|(_, cents, _, _)| *cents > 0)
        .map(|(staff_id, cents, name, branch_id)| {
            let name = name
                .or_else(|| staff_name_from_staff_list(conn, &staff_id, branch_id.as_deref()))
                .unwrap_or_else(|| staff_id.clone());
            (staff_id, name, cents)
        })
        .collect();
    tips.sort_by(|left, right| {
        left.1
            .to_lowercase()
            .cmp(&right.1.to_lowercase())
            .then_with(|| left.0.cmp(&right.0))
    });
    Ok(tips
        .into_iter()
        .map(|(staff_id, staff_name, cents)| {
            serde_json::json!({
                "staffId": staff_id,
                "staffName": staff_name,
                "amount": Cents::new(cents).to_f64_dp2(),
            })
        })
        .collect())
}

pub fn generate_z_report(db: &DbState, payload: &Value) -> Result<Value, String> {
    let conn = db
        .lock_traced("z_report_generate")
        .map_err(|e| e.to_string())?;

    let shift_id = str_field(payload, "shiftId")
        .or_else(|| str_field(payload, "shift_id"))
        .ok_or("Missing shiftId")?;

    // A gift-bound original reports only its adopted canonical close, and an
    // earlier stored report must already carry it.
    let gift_close = load_gift_close_report_for_shift(&conn, &shift_id)?;
    if let Some(message) = gift_close.blocker_message() {
        return Err(message);
    }

    // Check for existing z_report (idempotent)
    let existing: Option<String> = conn
        .query_row(
            "SELECT id FROM z_reports WHERE shift_id = ?1",
            params![shift_id],
            |row| row.get(0),
        )
        .ok();

    if let Some(existing_id) = existing {
        ensure_gift_close_snapshot_current(&conn, &existing_id, &gift_close)?;
        // Return the existing report
        return get_z_report_by_id(&conn, &existing_id).map(|mut report| {
            if let Some(obj) = report.as_object_mut() {
                if let Some(terminal_name) = resolve_terminal_display_name(&conn, None) {
                    obj.entry("terminalName".to_string())
                        .or_insert(serde_json::Value::String(terminal_name));
                }
                if obj.get("shiftCount").is_none() {
                    if let Some(report_json) =
                        obj.get("reportJson").and_then(|value| value.as_str())
                    {
                        if let Ok(parsed) = serde_json::from_str::<Value>(report_json) {
                            if let Some(count) = parsed
                                .pointer("/shifts/total")
                                .and_then(Value::as_i64)
                                .filter(|count| *count > 0)
                            {
                                obj.insert("shiftCount".to_string(), serde_json::json!(count));
                            }
                        }
                    }
                }
            }
            serde_json::json!({
                "success": true,
                "existing": true,
                "zReportId": existing_id,
                "report": report,
            })
        });
    }

    // Verify shift exists and is closed
    let shift = conn
        .query_row(
            "SELECT id, staff_id, staff_name, role_type, status,
                    opening_cash_amount, closing_cash_amount,
                    expected_cash_amount, cash_variance,
                    check_in_time, check_out_time, branch_id, terminal_id,
                    report_date, period_start_at,
                    repair_tender_sales, repair_cash_sales, repair_card_sales,
                    repair_orders_count, repair_projection_version,
                    repair_projection_synced_at
             FROM staff_shifts WHERE id = ?1",
            params![shift_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,          // id
                    row.get::<_, String>(1)?,          // staff_id
                    row.get::<_, Option<String>>(2)?,  // staff_name
                    row.get::<_, String>(3)?,          // role_type
                    row.get::<_, String>(4)?,          // status
                    row.get::<_, f64>(5)?,             // opening_cash
                    row.get::<_, Option<f64>>(6)?,     // closing_cash
                    row.get::<_, Option<f64>>(7)?,     // expected_cash
                    row.get::<_, Option<f64>>(8)?,     // cash_variance
                    row.get::<_, Option<String>>(9)?,  // check_in_time
                    row.get::<_, Option<String>>(10)?, // check_out_time
                    row.get::<_, Option<String>>(11)?, // branch_id
                    row.get::<_, Option<String>>(12)?, // terminal_id
                    row.get::<_, Option<String>>(13)?, // report_date
                    row.get::<_, Option<String>>(14)?, // period_start_at
                    row.get::<_, f64>(15)?,            // repair_tender_sales
                    row.get::<_, f64>(16)?,            // repair_cash_sales
                    row.get::<_, f64>(17)?,            // repair_card_sales
                    row.get::<_, i64>(18)?,            // repair_orders_count
                    row.get::<_, i64>(19)?,            // repair_projection_version
                    row.get::<_, Option<String>>(20)?, // repair_projection_synced_at
                ))
            },
        )
        .map_err(|_| format!("Shift not found: {shift_id}"))?;

    let (
        _shift_id,
        staff_id,
        staff_name,
        role_type,
        status,
        opening_cash,
        closing_cash,
        expected_cash,
        cash_variance,
        check_in_time,
        check_out_time,
        shift_branch_id,
        shift_terminal_id,
        stored_report_date,
        stored_period_start_at,
        repair_tender_sales,
        repair_cash_sales,
        repair_card_sales,
        repair_orders_count,
        repair_projection_version,
        repair_projection_synced_at,
    ) = shift;

    if status != "closed" {
        return Err(format!(
            "Shift must be closed to generate Z-report (current status: {status})"
        ));
    }
    let has_repair_projection = repair_projection_version > 0
        || repair_tender_sales.abs() > 0.000001
        || repair_cash_sales.abs() > 0.000001
        || repair_card_sales.abs() > 0.000001
        || repair_orders_count != 0;
    if has_repair_projection
        && (repair_projection_version <= 0
            || repair_projection_synced_at
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .is_none())
    {
        return Err("REPAIR_REPORTING_EVIDENCE_REQUIRED".to_string());
    }
    let primary_shift = ReportStaffShift {
        id: shift_id.to_string(),
        staff_id: staff_id.clone(),
        staff_name: staff_name.clone(),
        role_type: role_type.clone(),
        status: status.clone(),
        opening_cash,
        closing_cash,
        expected_cash,
        cash_variance,
        check_in_time: check_in_time.clone(),
        check_out_time: check_out_time.clone(),
    };

    let terminal_id = shift_terminal_id
        .clone()
        .unwrap_or_else(|| storage::get_credential("terminal_id").unwrap_or_default());
    let terminal_name = resolve_terminal_display_name(&conn, None);
    let branch_id =
        shift_branch_id.unwrap_or_else(|| storage::get_credential("branch_id").unwrap_or_default());

    // --- Aggregate data from the shift ---

    // Orders: count, gross sales, discounts, tips.
    //
    // Wave 6 H16 — invariant: `orders.total_amount` is the POST-discount
    // order total. `gross` here reconstructs the PRE-discount revenue by
    // adding `discount_amount` back in: `SUM(total_amount + discount_amount)`.
    // The downstream `net_sales = gross - refunds - voids - discounts`
    // formula in `build_z_report_*` therefore does NOT double-deduct
    // discounts: gross is pre-discount, subtracting `discounts_total`
    // brings it back to post-discount revenue, and the remaining
    // refund/void subtractions are on money that was actually recognised
    // but later returned. If the schema convention for `total_amount`
    // ever changes (e.g. starts storing pre-discount), this reconstruction
    // formula MUST change too.
    // Gap review P0-03: exclude live never-settled table tabs from shift gross —
    // same rule as the date-based aggregates, or the single-shift Z reports
    // uncollected tab money as revenue.
    let single_shift_open_tab = business_day::open_unsettled_table_tab_expr("o");
    let returned_history_order = returned_history_order_filter_sql(&terminal_id);
    let returned_history_payment = returned_reconstructed_history_sql("op", &terminal_id);
    // The orders of this shift's `sales.totalSales`. The printed VAT below
    // sums over these same rows.
    let single_shift_orders_from = format!(
        "FROM orders o
         WHERE o.staff_shift_id = ?1
           AND COALESCE(o.is_ghost, 0) = 0
           AND COALESCE(o.is_test, 0) = 0
           AND COALESCE(o.order_context, '') <> 'repair_settlement'
           AND o.status NOT IN ('cancelled', 'canceled')
           AND NOT {single_shift_open_tab}
           AND {returned_history_order}"
    );
    let single_shift_order_agg_sql = format!(
        "SELECT COUNT(*) as cnt,
                COALESCE(SUM(o.total_amount + COALESCE(o.discount_amount, 0)), 0) as gross,
                COALESCE(SUM(o.discount_amount), 0) as discounts,
                COALESCE(SUM(o.tip_amount), 0) as tips
         {single_shift_orders_from}"
    );
    let order_agg = conn
        .query_row(&single_shift_order_agg_sql, params![shift_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, f64>(1)?,
                row.get::<_, f64>(2)?,
                row.get::<_, f64>(3)?,
            ))
        })
        .unwrap_or((0, 0.0, 0.0, 0.0));

    let (ordinary_total_orders, order_gross_sales, order_discounts_total, tips_total) = order_agg;
    // Line discounts (founder, 28/11/2026) join the discounts and the gross alike.
    let line_discounts_total = Cents::new(load_line_discount_cents(
        &conn,
        &single_shift_orders_from,
        params![shift_id],
    )?)
    .to_f64_dp2();
    let ordinary_gross_sales = order_gross_sales + line_discounts_total;
    let discounts_total = order_discounts_total + line_discounts_total;
    let staff_tips = load_staff_tips(&conn, &single_shift_orders_from, params![shift_id])?;
    let (order_tax_total_cents, order_vat_breakdown) = order_vat_cents(
        &conn,
        &format!("{ORDER_VAT_COLUMNS} {single_shift_orders_from}"),
        params![shift_id],
    )?;
    // #180: the shift's repair VAT joins the table and the Z's VAT.
    let vat_breakdown = merge_repair_vat_into_z_breakdown(
        &order_vat_breakdown,
        load_repair_vat_sales(
            &conn,
            &[(
                shift_id.to_string(),
                repair_projection_version,
                repair_orders_count,
            )],
        )
        .as_ref(),
    );
    let tax_total_cents =
        with_repair_vat_cents(order_tax_total_cents, &order_vat_breakdown, &vat_breakdown);
    let total_orders = ordinary_total_orders + repair_orders_count;
    let hotel = hotel_report_totals(&conn, &single_shift_orders_from, params![shift_id])?;
    let gross_sales =
        ordinary_gross_sales + repair_tender_sales - hotel["transferGross"].as_f64().unwrap_or(0.0);

    // Payments: breakdown by method
    let mut pay_stmt = conn
        .prepare(&format!(
            // W4b-iii: cents-with-real-fallback shim (removed in 4e).
            // THE-437: platform_ref splits bank-settled platform money out of
            // `other` — see the multi-shift twin in build_z_report_for_date.
            "SELECT op.method,
                    CASE WHEN op.method NOT IN ('cash','card','twint')
                              AND COALESCE(op.transaction_ref, '') LIKE 'platform_settlement:%'
                         THEN COALESCE(op.transaction_ref, '')
                         ELSE '' END AS platform_ref,
                    COUNT(*) as cnt,
                    COALESCE(SUM(COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER))), 0) as total,
                    COALESCE(SUM(CASE WHEN op.method = 'twint' AND o.status IN ('cancelled','canceled','refunded') THEN COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER)) ELSE 0 END),0) as retained_total
             FROM order_payments op
             JOIN orders o ON o.id = op.order_id
             WHERE op.staff_shift_id = ?1
               AND NOT {returned_history_payment}
               AND (op.status = 'completed' AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = ''))
               AND COALESCE(o.is_ghost, 0) = 0
               AND COALESCE(o.is_test, 0) = 0
               AND COALESCE(o.order_context, '') <> 'repair_settlement'
               AND (?2 = '' OR o.branch_id = ?2 OR o.branch_id IS NULL)
               AND (op.method <> 'twint' OR op.currency = 'CHF')
               AND (op.method = 'twint' OR o.status NOT IN ('cancelled', 'canceled', 'refunded'))
             GROUP BY op.method, platform_ref",
        ))
        .map_err(|e| format!("prepare payment query: {e}"))?;

    let mut cash_sales = 0.0_f64;
    let mut card_sales = 0.0_f64;
    let mut twint_sales = 0.0_f64;
    let mut retained_twint_sales = 0.0_f64;
    let mut other_sales = 0.0_f64;
    let mut platform_online_sales = 0.0_f64;
    let mut platform_cod_sales = 0.0_f64;
    let mut cash_count = 0_i64;
    let mut card_count = 0_i64;
    let mut twint_count = 0_i64;
    let mut other_count = 0_i64;
    let mut platform_online_count = 0_i64;
    let mut platform_cod_count = 0_i64;

    let pay_rows = pay_stmt
        .query_map(params![shift_id, branch_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                Cents::new(row.get::<_, i64>(3)?).to_f64_dp2(),
                Cents::new(row.get::<_, i64>(4)?).to_f64_dp2(),
            ))
        })
        .map_err(|e| format!("query payments: {e}"))?;

    for row in pay_rows.flatten() {
        let (method, platform_ref, count, total, retained_total) = row;
        match method.as_str() {
            "cash" => {
                cash_sales += total;
                cash_count += count;
            }
            "card" => {
                card_sales += total;
                card_count += count;
            }
            "twint" => {
                twint_sales += total;
                retained_twint_sales += retained_total;
                twint_count += count;
            }
            _ if platform_ref.starts_with("platform_settlement:online") => {
                platform_online_sales += total;
                platform_online_count += count;
            }
            _ if platform_ref.starts_with("platform_settlement:cod") => {
                platform_cod_sales += total;
                platform_cod_count += count;
            }
            _ => {
                other_sales += total;
                other_count += count;
            }
        }
    }
    cash_sales += repair_cash_sales;
    card_sales += repair_card_sales;
    other_sales += repair_tender_sales - repair_cash_sales - repair_card_sales;
    if repair_orders_count > 0 {
        if repair_cash_sales.abs() > 0.000001 && repair_card_sales.abs() <= 0.000001 {
            cash_count += repair_orders_count;
        } else if repair_card_sales.abs() > 0.000001 && repair_cash_sales.abs() <= 0.000001 {
            card_count += repair_orders_count;
        } else {
            other_count += repair_orders_count;
        }
    }

    let (tender_reconciliation, _, _) = load_tender_reconciliation(
        &conn,
        &format!("op.staff_shift_id=?1 AND (?2='' OR o.branch_id=?2 OR o.branch_id IS NULL) AND NOT {returned_history_payment}"),
        params![shift_id,branch_id],
        "COALESCE(pa.staff_shift_id,op.staff_shift_id,o.staff_shift_id)=?1 AND (?2='' OR o.branch_id=?2 OR o.branch_id IS NULL)",
        params![shift_id,branch_id],
        (repair_tender_sales,repair_cash_sales,repair_card_sales,repair_orders_count),
    )?;

    // Adjustments: refunds and voids.
    //
    // Use COALESCE(op.staff_shift_id, o.staff_shift_id) so adjustments on
    // orders whose payment row has a NULL staff_shift_id (delivery orders,
    // unassigned driver) still aggregate under the owning shift via the
    // order's shift_id. Previously the bare `op.staff_shift_id = ?1` filter
    // silently dropped these, under-reporting refunds/voids in the Z-report.
    let mut adj_stmt = conn
        .prepare(
            // W4b-iii: cents-with-real-fallback shim (removed in 4e).
            "SELECT pa.adjustment_type,
                    COALESCE(SUM(COALESCE(pa.amount_cents, CAST(ROUND(pa.amount * 100) AS INTEGER))), 0)
             FROM payment_adjustments pa
             JOIN order_payments op ON pa.payment_id = op.id
             JOIN orders o ON o.id = op.order_id
             WHERE COALESCE(op.staff_shift_id, o.staff_shift_id) = ?1
               AND COALESCE(pa.imported_remote, 0) = 0
               AND COALESCE(o.is_ghost, 0) = 0
               AND COALESCE(o.is_test, 0) = 0
               AND COALESCE(o.order_context, '') <> 'repair_settlement'
               AND o.status NOT IN ('cancelled', 'canceled')
             GROUP BY pa.adjustment_type",
        )
        .map_err(|e| format!("prepare adjustment query: {e}"))?;

    let mut refunds_total = 0.0_f64;
    let mut voids_total = 0.0_f64;

    let adj_rows = adj_stmt
        .query_map(params![shift_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                Cents::new(row.get::<_, i64>(1)?).to_f64_dp2(),
            ))
        })
        .map_err(|e| format!("query adjustments: {e}"))?;

    for row in adj_rows.flatten() {
        let (adj_type, amount) = row;
        match adj_type.as_str() {
            "refund" => refunds_total = amount,
            "void" => voids_total = amount,
            _ => warn!("Unknown adjustment type: {adj_type}"),
        }
    }

    // Expenses
    // W4b-iii: cents-with-real-fallback shim (removed in 4e).
    let expenses_total: f64 = conn
        .query_row(
            "SELECT COALESCE(SUM(COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER))), 0)
             FROM shift_expenses WHERE staff_shift_id = ?1",
            params![shift_id],
            |row| row.get::<_, i64>(0).map(|c| Cents::new(c).to_f64_dp2()),
        )
        .unwrap_or(0.0);

    // Expense items for report_json
    let mut exp_stmt = conn
        .prepare(
            // W4b-iii: cents-with-real-fallback shim (removed in 4e).
            "SELECT se.id, se.expense_type,
                    COALESCE(se.amount_cents, CAST(ROUND(se.amount * 100) AS INTEGER), 0),
                    se.description, se.created_at, ss.staff_name
             FROM shift_expenses se
             LEFT JOIN staff_shifts ss ON ss.id = se.staff_shift_id
             WHERE se.staff_shift_id = ?1
             ORDER BY se.created_at ASC",
        )
        .map_err(|e| format!("prepare expense query: {e}"))?;

    let expense_items: Vec<Value> = exp_stmt
        .query_map(params![shift_id], |row| {
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "expenseType": row.get::<_, Option<String>>(1)?,
                "amount": Cents::new(row.get::<_, i64>(2)?).to_f64_dp2(),
                "description": row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                "createdAt": row.get::<_, String>(4)?,
                "staffName": row.get::<_, Option<String>>(5)?,
            }))
        })
        .map_err(|e| format!("query expenses: {e}"))?
        .filter_map(|r| r.ok())
        .collect();

    // Cash drawer session
    // W4b-iii: cents-with-real-fallback shim on 12 monetary cols.
    let mut drawer = conn
        .query_row(
            "SELECT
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
                reconciled,
                COALESCE(total_staff_payments_cents, CAST(ROUND(total_staff_payments * 100) AS INTEGER), 0)
             FROM cash_drawer_sessions WHERE staff_shift_id = ?1",
            params![shift_id],
            |row| {
                let reconciled: bool = row.get::<_, i64>(11).unwrap_or(0) != 0;
                Ok(serde_json::json!({
                    "openingTotal": Cents::new(row.get::<_, i64>(0).unwrap_or(0)).to_f64_dp2(),
                    "closing": row.get::<_, Option<i64>>(1)?
                        .map(|c| Cents::new(c).to_f64_dp2()).unwrap_or(0.0),
                    "expected": row.get::<_, Option<i64>>(2)?
                        .map(|c| Cents::new(c).to_f64_dp2()).unwrap_or(0.0),
                    "totalVariance": row.get::<_, Option<i64>>(3)?
                        .map(|c| Cents::new(c).to_f64_dp2()).unwrap_or(0.0),
                    "cashSales": Cents::new(row.get::<_, i64>(4).unwrap_or(0)).to_f64_dp2(),
                    "cardSales": Cents::new(row.get::<_, i64>(5).unwrap_or(0)).to_f64_dp2(),
                    "totalRefunds": Cents::new(row.get::<_, i64>(6).unwrap_or(0)).to_f64_dp2(),
                    "totalExpenses": Cents::new(row.get::<_, i64>(7).unwrap_or(0)).to_f64_dp2(),
                    "totalCashDrops": Cents::new(row.get::<_, i64>(8).unwrap_or(0)).to_f64_dp2(),
                    "driverCashGiven": Cents::new(row.get::<_, i64>(9).unwrap_or(0)).to_f64_dp2(),
                    "driverCashReturned": Cents::new(row.get::<_, i64>(10).unwrap_or(0)).to_f64_dp2(),
                    "unreconciledCount": if reconciled { 0 } else { 1 },
                    "staffPaymentsTotal": Cents::new(row.get::<_, i64>(12).unwrap_or(0)).to_f64_dp2(),
                }))
            },
        )
        .ok();

    if let Some(drawer) = drawer.as_mut() {
        drawer["repairCash"] = serde_json::json!(repair_cash_sales);
        if check_out_time.is_none() && matches!(role_type.as_str(), "cashier" | "manager") {
            let amount =
                |key: &str| Cents::round_half_even(drawer[key].as_f64().unwrap_or_default());
            let cash = amount("cashSales") + Cents::round_half_even(repair_cash_sales);
            let expected = amount("openingTotal") + cash
                - amount("totalRefunds")
                - amount("totalExpenses")
                - amount("staffPaymentsTotal")
                - amount("totalCashDrops")
                - amount("driverCashGiven")
                + amount("driverCashReturned");
            drawer["cashSales"] = serde_json::json!(cash.to_f64_dp2());
            drawer["expected"] = serde_json::json!(expected.to_f64_dp2());
        }
    }

    let (driver_cash_breakdown, waiter_cash_breakdown) = match role_type.as_str() {
        "cashier" | "manager" => {
            let staff_rows = crate::shifts::build_cashier_staff_checkout_rows(
                &conn,
                &shift_id,
                &branch_id,
                &terminal_id,
                check_in_time.as_deref().unwrap_or(""),
                check_out_time.as_deref(),
            )?;
            let driver_rows = staff_rows
                .iter()
                .filter(|row| row["role_type"].as_str() == Some("driver"))
                .map(|row| {
                    build_staff_cash_breakdown_row(
                        &conn,
                        row["shift_id"].as_str().unwrap_or_default(),
                        row["driver_name"].as_str(),
                        "driver",
                        row["starting_amount"].as_f64().unwrap_or_default(),
                    )
                })
                .collect::<Result<Vec<_>, _>>()?;
            let waiter_rows = staff_rows
                .iter()
                .filter(|row| row["role_type"].as_str() == Some("server"))
                .map(shift_summary_row_to_cash_breakdown)
                .collect::<Vec<Value>>();
            (driver_rows, waiter_rows)
        }
        "driver" => (
            vec![build_staff_cash_breakdown_row(
                &conn,
                &shift_id,
                staff_name.as_deref(),
                "driver",
                opening_cash,
            )?],
            Vec::new(),
        ),
        "server" => (
            Vec::new(),
            vec![build_staff_cash_breakdown_row(
                &conn,
                &shift_id,
                staff_name.as_deref(),
                "server",
                opening_cash,
            )?],
        ),
        _ => (Vec::new(), Vec::new()),
    };

    if drawer.is_none() {
        drawer = Some(serde_json::json!({
            "totalVariance": cash_variance,
            "openingTotal": opening_cash,
            "closing": closing_cash,
            "expected": expected_cash,
            "totalCashDrops": 0.0,
            "driverCashGiven": 0.0,
            "driverCashReturned": 0.0,
            "staffPaymentsTotal": 0.0,
            "unreconciledCount": 0,
        }));
    }

    if let Some(ref mut drawer_obj) = drawer {
        if let Some(obj) = drawer_obj.as_object_mut() {
            obj.insert(
                "driverCashBreakdown".to_string(),
                Value::Array(driver_cash_breakdown.clone()),
            );
            obj.insert(
                "waiterCashBreakdown".to_string(),
                Value::Array(waiter_cash_breakdown.clone()),
            );
        }
    }

    // Order type breakdown (dine-in, takeaway, delivery).
    //
    // Wave 2b: subtract refund adjustments before emitting per-type
    // totals. Previously the query summed `orders.total_amount` only,
    // which overstates delivery/takeaway/dine-in revenue whenever
    // refunds are recorded against an order but leave the order in
    // a non-cancelled status. The per-order refund subtotal is
    // pre-aggregated in a subquery so the LEFT JOIN does not
    // multiply `total_amount` by the number of adjustments per order.
    // Gap review P0-03: exclude live never-settled table tabs, mirroring the
    // shift gross aggregate above.
    let shift_ot_open_tab = business_day::open_unsettled_table_tab_expr("o");
    let shift_ot_sql = format!(
        // W4b-iii: cents-with-real-fallback shim (removed in 4e).
        "SELECT COALESCE(o.order_type, 'dine-in'),
                COUNT(*),
                COALESCE(SUM(COALESCE(o.total_amount_cents, CAST(ROUND(o.total_amount * 100) AS INTEGER))), 0)
                    - COALESCE(SUM(COALESCE(r.refund_sum_cents, 0)), 0) AS net_total_cents
         FROM orders o
         LEFT JOIN (
             SELECT order_id,
                    SUM(COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER))) AS refund_sum_cents
             FROM payment_adjustments
             WHERE adjustment_type = 'refund' AND COALESCE(imported_remote, 0) = 0
             GROUP BY order_id
         ) r ON r.order_id = o.id
         WHERE o.staff_shift_id = ?1
           AND COALESCE(o.is_ghost, 0) = 0
           AND COALESCE(o.is_test, 0) = 0
           AND COALESCE(o.order_context, '') <> 'repair_settlement'
           AND o.status NOT IN ('cancelled', 'canceled')
           AND COALESCE(o.order_context,'') <> 'folio_settlement'
           AND NOT {shift_ot_open_tab}
           AND {returned_history_order}
         GROUP BY COALESCE(o.order_type, 'dine-in')"
    );
    // Order-type NET is per-order coverage: a gift card row's proven return
    // cumulative counts once, as in settlement coverage, so only the part no
    // refund adjustment records here is subtracted. Refund, void and cash
    // movement totals stay bound to the recorded adjustments.
    let unrecorded_gift_returns =
        shift_unrecorded_gift_returns_by_order_type(&conn, &shift_id, &shift_ot_open_tab)?;
    let mut ot_stmt = conn
        .prepare(&shift_ot_sql)
        .map_err(|e| format!("prepare order_type query: {e}"))?;

    let mut room_service_orders = 0_i64;
    let mut room_service_sales = 0.0_f64;
    // «Υπηρεσίες» (founder 29/11/2026): sales of services, their own Z line.
    let mut service_orders = 0_i64;
    let mut service_sales = 0.0_f64;
    let mut drive_through_orders = 0_i64;
    let mut drive_through_sales = 0.0_f64;
    let mut dine_in_orders = 0_i64;
    let mut dine_in_sales = 0.0_f64;
    let mut takeaway_orders = 0_i64;
    let mut takeaway_sales = 0.0_f64;
    let mut delivery_orders = 0_i64;
    let mut delivery_sales = 0.0_f64;

    let ot_rows = ot_stmt
        .query_map(params![shift_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| format!("query order_type: {e}"))?;

    for row in ot_rows.flatten() {
        let (otype, count, net_cents) = row;
        let unrecorded = unrecorded_gift_returns.get(&otype).copied().unwrap_or(0);
        let total = Cents::new(net_cents - unrecorded).to_f64_dp2();
        match otype.as_str() {
            "dine-in" | "dine_in" => {
                dine_in_orders += count;
                dine_in_sales += total;
            }
            "takeaway" | "pickup" => {
                takeaway_orders += count;
                takeaway_sales += total;
            }
            "room_service" | "room-service" => {
                room_service_orders += count;
                room_service_sales += total;
            }
            "service" => {
                service_orders += count;
                service_sales += total;
            }
            "drive_through" | "drive-through" | "drive_thru" => {
                drive_through_orders += count;
                drive_through_sales += total;
            }
            "delivery" => {
                delivery_orders += count;
                delivery_sales += total;
            }
            _ => {
                // Unknown order types count as dine-in
                dine_in_orders += count;
                dine_in_sales += total;
            }
        }
    }

    // Staff payments total (from staff_payments table if it exists)
    let staff_payments_total: f64 = conn
        .query_row(
            "SELECT COALESCE(SUM(amount), 0) FROM staff_payments WHERE cashier_shift_id = ?1",
            params![shift_id],
            |row| row.get(0),
        )
        .unwrap_or(0.0);
    let pending_expenses_count: i64 = conn
        .query_row(
            "SELECT COUNT(*)
             FROM shift_expenses
             WHERE staff_shift_id = ?1
               AND status = 'pending'
               AND (expense_type IS NULL OR expense_type != 'staff_payment')",
            params![shift_id],
            |row| row.get(0),
        )
        .unwrap_or(0);

    // --- Compute derived totals ---

    // net_sales subtracts voids_total from gross_sales. This is NOT double-counting
    // with cash_sales/card_sales: gross_sales comes from `orders.total_amount`
    // (order-level, includes orders whose payments were later voided), while
    // cash_sales/card_sales come from `op.status = 'completed'` (payment-level,
    // excludes voided payments). Gross is an order-side figure; voids adjust it
    // down to money actually recognized. A prior review flagged this as a possible
    // double-deduction — it isn't.
    let revenue_refunds_total =
        refunds_total - hotel["transferRefundsTotal"].as_f64().unwrap_or(0.0);
    let revenue_voids_total = voids_total - hotel["transferVoidsTotal"].as_f64().unwrap_or(0.0);
    let net_sales = gross_sales - revenue_refunds_total - revenue_voids_total - discounts_total;
    let opening = opening_cash;
    let closing = closing_cash.unwrap_or(0.0);
    let expected = expected_cash.unwrap_or(0.0);
    let variance = cash_variance.unwrap_or(0.0);

    let report_date = stored_report_date
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            let period_start_at = stored_period_start_at
                .filter(|value| !value.trim().is_empty())
                .or_else(|| {
                    check_in_time.as_deref().map(|timestamp| {
                        resolve_period_start_at(&conn, &branch_id, Some(timestamp))
                    })
                });

            period_start_at.as_deref().map(|period_start_at| {
                report_date_for_business_window(
                    &conn,
                    period_start_at,
                    check_out_time.as_deref().unwrap_or_else(|| {
                        check_in_time.as_deref().unwrap_or("1970-01-01T00:00:00Z")
                    }),
                )
            })
        })
        .unwrap_or_else(|| {
            // The store's today, never the UTC date (POS audit Π8).
            crate::store_time::format_now(
                crate::store_time::resolve_store_time_zone(&conn),
                "%Y-%m-%d",
            )
        });

    // Build payments breakdown JSON
    let payments_breakdown = serde_json::json!({
        "cash": { "count": cash_count, "total": cash_sales },
        "card": { "count": card_count, "total": card_sales },
        "twint": { "count": twint_count, "total": twint_sales },
        "other": { "count": other_count, "total": other_sales },
        "platform_online": { "count": platform_online_count, "total": platform_online_sales },
        "platform_cod": { "count": platform_cod_count, "total": platform_cod_sales },
    });
    let sales_by_type = load_sales_by_type_for_shift(&conn, &shift_id)?;
    let drawer_rows = load_drawer_rows_for_shift(&conn, &shift_id)?;
    let cash_breakdown_lookup = driver_cash_breakdown
        .iter()
        .chain(waiter_cash_breakdown.iter())
        .filter_map(|row| {
            row.get("driverShiftId")
                .and_then(Value::as_str)
                .map(|shift_id| (shift_id.to_string(), row.clone()))
        })
        .collect::<HashMap<_, _>>();
    let staff_reports = vec![build_staff_report(
        &conn,
        &primary_shift,
        &cash_breakdown_lookup,
        check_in_time
            .as_deref()
            .unwrap_or(business_day::EPOCH_RFC3339),
        check_out_time
            .as_deref()
            .unwrap_or(&Utc::now().to_rfc3339()),
    )?];
    let driver_summary = build_driver_summary(
        &staff_reports,
        &load_driver_unsettled_counts_for_shift(&conn, &primary_shift)?,
    );
    let shift_counts = serde_json::json!({
        "total": 1,
        "cashier": if matches!(role_type.as_str(), "cashier" | "manager") { 1 } else { 0 },
        "driver": if role_type == "driver" { 1 } else { 0 },
        "kitchen": if role_type == "kitchen" { 1 } else { 0 },
    });
    let now = Utc::now().to_rfc3339();
    let period_start = check_in_time
        .as_deref()
        .unwrap_or_else(|| check_out_time.as_deref().unwrap_or(now.as_str()));
    let period_end = check_out_time.as_deref().unwrap_or(now.as_str());

    // Build full report_json (matches Electron POS shape for server compat).
    // W4d-iv additive emission: every monetary float key (top-level and
    // nested) carries a `_cents` integer sibling so admin-dashboard can
    // read either shape during the bake window.
    let total_sales = gross_sales - discounts_total;
    let day_total = cash_sales
        + card_sales
        + twint_sales
        + other_sales
        + platform_online_sales
        + platform_cod_sales;
    if !gift_close.is_empty() {
        if let Some(drawer) = drawer.as_mut() {
            // The adopted mirror's expected is already the canonical total.
            let expected_cents = drawer
                .get("expected")
                .and_then(Value::as_f64)
                .map(|value| Cents::round_half_even(value).as_i64())
                .unwrap_or_default();
            gift_close.annotate_drawer(drawer, expected_cents);
        }
    }
    let currency = common_report_currency(report_currency_from_staff(&staff_reports, &gift_close));
    let presentation = load_z_report_presentation(db, &conn, &branch_id);
    let discarded_corrections = crate::edit_settlement_recovery::discarded_corrections(
        &conn,
        &branch_id,
        &period_start,
        &period_end,
    )?;
    let mut report_json = serde_json::json!({
        "discardedCorrections": discarded_corrections,
        "vatBreakdown": vat_breakdown,
        "currency": currency,
        "presentation": presentation,
        "hotel": hotel,
        "paymentsBreakdown": payments_breakdown,
        "tenderReconciliation": tender_reconciliation,
        "date": report_date,
        "shifts": shift_counts,
        "sales": {
            "totalOrders": total_orders,
            "totalSales": total_sales,
            "totalSales_cents": Cents::round_half_even(total_sales).as_i64(),
            // The z_reports columns of this row, so the copy the server keeps
            // carries what the printed Z prints (founder, 14/10/2026).
            "revenueRefundsTotal":revenue_refunds_total,"revenueRefundsTotal_cents":Cents::round_half_even(revenue_refunds_total).as_i64(),
            "revenueVoidsTotal":revenue_voids_total,"revenueVoidsTotal_cents":Cents::round_half_even(revenue_voids_total).as_i64(),
            "grossSales": gross_sales,
            "grossSales_cents": Cents::round_half_even(gross_sales).as_i64(),
            "netSales": net_sales,
            "netSales_cents": Cents::round_half_even(net_sales).as_i64(),
            "refundsTotal": refunds_total,
            "refundsTotal_cents": Cents::round_half_even(refunds_total).as_i64(),
            "voidsTotal": voids_total,
            "voidsTotal_cents": Cents::round_half_even(voids_total).as_i64(),
            // The VAT this shift's orders carry (`order_vat_cents`).
            "taxTotal": Cents::new(tax_total_cents).to_f64_dp2(),
            "taxTotal_cents": tax_total_cents,
            "discountsTotal": discounts_total,
            "discountsTotal_cents": Cents::round_half_even(discounts_total).as_i64(),
            "cashSales": cash_sales,
            "cashSales_cents": Cents::round_half_even(cash_sales).as_i64(),
            "cardSales": card_sales,
            "cardSales_cents": Cents::round_half_even(card_sales).as_i64(),
            "twintSales": twint_sales,
            "twintPaymentCount": twint_count,
            "retainedTwintSales": retained_twint_sales,
            "retainedTwintSalesCents": Cents::round_half_even(retained_twint_sales).as_i64(),
            "twintSalesCents": Cents::round_half_even(twint_sales).as_i64(),
            "twint_sales_cents": Cents::round_half_even(twint_sales).as_i64(),
            "platformOnlineSales": platform_online_sales,
            "platformOnlineSales_cents": Cents::round_half_even(platform_online_sales).as_i64(),
            "platformCodSales": platform_cod_sales,
            "platformCodSales_cents": Cents::round_half_even(platform_cod_sales).as_i64(),
            "roomServiceOrders": room_service_orders,"roomServiceSales":room_service_sales,
            "roomServiceSales_cents":Cents::round_half_even(room_service_sales).as_i64(),
            "driveThroughOrders":drive_through_orders,"driveThroughSales":drive_through_sales,
            "driveThroughSales_cents":Cents::round_half_even(drive_through_sales).as_i64(),
            "dineInOrders": dine_in_orders,
            "dineInSales": dine_in_sales,
            "dineInSales_cents": Cents::round_half_even(dine_in_sales).as_i64(),
            "takeawayOrders": takeaway_orders,
            "takeawaySales": takeaway_sales,
            "takeawaySales_cents": Cents::round_half_even(takeaway_sales).as_i64(),
            "deliveryOrders": delivery_orders,
            "deliverySales": delivery_sales,
            "deliverySales_cents": Cents::round_half_even(delivery_sales).as_i64(),
            // Repair tender/revenue is server-owned and never mirrored into
            // the generic local order/payment queues. Older JSON omits these
            // keys; readers default them to zero.
            "repairOrders": repair_orders_count,
            "repairSales": repair_tender_sales,
            "repairSales_cents": Cents::round_half_even(repair_tender_sales).as_i64(),
            "byType": sales_by_type,
        },
        "cashDrawer": drawer.as_ref().unwrap_or(&serde_json::json!({
            "totalVariance": variance,
            "totalVariance_cents": Cents::round_half_even(variance).as_i64(),
            "openingTotal": opening,
            "openingTotal_cents": Cents::round_half_even(opening).as_i64(),
        })),
        "expenses": {
            "total": expenses_total,
            "total_cents": Cents::round_half_even(expenses_total).as_i64(),
            "staffPaymentsTotal": staff_payments_total,
            "staffPaymentsTotal_cents": Cents::round_half_even(staff_payments_total).as_i64(),
            "pendingCount": pending_expenses_count,
            "items": expense_items,
        },
        "driverEarnings": driver_summary,
        "drawers": drawer_rows,
        "staffPayments": {
            "total": staff_payments_total,
            "total_cents": Cents::round_half_even(staff_payments_total).as_i64(),
        },
        "tips": {
            "total": tips_total,
            "total_cents": Cents::round_half_even(tips_total).as_i64(),
        },
        "staffTips": staff_tips,
        "daySummary": {
            "cashTotal": cash_sales,
            "cashTotal_cents": Cents::round_half_even(cash_sales).as_i64(),
            "cardTotal": card_sales,
            "cardTotal_cents": Cents::round_half_even(card_sales).as_i64(),
            "twintTotal": twint_sales,
            "twintTotal_cents": Cents::round_half_even(twint_sales).as_i64(),
            "platformOnlineTotal": platform_online_sales,
            "platformOnlineTotal_cents": Cents::round_half_even(platform_online_sales).as_i64(),
            "platformCodTotal": platform_cod_sales,
            "platformCodTotal_cents": Cents::round_half_even(platform_cod_sales).as_i64(),
            "total": day_total,
            "total_cents": Cents::round_half_even(day_total).as_i64(),
            "totalOrders": total_orders,
        },
        "staffReports": staff_reports,
    });
    // «Υπηρεσίες» (founder 29/11/2026): its figures are written only on a day with service sales, so a Z without
    // them reads exactly as released (the frozen no-waiter baseline), as the hotel figures of #59.
    if service_orders != 0 || service_sales != 0.0 {
        report_json["sales"]["serviceOrders"] = serde_json::json!(service_orders);
        report_json["sales"]["serviceSales"] = serde_json::json!(service_sales);
        report_json["sales"]["serviceSales_cents"] =
            serde_json::json!(Cents::round_half_even(service_sales).as_i64());
    }
    if !gift_close.is_empty() {
        if let Some(obj) = report_json.as_object_mut() {
            obj.insert(
                GIFT_CLOSE_REPORT_KEY.to_string(),
                gift_close.projection_value(),
            );
        }
    }
    canonicalize_report_json_period(&mut report_json, period_start, period_end);

    // --- Persist in transaction ---

    let z_report_id = Uuid::new_v4().to_string();
    let payments_json_str = payments_breakdown.to_string();
    let report_json_str = report_json.to_string();
    let idempotency_key = format!("zreport:{z_report_id}");

    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| format!("begin transaction: {e}"))?;

    // Re-check idempotency inside the BEGIN IMMEDIATE critical section.
    // The pre-transaction SELECT near the top of this function is a fast
    // path that avoids doing the aggregation work if a report already
    // exists, but two concurrent callers can both pass that early check
    // and then serialize on this write lock. Without this re-check the
    // second caller would INSERT a duplicate z_report row for the same
    // shift_id (there is no UNIQUE constraint on z_reports.shift_id).
    let racing_existing: Option<String> = conn
        .query_row(
            "SELECT id FROM z_reports WHERE shift_id = ?1",
            params![shift_id],
            |row| row.get(0),
        )
        .ok();
    if let Some(existing_id) = racing_existing {
        // Wave 6: ROLLBACK, not COMMIT. We opened BEGIN IMMEDIATE but
        // performed no writes on the idempotency-race short-circuit
        // path; COMMIT forces a zero-op WAL checkpoint marker.
        // ROLLBACK is semantically identical (no writes to undo) and
        // keeps the journal clean.
        let _ = conn.execute_batch("ROLLBACK");
        ensure_gift_close_snapshot_current(&conn, &existing_id, &gift_close)?;
        return get_z_report_by_id(&conn, &existing_id).map(|report| {
            serde_json::json!({
                "success": true,
                "existing": true,
                "report": report,
            })
        });
    }

    // W4c dual-write: every monetary REAL column gets its `_cents` sibling.
    let gross_sales_cents = Cents::round_half_even(gross_sales).as_i64();
    let net_sales_cents = Cents::round_half_even(net_sales).as_i64();
    let cash_sales_cents = Cents::round_half_even(cash_sales).as_i64();
    let card_sales_cents = Cents::round_half_even(card_sales).as_i64();
    let refunds_total_cents = Cents::round_half_even(refunds_total).as_i64();
    let voids_total_cents = Cents::round_half_even(voids_total).as_i64();
    let discounts_total_cents = Cents::round_half_even(discounts_total).as_i64();
    let tips_total_cents = Cents::round_half_even(tips_total).as_i64();
    let expenses_total_cents = Cents::round_half_even(expenses_total).as_i64();
    let variance_cents = Cents::round_half_even(variance).as_i64();
    let opening_cents = Cents::round_half_even(opening).as_i64();
    let closing_cents = Cents::round_half_even(closing).as_i64();
    let expected_cents = Cents::round_half_even(expected).as_i64();
    let result = (|| -> Result<(), String> {
        conn.execute(
            "INSERT INTO z_reports (
                id, shift_id, branch_id, terminal_id, report_date, generated_at,
                gross_sales, gross_sales_cents,
                net_sales, net_sales_cents,
                total_orders,
                cash_sales, cash_sales_cents,
                card_sales, card_sales_cents,
                refunds_total, refunds_total_cents,
                voids_total, voids_total_cents,
                discounts_total, discounts_total_cents,
                tips_total, tips_total_cents,
                expenses_total, expenses_total_cents,
                cash_variance, cash_variance_cents,
                opening_cash, opening_cash_cents,
                closing_cash, closing_cash_cents,
                expected_cash, expected_cash_cents,
                payments_breakdown_json, report_json,
                sync_state, created_at, updated_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6,
                ?7, ?8,
                ?9, ?10,
                ?11,
                ?12, ?13,
                ?14, ?15,
                ?16, ?17,
                ?18, ?19,
                ?20, ?21,
                ?22, ?23,
                ?24, ?25,
                ?26, ?27,
                ?28, ?29,
                ?30, ?31,
                ?32, ?33,
                ?34, ?35,
                'pending', ?36, ?36
             )",
            params![
                z_report_id,
                shift_id,
                branch_id,
                terminal_id,
                report_date,
                now,
                gross_sales,
                gross_sales_cents,
                net_sales,
                net_sales_cents,
                total_orders,
                cash_sales,
                cash_sales_cents,
                card_sales,
                card_sales_cents,
                refunds_total,
                refunds_total_cents,
                voids_total,
                voids_total_cents,
                discounts_total,
                discounts_total_cents,
                tips_total,
                tips_total_cents,
                expenses_total,
                expenses_total_cents,
                variance,
                variance_cents,
                opening,
                opening_cents,
                closing,
                closing_cents,
                expected,
                expected_cents,
                payments_json_str,
                report_json_str,
                now,
            ],
        )
        .map_err(|e| format!("insert z_report: {e}"))?;

        // Wave 5 Session 6: enqueue via canonical parity queue. The legacy
        // stamp `idempotency_key` ("zreport:{id}") is no longer needed —
        // parity's default dispatch reads the entity row's idempotency_key
        // column, and for `z_reports` (not in v47) falls back to the
        // deterministic synthetic `entity:z_reports:{id}`. Admin dedup is
        // on the business key (z_report_id + shift_id), so format changes
        // don't break exactly-once.
        let _ = idempotency_key; // Kept in scope for log tracing elsewhere.
        let sync_payload = serde_json::json!({
            "terminal_id": terminal_id,
            "branch_id": branch_id,
            "report_date": report_date,
            "report_data": report_json,
        });

        sync_queue::enqueue_payload_item(
            &conn,
            "z_reports",
            &z_report_id,
            "INSERT",
            &sync_payload,
            Some(1),
            Some("z_report"),
            Some("manual"),
            Some(1),
        )
        .map_err(|e| format!("enqueue z_report sync: {e}"))?;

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

    // Deliberately NO `last_z_report_timestamp` write here: generating a Z
    // row is not closing the day. `report_generate_z_report` generates and
    // then DISCARDS a single-shift report as a preview, and the submission
    // flow can fail after generation — advancing the retention marker from
    // this function would let a mere preview hide (and later prune) orders
    // no Z has settled. The marker moves only inside
    // `apply_local_day_rollover`'s transaction, the atomic close that also
    // discards the Z on failure.

    info!(
        z_report_id = %z_report_id,
        shift_id = %shift_id,
        gross_sales = %gross_sales,
        net_sales = %net_sales,
        "Z-report generated"
    );

    Ok(serde_json::json!({
        "success": true,
        "existing": false,
        "zReportId": z_report_id,
        "report": {
            "id": z_report_id,
            "currency": report_json.get("currency").cloned().unwrap_or(Value::Null),
            "shiftId": shift_id,
            "shiftCount": 1,
            "branchId": branch_id,
            "terminalId": terminal_id,
            "terminalName": terminal_name,
            "reportDate": report_date,
            "generatedAt": now,
            "revenueRefundsTotal":revenue_refunds_total,"revenueRefundsTotal_cents":Cents::round_half_even(revenue_refunds_total).as_i64(),
            "revenueVoidsTotal":revenue_voids_total,"revenueVoidsTotal_cents":Cents::round_half_even(revenue_voids_total).as_i64(),
            "grossSales": gross_sales,
            "netSales": net_sales,
            "totalOrders": total_orders,
            "cashSales": cash_sales,
            "cardSales": card_sales,
            "twintSales": twint_sales,
            "refundsTotal": refunds_total,
            "voidsTotal": voids_total,
            "discountsTotal": discounts_total,
            "tipsTotal": tips_total,
            "expensesTotal": expenses_total,
            "cashVariance": variance,
            "openingCash": opening,
            "closingCash": closing,
            "expectedCash": expected,
            "paymentsBreakdown": payments_breakdown,
            "reportJson": report_json,
            "syncState": "pending",
        },
    }))
}

// ---------------------------------------------------------------------------
// Get / List
// ---------------------------------------------------------------------------

/// Get a single z_report by its ID.
pub fn get_z_report(db: &DbState, payload: &Value) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;

    let z_report_id = str_field(payload, "zReportId")
        .or_else(|| str_field(payload, "z_report_id"))
        .or_else(|| str_field(payload, "id"))
        .ok_or("Missing zReportId")?;

    get_z_report_by_id(&conn, &z_report_id).map(|report| {
        serde_json::json!({
            "success": true,
            "report": report,
        })
    })
}

/// List z_reports filtered by shift or date range.
pub fn list_z_reports(db: &DbState, payload: &Value) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;

    let shift_id = str_field(payload, "shiftId").or_else(|| str_field(payload, "shift_id"));
    let start_date = str_field(payload, "startDate").or_else(|| str_field(payload, "start_date"));
    let end_date = str_field(payload, "endDate").or_else(|| str_field(payload, "end_date"));

    let (sql, param_values): (String, Vec<String>) = if let Some(sid) = shift_id {
        (
            "SELECT * FROM z_reports WHERE shift_id = ?1 ORDER BY generated_at DESC".to_string(),
            vec![sid],
        )
    } else if let (Some(start), Some(end)) = (start_date, end_date) {
        (
            "SELECT * FROM z_reports WHERE report_date BETWEEN ?1 AND ?2 ORDER BY generated_at DESC"
                .to_string(),
            vec![start, end],
        )
    } else {
        // Default: last 30 days
        (
            "SELECT * FROM z_reports WHERE report_date >= date('now', '-30 days') ORDER BY generated_at DESC LIMIT 50"
                .to_string(),
            vec![],
        )
    };

    let mut stmt = conn.prepare(&sql).map_err(|e| format!("prepare: {e}"))?;

    let reports: Vec<Value> = match param_values.len() {
        0 => {
            let rows = stmt
                .query_map([], map_z_report_row)
                .map_err(|e| format!("query: {e}"))?;
            rows.filter_map(|r| r.ok()).collect()
        }
        1 => {
            let rows = stmt
                .query_map(params![param_values[0]], map_z_report_row)
                .map_err(|e| format!("query: {e}"))?;
            rows.filter_map(|r| r.ok()).collect()
        }
        2 => {
            let rows = stmt
                .query_map(params![param_values[0], param_values[1]], map_z_report_row)
                .map_err(|e| format!("query: {e}"))?;
            rows.filter_map(|r| r.ok()).collect()
        }
        _ => return Err("Too many parameters".into()),
    };

    Ok(serde_json::json!({
        "success": true,
        "reports": reports,
        "count": reports.len(),
    }))
}

// ---------------------------------------------------------------------------
// Print
// ---------------------------------------------------------------------------

/// Enqueue a z_report for printing via the print spooler.
pub fn print_z_report(
    db: &DbState,
    payload: &Value,
    invalidator: &dyn crate::print::PrintQueueInvalidator,
) -> Result<Value, String> {
    let z_report_id = str_field(payload, "zReportId")
        .or_else(|| str_field(payload, "z_report_id"))
        .or_else(|| str_field(payload, "id"))
        .ok_or("Missing zReportId")?;

    // Verify the z_report exists
    {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        conn.query_row(
            "SELECT id FROM z_reports WHERE id = ?1",
            params![z_report_id],
            |row| row.get::<_, String>(0),
        )
        .map_err(|_| format!("Z-report not found: {z_report_id}"))?;
    }

    crate::print::enqueue_print_job(db, "z_report", &z_report_id, None, invalidator)
}

fn get_end_of_day_status_at(
    db: &DbState,
    payload: &Value,
    now: DateTime<Utc>,
) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;

    let branch_id = str_field(payload, "branchId")
        .or_else(|| str_field(payload, "branch_id"))
        .unwrap_or_else(|| storage::get_credential("branch_id").unwrap_or_default());

    let now_rfc3339 = now.to_rfc3339();
    let _ = order_ownership::repair_historical_pickup_financial_attribution(
        &conn,
        branch_id.as_str(),
        &now_rfc3339,
    )?;
    let active_period_start_at =
        resolve_period_start_at(&conn, &branch_id, Some(now_rfc3339.as_str()));

    let latest_z_report = conn
        .query_row(
            "SELECT id, sync_state, report_date
             FROM z_reports
             WHERE branch_id = ?1 OR branch_id IS NULL
             ORDER BY generated_at DESC
             LIMIT 1",
            params![branch_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|e| format!("query latest z-report status: {e}"))?;

    // No clock decides this (founder rule R1, 13/10/2026): the Z is pending
    // from the last checkout of a day with activity (R2) until the Z runs,
    // and never while a shift is checked in (R3).
    if let Some(context) = load_pending_z_report_context(&conn, &branch_id) {
        return Ok(serde_json::json!({
            "status": "pending_local_submit",
            "pendingReportDate": context.report_date,
            "cutoffAt": context.cutoff_at,
            "periodStartAt": context.period_start_at,
            "dayStartAt": context.day_start_at,
            // An issued Z (generated and queued) still awaiting its local
            // finalization, as opposed to a day simply ready to close.
            "zIssued": context.frozen,
            "activeReportDate": Value::Null,
            "activePeriodStartAt": Value::Null,
            "latestZReportId": latest_z_report.as_ref().map(|row| row.0.clone()),
            "latestZReportSyncState": latest_z_report.as_ref().map(|row| row.1.clone()),
            "canOpenPendingZReport": true,
        }));
    }

    // The open POS day's start (R5) rides on every status: the renderer warns
    // when a day has stayed open for more than a day (never blocking).
    let live_window = live_z_report_window(
        &conn,
        &branch_id,
        resolve_lower_bound_mode(&conn),
        &now_rfc3339,
    );

    if let Some((latest_id, latest_sync_state, latest_report_date)) = latest_z_report {
        if latest_sync_state != "applied" {
            return Ok(serde_json::json!({
                "status": "submitted_pending_admin",
                "zIssued": false,
                "pendingReportDate": latest_report_date,
                "cutoffAt": Value::Null,
                "periodStartAt": Value::Null,
                "dayStartAt": live_window.day_start_at,
                "activeReportDate": Value::Null,
                "activePeriodStartAt": Value::Null,
                "latestZReportId": latest_id,
                "latestZReportSyncState": latest_sync_state,
                "canOpenPendingZReport": false,
            }));
        }
    }

    Ok(serde_json::json!({
        "status": "idle",
        "zIssued": false,
        "pendingReportDate": Value::Null,
        "cutoffAt": Value::Null,
        "periodStartAt": Value::Null,
        // The live window's date: the POS day start (R5), never the clock.
        "activeReportDate": live_window.report_date,
        "activePeriodStartAt": active_period_start_at,
        "dayStartAt": live_window.day_start_at,
        "latestZReportId": Value::Null,
        "latestZReportSyncState": Value::Null,
        "canOpenPendingZReport": false,
    }))
}

pub fn get_end_of_day_status(db: &DbState, payload: &Value) -> Result<Value, String> {
    get_end_of_day_status_at(db, payload, Utc::now())
}

// ---------------------------------------------------------------------------
// Multi-shift aggregation (Gap 7)
// ---------------------------------------------------------------------------

/// Build a multi-shift Z-report snapshot for a branch/date window.
///
/// The returned value is not persisted. Callers choose whether the snapshot
/// is used as a preview or materialized into `z_reports` and `sync_queue`.
/// Orders this Z window would have counted before 16/09/2026 but that belong
/// to a day an earlier Z already closed (see
/// `business_day::z_report_reportable_order_expr`). Reported, never totalled:
/// hiding money silently is the failure mode we are fixing, not the fix.
fn load_carried_over_from_closed_days(
    conn: &Connection,
    branch_id: &str,
    period_start: &str,
    cutoff_at: Option<&str>,
    lower_bound_mode: LowerBoundMode,
    last_z_anchor: Option<&str>,
) -> Result<Value, String> {
    let financial_expr = business_day::order_financial_timestamp_expr("o");
    let financial_predicate = lower_bound_mode.sql_predicate(&financial_expr, "?1");
    let swept = business_day::paid_order_swept_by_last_z_expr("o", "?4");
    let sql = format!(
        "SELECT COUNT(*),
                COALESCE(SUM(COALESCE(o.total_amount_cents,
                                      CAST(ROUND(o.total_amount * 100) AS INTEGER), 0)), 0)
         FROM orders o
         WHERE {financial_predicate}
           AND (?2 IS NULL OR julianday({financial_expr}) <= julianday(?2))
           AND (?3 = '' OR o.branch_id = ?3 OR o.branch_id IS NULL)
           AND COALESCE(o.is_ghost, 0) = 0
           AND COALESCE(o.is_test, 0) = 0
           AND COALESCE(o.order_context, '') <> 'repair_settlement'
           AND o.status NOT IN ('cancelled', 'canceled')
           AND {swept}"
    );
    let (count, amount_cents) = conn
        .query_row(
            &sql,
            params![period_start, cutoff_at, branch_id, last_z_anchor],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .unwrap_or((0, 0));

    Ok(serde_json::json!({
        "orders": count,
        "amount": Cents::new(amount_cents).to_f64_dp2(),
        "amount_cents": amount_cents,
    }))
}

/// Orders whose `plugin` names a source we cannot classify — neither one of
/// our own channels nor a marketplace we know.
///
/// These are deliberately NOT filed under ΠΛΑΤΦΟΡΜΕΣ (see `crate::platforms`
/// for why: `plugin` shares its namespace with payment gateways, analytics and
/// e-commerce integrations, and guessing an unrecognised slug into a delivery
/// marketplace would be a fabrication). Their money is untouched — it stays in
/// `sales.totalSales` and `daySummary.total` like any other order, because the
/// platform block is a breakdown, not a total. Only the attribution is
/// withheld, and it is withheld out loud: the slug, the count and the amount
/// are reported here so the slug can be added to the classifier.
fn load_unclassified_platform_sources(
    conn: &Connection,
    branch_id: &str,
    period_start: &str,
    cutoff_at: Option<&str>,
    lower_bound_mode: LowerBoundMode,
    last_z_anchor: Option<&str>,
) -> Result<Vec<Value>, String> {
    let financial_expr = business_day::order_financial_timestamp_expr("o");
    let financial_predicate = lower_bound_mode.sql_predicate(&financial_expr, "?1");
    let reportable_order = business_day::z_report_reportable_order_expr("o", "?4");
    let is_unknown = crate::platforms::unknown_platform_sql_predicate("o.plugin");
    let sql = format!(
        "SELECT LOWER(TRIM(COALESCE(o.plugin, ''))) AS source,
                COUNT(*),
                COALESCE(SUM(COALESCE(o.total_amount_cents,
                                      CAST(ROUND(o.total_amount * 100) AS INTEGER), 0)), 0)
         FROM orders o
         WHERE {financial_predicate}
           AND (?2 IS NULL OR julianday({financial_expr}) <= julianday(?2))
           AND (?3 = '' OR o.branch_id = ?3 OR o.branch_id IS NULL)
           AND COALESCE(o.is_ghost, 0) = 0
           AND COALESCE(o.is_test, 0) = 0
           AND COALESCE(o.order_context, '') <> 'repair_settlement'
           AND o.status NOT IN ('cancelled', 'canceled')
           AND {reportable_order}
           AND {is_unknown}
         GROUP BY source
         ORDER BY source"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("prepare unclassified platform sources: {e}"))?;
    let rows = stmt
        .query_map(
            params![period_start, cutoff_at, branch_id, last_z_anchor],
            |row| {
                let source: String = row.get(0)?;
                let orders: i64 = row.get(1)?;
                let amount_cents: i64 = row.get(2)?;
                Ok(serde_json::json!({
                    "source": source,
                    "orders": orders,
                    "amount": Cents::new(amount_cents).to_f64_dp2(),
                    "amount_cents": amount_cents,
                }))
            },
        )
        .map_err(|e| format!("query unclassified platform sources: {e}"))?;
    Ok(rows.filter_map(|row| row.ok()).collect())
}

/// Explain only money deliberately excluded from the completed-payment side.
/// Order-level refunds remain a legacy explanation. A completed order may also
/// retain its gross value after an individual receipt is fully refunded. That
/// receipt leaves payment coverage, but its linked refund adjustments still
/// prove the returned money. Partial refunds on completed receipts do not leave
/// gross coverage, so they must not be explained again here.
fn load_reconciliation_explanations(
    conn: &Connection,
    branch_id: &str,
    period_start: &str,
    cutoff_at: Option<&str>,
    lower_bound_mode: LowerBoundMode,
    last_z_anchor: Option<&str>,
) -> Result<(i64, i64), String> {
    let financial_expr = business_day::order_financial_timestamp_expr("o");
    let financial_predicate = lower_bound_mode.sql_predicate(&financial_expr, "?1");
    let reportable_order = business_day::z_report_reportable_order_expr("o", "?4");
    // Aggregate per receipt before per order: multiple refund adjustments must
    // not multiply the receipt, and a returned split portion cannot explain a
    // missing payment for the rest of the check. Never count both refund shapes.
    let sql = format!(
        "WITH explanations AS (
           SELECT CASE WHEN LOWER(TRIM(COALESCE(o.status, ''))) = 'refunded'
             THEN COALESCE(o.total_amount_cents,
                           CAST(ROUND(o.total_amount * 100) AS INTEGER), 0)
             ELSE COALESCE((
               SELECT SUM(MAX(0, MIN(
                 COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER), 0),
                 COALESCE((SELECT SUM(COALESCE(pa.amount_cents,
                                  CAST(ROUND(pa.amount * 100) AS INTEGER), 0))
                           FROM payment_adjustments pa
                           WHERE pa.payment_id = op.id AND pa.order_id = o.id
                             AND pa.adjustment_type = 'refund'), 0))))
               FROM order_payments op
               WHERE op.order_id = o.id AND op.status = 'refunded'
                 AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed'
                          AND TRIM(COALESCE(op.remote_payment_id, '')) = '')
                 AND (op.method <> 'twint' OR op.currency = 'CHF')
             ), 0) END AS amount_cents
           FROM orders o
           WHERE {financial_predicate}
             AND (?2 IS NULL OR julianday({financial_expr}) <= julianday(?2))
             AND (?3 = '' OR o.branch_id = ?3 OR o.branch_id IS NULL)
             AND COALESCE(o.is_ghost, 0) = 0
             AND COALESCE(o.is_test, 0) = 0
             AND COALESCE(o.order_context, '') <> 'repair_settlement'
             AND o.status NOT IN ('cancelled', 'canceled')
             AND {reportable_order}
         )
         SELECT COUNT(*), COALESCE(SUM(amount_cents), 0)
         FROM explanations WHERE amount_cents > 0"
    );
    conn.query_row(
        &sql,
        params![period_start, cutoff_at, branch_id, last_z_anchor],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
    )
    .map_err(|e| format!("load reconciliation explanations: {e}"))
}

/// The Z-report reconciliation block: does the order side of the day agree
/// with the payment side, and if not, exactly which orders break it?
///
/// Founder rule (16/09/2026): «Αν ένα order θεωρείται οικονομικά paid, πρέπει
/// να υπάρχει αντίστοιχη canonical completed payment κάλυψη για το ποσό του.»
/// This block is how the Z proves that rule held for the day — and refuses to
/// close when it did not.
///
/// `orderTurnover` is the order side (Σ order totals, = `sales.totalSales`);
/// `paymentCoverage` is the ledger side (Σ completed payments, =
/// `daySummary.total`). They are reported SEPARATELY and never summed: the
/// founder's efood «x43 / €504,80» is platform turnover already inside both,
/// not an extra amount to add on top.
fn build_z_integrity_block(
    order_turnover: f64,
    payment_coverage: f64,
    older_payment_cents: i64,
    carried_over: &Value,
    unclassified_platforms: &[Value],
    refunded_orders: (i64, i64),
    charged_to_room: (i64, i64, i64),
    blockers: &[UnsettledPaymentBlocker],
) -> Value {
    let mut uncovered_cents = 0_i64;
    let mut excess_cents = 0_i64;
    let mut blocking = 0_i64;
    let mut warnings = 0_i64;
    let mut by_reason: std::collections::BTreeMap<String, (i64, i64)> =
        std::collections::BTreeMap::new();

    for blocker in blockers {
        if blocker.is_blocking() {
            blocking += 1;
        } else {
            warnings += 1;
        }
        let difference = blocker.difference_cents;
        if difference > 0 {
            uncovered_cents += difference;
        } else {
            excess_cents += -difference;
        }
        let entry = by_reason
            .entry(blocker.reason_code.clone())
            .or_insert((0, 0));
        entry.0 += 1;
        entry.1 += difference;
    }

    let reasons: Vec<Value> = by_reason
        .into_iter()
        .map(|(reason_code, (count, difference_cents))| {
            serde_json::json!({
                "reasonCode": reason_code,
                "orders": count,
                "differenceCents": difference_cents,
                "difference": Cents::new(difference_cents).to_f64_dp2(),
            })
        })
        .collect();

    let turnover_cents = Cents::round_half_even(order_turnover).as_i64();
    let coverage_cents = Cents::round_half_even(payment_coverage).as_i64();
    let difference_cents = turnover_cents - coverage_cents;

    // Returned receipts leave coverage; later payments of older sales add
    // coverage without adding turnover. Only the residual is a real break.
    let (refunded_order_count, refunded_order_cents) = refunded_orders;
    // Hotel simulation #59 (28/11/2026): orders a guest folio holds (`folio_charged`, so a
    // charge that failed is not among them) are turnover with no till payment by design; they
    // are paid at checkout. They read as a red «difference» before; they are explained here.
    // And the reverse at checkout: a folio settlement collects room charges of earlier days. That
    // money is coverage with no turnover of the day (`transferGross` leaves the order side).
    let (charged_to_room_count, charged_to_room_cents, room_charges_collected_cents) =
        charged_to_room;
    let explained_cents = refunded_order_cents - older_payment_cents + charged_to_room_cents
        - room_charges_collected_cents;
    let unexplained_cents = difference_cents - explained_cents;
    // `reconciled` is the single flag the UI colours on and the operator
    // reads. It must mean "nothing here is wrong", not "the arithmetic is
    // zero" — a legitimate refund must not paint the panel red, and a real
    // gap must not be excused by one.
    let reconciled = blocking == 0 && unexplained_cents == 0;
    // Hotel lines only when a room charge took part, so a store without rooms reports exactly
    // as before (the no-waiter baseline is shared by both tills).
    let hotel_lines = (charged_to_room_count != 0
        || charged_to_room_cents != 0
        || room_charges_collected_cents != 0)
        .then(|| {
            serde_json::json!({
                "chargedToRoom": {
                    "orders": charged_to_room_count,
                    "amount": Cents::new(charged_to_room_cents).to_f64_dp2(),
                    "amount_cents": charged_to_room_cents,
                },
                "roomChargesCollected": {
                    "amount": Cents::new(room_charges_collected_cents).to_f64_dp2(),
                    "amount_cents": room_charges_collected_cents,
                },
            })
        });

    let mut integrity = serde_json::json!({
        // Order side vs ledger side. Shown side by side in the Z; never added.
        "orderTurnover": Cents::new(turnover_cents).to_f64_dp2(),
        "orderTurnover_cents": turnover_cents,
        "paymentCoverage": Cents::new(coverage_cents).to_f64_dp2(),
        "paymentCoverage_cents": coverage_cents,
        "difference": Cents::new(difference_cents).to_f64_dp2(),
        "difference_cents": difference_cents,
        // Returned money excluded from coverage, less payments of older sales.
        "explainedDifference": Cents::new(explained_cents).to_f64_dp2(),
        "explainedDifference_cents": explained_cents,
        "olderOrderPayments": {
            "amount": Cents::new(older_payment_cents).to_f64_dp2(),
            "amount_cents": older_payment_cents,
        },
        "refundedOrders": {
            "orders": refunded_order_count,
            "amount": Cents::new(refunded_order_cents).to_f64_dp2(),
            "amount_cents": refunded_order_cents,
        },
        // What is left over. THIS is the number that means something is wrong.
        "unexplainedDifference": Cents::new(unexplained_cents).to_f64_dp2(),
        "unexplainedDifference_cents": unexplained_cents,
        // Money the day is short because a paid order has no ledger row.
        "uncoveredAmount": Cents::new(uncovered_cents).to_f64_dp2(),
        "uncoveredAmount_cents": uncovered_cents,
        // Money the ledger holds beyond the orders' worth (overpay/duplicate).
        "excessAmount": Cents::new(excess_cents).to_f64_dp2(),
        "excessAmount_cents": excess_cents,
        "blockingFindings": blocking,
        "warningFindings": warnings,
        "findingsByReason": reasons,
        "findings": blockers,
        "carriedOverFromClosedDays": carried_over.clone(),
        // Sources recorded on orders that name neither our own channels nor a
        // marketplace we know. Their money is fully counted in the totals
        // above; only their attribution to a platform is withheld, and it is
        // named here so the slug can be classified.
        "unclassifiedPlatforms": unclassified_platforms.to_vec(),
        "reconciled": reconciled,
    });
    if let (Some(lines), Some(target)) = (hotel_lines, integrity.as_object_mut()) {
        if let Some(lines) = lines.as_object() {
            for (key, value) in lines {
                target.insert(key.clone(), value.clone());
            }
        }
    }
    integrity
}

fn reconciliation_tender(method: &str, platform_ref: &str) -> &'static str {
    match method {
        "cash" => "cash",
        "card" => "card",
        "twint" => "twint",
        _ if platform_ref.starts_with("platform_settlement:online") => "platformOnline",
        _ if platform_ref.starts_with("platform_settlement:cod") => "platformCod",
        _ => "other",
    }
}

// Gross receipts and payouts explain each other without changing sales or drawer math.
fn load_tender_reconciliation(
    conn: &Connection,
    received_scope: &str,
    received_params: impl rusqlite::Params,
    refund_scope: &str,
    refund_params: impl rusqlite::Params,
    repair: (f64, f64, f64, i64),
) -> Result<(Value, Vec<String>, Vec<String>), String> {
    let mut buckets = std::collections::BTreeMap::<&str, [i64; 4]>::new();
    let mut payment_ids = Vec::new();
    let mut adjustment_ids = Vec::new();
    // A resolved review is stored as voided, but it was never a receipt.
    // Ordinary voided receipts still pair with their separate adjustments.
    let set_aside = crate::payment_review::set_aside_payment_sql("op");
    let received_sql = format!(
        "SELECT op.method, COALESCE(op.transaction_ref,''),
                COALESCE(op.amount_cents,CAST(ROUND(op.amount*100) AS INTEGER),0), op.id
         FROM order_payments op JOIN orders o ON o.id=op.order_id
         WHERE {received_scope}
           AND NOT {set_aside}
           AND op.status IN ('completed','refunded','partially_refunded','voided')
           AND NOT (COALESCE(op.payment_origin,'')='sync_reconstructed'
                    AND TRIM(COALESCE(op.remote_payment_id,''))='')
           AND COALESCE(o.is_ghost,0)=0 AND COALESCE(o.is_test,0)=0
           AND COALESCE(o.order_context,'')<>'repair_settlement'
           AND (op.method<>'twint' OR op.currency='CHF')"
    );
    let mut stmt = conn.prepare(&received_sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(received_params, |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    for row in rows {
        let (method, reference, cents, id) = row.map_err(|e| e.to_string())?;
        payment_ids.push(id);
        let bucket = buckets
            .entry(reconciliation_tender(&method, &reference))
            .or_default();
        bucket[0] += cents;
        bucket[1] += 1;
    }
    let refund_sql = format!(
        "SELECT COALESCE(NULLIF(TRIM(pa.refund_method),''),op.method,'other'),
                COALESCE(op.transaction_ref,''),
                COALESCE(pa.amount_cents,CAST(ROUND(pa.amount*100) AS INTEGER),0), pa.id
         FROM payment_adjustments pa JOIN orders o ON o.id=pa.order_id
         LEFT JOIN order_payments op ON op.id=pa.payment_id
         WHERE {refund_scope}
           AND pa.adjustment_type IN ('refund','void') AND COALESCE(pa.imported_remote,0)=0
           AND COALESCE(o.is_ghost,0)=0 AND COALESCE(o.is_test,0)=0
           AND COALESCE(o.order_context,'')<>'repair_settlement'"
    );
    let mut stmt = conn.prepare(&refund_sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(refund_params, |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    for row in rows {
        let (method, reference, cents, id) = row.map_err(|e| e.to_string())?;
        adjustment_ids.push(id);
        let bucket = buckets
            .entry(reconciliation_tender(&method, &reference))
            .or_default();
        bucket[2] += cents;
        bucket[3] += 1;
    }
    let (total, cash, card, count) = repair;
    let cash_only = cash.abs() > 0.000001 && card.abs() <= 0.000001;
    let card_only = card.abs() > 0.000001 && cash.abs() <= 0.000001;
    for (tender, amount, received_count) in [
        ("cash", cash, if cash_only { count } else { 0 }),
        ("card", card, if card_only { count } else { 0 }),
        (
            "other",
            total - cash - card,
            if !cash_only && !card_only { count } else { 0 },
        ),
    ] {
        let cents = Cents::round_half_even(amount).as_i64();
        if cents != 0 {
            let bucket = buckets.entry(tender).or_default();
            bucket[0] += cents;
            bucket[1] += received_count;
        }
    }
    let mut received = 0;
    let mut refunded = 0;
    let mut lines = Vec::new();
    for tender in [
        "cash",
        "card",
        "twint",
        "other",
        "platformOnline",
        "platformCod",
    ] {
        let Some([taken, taken_count, returned, returned_count]) = buckets.get(tender).copied()
        else {
            continue;
        };
        if taken == 0 && returned == 0 {
            continue;
        }
        received += taken;
        refunded += returned;
        lines.push(serde_json::json!({"tender":tender,
            "received":Cents::new(taken).to_f64_dp2(),"receivedCents":taken,"receivedCount":taken_count,
            "refunded":Cents::new(returned).to_f64_dp2(),"refundedCents":returned,"refundedCount":returned_count,
            "kept":Cents::new(taken-returned).to_f64_dp2(),"keptCents":taken-returned}));
    }
    Ok((
        serde_json::json!({"version":1,"lines":lines,"totals":{
        "received":Cents::new(received).to_f64_dp2(),"receivedCents":received,
        "refunded":Cents::new(refunded).to_f64_dp2(),"refundedCents":refunded,
        "kept":Cents::new(received-refunded).to_f64_dp2(),"keptCents":received-refunded}}),
        payment_ids,
        adjustment_ids,
    ))
}

/// Returned server mirrors are history, not this till's sale. A recorded
/// collecting shift on this terminal preserves master's original custody.
fn returned_reconstructed_history_sql(alias: &str, terminal_id: &str) -> String {
    let terminal = terminal_id.replace('\'', "''");
    format!(
        "(COALESCE({alias}.payment_origin,'') = 'sync_reconstructed'
          AND (COALESCE(CASE WHEN json_valid({alias}.metadata) THEN json_extract({alias}.metadata,'$.canonical_return_status') END,'') IN ('refunded','voided')
               OR EXISTS (SELECT 1 FROM payment_adjustments history_return
                      WHERE history_return.payment_id={alias}.id
                        AND history_return.imported_remote=1
                        AND history_return.adjustment_type IN ('refund','void')))
          AND NOT EXISTS (SELECT 1 FROM staff_shifts collector
                          WHERE collector.id={alias}.staff_shift_id
                            AND collector.terminal_id='{terminal}' AND '{terminal}'<>''))"
    )
}

/// Leave master's order population intact unless its only real receipts are
/// returned history. In particular, an original local receipt keeps its order.
fn returned_history_order_filter_sql(terminal_id: &str) -> String {
    let history = returned_reconstructed_history_sql("history_payment", terminal_id);
    let original = returned_reconstructed_history_sql("original_payment", terminal_id);
    let placeholder = crate::payments::placeholder_payment_sql("original_payment");
    format!(
        "(NOT EXISTS (SELECT 1 FROM order_payments history_payment
                      WHERE history_payment.order_id=o.id AND {history})
          OR EXISTS (SELECT 1 FROM order_payments original_payment
                     WHERE original_payment.order_id=o.id AND NOT {original} AND NOT {placeholder}))"
    )
}

fn build_z_report_for_date(
    db: &DbState,
    payload: &Value,
    include_active_shifts: bool,
) -> Result<BuiltDateZReport, String> {
    build_z_report_for_window(db, payload, include_active_shifts, None)
}

/// `closing_window` is the window a Z submission froze at its own moment
/// (`prepare_z_report_submission`): generation and the rollover must close
/// the very same bounds, so the submission never lets this re-resolve them.
fn build_z_report_for_window(
    db: &DbState,
    payload: &Value,
    include_active_shifts: bool,
    closing_window: Option<&EffectiveZReportWindow>,
) -> Result<BuiltDateZReport, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;

    let branch_id = str_field(payload, "branchId")
        .or_else(|| str_field(payload, "branch_id"))
        .unwrap_or_else(|| storage::get_credential("branch_id").unwrap_or_default());
    let now = Utc::now().to_rfc3339();
    let _ = order_ownership::repair_historical_pickup_financial_attribution(
        &conn,
        branch_id.as_str(),
        &now,
    )?;
    let window = match closing_window {
        Some(window) => window.clone(),
        None => resolve_effective_z_report_window(&conn, &branch_id, payload),
    };
    let day_start_at = window.day_start_at.clone();
    let date = window.report_date.clone();
    let period_start = window.period_start_at.clone();
    let cutoff_at = window.cutoff_at.clone();
    let lower_bound_mode = window.lower_bound_mode;
    let cutoff_param = cutoff_at.as_deref();
    let period_end = cutoff_at.clone().unwrap_or_else(|| now.clone());
    let repair_projection = load_server_repair_projection(
        &conn,
        branch_id.as_str(),
        period_start.as_str(),
        period_end.as_str(),
    )?;
    let repair_orders_count = repair_projection
        .get("repairOrders")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let repair_tender_sales = repair_projection
        .get("repairSales")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let repair_cash_sales = repair_projection
        .get("repairCashSales")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let repair_card_sales = repair_projection
        .get("repairCardSales")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);

    info!(
        branch_id = %branch_id,
        date = %date,
        period_start = %period_start,
        cutoff_at = ?cutoff_at,
        "Generating multi-shift Z-report"
    );

    // --- Query all reportable shifts since period_start for this branch ---
    //
    // Live previews include active shifts so the Z modal can show current
    // staff status and order activity. Final Z generation still passes
    // `include_active_shifts = false`, and submission keeps its active-shift
    // precondition before any persisted report is created.
    let shift_start_predicate = lower_bound_mode.sql_predicate("check_in_time", "?1");
    let shift_status_filter = if include_active_shifts {
        "status IN ('closed', 'active')"
    } else {
        "status = 'closed'"
    };
    let mut shift_stmt = conn
        .prepare(&format!(
            "SELECT id, staff_id, staff_name, role_type, status,
                    opening_cash_amount, closing_cash_amount,
                    expected_cash_amount, cash_variance,
                    check_in_time, check_out_time, branch_id, terminal_id,
                    calculation_version
             FROM staff_shifts
             WHERE {shift_start_predicate}
               AND (branch_id = ?2 OR branch_id IS NULL)
               AND {shift_status_filter}
               AND (?3 IS NULL OR julianday(COALESCE(check_out_time, check_in_time)) <= julianday(?3))
             ORDER BY check_in_time ASC"
        ))
        .map_err(|e| format!("prepare shift query: {e}"))?;

    let shifts: Vec<ReportStaffShift> = shift_stmt
        .query_map(params![period_start, branch_id, cutoff_param], |row| {
            Ok(ReportStaffShift {
                id: row.get(0)?,
                staff_id: row.get(1)?,
                staff_name: row.get(2)?,
                role_type: row.get(3)?,
                status: row.get(4)?,
                opening_cash: row.get(5)?,
                closing_cash: row.get(6)?,
                expected_cash: row.get(7)?,
                cash_variance: row.get(8)?,
                check_in_time: row.get(9)?,
                check_out_time: row.get(10)?,
            })
        })
        .map_err(|e| format!("query shifts: {e}"))?
        .filter_map(|r| r.ok())
        .collect();

    // Count shifts by role
    let shifts_total = shifts.len() as i64;
    let shifts_cashier = shifts.iter().filter(|s| s.role_type == "cashier").count() as i64;
    let shifts_driver = shifts.iter().filter(|s| s.role_type == "driver").count() as i64;
    let shifts_kitchen = shifts.iter().filter(|s| s.role_type == "kitchen").count() as i64;

    // --- Aggregate orders across all shifts in the period ---
    let financial_expr = business_day::order_financial_timestamp_expr("o");
    let financial_predicate = lower_bound_mode.sql_predicate(&financial_expr, "?1");
    // Gap review P0-03: open tabs are exempt from the closeout gate, so they can
    // still exist here — but their money was never collected, so they must not
    // be reported as revenue. They are counted on the day they are settled.
    //
    // 16/09/2026: the same predicate now also drops paid orders the LAST Z
    // already closed. Turnover and the payment-integrity gate must report on
    // ONE population — when they disagreed, a closed day's order whose
    // `updated_at` drifted back into the window inflated turnover while being
    // exempt from the check that would have caught it. See
    // `business_day::z_report_reportable_order_expr`.
    let history_terminal_id = db::get_setting(&conn, "terminal", "terminal_id")
        .or_else(|| storage::get_credential("terminal_id"))
        .unwrap_or_default();
    let returned_history_order = returned_history_order_filter_sql(&history_terminal_id);
    let returned_history_payment = returned_reconstructed_history_sql("op", &history_terminal_id);
    let last_z_anchor = business_day::last_z_anchor_utc(&conn);
    let reportable_order = business_day::z_report_reportable_order_expr("o", "?4");
    // The orders of `sales.totalSales`. The printed VAT below sums over these
    // same rows, so turnover and VAT never report two populations.
    let reportable_orders_from = format!(
        "FROM orders o
         WHERE {financial_predicate}
           AND (?2 IS NULL OR julianday({financial_expr}) <= julianday(?2))
           AND (?3 = '' OR o.branch_id = ?3 OR o.branch_id IS NULL)
           AND COALESCE(o.is_ghost, 0) = 0
           AND COALESCE(o.is_test, 0) = 0
           AND COALESCE(o.order_context, '') <> 'repair_settlement'
           AND o.status NOT IN ('cancelled', 'canceled')
           AND {reportable_order}
           AND {returned_history_order}"
    );
    let order_agg_sql = format!(
        // W4b-iii: cents-with-real-fallback shim (removed in 4e).
        "SELECT COUNT(*) as cnt,
                COALESCE(SUM(COALESCE(o.total_amount_cents, CAST(ROUND(o.total_amount * 100) AS INTEGER))
                             + COALESCE(o.discount_amount_cents, CAST(ROUND(o.discount_amount * 100) AS INTEGER), 0)), 0) as gross_cents,
                COALESCE(SUM(COALESCE(o.discount_amount_cents, CAST(ROUND(o.discount_amount * 100) AS INTEGER))), 0) as discounts_cents,
                COALESCE(SUM(COALESCE(o.tip_amount_cents, CAST(ROUND(o.tip_amount * 100) AS INTEGER))), 0) as tips_cents
         {reportable_orders_from}"
    );
    let order_agg = conn
        .query_row(
            &order_agg_sql,
            params![period_start, cutoff_param, branch_id, last_z_anchor],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    Cents::new(row.get::<_, i64>(1)?).to_f64_dp2(),
                    Cents::new(row.get::<_, i64>(2)?).to_f64_dp2(),
                    Cents::new(row.get::<_, i64>(3)?).to_f64_dp2(),
                ))
            },
        )
        .unwrap_or((0, 0.0, 0.0, 0.0));

    let (ordinary_orders, order_gross_sales, order_discounts_total, tips_total) = order_agg;
    // Line discounts (founder, 28/11/2026) join the discounts and the gross alike.
    let line_discount_cents = load_line_discount_cents(
        &conn,
        &reportable_orders_from,
        params![period_start, cutoff_param, branch_id, last_z_anchor],
    )?;
    let ordinary_gross_sales =
        Cents::new(Cents::round_half_even(order_gross_sales).as_i64() + line_discount_cents)
            .to_f64_dp2();
    let discounts_total =
        Cents::new(Cents::round_half_even(order_discounts_total).as_i64() + line_discount_cents)
            .to_f64_dp2();
    let staff_tips = load_staff_tips(
        &conn,
        &reportable_orders_from,
        params![period_start, cutoff_param, branch_id, last_z_anchor],
    )?;
    let (order_tax_total_cents, order_vat_breakdown) = order_vat_cents(
        &conn,
        &format!("{ORDER_VAT_COLUMNS} {reportable_orders_from}"),
        params![period_start, cutoff_param, branch_id, last_z_anchor],
    )?;
    // #180: the repair VAT of the shifts whose repair money this Z counts.
    let vat_breakdown =
        merge_repair_vat_into_z_breakdown(&order_vat_breakdown, repair_projection.get("repairVat"));
    let tax_total_cents =
        with_repair_vat_cents(order_tax_total_cents, &order_vat_breakdown, &vat_breakdown);

    // What the predicate above held back, so it is excluded from the totals
    // but never from the operator's sight (rendered as «μεταφορά από κλεισμένη
    // ημέρα» in the Z reconciliation panel).
    let carried_over = load_carried_over_from_closed_days(
        &conn,
        branch_id.as_str(),
        period_start.as_str(),
        cutoff_param,
        lower_bound_mode,
        last_z_anchor.as_deref(),
    )?;
    let total_orders = ordinary_orders + repair_orders_count;
    let mut hotel = hotel_report_totals(
        &conn,
        &reportable_orders_from,
        params![period_start, cutoff_param, branch_id, last_z_anchor],
    )?;
    let gross_sales =
        ordinary_gross_sales + repair_tender_sales - hotel["transferGross"].as_f64().unwrap_or(0.0);

    // --- Payments: breakdown by method across all shifts ---
    let payment_scope_expr = business_day::order_financial_timestamp_expr("o");
    let payment_scope_predicate = lower_bound_mode.sql_predicate(&payment_scope_expr, "?1");
    let payment_order_window = format!(
        "({payment_scope_predicate}
          AND (?2 IS NULL OR julianday({payment_scope_expr}) <= julianday(?2)))"
    );
    let older_payment_scope =
        z_report_older_movement_scope_sql("op", "paymentIds", lower_bound_mode);
    // W4b-iii: cents-with-real-fallback shim (removed in 4e).
    // THE-437: platform-settled money (prepaid online, or COD collected by the
    // platform's own rider) is auto-recorded as method='other' with a
    // `platform_settlement:*` transaction_ref. Split it out of the catch-all
    // `other` bucket so the Z shows it as its own line — revenue that arrives
    // by bank settlement and must never look like drawer cash.
    //
    // For orders of the window, population parity with turnover (review item E,
    // 16/09/2026). This query carries no `{reportable_order}` clause and does
    // not need one: BOTH halves of that predicate
    // (`open_unsettled_table_tab_expr`, `paid_order_swept_by_last_z_expr`)
    // require `NOT EXISTS (a completed order_payments row)`, and this query
    // only counts `op.status = 'completed'`. An order the predicate hides
    // therefore contributes zero here by construction — the two sides agree on
    // the same orders. Pinned by
    // `test_turnover_and_coverage_agree_on_the_reportable_population`; if that
    // predicate ever stops requiring "no completed payments", this query must
    // grow the clause (and a `?4` anchor param) or coverage will outrun
    // turnover.
    let payment_scope_sql = format!(
        "SELECT op.method,
                CASE WHEN op.method NOT IN ('cash','card','twint')
                          AND COALESCE(op.transaction_ref, '') LIKE 'platform_settlement:%'
                     THEN COALESCE(op.transaction_ref, '')
                     ELSE '' END AS platform_ref,
                COUNT(*) as cnt,
                COALESCE(SUM(COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER))), 0) as total,
                    COALESCE(SUM(CASE WHEN op.method = 'twint' AND o.status IN ('cancelled','canceled','refunded') THEN COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER)) ELSE 0 END),0) as retained_total,
                COALESCE(SUM(CASE WHEN {payment_order_window} THEN 0
                    ELSE COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER)) END), 0),
                json_group_array(op.id)
         FROM order_payments op
         JOIN orders o ON o.id = op.order_id
         WHERE ({payment_order_window} OR {older_payment_scope})
           AND (?3 = '' OR o.branch_id = ?3 OR o.branch_id IS NULL)
           AND NOT {returned_history_payment}
           AND (op.status = 'completed' AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = ''))
           AND COALESCE(o.is_ghost, 0) = 0
           AND COALESCE(o.is_test, 0) = 0
           AND COALESCE(o.order_context, '') <> 'repair_settlement'
           AND (op.method <> 'twint' OR op.currency = 'CHF')
           AND (op.method = 'twint' OR o.status NOT IN ('cancelled', 'canceled', 'refunded'))
         GROUP BY op.method, platform_ref"
    );
    let mut pay_stmt = conn
        .prepare(&payment_scope_sql)
        .map_err(|e| format!("prepare payment query: {e}"))?;

    let mut cash_sales = 0.0_f64;
    let mut card_sales = 0.0_f64;
    let mut twint_sales = 0.0_f64;
    let mut retained_twint_sales = 0.0_f64;
    let mut other_sales = 0.0_f64;
    let mut platform_online_sales = 0.0_f64;
    let mut platform_cod_sales = 0.0_f64;
    let mut cash_count = 0_i64;
    let mut card_count = 0_i64;
    let mut twint_count = 0_i64;
    let mut other_count = 0_i64;
    let mut platform_online_count = 0_i64;
    let mut platform_cod_count = 0_i64;
    let mut older_payment_cents = 0_i64;
    let mut counted_payment_ids = Vec::<String>::new();

    let pay_rows = pay_stmt
        .query_map(params![period_start, cutoff_param, branch_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                Cents::new(row.get::<_, i64>(3)?).to_f64_dp2(),
                Cents::new(row.get::<_, i64>(4)?).to_f64_dp2(),
                row.get::<_, i64>(5)?,
                row.get::<_, String>(6)?,
            ))
        })
        .map_err(|e| format!("query payments: {e}"))?;

    for row in pay_rows.flatten() {
        let (method, platform_ref, count, total, retained_total, older_cents, ids) = row;
        older_payment_cents += older_cents;
        counted_payment_ids.extend(
            serde_json::from_str::<Vec<String>>(&ids)
                .map_err(|e| format!("read counted Z payments: {e}"))?,
        );
        match method.as_str() {
            "cash" => {
                cash_sales += total;
                cash_count += count;
            }
            "card" => {
                card_sales += total;
                card_count += count;
            }
            "twint" => {
                twint_sales += total;
                retained_twint_sales += retained_total;
                twint_count += count;
            }
            _ if platform_ref.starts_with("platform_settlement:online") => {
                platform_online_sales += total;
                platform_online_count += count;
            }
            _ if platform_ref.starts_with("platform_settlement:cod") => {
                platform_cod_sales += total;
                platform_cod_count += count;
            }
            _ => {
                other_sales += total;
                other_count += count;
            }
        }
    }
    cash_sales += repair_cash_sales;
    card_sales += repair_card_sales;
    other_sales += repair_tender_sales - repair_cash_sales - repair_card_sales;
    if repair_orders_count > 0 {
        if repair_cash_sales.abs() > 0.000001 && repair_card_sales.abs() <= 0.000001 {
            cash_count += repair_orders_count;
        } else if repair_card_sales.abs() > 0.000001 && repair_cash_sales.abs() <= 0.000001 {
            card_count += repair_orders_count;
        } else {
            other_count += repair_orders_count;
        }
    }

    // --- Per-platform breakdown (founder request 01/09/2026) ---
    //
    // The Z slip gets a ΠΛΑΤΦΟΡΜΕΣ section mirroring ΕΞΟΔΑ: per platform,
    // orders carried by the platform's own rider show count + amount (bank
    // money), while orders delivered by the store's own driver split into
    // the cash/card actually collected (those also keep appearing inside the
    // driver's own checkout section, unchanged).
    #[derive(Default)]
    struct PlatformDayAgg {
        fleet_orders: i64,
        fleet_amount: f64,
        vendor_orders: i64,
        vendor_amount: f64,
        vendor_cash: f64,
        vendor_card: f64,
    }
    let mut platform_aggs: std::collections::BTreeMap<String, PlatformDayAgg> =
        std::collections::BTreeMap::new();
    {
        let platform_scope_expr = business_day::order_financial_timestamp_expr("o");
        let platform_scope_predicate = lower_bound_mode.sql_predicate(&platform_scope_expr, "?1");
        // «POS x37» (founder, 16/09/2026): this block used to group every
        // order whose `plugin` was merely non-empty, so the store's own till
        // (`plugin = 'pos'`) printed inside ΠΛΑΤΦΟΡΜΕΣ next to efood and
        // Wolt. Only a marketplace we can NAME belongs here — the list is
        // closed, and anything else is reported as unclassified rather than
        // filed under a platform. See `crate::platforms`.
        let is_external_platform = crate::platforms::external_marketplace_sql_predicate("o.plugin");
        // instr() instead of LIKE: the marker contains `_`, which LIKE treats
        // as a single-character wildcard.
        let platform_orders_sql = format!(
            "SELECT LOWER(TRIM(COALESCE(o.plugin, ''))) AS platform,
                    CASE WHEN instr(COALESCE(o.ghost_metadata, ''),
                                    '\"delivery_provider\":\"platform_delivery\"') > 0
                         THEN 1 ELSE 0 END AS platform_fleet,
                    COUNT(*) AS cnt,
                    COALESCE(SUM(COALESCE(o.total_amount_cents,
                                          CAST(ROUND(o.total_amount * 100) AS INTEGER), 0)), 0)
             FROM orders o
             WHERE {platform_scope_predicate}
               AND (?2 IS NULL OR julianday({platform_scope_expr}) <= julianday(?2))
               AND (?3 = '' OR o.branch_id = ?3 OR o.branch_id IS NULL)
               AND COALESCE(o.is_ghost, 0) = 0
               AND COALESCE(o.is_test, 0) = 0
               AND o.status NOT IN ('cancelled', 'canceled', 'refunded')
               AND {is_external_platform}
               AND {reportable_order}
             GROUP BY platform, platform_fleet"
        );
        let mut platform_stmt = conn
            .prepare(&platform_orders_sql)
            .map_err(|e| format!("prepare platform breakdown query: {e}"))?;
        let platform_rows = platform_stmt
            .query_map(
                params![period_start, cutoff_param, branch_id, last_z_anchor],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        Cents::new(row.get::<_, i64>(3)?).to_f64_dp2(),
                    ))
                },
            )
            .map_err(|e| format!("query platform breakdown: {e}"))?;
        for row in platform_rows.flatten() {
            let (platform, is_platform_fleet, count, total) = row;
            let agg = platform_aggs.entry(platform).or_default();
            if is_platform_fleet == 1 {
                agg.fleet_orders += count;
                agg.fleet_amount += total;
            } else {
                agg.vendor_orders += count;
                agg.vendor_amount += total;
            }
        }

        let vendor_payments_sql = format!(
            "SELECT LOWER(TRIM(COALESCE(o.plugin, ''))) AS platform,
                    op.method,
                    COALESCE(SUM(COALESCE(op.amount_cents,
                                          CAST(ROUND(op.amount * 100) AS INTEGER))), 0)
             FROM order_payments op
             JOIN orders o ON o.id = op.order_id
             WHERE (({platform_scope_predicate}
               AND (?2 IS NULL OR julianday({platform_scope_expr}) <= julianday(?2)))
               OR {older_payment_scope})
               AND (?3 = '' OR o.branch_id = ?3 OR o.branch_id IS NULL)
               AND (op.status = 'completed' AND NOT (COALESCE(op.payment_origin, '') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id, '')) = ''))
               AND op.method IN ('cash', 'card')
               AND COALESCE(o.is_ghost, 0) = 0
               AND COALESCE(o.is_test, 0) = 0
               AND o.status NOT IN ('cancelled', 'canceled', 'refunded')
               AND {is_external_platform}
               AND instr(COALESCE(o.ghost_metadata, ''),
                         '\"delivery_provider\":\"platform_delivery\"') = 0
             GROUP BY platform, op.method"
        );
        let mut vendor_stmt = conn
            .prepare(&vendor_payments_sql)
            .map_err(|e| format!("prepare platform vendor payments query: {e}"))?;
        let vendor_rows = vendor_stmt
            .query_map(params![period_start, cutoff_param, branch_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    Cents::new(row.get::<_, i64>(2)?).to_f64_dp2(),
                ))
            })
            .map_err(|e| format!("query platform vendor payments: {e}"))?;
        for row in vendor_rows.flatten() {
            let (platform, method, total) = row;
            let agg = platform_aggs.entry(platform).or_default();
            match method.as_str() {
                "cash" => agg.vendor_cash += total,
                "card" => agg.vendor_card += total,
                _ => {}
            }
        }
    }
    let platform_breakdown: Vec<Value> = platform_aggs
        .iter()
        .map(|(platform, agg)| {
            serde_json::json!({
                "platform": platform,
                "fleetOrders": agg.fleet_orders,
                "fleetAmount": agg.fleet_amount,
                "fleetAmount_cents": Cents::round_half_even(agg.fleet_amount).as_i64(),
                "vendorOrders": agg.vendor_orders,
                "vendorAmount": agg.vendor_amount,
                "vendorAmount_cents": Cents::round_half_even(agg.vendor_amount).as_i64(),
                "vendorCash": agg.vendor_cash,
                "vendorCash_cents": Cents::round_half_even(agg.vendor_cash).as_i64(),
                "vendorCard": agg.vendor_card,
                "vendorCard_cents": Cents::round_half_even(agg.vendor_card).as_i64(),
            })
        })
        .collect();

    // --- Adjustments: refunds and voids across all shifts ---
    let adjustment_scope_predicate = lower_bound_mode.sql_predicate("pa.created_at", "?1");
    let uncounted_adjustment_scope = z_report_uncounted_movement_sql("pa", "adjustmentIds");
    let uncounted_receipt_scope = z_report_uncounted_movement_sql("op", "paymentIds");
    // A later return must not move the original receipt into its payout day.
    let receipt_scope_expr = payment_scope_expr.replace(
        "op_fin.status = 'completed'",
        "op_fin.status IN ('completed','refunded','partially_refunded','voided')",
    );
    let receipt_scope_predicate = lower_bound_mode.sql_predicate(&receipt_scope_expr, "?1");
    let (tender_reconciliation, reconciliation_payment_ids, reconciliation_adjustment_ids) = load_tender_reconciliation(
        &conn,
        &format!("(({receipt_scope_predicate} AND (?2 IS NULL OR julianday({receipt_scope_expr})<=julianday(?2)))
                  OR {older_payment_scope}) AND {uncounted_receipt_scope}
                  AND (?3='' OR o.branch_id=?3 OR o.branch_id IS NULL) AND NOT {returned_history_payment}"),
        params![period_start,cutoff_param,branch_id],
        &format!("{adjustment_scope_predicate} AND {uncounted_adjustment_scope}
                  AND (?2 IS NULL OR julianday(pa.created_at)<=julianday(?2))
                  AND (?3='' OR o.branch_id=?3 OR o.branch_id IS NULL)"),
        params![period_start,cutoff_param,branch_id],
        (repair_tender_sales,repair_cash_sales,repair_card_sales,repair_orders_count),
    )?;

    // Returned receipts keep the sale's original instant after its status changes.
    let sale_scope_expr = format!(
        "COALESCE((SELECT MIN(julianday(sale_payment.created_at)) FROM order_payments sale_payment
                    WHERE sale_payment.order_id = o.id
                      AND sale_payment.status IN ('completed', 'refunded', 'voided')),
                  julianday({financial_expr}))"
    );
    let sale_start_predicate = lower_bound_mode.sql_predicate(&sale_scope_expr, "?1");
    let sales_adjustment_predicate = format!(
        "(o.status NOT IN ('cancelled', 'canceled', 'refunded') OR NOT ({sale_start_predicate}))"
    );
    let adjustment_scope_sql = format!(
        // W4b-iii: cents-with-real-fallback shim (removed in 4e).
        "SELECT COALESCE(o.order_context, ''), COALESCE(o.items, '[]'),
                COALESCE(o.total_amount_cents, CAST(ROUND(o.total_amount * 100) AS INTEGER), 0),
                COALESCE(SUM(CASE WHEN pa.adjustment_type = 'refund'
                    THEN COALESCE(pa.amount_cents, CAST(ROUND(pa.amount * 100) AS INTEGER)) ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN pa.adjustment_type = 'void'
                    THEN COALESCE(pa.amount_cents, CAST(ROUND(pa.amount * 100) AS INTEGER)) ELSE 0 END), 0),
                CASE WHEN {sales_adjustment_predicate} THEN 1 ELSE 0 END,
                json_group_array(pa.id)
         FROM payment_adjustments pa
         JOIN orders o ON o.id = pa.order_id
         WHERE {adjustment_scope_predicate}
           AND {uncounted_adjustment_scope}
           AND COALESCE(pa.imported_remote, 0) = 0
           AND (?2 IS NULL OR julianday(pa.created_at) <= julianday(?2))
           AND (?3 = '' OR o.branch_id = ?3 OR o.branch_id IS NULL)
           AND COALESCE(o.is_ghost, 0) = 0
           AND COALESCE(o.is_test, 0) = 0
           AND COALESCE(o.order_context, '') <> 'repair_settlement'
           AND ({sales_adjustment_predicate}
                OR (o.order_context = 'folio_settlement' AND o.status = 'refunded'))
         GROUP BY o.id"
    );
    let mut adj_stmt = conn
        .prepare(&adjustment_scope_sql)
        .map_err(|e| format!("prepare adjustment query: {e}"))?;

    // Tender-only returns still belong to the frozen movement ledger.
    counted_payment_ids.extend(reconciliation_payment_ids);
    let mut counted_adjustment_ids = reconciliation_adjustment_ids;
    let (mut refunds_cents, mut voids_cents) = (0_i64, 0_i64);
    let (mut transfer_refunds_cents, mut transfer_voids_cents) = (0_i64, 0_i64);

    let adj_rows = adj_stmt
        .query_map(params![period_start, cutoff_param, branch_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, bool>(5)?,
                row.get::<_, String>(6)?,
            ))
        })
        .map_err(|e| format!("query adjustments: {e}"))?;

    for row in adj_rows {
        let (context, items, total, refunds, voids, count_in_sales, ids) =
            row.map_err(|e| format!("read adjustments: {e}"))?;
        counted_adjustment_ids.extend(
            serde_json::from_str::<Vec<String>>(&ids)
                .map_err(|e| format!("read counted Z adjustments: {e}"))?,
        );
        if count_in_sales {
            refunds_cents += refunds;
            voids_cents += voids;
        }
        if context == "folio_settlement" && total > 0 {
            let lines: Vec<Value> = serde_json::from_str(&items)
                .map_err(|e| format!("Invalid folio settlement lines: {e}"))?;
            let transfers: i64 = lines
                .iter()
                .filter(|line| {
                    line.get("folio_line_kind").and_then(Value::as_str) == Some("transfer")
                })
                .map(|line| {
                    Cents::round_half_even(
                        line.get("total_price")
                            .or_else(|| line.get("line_total_gross"))
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0),
                    )
                    .as_i64()
                })
                .sum();
            if transfers > 0 {
                let share = |amount: i64| {
                    ((amount as i128 * transfers as i128 + total as i128 / 2) / total as i128)
                        as i64
                };
                transfer_refunds_cents += share(refunds);
                transfer_voids_cents += share(refunds + voids) - share(refunds);
            }
        }
    }
    let refunds_total = Cents::new(refunds_cents).to_f64_dp2();
    let voids_total = Cents::new(voids_cents).to_f64_dp2();
    counted_payment_ids.sort_unstable();
    counted_payment_ids.dedup();
    counted_adjustment_ids.sort_unstable();
    counted_adjustment_ids.dedup();
    // Transfer returns follow this window too, without lowering revenue twice.
    let transfer_gross_cents = hotel["transferGross_cents"].as_i64().unwrap_or(0);
    for (key, cents) in [
        ("transferRefundsTotal", transfer_refunds_cents),
        ("transferVoidsTotal", transfer_voids_cents),
        (
            "roomChargesCollected",
            transfer_gross_cents - transfer_refunds_cents - transfer_voids_cents,
        ),
    ] {
        hotel[key] = serde_json::json!(Cents::new(cents).to_f64_dp2());
        hotel[format!("{key}_cents")] = serde_json::json!(cents);
    }

    // --- Expenses (excluding staff_payment type) across all shifts ---
    // W4b-iii: cents-with-real-fallback shim (removed in 4e).
    let expenses_total: f64 = conn
        .query_row(
            &format!(
                "SELECT COALESCE(SUM(COALESCE(amount_cents, CAST(ROUND(amount * 100) AS INTEGER))), 0)
                 FROM shift_expenses
                 WHERE {}
                   AND (?2 IS NULL OR julianday(created_at) <= julianday(?2))
                   AND (?3 = '' OR branch_id = ?3 OR branch_id IS NULL)
                   AND (expense_type IS NULL OR expense_type != 'staff_payment')",
                lower_bound_mode.sql_predicate("created_at", "?1")
            ),
            params![period_start, cutoff_param, branch_id],
            |row| row.get::<_, i64>(0).map(|c| Cents::new(c).to_f64_dp2()),
        )
        .unwrap_or(0.0);

    // Expense items for report_json
    let mut exp_stmt = conn
        .prepare(&format!(
            // W4b-iii: cents-with-real-fallback shim (removed in 4e).
            "SELECT se.id, se.expense_type,
                    COALESCE(se.amount_cents, CAST(ROUND(se.amount * 100) AS INTEGER), 0),
                    se.description, se.created_at, ss.staff_name
             FROM shift_expenses se
             LEFT JOIN staff_shifts ss ON ss.id = se.staff_shift_id
             WHERE {}
               AND (?2 IS NULL OR julianday(se.created_at) <= julianday(?2))
               AND (?3 = '' OR se.branch_id = ?3 OR se.branch_id IS NULL)
               AND (se.expense_type IS NULL OR se.expense_type != 'staff_payment')
             ORDER BY se.created_at ASC",
            lower_bound_mode.sql_predicate("se.created_at", "?1")
        ))
        .map_err(|e| format!("prepare expense query: {e}"))?;

    let expense_items: Vec<Value> = exp_stmt
        .query_map(params![period_start, cutoff_param, branch_id], |row| {
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "expenseType": row.get::<_, Option<String>>(1)?,
                "amount": Cents::new(row.get::<_, i64>(2)?).to_f64_dp2(),
                "description": row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                "createdAt": row.get::<_, String>(4)?,
                "staffName": row.get::<_, Option<String>>(5)?,
            }))
        })
        .map_err(|e| format!("query expenses: {e}"))?
        .filter_map(|r| r.ok())
        .collect();

    // --- Cash drawer sessions (aggregate across all shifts) ---
    // W4b-iii: cents-with-real-fallback shim on 12 monetary SUMs.
    let drawer_expected_expr = drawer_expected_cents_expr(None);
    let mut drawer_agg = conn
        .query_row(
            &format!(
                "SELECT
                    COALESCE(SUM(COALESCE(opening_amount_cents, CAST(ROUND(opening_amount * 100) AS INTEGER))), 0),
                    COALESCE(SUM(COALESCE(closing_amount_cents, CAST(ROUND(closing_amount * 100) AS INTEGER))), 0),
                    COALESCE(SUM({drawer_expected_expr}), 0),
                    COALESCE(SUM(COALESCE(variance_amount_cents, CAST(ROUND(variance_amount * 100) AS INTEGER))), 0),
                    COALESCE(SUM(COALESCE(total_cash_sales_cents, CAST(ROUND(total_cash_sales * 100) AS INTEGER))), 0),
                    COALESCE(SUM(COALESCE(total_card_sales_cents, CAST(ROUND(total_card_sales * 100) AS INTEGER))), 0),
                    COALESCE(SUM(COALESCE(total_refunds_cents, CAST(ROUND(total_refunds * 100) AS INTEGER))), 0),
                    COALESCE(SUM(COALESCE(total_expenses_cents, CAST(ROUND(total_expenses * 100) AS INTEGER))), 0),
                    COALESCE(SUM(COALESCE(cash_drops_cents, CAST(ROUND(cash_drops * 100) AS INTEGER))), 0),
                    COALESCE(SUM(COALESCE(driver_cash_given_cents, CAST(ROUND(driver_cash_given * 100) AS INTEGER))), 0),
                    COALESCE(SUM(COALESCE(driver_cash_returned_cents, CAST(ROUND(driver_cash_returned * 100) AS INTEGER))), 0),
                    SUM(CASE WHEN (reconciled = 0 OR reconciled IS NULL) THEN 1 ELSE 0 END),
                    COALESCE(SUM(COALESCE(total_staff_payments_cents, CAST(ROUND(total_staff_payments * 100) AS INTEGER))), 0)
             FROM cash_drawer_sessions
             WHERE {}
               AND (?2 IS NULL OR julianday(opened_at) <= julianday(?2))
               AND (?3 = '' OR branch_id = ?3 OR branch_id IS NULL)",
                lower_bound_mode.sql_predicate("opened_at", "?1")
            ),
            params![period_start, cutoff_param, branch_id],
            |row| {
                Ok(serde_json::json!({
                    "openingTotal": Cents::new(row.get::<_, i64>(0)?).to_f64_dp2(),
                    "closing": Cents::new(row.get::<_, i64>(1)?).to_f64_dp2(),
                    "expected": Cents::new(row.get::<_, i64>(2)?).to_f64_dp2(),
                    "totalVariance": Cents::new(row.get::<_, i64>(3)?).to_f64_dp2(),
                    "cashSales": Cents::new(row.get::<_, i64>(4)?).to_f64_dp2(),
                    "cardSales": Cents::new(row.get::<_, i64>(5)?).to_f64_dp2(),
                    "totalRefunds": Cents::new(row.get::<_, i64>(6)?).to_f64_dp2(),
                    "totalExpenses": Cents::new(row.get::<_, i64>(7)?).to_f64_dp2(),
                    "totalCashDrops": Cents::new(row.get::<_, i64>(8)?).to_f64_dp2(),
                    "driverCashGiven": Cents::new(row.get::<_, i64>(9)?).to_f64_dp2(),
                    "driverCashReturned": Cents::new(row.get::<_, i64>(10)?).to_f64_dp2(),
                    "unreconciledCount": row.get::<_, i64>(11)?,
                    "staffPaymentsTotal": Cents::new(row.get::<_, i64>(12)?).to_f64_dp2(),
                }))
            },
        )
        .ok();

    let cash_breakdown_rows: Vec<Value> = shifts
        .iter()
        .filter(|shift| matches!(shift.role_type.as_str(), "driver" | "server"))
        .map(|shift| {
            build_staff_cash_breakdown_row(
                &conn,
                &shift.id,
                shift.staff_name.as_deref(),
                &shift.role_type,
                shift.opening_cash,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;

    let driver_cash_breakdown: Vec<Value> = cash_breakdown_rows
        .iter()
        .filter(|row| row["roleType"].as_str() == Some("driver"))
        .cloned()
        .collect();
    let waiter_cash_breakdown: Vec<Value> = cash_breakdown_rows
        .iter()
        .filter(|row| row["roleType"].as_str() == Some("server"))
        .cloned()
        .collect();

    // --- Order type breakdown across all shifts in the period ---
    let order_type_scope_expr = business_day::order_financial_timestamp_expr("o");
    let order_type_scope_predicate = lower_bound_mode.sql_predicate(&order_type_scope_expr, "?1");
    // Gap review P0-03: keep the per-type breakdown consistent with the main
    // order aggregate — uncollected open tabs are not part of this day's sales.
    let order_type_open_tab = business_day::open_unsettled_table_tab_expr("o");
    // W4b-iii: cents-with-real-fallback shim (removed in 4e).
    let order_type_scope_sql = format!(
        "SELECT COALESCE(o.order_type, 'dine-in'), COUNT(*),
                COALESCE(SUM(COALESCE(o.total_amount_cents, CAST(ROUND(o.total_amount * 100) AS INTEGER))), 0)
         FROM orders o
         WHERE {order_type_scope_predicate}
           AND (?2 IS NULL OR julianday({order_type_scope_expr}) <= julianday(?2))
           AND (?3 = '' OR o.branch_id = ?3 OR o.branch_id IS NULL)
           AND COALESCE(o.is_ghost, 0) = 0
           AND COALESCE(o.is_test, 0) = 0
           AND COALESCE(o.order_context, '') <> 'repair_settlement'
           AND o.status NOT IN ('cancelled', 'canceled')
           AND COALESCE(o.order_context,'') <> 'folio_settlement'
           AND NOT {order_type_open_tab}
           AND {returned_history_order}
         GROUP BY COALESCE(o.order_type, 'dine-in')"
    );
    let mut ot_stmt = conn
        .prepare(&order_type_scope_sql)
        .map_err(|e| format!("prepare order_type query: {e}"))?;

    let mut room_service_orders = 0_i64;
    let mut room_service_sales = 0.0_f64;
    // «Υπηρεσίες» (founder 29/11/2026): sales of services, their own Z line.
    let mut service_orders = 0_i64;
    let mut service_sales = 0.0_f64;
    let mut drive_through_orders = 0_i64;
    let mut drive_through_sales = 0.0_f64;
    let mut dine_in_orders = 0_i64;
    let mut dine_in_sales = 0.0_f64;
    let mut takeaway_orders = 0_i64;
    let mut takeaway_sales = 0.0_f64;
    let mut delivery_orders = 0_i64;
    let mut delivery_sales = 0.0_f64;

    let ot_rows = ot_stmt
        .query_map(params![period_start, cutoff_param, branch_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                Cents::new(row.get::<_, i64>(2)?).to_f64_dp2(),
            ))
        })
        .map_err(|e| format!("query order_type: {e}"))?;

    for row in ot_rows.flatten() {
        let (otype, count, total) = row;
        match otype.as_str() {
            "dine-in" | "dine_in" => {
                dine_in_orders += count;
                dine_in_sales += total;
            }
            "takeaway" | "pickup" => {
                takeaway_orders += count;
                takeaway_sales += total;
            }
            "room_service" | "room-service" => {
                room_service_orders += count;
                room_service_sales += total;
            }
            "service" => {
                service_orders += count;
                service_sales += total;
            }
            "drive_through" | "drive-through" | "drive_thru" => {
                drive_through_orders += count;
                drive_through_sales += total;
            }
            "delivery" => {
                delivery_orders += count;
                delivery_sales += total;
            }
            _ => {
                dine_in_orders += count;
                dine_in_sales += total;
            }
        }
    }

    // --- Staff payments total across all shifts ---
    let staff_payments_total: f64 = conn
        .query_row(
            &format!(
                "SELECT COALESCE(SUM(sp.amount), 0)
                 FROM staff_payments sp
                 LEFT JOIN staff_shifts ss ON ss.id = sp.cashier_shift_id
                 WHERE {}
                   AND (?2 IS NULL OR julianday(sp.created_at) <= julianday(?2))
                   AND (?3 = '' OR ss.branch_id = ?3 OR ss.branch_id IS NULL)",
                lower_bound_mode.sql_predicate("sp.created_at", "?1")
            ),
            params![period_start, cutoff_param, branch_id],
            |row| row.get(0),
        )
        .unwrap_or(0.0);
    let pending_expenses_count: i64 = conn
        .query_row(
            &format!(
                "SELECT COUNT(*)
             FROM shift_expenses
             WHERE {}
               AND (?2 IS NULL OR julianday(created_at) <= julianday(?2))
               AND (?3 = '' OR branch_id = ?3 OR branch_id IS NULL)
               AND status = 'pending'
               AND (expense_type IS NULL OR expense_type != 'staff_payment')",
                lower_bound_mode.sql_predicate("created_at", "?1")
            ),
            params![period_start, cutoff_param, branch_id],
            |row| row.get(0),
        )
        .unwrap_or(0);

    // --- Compute derived totals ---
    // See single-shift path for the rationale: gross_sales is order-level
    // (orders.total_amount, NOT cash_sales + card_sales), so subtracting
    // voids_total does not double-count against payment-level figures.
    let revenue_refunds_total =
        refunds_total - hotel["transferRefundsTotal"].as_f64().unwrap_or(0.0);
    let revenue_voids_total = voids_total - hotel["transferVoidsTotal"].as_f64().unwrap_or(0.0);
    let net_sales = gross_sales - revenue_refunds_total - revenue_voids_total - discounts_total;

    // Driver/server amounts are wallets handed out from the till, not extra
    // physical drawers. These role-filtered values are only the legacy
    // fallback when no cash_drawer_session snapshots exist.
    let physical_till_shifts = shifts
        .iter()
        .filter(|shift| matches!(shift.role_type.as_str(), "cashier" | "manager"))
        .collect::<Vec<_>>();
    let mut total_opening: f64 = physical_till_shifts
        .iter()
        .map(|shift| shift.opening_cash)
        .sum();
    let mut total_closing: f64 = physical_till_shifts
        .iter()
        .map(|shift| shift.closing_cash.unwrap_or(0.0))
        .sum();
    let mut total_expected: f64 = physical_till_shifts
        .iter()
        .map(|shift| shift.expected_cash.unwrap_or(0.0))
        .sum();
    let mut total_variance: f64 = physical_till_shifts
        .iter()
        .map(|shift| shift.cash_variance.unwrap_or(0.0))
        .sum();

    if drawer_agg.is_none() {
        drawer_agg = Some(serde_json::json!({
            "totalVariance": total_variance,
            "openingTotal": total_opening,
            "closing": total_closing,
            "expected": total_expected,
            "totalCashDrops": 0.0,
            "driverCashGiven": 0.0,
            "driverCashReturned": 0.0,
            "unreconciledCount": 0,
            "staffPaymentsTotal": staff_payments_total,
        }));
    }

    if let Some(ref mut drawer) = drawer_agg {
        if let Some(obj) = drawer.as_object_mut() {
            obj.insert(
                "driverCashBreakdown".to_string(),
                Value::Array(driver_cash_breakdown.clone()),
            );
            obj.insert(
                "waiterCashBreakdown".to_string(),
                Value::Array(waiter_cash_breakdown.clone()),
            );
        }
    }

    let terminal_id = storage::get_credential("terminal_id").unwrap_or_default();
    let terminal_name = resolve_terminal_display_name(&conn, None);

    let payments_breakdown = serde_json::json!({
        "cash": { "count": cash_count, "total": cash_sales },
        "card": { "count": card_count, "total": card_sales },
        "twint": { "count": twint_count, "total": twint_sales },
        "other": { "count": other_count, "total": other_sales },
        "platform_online": { "count": platform_online_count, "total": platform_online_sales },
        "platform_cod": { "count": platform_cod_count, "total": platform_cod_sales },
    });
    let mut sales_by_type = load_sales_by_type_for_period(
        &conn,
        branch_id.as_str(),
        &period_start,
        cutoff_param,
        lower_bound_mode,
    )?;
    if let Some(by_type) = sales_by_type.as_object_mut() {
        by_type.insert(
            "repair".to_string(),
            serde_json::json!({
                "count": repair_orders_count,
                "total": repair_tender_sales,
                "cash": repair_cash_sales,
                "card": repair_card_sales,
                "other": repair_tender_sales - repair_cash_sales - repair_card_sales,
            }),
        );
    }
    let drawer_rows = load_drawer_rows_for_period(
        &conn,
        &period_start,
        cutoff_param,
        lower_bound_mode,
        branch_id.as_str(),
    )?;
    let gift_close = {
        let mut gift_close = load_gift_close_report_for_window(
            &conn,
            branch_id.as_str(),
            period_start.as_str(),
            cutoff_param,
            lower_bound_mode,
        )?;
        // A confirmed original reports only inside this report's own drawer
        // population; anything else is a scope mismatch, never a silent skip.
        let report_drawer_ids = drawer_rows
            .iter()
            .filter_map(|row| row.get("id").and_then(Value::as_str))
            .collect::<std::collections::HashSet<_>>();
        let (in_report, outside): (Vec<_>, Vec<_>) = std::mem::take(&mut gift_close.originals)
            .into_iter()
            .partition(|row| report_drawer_ids.contains(row.drawer_id.as_str()));
        gift_close.originals = in_report;
        gift_close
            .blockers
            .extend(outside.into_iter().map(|row| GiftCloseBlocker {
                code: GIFT_CLOSE_PROOF_MISMATCH,
                shift_id: row.shift_id,
                drawer_id: row.drawer_id,
                staff_id: row.staff_id,
                staff_name: row.staff_name,
                pending_reason: None,
            }));
        gift_close
    };
    if let Some(drawer) = drawer_agg.as_mut() {
        let cash_cents: i64 = drawer_rows
            .iter()
            .map(|row| {
                Cents::round_half_even(row["cashSales"].as_f64().unwrap_or_default()).as_i64()
            })
            .sum();
        let repair_cents: i64 = drawer_rows
            .iter()
            .map(|row| {
                Cents::round_half_even(row["repairCash"].as_f64().unwrap_or_default()).as_i64()
            })
            .sum();
        drawer["cashSales"] = serde_json::json!(Cents::new(cash_cents).to_f64_dp2());
        drawer["repairCash"] = serde_json::json!(Cents::new(repair_cents).to_f64_dp2());
    }
    let mut money_in_drawer = if drawer_rows.is_empty() {
        if include_active_shifts {
            total_expected + total_variance
        } else {
            total_closing
        }
    } else {
        money_in_drawer_from_rows(&drawer_rows)
    };

    if !drawer_rows.is_empty() {
        total_opening = opening_in_drawer_from_rows(&drawer_rows);
        total_closing = money_in_drawer;

        let drawer_number = |key: &str| {
            drawer_agg
                .as_ref()
                .and_then(|drawer| drawer.get(key))
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
        };
        let expected_cents = Cents::round_half_even(total_opening).as_i64()
            + Cents::round_half_even(drawer_number("cashSales")).as_i64()
            - Cents::round_half_even(drawer_number("totalRefunds")).as_i64()
            - Cents::round_half_even(drawer_number("totalExpenses")).as_i64()
            - Cents::round_half_even(drawer_number("staffPaymentsTotal")).as_i64()
            - Cents::round_half_even(drawer_number("totalCashDrops")).as_i64()
            - Cents::round_half_even(drawer_number("driverCashGiven")).as_i64()
            + Cents::round_half_even(drawer_number("driverCashReturned")).as_i64()
            // Adopted gift-bound closes: the canonical gift liability cash and
            // canonical ordinary correction, each added exactly once.
            + gift_close.gift_cash_cents()
            + gift_close.ordinary_adjustment_cents();
        let closing_cents = Cents::round_half_even(total_closing).as_i64();
        total_expected = Cents::new(expected_cents).to_f64_dp2();
        total_variance = Cents::new(closing_cents - expected_cents).to_f64_dp2();
    } else {
        // Keep the response and report JSON aligned for legacy days that only
        // have cashier/manager shift snapshots.
        total_closing = money_in_drawer;
    }
    money_in_drawer = total_closing;

    if let Some(ref mut drawer) = drawer_agg {
        if let Some(obj) = drawer.as_object_mut() {
            for (key, value) in [
                ("openingTotal", total_opening),
                ("closing", total_closing),
                ("expected", total_expected),
                ("totalVariance", total_variance),
                ("moneyInDrawer", money_in_drawer),
            ] {
                obj.insert(key.to_string(), serde_json::json!(value));
                obj.insert(
                    format!("{key}_cents"),
                    serde_json::json!(Cents::round_half_even(value).as_i64()),
                );
            }
        }
    }
    if !gift_close.is_empty() {
        if let Some(ref mut drawer) = drawer_agg {
            gift_close.annotate_drawer(drawer, Cents::round_half_even(total_expected).as_i64());
        }
    }
    let cash_breakdown_lookup = driver_cash_breakdown
        .iter()
        .chain(waiter_cash_breakdown.iter())
        .filter_map(|row| {
            row.get("driverShiftId")
                .and_then(Value::as_str)
                .map(|shift_id| (shift_id.to_string(), row.clone()))
        })
        .collect::<HashMap<_, _>>();

    // --- Build per-staff reports ---
    let staff_reports: Vec<Value> = shifts
        .iter()
        .map(|shift| {
            build_staff_report(
                &conn,
                shift,
                &cash_breakdown_lookup,
                &period_start,
                &period_end,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let driver_summary = build_driver_summary(
        &staff_reports,
        &load_driver_unsettled_counts_for_period(
            &conn,
            &period_start,
            cutoff_param,
            lower_bound_mode,
        )?,
    );
    // Day-level order list (store + platform) for the modal's Orders tab;
    // same window and predicate as the `totalOrders` aggregate above.
    let (day_orders, day_orders_truncated) = load_day_order_details(
        &conn,
        branch_id.as_str(),
        period_start.as_str(),
        cutoff_param,
        lower_bound_mode,
    )?;

    // Build Electron-compatible report_json.
    // W4d-iv additive emission: every monetary float key carries a `_cents`
    // sibling. Mirrors the single-shift body at line 2844.
    let total_sales = gross_sales - discounts_total;
    let day_total = cash_sales
        + card_sales
        + twint_sales
        + other_sales
        + platform_online_sales
        + platform_cod_sales;

    // Reconciliation, computed on the SAME window and population as the
    // totals above. `sales.totalSales` is the order side, `daySummary.total`
    // the ledger side; when they disagree, `integrity.findings` names every
    // order responsible and `prepare_z_report_submission` refuses to close.
    let mut integrity_blockers = payment_integrity::load_branch_window_payment_blockers(
        &conn,
        branch_id.as_str(),
        period_start.as_str(),
        cutoff_param,
        lower_bound_mode == LowerBoundMode::Inclusive,
    )
    .map_err(|e| format!("load z-report integrity findings: {e}"))?;
    // The same `payments_need_review` findings the submission refuses on, so
    // the preview lists them (with their resolve action) before anyone
    // presses close. They carry no difference: the payments are counted
    // nowhere.
    integrity_blockers.extend(
        payment_integrity::load_payments_need_review_blockers(
            &conn,
            branch_id.as_str(),
            cutoff_param,
        )
        .map_err(|e| format!("load z-report payments needing review: {e}"))?,
    );
    // And the charged payments not saved, with their Save and resolve actions.
    integrity_blockers.extend(
        payment_integrity::load_payments_not_saved_blockers(&conn, branch_id.as_str())
            .map_err(|e| format!("load z-report charged payments not saved: {e}"))?,
    );
    // Cancelled orders of the period that still claim money with no payment
    // record (item D7, round 2): listed as WARNINGS, never blocking (no till
    // action resolves a cancel with no money). The submission gate
    // (`load_unsettled_payment_blockers_for_window`) does not read them.
    integrity_blockers.extend(
        payment_integrity::load_cancelled_order_claims_payment_findings(
            &conn,
            branch_id.as_str(),
            period_start.as_str(),
            cutoff_param,
            lower_bound_mode == LowerBoundMode::Inclusive,
        )
        .map_err(|e| format!("load z-report cancelled orders claiming a payment: {e}"))?,
    );
    let unclassified_platforms = load_unclassified_platform_sources(
        &conn,
        branch_id.as_str(),
        period_start.as_str(),
        cutoff_param,
        lower_bound_mode,
        last_z_anchor.as_deref(),
    )?;
    let refunded_orders = load_reconciliation_explanations(
        &conn,
        branch_id.as_str(),
        period_start.as_str(),
        cutoff_param,
        lower_bound_mode,
        last_z_anchor.as_deref(),
    )?;
    let integrity = build_z_integrity_block(
        total_sales,
        day_total,
        older_payment_cents,
        &carried_over,
        &unclassified_platforms,
        refunded_orders,
        (
            hotel["chargedToRoomCount"].as_i64().unwrap_or(0),
            hotel["chargedToRoom_cents"].as_i64().unwrap_or(0),
            hotel["roomChargesCollected_cents"].as_i64().unwrap_or(0),
        ),
        &integrity_blockers,
    );

    let currency = if repair_orders_count != 0
        || repair_tender_sales != 0.0
        || repair_cash_sales != 0.0
        || repair_card_sales != 0.0
    {
        None
    } else {
        report_window_currency(
            &conn,
            &branch_id,
            &period_start,
            cutoff_param,
            lower_bound_mode,
            report_currency_from_staff(&staff_reports, &gift_close),
        )?
    };
    let presentation = load_z_report_presentation(db, &conn, &branch_id);
    let discarded_corrections = crate::edit_settlement_recovery::discarded_corrections(
        &conn,
        &branch_id,
        &period_start,
        &period_end,
    )?;
    let mut report_json = serde_json::json!({
        "discardedCorrections": discarded_corrections,
        "countedMovements": { "paymentIds": counted_payment_ids, "adjustmentIds": counted_adjustment_ids },
        "vatBreakdown": vat_breakdown,
        "currency": currency,
        "presentation": presentation,
        "hotel": hotel,
        "paymentsBreakdown": payments_breakdown,
        "tenderReconciliation": tender_reconciliation,
        "date": date,
        "shifts": {
            "total": shifts_total,
            "cashier": shifts_cashier,
            "driver": shifts_driver,
            "kitchen": shifts_kitchen,
        },
        "sales": {
            "totalOrders": total_orders,
            "totalSales": total_sales,
            "totalSales_cents": Cents::round_half_even(total_sales).as_i64(),
            // The z_reports columns of this row, so the copy the server keeps
            // carries what the printed Z prints (founder, 14/10/2026).
            "revenueRefundsTotal":revenue_refunds_total,"revenueRefundsTotal_cents":Cents::round_half_even(revenue_refunds_total).as_i64(),
            "revenueVoidsTotal":revenue_voids_total,"revenueVoidsTotal_cents":Cents::round_half_even(revenue_voids_total).as_i64(),
            "grossSales": gross_sales,
            "grossSales_cents": Cents::round_half_even(gross_sales).as_i64(),
            "netSales": net_sales,
            "netSales_cents": Cents::round_half_even(net_sales).as_i64(),
            "refundsTotal": refunds_total,
            "refundsTotal_cents": Cents::round_half_even(refunds_total).as_i64(),
            "voidsTotal": voids_total,
            "voidsTotal_cents": Cents::round_half_even(voids_total).as_i64(),
            // The VAT these orders carry (`order_vat_cents`).
            "taxTotal": Cents::new(tax_total_cents).to_f64_dp2(),
            "taxTotal_cents": tax_total_cents,
            "discountsTotal": discounts_total,
            "discountsTotal_cents": Cents::round_half_even(discounts_total).as_i64(),
            "cashSales": cash_sales,
            "cashSales_cents": Cents::round_half_even(cash_sales).as_i64(),
            "cardSales": card_sales,
            "cardSales_cents": Cents::round_half_even(card_sales).as_i64(),
            "twintSales": twint_sales,
            "twintPaymentCount": twint_count,
            "retainedTwintSales": retained_twint_sales,
            "retainedTwintSalesCents": Cents::round_half_even(retained_twint_sales).as_i64(),
            "twintSalesCents": Cents::round_half_even(twint_sales).as_i64(),
            "twint_sales_cents": Cents::round_half_even(twint_sales).as_i64(),
            "platformOnlineSales": platform_online_sales,
            "platformOnlineSales_cents": Cents::round_half_even(platform_online_sales).as_i64(),
            "platformCodSales": platform_cod_sales,
            "platformCodSales_cents": Cents::round_half_even(platform_cod_sales).as_i64(),
            "platforms": platform_breakdown,
            "roomServiceOrders": room_service_orders,"roomServiceSales":room_service_sales,
            "roomServiceSales_cents":Cents::round_half_even(room_service_sales).as_i64(),
            "driveThroughOrders":drive_through_orders,"driveThroughSales":drive_through_sales,
            "driveThroughSales_cents":Cents::round_half_even(drive_through_sales).as_i64(),
            "dineInOrders": dine_in_orders,
            "dineInSales": dine_in_sales,
            "dineInSales_cents": Cents::round_half_even(dine_in_sales).as_i64(),
            "takeawayOrders": takeaway_orders,
            "takeawaySales": takeaway_sales,
            "takeawaySales_cents": Cents::round_half_even(takeaway_sales).as_i64(),
            "deliveryOrders": delivery_orders,
            "deliverySales": delivery_sales,
            "deliverySales_cents": Cents::round_half_even(delivery_sales).as_i64(),
            "repairOrders": repair_orders_count,
            "repairSales": repair_tender_sales,
            "repairSales_cents": Cents::round_half_even(repair_tender_sales).as_i64(),
            "byType": sales_by_type,
        },
        "cashDrawer": drawer_agg.as_ref().unwrap_or(&serde_json::json!({
            "totalVariance": total_variance,
            "totalVariance_cents": Cents::round_half_even(total_variance).as_i64(),
            "openingTotal": total_opening,
            "openingTotal_cents": Cents::round_half_even(total_opening).as_i64(),
        })),
        "expenses": {
            "total": expenses_total,
            "total_cents": Cents::round_half_even(expenses_total).as_i64(),
            "staffPaymentsTotal": staff_payments_total,
            "staffPaymentsTotal_cents": Cents::round_half_even(staff_payments_total).as_i64(),
            "pendingCount": pending_expenses_count,
            "items": expense_items,
        },
        "driverEarnings": driver_summary,
        "drawers": drawer_rows,
        "staffPayments": {
            "total": staff_payments_total,
            "total_cents": Cents::round_half_even(staff_payments_total).as_i64(),
        },
        "tips": {
            "total": tips_total,
            "total_cents": Cents::round_half_even(tips_total).as_i64(),
        },
        "staffTips": staff_tips,
        "daySummary": {
            "cashTotal": cash_sales,
            "cashTotal_cents": Cents::round_half_even(cash_sales).as_i64(),
            "cardTotal": card_sales,
            "cardTotal_cents": Cents::round_half_even(card_sales).as_i64(),
            "twintTotal": twint_sales,
            "twintTotal_cents": Cents::round_half_even(twint_sales).as_i64(),
            "platformOnlineTotal": platform_online_sales,
            "platformOnlineTotal_cents": Cents::round_half_even(platform_online_sales).as_i64(),
            "platformCodTotal": platform_cod_sales,
            "platformCodTotal_cents": Cents::round_half_even(platform_cod_sales).as_i64(),
            "total": day_total,
            "total_cents": Cents::round_half_even(day_total).as_i64(),
            "totalOrders": total_orders,
        },
        "staffReports": staff_reports,
        // Founder (06/09/2026): the Orders tab lists the whole day, not the
        // staff subset. Date-path only — the legacy single-shift builder
        // (`generate_z_report`) reports one shift by design.
        "dayOrders": day_orders,
        "dayOrdersTruncated": day_orders_truncated,
        // Founder rule 16/09/2026: a paid order must have canonical completed
        // payment coverage. This block is the Z's proof, and the reason it
        // refuses to close when the proof fails.
        "integrity": integrity,
    });
    // «Υπηρεσίες» (founder 29/11/2026): its figures are written only on a day with service sales, so a Z without
    // them reads exactly as released (the frozen no-waiter baseline), as the hotel figures of #59.
    if service_orders != 0 || service_sales != 0.0 {
        report_json["sales"]["serviceOrders"] = serde_json::json!(service_orders);
        report_json["sales"]["serviceSales"] = serde_json::json!(service_sales);
        report_json["sales"]["serviceSales_cents"] =
            serde_json::json!(Cents::round_half_even(service_sales).as_i64());
    }
    if !gift_close.is_empty() {
        if let Some(obj) = report_json.as_object_mut() {
            obj.insert(
                GIFT_CLOSE_REPORT_KEY.to_string(),
                gift_close.projection_value(),
            );
        }
    }
    canonicalize_report_json_period(&mut report_json, period_start.as_str(), period_end.as_str());
    if let Some(obj) = report_json.as_object_mut() {
        obj.insert(
            BUSINESS_DAY_START_REPORT_KEY.to_string(),
            day_start_at.map_or(Value::Null, Value::String),
        );
    }

    Ok(BuiltDateZReport {
        shift_id_for_db: shifts.first().map(|s| s.id.clone()),
        shift_count: shifts.len() as i64,
        branch_id,
        terminal_id,
        terminal_name,
        report_date: date,
        generated_at: Utc::now().to_rfc3339(),
        gross_sales,
        net_sales,
        total_orders,
        cash_sales,
        card_sales,
        twint_sales,
        refunds_total,
        voids_total,
        discounts_total,
        tips_total,
        expenses_total,
        total_variance,
        total_opening,
        total_closing,
        total_expected,
        payments_breakdown,
        report_json,
        gift_close,
    })
}

pub fn preview_z_report_for_date(db: &DbState, payload: &Value) -> Result<Value, String> {
    if let Some(existing) = load_existing_local_z_report_response(db, payload)? {
        return Ok(existing);
    }

    let built = build_z_report_for_date(db, payload, true)?;
    if built.shift_count == 0 {
        info!("No closed shifts in period — returning preview-only Z-report");
    }
    Ok(preview_response_from_built_date_z_report(&built, true))
}

/// Persist the Z of the current window. The submission generates through
/// `generate_z_report_for_window` with the window it froze; this resolving
/// entry point serves tests and the gift-close print fixtures.
#[cfg_attr(not(test), allow(dead_code))]
pub fn generate_z_report_for_date(db: &DbState, payload: &Value) -> Result<Value, String> {
    generate_z_report_for_window(db, payload, None, None)
}

/// `phone_shifts`: the stored Z's phone staff section (`phoneShifts`, founder
/// rule 13/10/2026), already cut to the window; `None` when the phone-shift
/// check was skipped (a server without it), so the key stays absent.
fn generate_z_report_for_window(
    db: &DbState,
    payload: &Value,
    closing_window: Option<&EffectiveZReportWindow>,
    phone_shifts: Option<&[Value]>,
) -> Result<Value, String> {
    let mut built = build_z_report_for_window(db, payload, false, closing_window)?;
    if built.shift_count == 0 {
        info!("No closed shifts in period — returning preview-only Z-report");
        return Ok(preview_response_from_built_date_z_report(&built, true));
    }
    if let Some(message) = built.gift_close.blocker_message() {
        return Err(message);
    }

    let conn = db
        .lock_traced("z_report_generate_for_date")
        .map_err(|e| e.to_string())?;
    let (period_start, period_end) = extract_period_bounds_from_report_json(&built.report_json);
    let period_start =
        period_start.ok_or("Missing reportJson.periodStart for Z-report persistence")?;
    let period_end = period_end.ok_or("Missing reportJson.periodEnd for Z-report persistence")?;

    let matching_ids = load_matching_local_z_report_ids_for_window(
        &conn,
        built.branch_id.as_str(),
        built.report_date.as_str(),
        period_start.as_str(),
        period_end.as_str(),
    )?;

    if let Some(existing_id) = matching_ids.first() {
        let existing_id = existing_id.clone();
        // A retry of an issued Z closes its frozen window again. The rebuild
        // above only names that window and feeds the guards; the queue gets
        // the stored Z exactly as it was printed (founder rule 14/10/2026),
        // never the window as it reads now.
        ensure_gift_close_snapshot_current(&conn, &existing_id, &built.gift_close)?;
        match z_report_window_drift(&conn, &existing_id, &built) {
            Ok(drift) if !drift.is_empty() => warn!(
                z_report_id = %existing_id,
                drift = %drift.join(", "),
                "Stored Z-report differs from its window now; queueing the stored report unchanged"
            ),
            Ok(_) => {}
            Err(error) => warn!(
                z_report_id = %existing_id,
                error = %error,
                "Could not compare the stored Z-report with its window"
            ),
        }
        let stored_sync_payload = stored_z_report_sync_payload(&conn, &existing_id)?;
        ensure_z_report_sync_queue_row(
            &conn,
            &existing_id,
            &stored_sync_payload,
            &built.generated_at,
        )?;
        let _ = prune_duplicate_local_z_reports_for_window(
            &conn,
            built.branch_id.as_str(),
            built.report_date.as_str(),
            period_start.as_str(),
            period_end.as_str(),
            existing_id.as_str(),
        )?;

        return get_z_report_by_id(&conn, &existing_id).map(|mut report| {
            if let Some(obj) = report.as_object_mut() {
                if let Some(terminal_name) = built.terminal_name.clone() {
                    obj.entry("terminalName".to_string())
                        .or_insert(serde_json::Value::String(terminal_name));
                }
                obj.entry("shiftCount".to_string())
                    .or_insert(serde_json::json!(built.shift_count));
            }

            serde_json::json!({
                "success": true,
                "existing": true,
                "zReportId": existing_id,
                "report": report,
            })
        });
    }

    let z_report_id = Uuid::new_v4().to_string();
    // The phones' staff section rides only on a new report: an issued Z is
    // queued exactly as it was stored (above). `staffReports` and every total
    // stay the till's own.
    if let (Some(phone_shifts), Some(report)) = (phone_shifts, built.report_json.as_object_mut()) {
        report.insert(
            PHONE_SHIFTS_REPORT_KEY.to_string(),
            Value::Array(phone_shifts.to_vec()),
        );
    }
    // Offline week (founder 21/10/2026): the orders this window counted, by
    // the client id the server knows them by, so the server closes exactly
    // these under this Z whenever it arrives (replayed payments carry the
    // replay day); and the records a manager set aside (Ω4), listed as "not
    // on the server". Stored in the report itself: the server keeps the Z the
    // till stored and printed (founder rule 14/10/2026).
    let lower_bound_mode = closing_window
        .map(|window| window.lower_bound_mode)
        .unwrap_or_else(|| resolve_lower_bound_mode(&conn));
    let closed_order_client_ids = load_window_closed_order_client_ids(
        &conn,
        built.branch_id.as_str(),
        period_start.as_str(),
        period_end.as_str(),
        lower_bound_mode,
    )?;
    let not_on_server = load_not_on_server_entries(&conn, None, period_end.as_str())?;
    if let Some(report) = built.report_json.as_object_mut() {
        if !closed_order_client_ids.is_empty() {
            report.insert(
                CLOSED_ORDER_CLIENT_IDS_REPORT_KEY.to_string(),
                serde_json::json!(closed_order_client_ids),
            );
        }
        if !not_on_server.is_empty() {
            report.insert(
                NOT_ON_SERVER_REPORT_KEY.to_string(),
                Value::Array(
                    not_on_server
                        .iter()
                        .map(|entry| entry.value.clone())
                        .collect(),
                ),
            );
        }
    }
    let payments_json_str = built.payments_breakdown.to_string();
    let report_json_str = built.report_json.to_string();
    // The new row and its submission carry the same report.
    let sync_payload = serde_json::json!({
        "terminal_id": built.terminal_id,
        "branch_id": built.branch_id,
        "report_date": built.report_date,
        "report_data": built.report_json,
    })
    .to_string();
    let shift_id_for_db = built
        .shift_id_for_db
        .clone()
        .ok_or("Missing shiftId for persisted multi-shift Z-report")?;

    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| format!("begin transaction: {e}"))?;

    // Race-guard — see the single-shift generate_z_report path above for
    // rationale. Two callers that both pass the pre-tx idempotency SELECT
    // will serialize here; the second must exit without inserting a
    // duplicate row for the same shift.
    let racing_existing: Option<String> = conn
        .query_row(
            "SELECT id FROM z_reports WHERE shift_id = ?1",
            params![shift_id_for_db],
            |row| row.get(0),
        )
        .ok();
    if let Some(existing_id) = racing_existing {
        // Wave 6: ROLLBACK, not COMMIT. We opened BEGIN IMMEDIATE but
        // performed no writes on the idempotency-race short-circuit
        // path; COMMIT forces a zero-op WAL checkpoint marker.
        // ROLLBACK is semantically identical (no writes to undo) and
        // keeps the journal clean.
        let _ = conn.execute_batch("ROLLBACK");
        ensure_gift_close_snapshot_current(&conn, &existing_id, &built.gift_close)?;
        return get_z_report_by_id(&conn, &existing_id).map(|report| {
            serde_json::json!({
                "success": true,
                "existing": true,
                "report": report,
            })
        });
    }

    // W4c dual-write: every monetary REAL column gets its `_cents` sibling
    // (multi-shift z-report variant — uses `built.*` aggregates).
    let built_gross_sales_cents = Cents::round_half_even(built.gross_sales).as_i64();
    let built_net_sales_cents = Cents::round_half_even(built.net_sales).as_i64();
    let built_cash_sales_cents = Cents::round_half_even(built.cash_sales).as_i64();
    let built_card_sales_cents = Cents::round_half_even(built.card_sales).as_i64();
    let built_refunds_total_cents = Cents::round_half_even(built.refunds_total).as_i64();
    let built_voids_total_cents = Cents::round_half_even(built.voids_total).as_i64();
    let built_discounts_total_cents = Cents::round_half_even(built.discounts_total).as_i64();
    let built_tips_total_cents = Cents::round_half_even(built.tips_total).as_i64();
    let built_expenses_total_cents = Cents::round_half_even(built.expenses_total).as_i64();
    let built_total_variance_cents = Cents::round_half_even(built.total_variance).as_i64();
    let built_total_opening_cents = Cents::round_half_even(built.total_opening).as_i64();
    let built_total_closing_cents = Cents::round_half_even(built.total_closing).as_i64();
    let built_total_expected_cents = Cents::round_half_even(built.total_expected).as_i64();
    let result = (|| -> Result<(), String> {
        conn.execute(
            "INSERT INTO z_reports (
                id, shift_id, branch_id, terminal_id, report_date, generated_at,
                gross_sales, gross_sales_cents,
                net_sales, net_sales_cents,
                total_orders,
                cash_sales, cash_sales_cents,
                card_sales, card_sales_cents,
                refunds_total, refunds_total_cents,
                voids_total, voids_total_cents,
                discounts_total, discounts_total_cents,
                tips_total, tips_total_cents,
                expenses_total, expenses_total_cents,
                cash_variance, cash_variance_cents,
                opening_cash, opening_cash_cents,
                closing_cash, closing_cash_cents,
                expected_cash, expected_cash_cents,
                payments_breakdown_json, report_json,
                sync_state, created_at, updated_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6,
                ?7, ?8,
                ?9, ?10,
                ?11,
                ?12, ?13,
                ?14, ?15,
                ?16, ?17,
                ?18, ?19,
                ?20, ?21,
                ?22, ?23,
                ?24, ?25,
                ?26, ?27,
                ?28, ?29,
                ?30, ?31,
                ?32, ?33,
                ?34, ?35,
                'pending', ?36, ?36
             )",
            params![
                z_report_id,
                shift_id_for_db,
                built.branch_id,
                built.terminal_id,
                built.report_date,
                built.generated_at,
                built.gross_sales,
                built_gross_sales_cents,
                built.net_sales,
                built_net_sales_cents,
                built.total_orders,
                built.cash_sales,
                built_cash_sales_cents,
                built.card_sales,
                built_card_sales_cents,
                built.refunds_total,
                built_refunds_total_cents,
                built.voids_total,
                built_voids_total_cents,
                built.discounts_total,
                built_discounts_total_cents,
                built.tips_total,
                built_tips_total_cents,
                built.expenses_total,
                built_expenses_total_cents,
                built.total_variance,
                built_total_variance_cents,
                built.total_opening,
                built_total_opening_cents,
                built.total_closing,
                built_total_closing_cents,
                built.total_expected,
                built_total_expected_cents,
                payments_json_str,
                report_json_str,
                built.generated_at,
            ],
        )
        .map_err(|e| format!("insert z_report: {e}"))?;

        // The frozen window and the counted orders (migration v104).
        conn.execute(
            "UPDATE z_reports
                SET window_period_start = ?2, window_cutoff = ?3, closed_order_client_ids = ?4
              WHERE id = ?1",
            params![
                z_report_id,
                period_start,
                period_end,
                serde_json::json!(closed_order_client_ids).to_string()
            ],
        )
        .map_err(|e| format!("store the z_report window: {e}"))?;
        attribute_not_on_server_entries(&conn, &z_report_id, &not_on_server)?;

        ensure_z_report_sync_queue_row(&conn, &z_report_id, &sync_payload, &built.generated_at)?;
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

    info!(
        z_report_id = %z_report_id,
        shifts_count = %built.shift_count,
        gross_sales = %built.gross_sales,
        net_sales = %built.net_sales,
        "Multi-shift Z-report generated"
    );

    Ok(serde_json::json!({
        "success": true,
        "existing": false,
        "zReportId": z_report_id,
        "report": {
            "id": z_report_id,
            "currency": built.report_json.get("currency").cloned().unwrap_or(Value::Null),
            "shiftId": shift_id_for_db,
            "shiftCount": built.shift_count,
            "branchId": built.branch_id,
            "terminalId": built.terminal_id,
            "terminalName": built.terminal_name,
            "reportDate": built.report_date,
            "generatedAt": built.generated_at,
            "grossSales": built.gross_sales,
            "netSales": built.net_sales,
            "totalOrders": built.total_orders,
            "cashSales": built.cash_sales,
            "cardSales": built.card_sales,
            "twintSales": built.twint_sales,
            "refundsTotal": built.refunds_total,
            "voidsTotal": built.voids_total,
            "discountsTotal": built.discounts_total,
            "tipsTotal": built.tips_total,
            "expensesTotal": built.expenses_total,
            "cashVariance": built.total_variance,
            "openingCash": built.total_opening,
            "closingCash": built.total_closing,
            "expectedCash": built.total_expected,
            "paymentsBreakdown": built.payments_breakdown,
            "reportJson": built.report_json,
            "syncState": "pending",
        },
    }))
}

// ---------------------------------------------------------------------------
// Submit Z-report + finalize end-of-day (Gap 8)
// ---------------------------------------------------------------------------

fn payload_for_z_report_window(
    payload: &Value,
    branch_id: &str,
    window: &EffectiveZReportWindow,
) -> Value {
    let mut normalized = payload.as_object().cloned().unwrap_or_default();
    normalized.insert("branchId".to_string(), Value::String(branch_id.to_string()));
    normalized.insert(
        "date".to_string(),
        Value::String(window.report_date.clone()),
    );
    Value::Object(normalized)
}

pub(crate) fn prepare_z_report_submission(
    db: &DbState,
    payload: &Value,
) -> Result<PreparedZReportSubmission, String> {
    prepare_z_report_submission_at(db, payload, Utc::now())
}

/// [`prepare_z_report_submission`] with the unit's closed phone shifts, as the
/// readiness check read them (founder rule 13/10/2026): the ones that closed
/// inside the window go into the stored Z as `phoneShifts`.
pub(crate) fn prepare_z_report_submission_with_phone_shifts(
    db: &DbState,
    payload: &Value,
    closed_phone_shifts: Option<&[Value]>,
) -> Result<PreparedZReportSubmission, String> {
    prepare_z_report_submission_at_with_phone_shifts(db, payload, Utc::now(), closed_phone_shifts)
}

/// The branch a Z submission closes: the payload's, else this terminal's.
fn submission_branch_id(payload: &Value) -> String {
    str_field(payload, "branchId")
        .or_else(|| str_field(payload, "branch_id"))
        .unwrap_or_else(|| storage::get_credential("branch_id").unwrap_or_default())
}

/// What the phone-shift check of a Z submission reads (founder rule
/// 13/10/2026), before the window is frozen: `since` is the window start (the
/// end of the previous Z), `None` for a till that never closed one; the
/// cutoff is set only for a Z already issued, whose later phone check-ins
/// belong to the next POS day.
pub(crate) struct UnitShiftCheckWindow {
    pub since: Option<String>,
    pub frozen_cutoff: Option<String>,
}

pub(crate) fn unit_shift_check_window(
    db: &DbState,
    payload: &Value,
) -> Result<UnitShiftCheckWindow, String> {
    let branch_id = submission_branch_id(payload);
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let window = resolve_current_z_report_window(&conn, &branch_id);
    Ok(UnitShiftCheckWindow {
        since: Some(window.period_start_at)
            .filter(|start| !start.trim().is_empty() && !business_day::is_epoch_timestamp(start)),
        frozen_cutoff: window.cutoff_at.filter(|_| window.frozen),
    })
}

/// Founder rules (13/10/2026): the Z refuses while ANY shift is checked in
/// (R3), and "executing the Z clears everything" (R4): the window ends at the
/// moment of the Z, and the generated report, the post-submission sync gate
/// and the rollover share that one cutoff. A retry of a Z already issued
/// (generated and queued, the day not yet finalized) closes the same frozen
/// window again, so the queued report and the rollover never disagree.
pub(crate) fn prepare_z_report_submission_at(
    db: &DbState,
    payload: &Value,
    now: DateTime<Utc>,
) -> Result<PreparedZReportSubmission, String> {
    prepare_z_report_submission_at_with_phone_shifts(db, payload, now, None)
}

fn prepare_z_report_submission_at_with_phone_shifts(
    db: &DbState,
    payload: &Value,
    now: DateTime<Utc>,
    closed_phone_shifts: Option<&[Value]>,
) -> Result<PreparedZReportSubmission, String> {
    let branch_id = submission_branch_id(payload);
    let now_rfc3339 = now.to_rfc3339();

    // --- Pre-condition: every shift is checked out, then freeze the window ---
    // One lock scope: no check-in can slip between the gate and the cutoff.
    let window = {
        let conn = db
            .lock_traced("z_report_submit")
            .map_err(|e| e.to_string())?;
        let _ = order_ownership::repair_historical_pickup_financial_attribution(
            &conn,
            branch_id.as_str(),
            &now_rfc3339,
        )?;

        // Submission always closes the current window. A date picker is
        // useful for historical preview, but must never choose the report
        // identity or rollover bounds for a commit.
        let window = closing_z_report_window_at(&conn, &branch_id, &now_rfc3339);

        // R3: no check-in time exemption when starting a Z (Tomikro
        // 13/10/2026: the 03:45 cashier was exempt from a Z frozen at 03:44,
        // and survived it). A Z already issued is only held by a shift that
        // was in by its frozen cutoff; the next day's shifts do not hold it.
        let issued_cutoff = window.cutoff_at.as_deref().filter(|_| window.frozen);
        let mut stmt = conn
            .prepare(&format!(
                "SELECT id, COALESCE(staff_name, staff_id) as name
                 FROM staff_shifts
                 WHERE {ACTIVE_CLOSEOUT_SHIFT_PREDICATE}
                 ORDER BY COALESCE(check_in_time, created_at, updated_at) ASC, id ASC"
            ))
            .map_err(|e| format!("prepare active-shift check: {e}"))?;

        let active_names: Vec<String> = stmt
            .query_map(params![branch_id, issued_cutoff], |row| {
                row.get::<_, String>(1)
            })
            .map_err(|e| format!("query active shifts: {e}"))?
            .filter_map(|r| r.ok())
            .collect();

        if !active_names.is_empty() {
            return Err(format!(
                "Cannot generate Z-report: {} staff still checked in: {}",
                active_names.len(),
                active_names.join(", ")
            ));
        }

        window
    };

    // --- Pre-condition: all orders must have settled payments ---
    {
        let conn = db
            .lock_traced("z_report_submit")
            .map_err(|e| e.to_string())?;
        let blockers = load_unsettled_payment_blockers_for_window(&conn, &branch_id, &window)?;
        if let Some(message) = unsettled_payment_blocker_message(&blockers) {
            return Err(message);
        }
    }

    // --- Pre-condition: every closed gift-bound drawer is canonically closed ---
    // Adopted proof is the evidence, never generic sync-queue emptiness.
    {
        let conn = db
            .lock_traced("z_report_submit")
            .map_err(|e| e.to_string())?;
        let gift_close = load_gift_close_report_for_effective_window(&conn, &branch_id, &window)?;
        if let Some(message) = gift_close.blocker_message() {
            return Err(message);
        }
    }

    // Step 1: Generate the report (multi-shift or single-shift)
    let has_shift_id = str_field(payload, "shiftId")
        .or_else(|| str_field(payload, "shift_id"))
        .is_some();
    let has_branch_date =
        str_field(payload, "branchId").is_some() || str_field(payload, "date").is_some();
    let window_payload = payload_for_z_report_window(payload, &branch_id, &window);

    // The phone shifts that closed inside this window (the frozen cutoff for
    // an issued Z, this moment otherwise).
    let phone_shifts = closed_phone_shifts.map(|closed| {
        crate::unit_shift_readiness::phone_shifts_for_z_window(
            closed,
            &window.period_start_at,
            window.cutoff_at.as_deref().unwrap_or(now_rfc3339.as_str()),
        )
    });

    let generated = if has_shift_id && !has_branch_date {
        generate_z_report(db, payload)?
    } else {
        generate_z_report_for_window(db, &window_payload, Some(&window), phone_shifts.as_deref())?
    };

    let z_report_id = extract_z_report_id(&generated);
    let created_new_z_report = z_report_id.is_some() && !z_report_result_is_existing(&generated);

    let rollover_timestamp = window
        .cutoff_at
        .clone()
        .ok_or("Missing Z-report cutoff for the local day rollover")?;

    // The Z is issued: freeze its window. A retry, the post-submission sync
    // gate (`unsynced_money_in_closing_window`) and the rollover read it.
    {
        let conn = db
            .lock_traced("z_report_submit")
            .map_err(|e| e.to_string())?;
        // K5: the slot is single (founder decision). This Z is already
        // written and queued and needs its frozen window for a safe retry,
        // so it takes the slot; the other branch's queued Z still delivers.
        // A till moved to another branch while a Z is pending is a known
        // residual risk; the multi-slot pending-Z design (offline-week wave
        // 2) is where it gets solved.
        if let Some(other) = other_branch_issued_z_context(&conn, &branch_id) {
            warn!(
                branch_id = %branch_id,
                pending_branch_id = %other.branch_id,
                pending_report_date = %other.report_date,
                pending_cutoff_at = %other.cutoff_at,
                "Issued Z replaces another branch's pending Z window in the single slot"
            );
        }
        persist_pending_z_report_context(
            &conn,
            &PendingZReportContext {
                branch_id: branch_id.clone(),
                report_date: window.report_date.clone(),
                cutoff_at: rollover_timestamp.clone(),
                period_start_at: window.period_start_at.clone(),
                day_start_at: window.day_start_at.clone(),
                frozen: true,
            },
        )?;
    }

    info!(
        timestamp = %rollover_timestamp,
        z_report_id = ?z_report_id,
        "Starting local Z-report day rollover"
    );

    Ok(PreparedZReportSubmission {
        generated,
        z_report_id,
        created_new_z_report,
        report_date: window.report_date,
        rollover_timestamp,
        period_start_at: window.period_start_at,
    })
}

pub(crate) fn finalize_prepared_z_report_submission(
    db: &DbState,
    prepared: &PreparedZReportSubmission,
) -> Result<Value, String> {
    // An earlier Z closed on this till still waits for the server: this Z
    // must not delete its window (offline week, invariant 1). Refused before
    // the rollover, so the issued Z and its queued submission stay as they
    // are (the submission closes it locally instead, `commands::analytics`).
    {
        let conn = db
            .lock_traced("z_report_submit")
            .map_err(|e| e.to_string())?;
        refuse_rollover_over_unconfirmed_local_z(&conn, &prepared.rollover_timestamp)?;
    }
    // Step 2: Atomically advance the business-day cutoff, reset counters, and
    // clear the local operational day tables.
    let cleanup = match apply_local_day_rollover(
        db,
        &prepared.report_date,
        &prepared.rollover_timestamp,
    ) {
        Ok(cleanup) => cleanup,
        Err(error) => {
            if prepared.created_new_z_report {
                if let Some(ref generated_id) = prepared.z_report_id {
                    match db.lock_traced("z_report_submit") {
                        Ok(conn) => {
                            if let Err(discard_error) =
                                discard_generated_z_report(&conn, generated_id)
                            {
                                error!(
                                    z_report_id = %generated_id,
                                    discard_error = %discard_error,
                                    "Failed to discard generated Z-report after local rollover failure"
                                );
                            }
                        }
                        Err(lock_error) => {
                            error!(
                                z_report_id = %generated_id,
                                lock_error = %lock_error,
                                "Failed to lock DB for Z-report discard after local rollover failure"
                            );
                        }
                    }
                }
            }

            return Err(error);
        }
    };

    let sync_state = if let Some(ref generated_id) = prepared.z_report_id {
        let conn = db
            .lock_traced("z_report_submit")
            .map_err(|e| e.to_string())?;
        current_z_report_sync_state(&conn, generated_id)
    } else {
        None
    };

    Ok(serde_json::json!({
        "success": true,
        "data": prepared.generated.clone(),
        "cleanup": cleanup,
        "lastZReportTimestamp": prepared.rollover_timestamp,
        "zReportId": prepared.z_report_id.clone(),
        "localDayClosed": true,
        "syncQueued": prepared.z_report_id.is_some(),
        "syncState": sync_state,
    }))
}

/// Submit a Z-report: generate (or return existing), perform the local
/// business-day rollover, and return the local close result plus queued
/// sync state for the admin submission.
#[cfg_attr(not(test), allow(dead_code))]
pub fn submit_z_report(db: &DbState, payload: &Value) -> Result<Value, String> {
    let prepared = prepare_z_report_submission(db, payload)?;
    finalize_prepared_z_report_submission(db, &prepared)
}

/// Finalize end-of-day: clear ALL operational data up to and including the
/// report date. Preserves z_reports, local_settings, menu_cache, and
/// printer_profiles.
///
/// Deletes in FK-safe order within a transaction.
/// Returns a JSON object with per-table deletion counts.
fn finalize_end_of_day_counts(conn: &Connection, cutoff_at: &str) -> Result<Value, String> {
    fn safe_delete(
        conn: &Connection,
        table: &str,
        sql: &str,
        cutoff_at: Option<&str>,
    ) -> Result<i64, String> {
        let execution = if sql.contains("?1") {
            conn.execute(sql, params![cutoff_at.unwrap_or_default()])
        } else {
            conn.execute(sql, [])
        };

        match execution {
            Ok(count) => Ok(count as i64),
            Err(e) => {
                if e.to_string().contains("no such table:") {
                    warn!(table = %table, error = %e, "Cleanup: optional table is absent");
                    return Ok(0);
                }
                warn!(table = %table, error = %e, "Cleanup: table delete failed");
                Err(format!("cleanup delete {table}: {e}"))
            }
        }
    }

    // Gap review P0-03: an unpaid order's financial timestamp falls back to its
    // created_at, so a bare cutoff filter selected still-open table tabs for
    // deletion — destroying a live order (and orphaning its table session) at
    // day close. The closeout gate deliberately lets the day close with a tab
    // open; the tab belongs to the business day it is eventually settled on.
    // The strict variant keeps cancelled/refunded/settled tabs deletable.
    // `rollover_order_predicate` is also the unsent-money gate's selector.
    //
    // Offline week (invariant 1, founder 21/10/2026): an order a queue row of
    // any status still needs stays, whole, with its payments, refunds and
    // earnings: a row a manager set aside (kept on its terminal status, out
    // of the gate above), an order update, its fiscal receipt. It goes with a
    // later rollover once nothing references it.
    let target_order_ids_sql = format!(
        "SELECT o.id
         FROM orders o
         WHERE {}
           AND NOT {}",
        rollover_order_predicate(conn, "?1")?,
        business_day::order_referenced_by_sync_queue_expr(conn, "o")?
    );

    let target_order_ids: Vec<String> = conn
        .prepare(&target_order_ids_sql)
        .map_err(|e| format!("prepare cleanup order selector: {e}"))?
        .query_map(params![cutoff_at], |row| row.get::<_, String>(0))
        .map_err(|e| format!("query cleanup order selector: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("collect cleanup order selector: {e}"))?;

    let rollover_protection = collect_rollover_protection(conn)?;

    conn.execute_batch(
        "DROP TABLE IF EXISTS temp_z_report_order_ids;
         CREATE TEMP TABLE temp_z_report_order_ids (
             id TEXT PRIMARY KEY
         );",
    )
    .map_err(|e| format!("prepare cleanup temp table: {e}"))?;

    for order_id in &target_order_ids {
        conn.execute(
            "INSERT OR IGNORE INTO temp_z_report_order_ids (id) VALUES (?1)",
            params![order_id],
        )
        .map_err(|e| format!("stage cleanup order id: {e}"))?;
    }

    stage_rollover_protection(conn, &rollover_protection)?;

    // The cleanup below deletes the window's payment rows. A payment set
    // aside as a possible duplicate is the only record of that money on this
    // terminal: it goes only once someone resolved it. The Z already refuses
    // on `payments_need_review`; a payment a sync pass set aside after that
    // check stops the close here (Android: `finalizeEndOfDay`).
    let set_aside =
        crate::payment_review::count_unresolved_set_aside_payments_for_cleanup(conn, cutoff_at)?;
    if set_aside > 0 {
        return Err(format!(
            "Cannot close the day: {set_aside} payment(s) set aside as possible duplicates must be resolved first ({})",
            crate::payment_review::PAYMENTS_NEED_REVIEW_REASON_CODE
        ));
    }
    // Nor while a card charged on this till is not saved: the record is the
    // only trace of money the customer paid (fix review 30/09/2026).
    if !crate::table_manual_cancellation::pending(conn, "")?.is_empty() {
        return Err("Cannot close the day: the original table cancellation return must be saved (table_cancellation_not_saved)".into());
    }
    let pending_edits = crate::edit_settlement_recovery::pending_financial_edits(conn, "")?.len();
    if pending_edits > 0 {
        return Err(format!("Cannot close the day: {pending_edits} confirmed order correction(s) need their original collection/refund saved (edit_settlement_not_saved)"));
    }
    let not_saved = crate::unsaved_payments::count(conn)?;
    if not_saved > 0 {
        return Err(format!(
            "Cannot close the day: {not_saved} charged payment(s) are not saved on this till yet ({})",
            crate::unsaved_payments::PAYMENTS_NOT_SAVED_REASON_CODE
        ));
    }
    // Nor while a payment, refund or other money record this step would
    // delete is still waiting to reach the server: its local row is what the
    // queued sync reads (06/10/2026: a refund deleted here never reached the
    // server). The pre-Z sync gate refuses first; this covers a record
    // queued after that check.
    let unsent_money = load_unsynced_money_for_cutoff(conn, cutoff_at)?;
    if !unsent_money.is_empty() {
        return Err(format!(
            "Cannot close the day: {} payment, refund, shift or staff money record(s) of this day have not reached the server yet ({MONEY_NOT_SYNCED_REASON})",
            unsent_money.len()
        ));
    }

    let mut cleared = serde_json::Map::new();

    // 1. payment_adjustments linked to orders inside the closed business window.
    let c = safe_delete(
        conn,
        "payment_adjustments",
        "DELETE FROM payment_adjustments
        WHERE order_id IN (SELECT id FROM temp_z_report_order_ids)",
        None,
    )?;
    cleared.insert("payment_adjustments".into(), serde_json::json!(c));

    // 2. order_payments linked to the same closed orders.
    let c = safe_delete(
        conn,
        "order_payments",
        "DELETE FROM order_payments
        WHERE order_id IN (SELECT id FROM temp_z_report_order_ids)",
        None,
    )?;
    cleared.insert("order_payments".into(), serde_json::json!(c));

    // 3. driver_earnings linked to the closed orders.
    let c = safe_delete(
        conn,
        "driver_earnings",
        "DELETE FROM driver_earnings
        WHERE order_id IN (SELECT id FROM temp_z_report_order_ids)",
        None,
    )?;
    cleared.insert("driver_earnings".into(), serde_json::json!(c));

    // 4. sync_queue -- only clear synced items that were already materialized before the cutoff.
    let c = safe_delete(
        conn,
        "sync_queue",
        "DELETE FROM sync_queue
         WHERE status = 'synced'
           AND julianday(created_at) <= julianday(?1)",
        Some(cutoff_at),
    )?;
    cleared.insert("sync_queue".into(), serde_json::json!(c));

    // 5. shift_expenses by their own operational timestamp.
    let c = safe_delete(
        conn,
        "shift_expenses",
        "DELETE FROM shift_expenses
         WHERE julianday(created_at) <= julianday(?1)
           AND id NOT IN (SELECT id FROM temp_rollover_protected_shift_expense_ids)",
        Some(cutoff_at),
    )?;
    cleared.insert("shift_expenses".into(), serde_json::json!(c));

    // 6. staff_payments by their own operational timestamp.
    let c = safe_delete(
        conn,
        "staff_payments",
        "DELETE FROM staff_payments
         WHERE julianday(created_at) <= julianday(?1)
           AND id NOT IN (SELECT id FROM temp_rollover_protected_staff_payment_ids)",
        Some(cutoff_at),
    )?;
    cleared.insert("staff_payments".into(), serde_json::json!(c));

    // 7. print_jobs of the closed day (finished or pending), with their
    // attempts. Jobs that are printing or hold a printer stay: see
    // `clear_closed_day_print_jobs`.
    let print_cleanup = clear_closed_day_print_jobs(conn, cutoff_at)?;
    cleared.insert("print_jobs".into(), serde_json::json!(print_cleanup.jobs));
    cleared.insert(
        "print_job_attempts".into(),
        serde_json::json!(print_cleanup.attempts),
    );
    cleared.insert(
        "print_jobs_kept_live".into(),
        serde_json::json!(print_cleanup.kept),
    );
    cleared.insert(
        "print_jobs_kept_evidence".into(),
        serde_json::json!(print_cleanup.retained_evidence),
    );

    // 8. cash_drawer_sessions by close/open timestamp.
    let c = safe_delete(
        conn,
        "cash_drawer_sessions",
        "DELETE FROM cash_drawer_sessions
         WHERE julianday(COALESCE(closed_at, opened_at, created_at)) <= julianday(?1)
           AND staff_shift_id NOT IN (SELECT id FROM temp_rollover_protected_shift_ids)",
        Some(cutoff_at),
    )?;
    cleared.insert("cash_drawer_sessions".into(), serde_json::json!(c));

    // 9. staff_shifts by close/check-in timestamp.
    //
    // Close anything still open BEFORE the sweep. A Z-report ends the business
    // day, so no shift may outlive it — and this DELETE used to match on the
    // timestamp alone, erasing `status='active'` rows from local SQLite while
    // the Supabase row kept `check_out_time IS NULL` forever. pos-tauri never
    // hydrates staff_shifts back from the server, so once the local copy was
    // gone, no terminal, no Z and no sync could ever close that row again. The
    // `staff_shifts_one_open_per_staff` partial unique index then refused that
    // person's check-ins on every OTHER terminal, while this one kept offering
    // them as available (the busy check exempts shifts on our own terminal).
    // One cashier sat in that state for twenty days.
    //
    // So: mark them abandoned, enqueue the closure so the server learns of it,
    // and only then let the sweep drop the local row.
    //
    // This scan is deliberately branch-blind, exactly like the DELETE it guards.
    // Do NOT add a branch predicate here to "match" the submission gate: the gate
    // is branch-scoped and the sweep is not, and the safe way to reconcile that
    // is for the protective step to cover everything the destructive step can
    // reach — never the other way round.
    let shifts_open_at_rollover: Vec<String> = {
        let mut stmt = conn
            .prepare(
                "SELECT id FROM staff_shifts
                  WHERE julianday(COALESCE(check_out_time, check_in_time, created_at)) <= julianday(?1)
                    AND id NOT IN (SELECT id FROM temp_rollover_protected_shift_ids)
                    AND (check_out_time IS NULL OR status = 'active')",
            )
            .map_err(|e| format!("prepare rollover open-shift scan: {e}"))?;
        let rows = stmt
            .query_map(params![cutoff_at], |row| row.get::<_, String>(0))
            .map_err(|e| format!("scan shifts left open at rollover: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("collect shifts left open at rollover: {e}"))?
    };

    for shift_id in &shifts_open_at_rollover {
        conn.execute(
            "UPDATE staff_shifts
                SET status = 'abandoned',
                    check_out_time = COALESCE(check_out_time, ?2),
                    updated_at = ?2
              WHERE id = ?1",
            params![shift_id, cutoff_at],
        )
        .map_err(|e| format!("close shift {shift_id} left open at rollover: {e}"))?;

        // Best-effort: the Admin z-report/submit route releases the terminal
        // unit's staff server-side as well, so a queue hiccup here degrades the
        // report rather than failing a close the server has already accepted.
        if let Err(e) = crate::shifts::replace_unfinished_shift_sync_rows_with_current_snapshot(
            conn, shift_id, cutoff_at,
        ) {
            warn!(
                shift_id = %shift_id,
                error = %e,
                "Z-report: failed to enqueue closure for a shift left open at rollover"
            );
        }
    }

    if !shifts_open_at_rollover.is_empty() {
        warn!(
            count = shifts_open_at_rollover.len(),
            "Z-report: closed shifts that were still open at day rollover"
        );
    }
    cleared.insert(
        "staff_shifts_closed_at_rollover".into(),
        serde_json::json!(shifts_open_at_rollover.len()),
    );

    let c = safe_delete(
        conn,
        "staff_shifts",
        "DELETE FROM staff_shifts
         WHERE julianday(COALESCE(check_out_time, check_in_time, created_at)) <= julianday(?1)
           AND id NOT IN (SELECT id FROM temp_rollover_protected_shift_ids)",
        Some(cutoff_at),
    )?;
    cleared.insert("staff_shifts".into(), serde_json::json!(c));

    // 10. orders in the closed business window. Payments/adjustments were already removed above.
    //
    // BEFORE deleting the orders, fold their items into the persistent
    // `top_sellers_rolling` table so the Featured tab in the menu picker
    // doesn't go blank after the rollover. Without this step, every
    // Z-report wipes the leaderboard's source data and the Featured tab
    // shows "no products" until a new day's worth of orders accumulates.
    // The aggregator reads from `temp_z_report_order_ids` (already
    // populated upstream in this function), parses each order's items
    // JSON, and UPSERTs per-(branch, menu_item) totals.
    match crate::commands::analytics::top_sellers_aggregate_into_rolling(conn) {
        Ok(upserts) => {
            info!(
                upserts,
                "Z-report: rolled order items into top_sellers_rolling"
            );
        }
        Err(e) => {
            // Don't block the Z-report on a leaderboard hiccup — log
            // and proceed. The Featured tab will simply fall back to
            // whatever's already in the rolling table from prior runs.
            warn!(error = %e, "Z-report: failed to update top_sellers_rolling (continuing)");
        }
    }

    let c = safe_delete(
        conn,
        "orders",
        "DELETE FROM orders
         WHERE id IN (SELECT id FROM temp_z_report_order_ids)",
        None,
    )?;
    cleared.insert("orders".into(), serde_json::json!(c));

    conn.execute_batch(
        "DROP TABLE IF EXISTS temp_z_report_order_ids;
         DROP TABLE IF EXISTS temp_rollover_protected_shift_ids;
         DROP TABLE IF EXISTS temp_rollover_protected_shift_expense_ids;
         DROP TABLE IF EXISTS temp_rollover_protected_staff_payment_ids;",
    )
    .map_err(|e| format!("cleanup temp tables: {e}"))?;

    Ok(Value::Object(cleared))
}

/// Row counts of the day close's print-queue step.
#[derive(Debug, Default, PartialEq, Eq)]
struct PrintJobCleanup {
    /// `print_jobs` rows deleted: finished jobs, and pending jobs that hold no
    /// printer.
    jobs: i64,
    /// `print_job_attempts` rows deleted: those of the deleted jobs, plus
    /// finished attempts an older day close had already cut off their job.
    attempts: i64,
    /// Jobs from before the cutoff that stay: printing, holding a printer, or
    /// the source of a reprint that stays.
    kept: i64,
    /// Finished jobs from before the cutoff kept, with their attempts, as
    /// print evidence (`PRINT_EVIDENCE_RETENTION_DAYS`, `PRINT_EVIDENCE_MAX_JOBS`).
    retained_evidence: i64,
}

/// Days of finished print jobs (with their attempts) a day close keeps as
/// support evidence. Android: `PrintAttemptJournal` `RETENTION_DAYS`.
const PRINT_EVIDENCE_RETENTION_DAYS: i64 = 7;

/// Most finished print jobs a day close keeps as evidence. Android:
/// `PrintAttemptJournal` `MAX_ROWS`.
const PRINT_EVIDENCE_MAX_JOBS: i64 = 1000;

/// The day close's print-queue step: delete the print jobs of the closed day,
/// together with their attempts, and never one that holds a printer.
///
/// Incident (Tomikro Parisi, desktop 1.4.119, 30/09/2026): from the closing Z
/// at 03:25 every print stayed "pending" with transport "not started", while
/// Health said the printer was ready, and restarts did not help. This step
/// used to be `DELETE FROM print_jobs WHERE created_at <= cutoff`. It ran
/// while another print was being sent, so it deleted that job, and the
/// rollover runs with `PRAGMA foreign_keys = OFF`, so the `ON DELETE CASCADE`
/// to `print_job_attempts` did not fire. The attempt stayed in `submitting`
/// with no job above it: a durable printer blocker nothing could close.
/// Hydration retained the printer lane on every tick, the lane sweep refused
/// to release a lane with a blocker, every later job was deferred with no
/// attempt and no error, and staff had nothing to cancel because the queue
/// lists jobs, not attempts. The dispatcher now closes such legacy orphans
/// (`DispatchManager::sweep_orphaned_lanes`); this step no longer makes them.
///
/// A job goes only when all of these hold:
/// - it was created before the cutoff;
/// - its status is `pending` or final (`printed`, `dispatched`, `failed`,
///   `cancelled`), never `printing`;
/// - none of its attempts matches the dispatcher's printer-blocker predicate
///   (`print_dispatch::shared_attempt_blocker_predicate_sql`);
/// - no reprint that stays points at it (a reprint deleted in this same step
///   does not hold its source back);
/// - it is not among the newest finished jobs of the last 7 days (at most
///   1,000), kept with their attempts as print evidence for support exports
///   (06/10/2026; Android `PrintAttemptJournal` keeps 7 days or 1,000 rows).
///
/// Pending jobs go, as they did before 1.4.120: this same rollover deletes
/// the closed day's orders and shifts they would print, so a pending job kept
/// past the Z could no longer render. It would fail later, three such
/// failures raise a false `printer.critical_failure` incident
/// (`incident_reporting`), and a job left pending raises
/// `printer.jobs_not_printing`. Deleting one cannot orphan a send: the worker
/// moves a job from `pending` to `printing` in the transaction that creates
/// its attempt (`print_dispatch::prepare_managed_attempt`), so a pending job
/// has no attempt in flight, and a worker that selected a job this step
/// deletes finds no row to claim and creates no attempt. Its earlier,
/// finished attempts are deleted with it.
///
/// Foreign keys are off here, so the attempts of exactly those jobs are
/// deleted explicitly in the same transaction. Finished attempts whose job an
/// older version's day close had already deleted go too; a blocking orphan is
/// left to the lane sweep, which closes it under the printer lane lock.
///
/// Without `print_job_attempts` (a partial repair schema; a real POS database
/// always has it) nothing can hold a printer, so the jobs go by the status
/// and cutoff rules alone. Without `print_jobs` there is nothing to delete.
fn clear_closed_day_print_jobs(
    conn: &Connection,
    cutoff_at: &str,
) -> Result<PrintJobCleanup, String> {
    let table_present = |table: &str| -> Result<bool, String> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            params![table],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|e| format!("cleanup inspect {table}: {e}"))
    };
    if !table_present("print_jobs")? {
        // Repair fixtures may carry a partial schema without the spooler
        // (see db::migrate_v73); a real POS database always has this table.
        warn!("Cleanup: print queue tables are absent");
        return Ok(PrintJobCleanup::default());
    }
    let attempts_present = table_present("print_job_attempts")?;
    if !attempts_present {
        warn!("Cleanup: print_job_attempts is absent; print jobs are cleared by status alone");
    }
    let reprints_tracked = db::column_exists(conn, "print_jobs", "reprint_of_job_id")?;

    let no_blocking_attempt = if attempts_present {
        format!(
            "AND NOT EXISTS (
                 SELECT 1 FROM print_job_attempts attempt
                 WHERE attempt.print_job_id = job.id
                   AND {}
             )",
            crate::print_dispatch::shared_attempt_blocker_predicate_sql("attempt")
        )
    } else {
        String::new()
    };
    let no_kept_reprint = if reprints_tracked {
        "AND NOT EXISTS (
             SELECT 1 FROM print_jobs child
             WHERE child.reprint_of_job_id = job.id
               AND child.id NOT IN (SELECT id FROM temp_z_report_print_job_ids)
         )"
    } else {
        ""
    };
    let stage_jobs_sql = format!(
        "INSERT INTO temp_z_report_print_job_ids (id)
         SELECT job.id
         FROM print_jobs job
         WHERE julianday(job.created_at) <= julianday(?1)
           AND job.status IN ('pending', 'printed', 'dispatched', 'failed', 'cancelled')
           AND job.id NOT IN (SELECT id FROM temp_z_report_print_job_ids)
           AND job.id NOT IN (SELECT id FROM temp_z_report_print_evidence_ids)
           {no_blocking_attempt}
           {no_kept_reprint}"
    );

    conn.execute_batch(
        "DROP TABLE IF EXISTS temp_z_report_print_job_ids;
         CREATE TEMP TABLE temp_z_report_print_job_ids (
             id TEXT PRIMARY KEY
         );
         DROP TABLE IF EXISTS temp_z_report_print_evidence_ids;
         CREATE TEMP TABLE temp_z_report_print_evidence_ids (
             id TEXT PRIMARY KEY
         );",
    )
    .map_err(|e| format!("prepare print cleanup temp table: {e}"))?;

    // Print-attempt evidence outlives the day close (06/10/2026): a support
    // export the next morning had nothing, because every Z deleted the day's
    // finished jobs and their attempts. The newest finished jobs of the last
    // `PRINT_EVIDENCE_RETENTION_DAYS` days, at most `PRINT_EVIDENCE_MAX_JOBS`,
    // stay with their attempts, as Android keeps 7 days or 1,000 rows
    // (`PrintAttemptJournal`). A finished job never prints again, so keeping
    // it raises no printer incident; pending jobs still go (see above).
    let evidence_since = (Utc::now() - chrono::Duration::days(PRINT_EVIDENCE_RETENTION_DAYS))
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let retained = conn
        .execute(
            "INSERT INTO temp_z_report_print_evidence_ids (id)
             SELECT id
             FROM print_jobs
             WHERE status IN ('printed', 'dispatched', 'failed', 'cancelled')
               AND julianday(created_at) >= julianday(?1)
             ORDER BY julianday(created_at) DESC, id DESC
             LIMIT ?2",
            params![evidence_since, PRINT_EVIDENCE_MAX_JOBS],
        )
        .map_err(|e| format!("stage print evidence kept at day close: {e}"))?;

    // Leaves first: a reprint's source becomes deletable once the reprint is
    // staged. Every pass stages at least one new row or ends the loop.
    loop {
        let staged = conn
            .execute(&stage_jobs_sql, params![cutoff_at])
            .map_err(|e| format!("stage print jobs for day close: {e}"))?;
        if staged == 0 {
            break;
        }
    }

    let mut attempts = 0;
    if attempts_present {
        attempts += conn
            .execute(
                "DELETE FROM print_job_attempts
                 WHERE print_job_id IN (SELECT id FROM temp_z_report_print_job_ids)",
                [],
            )
            .map_err(|e| format!("cleanup delete print_job_attempts: {e}"))?;
    }
    let jobs = conn
        .execute(
            "DELETE FROM print_jobs
             WHERE id IN (SELECT id FROM temp_z_report_print_job_ids)",
            [],
        )
        .map_err(|e| format!("cleanup delete print_jobs: {e}"))?;
    let mut finished_orphan_attempts = 0;
    if attempts_present {
        finished_orphan_attempts = conn
            .execute(
                &format!(
                    "DELETE FROM print_job_attempts
                     WHERE NOT EXISTS (
                         SELECT 1 FROM print_jobs job
                         WHERE job.id = print_job_attempts.print_job_id
                     )
                       AND NOT {}",
                    crate::print_dispatch::shared_attempt_blocker_predicate_sql(
                        "print_job_attempts"
                    )
                ),
                [],
            )
            .map_err(|e| format!("cleanup delete orphaned print_job_attempts: {e}"))?;
        attempts += finished_orphan_attempts;
    }
    // Live jobs only: the finished evidence kept above is counted apart.
    let (kept, retained_evidence): (i64, i64) = conn
        .query_row(
            "SELECT
                 COALESCE(SUM(CASE WHEN id NOT IN (SELECT id FROM temp_z_report_print_evidence_ids)
                                   THEN 1 ELSE 0 END), 0),
                 COALESCE(SUM(CASE WHEN id IN (SELECT id FROM temp_z_report_print_evidence_ids)
                                   THEN 1 ELSE 0 END), 0)
             FROM print_jobs WHERE julianday(created_at) <= julianday(?1)",
            params![cutoff_at],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| format!("count print jobs kept at day close: {e}"))?;

    conn.execute_batch(
        "DROP TABLE IF EXISTS temp_z_report_print_job_ids;
         DROP TABLE IF EXISTS temp_z_report_print_evidence_ids;",
    )
    .map_err(|e| format!("cleanup print temp table: {e}"))?;

    if kept > 0 {
        info!(
            kept,
            "Z-report: kept print jobs that are printing, hold a printer, or are the source of a kept reprint"
        );
    }
    if retained > 0 {
        info!(
            retained_evidence,
            "Z-report: kept recent finished print jobs and their attempts as support evidence"
        );
    }
    if finished_orphan_attempts > 0 {
        warn!(
            count = finished_orphan_attempts,
            "Z-report: deleted finished print attempts whose print job was already gone"
        );
    }

    Ok(PrintJobCleanup {
        jobs: jobs as i64,
        attempts: attempts as i64,
        kept,
        retained_evidence,
    })
}

fn apply_local_day_rollover(
    db: &DbState,
    report_date: &str,
    rollover_timestamp: &str,
) -> Result<Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;

    info!(
        report_date = %report_date,
        timestamp = %rollover_timestamp,
        "Applying local Z-report day rollover"
    );

    conn.execute_batch("PRAGMA foreign_keys = OFF")
        .map_err(|e| format!("disable FK for local rollover: {e}"))?;
    if let Err(e) = conn.execute_batch("BEGIN IMMEDIATE") {
        let _ = conn.execute_batch("PRAGMA foreign_keys = ON");
        return Err(format!("begin local rollover transaction: {e}"));
    }

    let result = (|| -> Result<Value, String> {
        // A window an earlier Z closed on this till (offline) that the server
        // has not confirmed lies below this cutoff: deleting up to here would
        // delete it (invariant 1). The submission takes the local close
        // instead (`commands::analytics`); this refusal only guards the seam.
        refuse_rollover_over_unconfirmed_local_z(&conn, rollover_timestamp)?;
        // THIS is the moment the working day closes — the founder's model has
        // no other: a day opens with its first activity and ends only here,
        // whether it ran two hours or five days. The marker anchors the local
        // ledger's retention (`business_day::retention_cutoff_utc`): the
        // orders view and the daily prune both read it, so nothing is hidden
        // or deleted until a Z has settled it. It advances only inside this
        // transaction — the atomic rollover whose failure also discards the
        // freshly generated Z — never at Z *generation*, which previews
        // exercise and discard.
        advance_day_cursor(&conn, rollover_timestamp)?;

        let counts = finalize_end_of_day_counts(&conn, rollover_timestamp)?;
        // Confirmed local windows below this cutoff were deleted with it.
        mark_confirmed_local_windows_swept(&conn, rollover_timestamp)?;
        // The deletion floor follows the day cursor on a confirmed Z.
        db::set_setting(
            &conn,
            "system",
            business_day::LAST_CONFIRMED_Z_CUTOFF_KEY,
            rollover_timestamp,
        )?;
        Ok(counts)
    })();

    match result {
        Ok(counts) => {
            if let Err(error) = conn.execute_batch("COMMIT") {
                let _ = conn.execute_batch("ROLLBACK");
                let _ = conn.execute_batch("PRAGMA foreign_keys = ON");
                return Err(format!("commit local rollover: {error}"));
            }
            let _ = conn.execute_batch("PRAGMA foreign_keys = ON");
            info!(report_date = %report_date, "Local Z-report day rollover complete: {}", counts);
            Ok(counts)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            let _ = conn.execute_batch("PRAGMA foreign_keys = ON");
            error!(error = %e, "Local Z-report day rollover failed, rolled back");
            Err(e)
        }
    }
}

// ---------------------------------------------------------------------------
// Z without a connection: local close, server confirmation, deferred sweep
// (offline week Ω3 α, founder 21/10/2026; design-o3-o4, ADR-0006)
// ---------------------------------------------------------------------------

/// `z_reports.close_state` once a local Z's window was cleaned after the
/// server confirmed it (migration v104).
pub(crate) const Z_CLOSE_STATE_SWEPT: &str = "swept";

/// Typed refusal when an online rollover would run over a window an earlier
/// local Z still holds (invariant 1).
pub(crate) const Z_LOCAL_PENDING_REASON: &str = "z_local_pending";

/// Advance the day cursor to `cutoff`: `last_z_report_timestamp`,
/// `sync/orders_since`, the pending-context clear and the order counter
/// reset. The online rollover and the local close share it, inside their own
/// transaction. The deletion floor is not touched here.
fn advance_day_cursor(conn: &Connection, cutoff: &str) -> Result<(), String> {
    db::set_setting(conn, "system", "last_z_report_timestamp", cutoff)?;
    db::set_setting(conn, "sync", "orders_since", cutoff)?;
    clear_pending_z_report_context(conn)?;

    conn.execute(
        "INSERT INTO local_settings (setting_category, setting_key, setting_value, updated_at) \
         VALUES ('orders', 'order_counter', '0', datetime('now')) \
         ON CONFLICT(setting_category, setting_key) DO UPDATE SET \
            setting_value = '0', updated_at = datetime('now')",
        [],
    )
    .map_err(|e| format!("reset order counter: {e}"))?;

    info!("Order counter reset to 0 after Z-report");
    Ok(())
}

fn refuse_rollover_over_unconfirmed_local_z(conn: &Connection, cutoff: &str) -> Result<(), String> {
    let unconfirmed: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM z_reports
             WHERE close_state = ?1
               AND COALESCE(sync_state, '') <> 'applied'
               AND (window_cutoff IS NULL OR julianday(window_cutoff) <= julianday(?2))",
            params![business_day::Z_CLOSE_STATE_LOCAL, cutoff],
            |row| row.get(0),
        )
        .map_err(|e| format!("read the Zs closed on this till: {e}"))?;
    if unconfirmed > 0 {
        return Err(format!(
            "Cannot close the day: {unconfirmed} earlier Z(s) closed on this till have not been confirmed by the server yet ({Z_LOCAL_PENDING_REASON})"
        ));
    }
    Ok(())
}

fn mark_confirmed_local_windows_swept(conn: &Connection, cutoff: &str) -> Result<usize, String> {
    conn.execute(
        "UPDATE z_reports
            SET close_state = ?1, updated_at = ?3
          WHERE close_state = ?2
            AND sync_state = 'applied'
            AND julianday(window_cutoff) <= julianday(?4)",
        params![
            Z_CLOSE_STATE_SWEPT,
            business_day::Z_CLOSE_STATE_LOCAL,
            Utc::now().to_rfc3339(),
            cutoff
        ],
    )
    .map_err(|e| format!("mark swept local Z windows: {e}"))
}

/// Z reports closed on this till that the server has not confirmed yet, in
/// window order (oldest first).
pub(crate) fn unconfirmed_local_z_count(conn: &Connection) -> Result<i64, String> {
    conn.query_row(
        "SELECT COUNT(*) FROM z_reports
         WHERE close_state = ?1 AND COALESCE(sync_state, '') <> 'applied'",
        params![business_day::Z_CLOSE_STATE_LOCAL],
        |row| row.get(0),
    )
    .map_err(|e| format!("count the Zs closed on this till: {e}"))
}

/// A new Z must close behind the local Zs still waiting for the server
/// (design: "even online, it waits behind them"): any other local Z is
/// unconfirmed, or this one is not confirmed while others wait.
pub(crate) fn must_close_behind_local_zs(
    db: &DbState,
    z_report_id: Option<&str>,
) -> Result<bool, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let others: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM z_reports
             WHERE close_state = ?1 AND COALESCE(sync_state, '') <> 'applied'
               AND (?2 IS NULL OR id <> ?2)",
            params![business_day::Z_CLOSE_STATE_LOCAL, z_report_id],
            |row| row.get(0),
        )
        .map_err(|e| format!("count the Zs closed on this till: {e}"))?;
    Ok(others > 0)
}

/// The local close of a prepared Z (Ω3 α), one transaction (invariant 2):
/// the day cursor, `sync/orders_since`, the pending-context clear, the
/// counter reset, and `close_state = 'closed_local'` with the frozen window.
/// The stored report and its queued submission were written by the prepare.
/// Nothing is deleted: the window is swept once the server confirms the Z
/// (`sweep_confirmed_z_windows`). The deletion floor stays where it was; a
/// till that never stored one keeps the previous day cursor as its floor.
fn apply_local_day_close(
    conn: &Connection,
    prepared: &PreparedZReportSubmission,
    z_report_id: &str,
) -> Result<(), String> {
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| format!("begin local Z close transaction: {e}"))?;
    let result = (|| -> Result<(), String> {
        if db::get_setting(conn, "system", business_day::LAST_CONFIRMED_Z_CUTOFF_KEY).is_none() {
            let floor = business_day::last_z_anchor_utc(conn)
                .unwrap_or_else(|| business_day::EPOCH_RFC3339.to_string());
            db::set_setting(
                conn,
                "system",
                business_day::LAST_CONFIRMED_Z_CUTOFF_KEY,
                &floor,
            )?;
        }
        advance_day_cursor(conn, &prepared.rollover_timestamp)?;
        let closed = conn
            .execute(
                "UPDATE z_reports
                    SET close_state = ?2,
                        window_period_start = COALESCE(window_period_start, ?3),
                        window_cutoff = COALESCE(window_cutoff, ?4),
                        updated_at = ?5
                  WHERE id = ?1 AND close_state IS NULL",
                params![
                    z_report_id,
                    business_day::Z_CLOSE_STATE_LOCAL,
                    prepared.period_start_at,
                    prepared.rollover_timestamp,
                    Utc::now().to_rfc3339()
                ],
            )
            .map_err(|e| format!("mark the Z closed on this till: {e}"))?;
        if closed != 1 {
            return Err(format!(
                "Cannot close the day on this till: the stored Z {z_report_id} is missing or already closed"
            ));
        }
        Ok(())
    })();
    match result {
        Ok(()) => conn.execute_batch("COMMIT").map_err(|e| {
            let _ = conn.execute_batch("ROLLBACK");
            format!("commit local Z close: {e}")
        }),
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

/// Close a prepared Z on this till without the server (Ω3 α). Answers
/// `{ success, localClose, pendingUpload, zReportId, reportDate }`, with
/// `localDayClosed` so the renderer ends the day as after any Z.
pub(crate) fn close_prepared_z_report_locally(
    db: &DbState,
    prepared: &PreparedZReportSubmission,
) -> Result<Value, String> {
    let z_report_id = prepared
        .z_report_id
        .clone()
        .ok_or("Cannot close the day on this till: the Z has no stored report to send later")?;
    let conn = db
        .lock_traced("z_report_submit")
        .map_err(|e| e.to_string())?;
    apply_local_day_close(&conn, prepared, &z_report_id)?;
    info!(
        z_report_id = %z_report_id,
        report_date = %prepared.report_date,
        cutoff = %prepared.rollover_timestamp,
        "Z closed on this till; it is sent once the server is reachable"
    );
    // Confirmed already (a drain sent it before this close): sweep it now.
    if let Err(error) = sweep_confirmed_z_windows(&conn) {
        warn!(error = %error, "Sweep after a local Z close deferred");
    }
    let sync_state = current_z_report_sync_state(&conn, &z_report_id);
    Ok(serde_json::json!({
        "success": true,
        "localClose": true,
        "pendingUpload": sync_state.as_deref() != Some("applied"),
        "localDayClosed": true,
        "zReportId": z_report_id,
        "reportDate": prepared.report_date,
        "data": prepared.generated.clone(),
        "lastZReportTimestamp": prepared.rollover_timestamp,
        "syncQueued": true,
        "syncState": sync_state,
    }))
}

/// The server confirmed this Z (`/api/pos/z-report/submit` 2xx): the queue
/// (`sync_queue.rs`, W1) calls this on the Z row's success. It marks the Z
/// `applied` and sweeps every confirmed local window in order. Inside a
/// caller's transaction foreign keys cannot be switched off, so the sweep is
/// deferred there: the next Z submission, the Health read and every local
/// close run it. A sweep that cannot run is logged, never a failure of the
/// confirmation: the window's data stays until it can.
pub(crate) fn on_z_report_confirmed(conn: &Connection, z_report_id: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE z_reports
            SET sync_state = 'applied',
                sync_retry_count = 0,
                sync_last_error = NULL,
                sync_next_retry_at = NULL,
                updated_at = ?2
          WHERE id = ?1 AND COALESCE(sync_state, '') <> 'applied'",
        params![z_report_id, Utc::now().to_rfc3339()],
    )
    .map_err(|e| format!("mark z-report {z_report_id} confirmed: {e}"))?;
    if !conn.is_autocommit() {
        info!(
            z_report_id = %z_report_id,
            "Z confirmed inside a transaction; its window sweep is deferred"
        );
        return Ok(());
    }
    if let Err(error) = sweep_confirmed_z_windows(conn) {
        warn!(z_report_id = %z_report_id, error = %error, "Confirmed Z window sweep deferred");
    }
    Ok(())
}

/// Sweep, in window order, every local Z the server confirmed (design (b)):
/// `finalize_end_of_day_counts` bounded by that Z's cutoff (the deletion
/// floor it earns), with every existing protection, then `close_state =
/// 'swept'` and the floor advanced, each in one transaction. It stops at the
/// first local Z that is not confirmed (invariant 3: an earlier window is
/// never left behind) or whose sweep refuses (its data stays; Health shows
/// it). Answers how many windows were swept. Inside a caller's transaction it
/// does nothing.
pub(crate) fn sweep_confirmed_z_windows(conn: &Connection) -> Result<usize, String> {
    if !conn.is_autocommit() {
        return Ok(0);
    }
    let mut swept = 0;
    loop {
        let next: Option<(String, Option<String>, String)> = conn
            .query_row(
                "SELECT id, window_cutoff, COALESCE(sync_state, '')
                 FROM z_reports
                 WHERE close_state = ?1
                 ORDER BY julianday(COALESCE(window_cutoff, generated_at)) ASC,
                          generated_at ASC, id ASC
                 LIMIT 1",
                params![business_day::Z_CLOSE_STATE_LOCAL],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|e| format!("read the oldest Z closed on this till: {e}"))?;
        let Some((z_report_id, window_cutoff, sync_state)) = next else {
            break;
        };
        if sync_state != "applied" {
            break;
        }
        let cutoff = window_cutoff
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| format!("the local Z {z_report_id} has no frozen window cutoff"))?;
        sweep_one_confirmed_window(conn, &z_report_id, &cutoff)?;
        swept += 1;
    }
    Ok(swept)
}

fn sweep_one_confirmed_window(
    conn: &Connection,
    z_report_id: &str,
    cutoff: &str,
) -> Result<(), String> {
    // As the online rollover: `z_reports.shift_id` cascades from
    // `staff_shifts`, so the sweep runs with foreign keys off and never
    // cascades into a Z row.
    conn.execute_batch("PRAGMA foreign_keys = OFF")
        .map_err(|e| format!("disable FK for the Z window sweep: {e}"))?;
    if let Err(e) = conn.execute_batch("BEGIN IMMEDIATE") {
        let _ = conn.execute_batch("PRAGMA foreign_keys = ON");
        return Err(format!("begin the Z window sweep: {e}"));
    }
    let result = (|| -> Result<Value, String> {
        let counts = finalize_end_of_day_counts(conn, cutoff)?;
        let marked = conn
            .execute(
                "UPDATE z_reports SET close_state = ?2, updated_at = ?3
                  WHERE id = ?1 AND close_state = ?4 AND sync_state = 'applied'",
                params![
                    z_report_id,
                    Z_CLOSE_STATE_SWEPT,
                    Utc::now().to_rfc3339(),
                    business_day::Z_CLOSE_STATE_LOCAL
                ],
            )
            .map_err(|e| format!("mark the local Z {z_report_id} swept: {e}"))?;
        if marked != 1 {
            return Err(format!(
                "the local Z {z_report_id} changed during its sweep"
            ));
        }
        // The floor never moves back (a later window was already swept).
        let advance = db::get_setting(conn, "system", business_day::LAST_CONFIRMED_Z_CUTOFF_KEY)
            .filter(|stored| !business_day::is_epoch_timestamp(stored))
            .map(|stored| !business_day::instant_at_or_after(&stored, cutoff))
            .unwrap_or(true);
        if advance {
            db::set_setting(
                conn,
                "system",
                business_day::LAST_CONFIRMED_Z_CUTOFF_KEY,
                cutoff,
            )?;
        }
        Ok(counts)
    })();
    match result {
        Ok(counts) => {
            if let Err(error) = conn.execute_batch("COMMIT") {
                let _ = conn.execute_batch("ROLLBACK");
                let _ = conn.execute_batch("PRAGMA foreign_keys = ON");
                return Err(format!("commit the Z window sweep: {error}"));
            }
            let _ = conn.execute_batch("PRAGMA foreign_keys = ON");
            info!(z_report_id = %z_report_id, cutoff = %cutoff, "Confirmed local Z window swept: {}", counts);
            Ok(())
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            let _ = conn.execute_batch("PRAGMA foreign_keys = ON");
            warn!(z_report_id = %z_report_id, error = %error, "Confirmed local Z window kept");
            Err(error)
        }
    }
}

/// Run the deferred sweeps on a pool connection (best effort), and bring the
/// "not on the server" list of every unconfirmed Z up to date.
pub(crate) fn sweep_confirmed_z_windows_now(db: &DbState) {
    match db.lock_traced("z_report_sweep") {
        Ok(conn) => {
            if let Err(error) = sweep_confirmed_z_windows(&conn) {
                warn!(error = %error, "Confirmed local Z windows kept for now");
            }
            if let Err(error) = refresh_not_on_server_for_unconfirmed_zs(&conn) {
                warn!(error = %error, "Could not refresh the set-aside list of the waiting Zs");
            }
        }
        Err(error) => warn!(error = %error, "Confirmed local Z window sweep skipped"),
    }
}

// ---------------------------------------------------------------------------
// Health: the Zs closed on this till, and the rows refused for good (Ω3/Ω4)
// ---------------------------------------------------------------------------

/// A queue row a manager may set aside (design-o3-o4 §Ω4), as the Health view
/// lists it: refused for good (`failed` / `conflict` with a typed refusal, a
/// 4xx other than 408/425/429, a refused batch item, a refused offline
/// check-in, an unknown 409 parked as `UNKNOWN_CONFLICT_REVIEW`), or pending
/// on a shift the server holds and this till does not queue
/// (`SHIFT_WAITING_ON_SERVER`, Ω1). A transport failure, a rate limit, a 5xx,
/// a "not yet" item or a missing terminal identity heals by itself and is
/// not. The queue (`sync_queue::set_aside_queue_row`) decides again before it
/// writes; this mirrors its rule.
pub(crate) fn queue_row_refused_for_good(status: &str, error_message: Option<&str>) -> bool {
    let error = error_message.unwrap_or_default().trim();
    let code = error.split(':').next().unwrap_or_default().trim();
    if status == "pending" {
        return error.starts_with(crate::sync_queue::SHIFT_WAITING_ON_SERVER);
    }
    if !matches!(status, "failed" | "conflict") || error.is_empty() {
        return false;
    }
    let transient = matches!(code, "NETWORK_ERROR" | "PARITY_ITEM_RETRYABLE")
        || ["HTTP_5", "HTTP_408", "HTTP_425", "HTTP_429"]
            .iter()
            .any(|prefix| code.starts_with(prefix));
    let lower = error.to_ascii_lowercase();
    !transient && !lower.contains("terminal_id") && !lower.contains("rate limit")
}

/// The code and the server's sentence of a stored queue error
/// (`CODE: sentence`), bounded and sanitized for the Health view.
fn split_queue_error(error_message: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(error) = error_message
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return (None, None);
    };
    let (code, message) = match error.split_once(':') {
        Some((code, message)) => (code.trim(), Some(message.trim().to_string())),
        None => (error, None),
    };
    (
        crate::print::safe_operational_error(Some(code.to_string()), 120),
        crate::print::safe_operational_error(message.filter(|value| !value.is_empty()), 512),
    )
}

/// What the Health view lists for the Z gates (offline week, founder
/// 21/10/2026): every Z closed on this till still waiting for the server,
/// oldest first, with what it waits for; and every queue row of a Z-gate
/// table the server refused for good, with its code and the server's
/// sentence, and whether a manager set it aside. Runs the deferred sweeps
/// first. No customer data.
pub(crate) fn local_z_health(conn: &Connection) -> Result<Value, String> {
    if let Err(error) = sweep_confirmed_z_windows(conn) {
        warn!(error = %error, "Confirmed local Z windows kept for now");
    }
    let set_aside_present = set_aside_table_present(conn)?;
    let not_set_aside = not_set_aside_predicate(conn, "q")?;

    let mut statement = conn
        .prepare(
            "SELECT zr.id, zr.report_date, zr.window_period_start, zr.window_cutoff,
                    zr.close_state, COALESCE(zr.sync_state, ''),
                    q.status, q.error_message, q.next_retry_at
             FROM z_reports zr
             LEFT JOIN parity_sync_queue q
               ON q.table_name = 'z_reports' AND q.record_id = zr.id
             WHERE zr.close_state = ?1
             ORDER BY julianday(COALESCE(zr.window_cutoff, zr.generated_at)) ASC, zr.id ASC",
        )
        .map_err(|e| format!("prepare the Zs closed on this till: {e}"))?;
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = statement
        .query_map(params![business_day::Z_CLOSE_STATE_LOCAL], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
            ))
        })
        .map_err(|e| format!("query the Zs closed on this till: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("read the Zs closed on this till: {e}"))?;
    drop(statement);

    let mut local_zs = Vec::new();
    let mut earlier_unconfirmed = false;
    for (
        z_report_id,
        report_date,
        period_start,
        cutoff,
        _close_state,
        sync_state,
        queue_status,
        queue_error,
        next_retry_at,
    ) in rows
    {
        let confirmed = sync_state == "applied";
        let window_rows: i64 = match cutoff.as_deref() {
            Some(cutoff) => conn
                .query_row(
                    &format!(
                        "SELECT COUNT(*) FROM parity_sync_queue q
                         WHERE q.table_name IN {MONEY_PARITY_TABLES_SQL}
                           AND COALESCE(q.module_type, '') <> 'repairs'
                           AND julianday(q.created_at) <= julianday(?1)
                           AND {not_set_aside}"
                    ),
                    params![cutoff],
                    |row| row.get(0),
                )
                .map_err(|e| format!("count the rows a local Z waits for: {e}"))?,
            None => 0,
        };
        let refused = queue_status
            .as_deref()
            .is_some_and(|status| queue_row_refused_for_good(status, queue_error.as_deref()));
        let waits_for = if confirmed {
            "cleanup"
        } else if earlier_unconfirmed {
            "earlier_z"
        } else if refused {
            "server_refusal"
        } else if window_rows > 0 {
            "window_rows"
        } else {
            "sending"
        };
        let (error_code, server_message) = split_queue_error(queue_error.as_deref());
        local_zs.push(serde_json::json!({
            "zReportId": z_report_id,
            "reportDate": report_date,
            "periodStartAt": period_start,
            "cutoffAt": cutoff,
            "confirmed": confirmed,
            "waitsFor": waits_for,
            "windowRowsPending": window_rows,
            "queueStatus": queue_status,
            "errorCode": error_code,
            "serverMessage": server_message,
            "nextRetryAt": next_retry_at,
        }));
        if !confirmed {
            earlier_unconfirmed = true;
        }
    }

    let set_aside_columns = if set_aside_present {
        "sa.set_aside_at, sa.set_aside_by_staff_id, sa.reason_code"
    } else {
        "NULL, NULL, NULL"
    };
    let set_aside_join = if set_aside_present {
        "LEFT JOIN parity_sync_set_aside sa ON sa.queue_id = q.id"
    } else {
        ""
    };
    let mut statement = conn
        .prepare(&format!(
            "SELECT q.id, q.table_name, q.record_id, q.status, q.error_message, q.created_at,
                    CASE WHEN json_valid(q.data) THEN COALESCE(
                        json_extract(q.data, '$.amount_cents'),
                        json_extract(q.data, '$.amountCents'),
                        CAST(ROUND(json_extract(q.data, '$.amount') * 100) AS INTEGER)) END,
                    {set_aside_columns}
             FROM parity_sync_queue q
             {set_aside_join}
             WHERE q.table_name IN {MONEY_PARITY_TABLES_SQL}
               AND COALESCE(q.module_type, '') <> 'repairs'
               AND (q.status IN ('failed', 'conflict')
                    OR (q.status = 'pending' AND q.error_message LIKE ?1 || '%'))
             ORDER BY julianday(q.created_at) ASC, q.id ASC
             LIMIT 200"
        ))
        .map_err(|e| format!("prepare the refused Z-gate rows: {e}"))?;
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        String,
        String,
        String,
        String,
        Option<String>,
        String,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = statement
        .query_map(params![crate::sync_queue::SHIFT_WAITING_ON_SERVER], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
                row.get(9)?,
            ))
        })
        .map_err(|e| format!("query the refused Z-gate rows: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("read the refused Z-gate rows: {e}"))?;
    let refused: Vec<Value> = rows
        .into_iter()
        .filter(|row| row.7.is_some() || queue_row_refused_for_good(&row.3, row.4.as_deref()))
        .map(
            |(
                queue_id,
                table_name,
                record_id,
                status,
                error_message,
                created_at,
                amount_cents,
                set_aside_at,
                set_aside_by,
                set_aside_reason,
            )| {
                let (error_code, server_message) = split_queue_error(error_message.as_deref());
                serde_json::json!({
                    "queueId": queue_id,
                    "tableName": table_name,
                    "recordId": record_id,
                    "status": status,
                    "errorCode": error_code,
                    "serverMessage": server_message,
                    "createdAt": created_at,
                    "amountCents": amount_cents,
                    "setAside": set_aside_at.is_some(),
                    "setAsideAt": set_aside_at,
                    "setAsideByStaffId": set_aside_by,
                    "setAsideReason": set_aside_reason,
                })
            },
        )
        .collect();

    Ok(serde_json::json!({
        "success": true,
        "localZs": local_zs,
        "unconfirmedLocalZs": unconfirmed_local_z_count(conn)?,
        "refused": refused,
    }))
}

/// The refused row a manager is about to set aside (or bring back), checked
/// before the approval is asked, so a refusal never consumes a grant:
/// `(table_name, error code)`.
pub(crate) fn set_aside_candidate(
    conn: &Connection,
    queue_id: &str,
    undo: bool,
) -> Result<(String, String), String> {
    let row: Option<(String, String, Option<String>)> = conn
        .query_row(
            &format!(
                "SELECT table_name, status, error_message FROM parity_sync_queue
                 WHERE id = ?1 AND table_name IN {MONEY_PARITY_TABLES_SQL}
                   AND COALESCE(module_type, '') <> 'repairs'"
            ),
            params![queue_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|e| format!("read the row to set aside: {e}"))?;
    let Some((table_name, status, error_message)) = row else {
        return Err("SET_ASIDE_NOT_ELIGIBLE: the row is not a Z-gate row in the queue".to_string());
    };
    let listed = set_aside_table_present(conn)?
        && conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM parity_sync_set_aside WHERE queue_id = ?1)",
                params![queue_id],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|e| format!("read the set-aside listing: {e}"))?;
    if undo {
        if !listed {
            return Err("SET_ASIDE_NOT_LISTED: the row is not set aside".to_string());
        }
    } else {
        if listed {
            return Err("SET_ASIDE_ALREADY: the row is already set aside".to_string());
        }
        if !queue_row_refused_for_good(&status, error_message.as_deref()) {
            return Err(
                "SET_ASIDE_NOT_ELIGIBLE: the server has not refused this row for good".to_string(),
            );
        }
    }
    let code = split_queue_error(error_message.as_deref())
        .0
        .unwrap_or_else(|| status.to_ascii_uppercase());
    Ok((table_name, code))
}

/// `report_json` key: the client ids of the orders the window counted
/// (`report_data.closedOrderClientIds` on the server, at most 5,000).
pub(crate) const CLOSED_ORDER_CLIENT_IDS_REPORT_KEY: &str = "closedOrderClientIds";
/// `report_json` key: the records of the window a manager set aside (Ω4),
/// `[{table, recordId, amountCents?, reason}]`, printed as "Not on the server".
pub(crate) const NOT_ON_SERVER_REPORT_KEY: &str = "notOnServer";
/// The server closes at most this many listed orders per Z.
const CLOSED_ORDER_CLIENT_IDS_MAX: i64 = 5_000;

/// The client ids of the orders a window counted: the Z's order population
/// (`build_z_report_for_window`), cancelled orders of the window included,
/// by the id the order sync sends as `client_order_id` (`client_request_id`,
/// else the local id). Open table tabs, repair settlements, test and ghost
/// orders and orders an earlier Z closed are not listed.
fn load_window_closed_order_client_ids(
    conn: &Connection,
    branch_id: &str,
    period_start: &str,
    period_end: &str,
    lower_bound_mode: LowerBoundMode,
) -> Result<Vec<String>, String> {
    let financial_expr = business_day::order_financial_timestamp_expr("o");
    let financial_predicate = lower_bound_mode.sql_predicate(&financial_expr, "?1");
    let reportable_order = business_day::z_report_reportable_order_expr("o", "?4");
    let history_terminal_id = db::get_setting(conn, "terminal", "terminal_id")
        .or_else(|| storage::get_credential("terminal_id"))
        .unwrap_or_default();
    let returned_history_order = returned_history_order_filter_sql(&history_terminal_id);
    let sql = format!(
        "SELECT DISTINCT COALESCE(NULLIF(TRIM(COALESCE(o.client_request_id, '')), ''), o.id)
         FROM orders o
         WHERE {financial_predicate}
           AND julianday({financial_expr}) <= julianday(?2)
           AND (?3 = '' OR o.branch_id = ?3 OR o.branch_id IS NULL)
           AND COALESCE(o.is_ghost, 0) = 0
           AND COALESCE(o.is_test, 0) = 0
           AND COALESCE(o.order_context, '') <> 'repair_settlement'
           AND {reportable_order}
           AND {returned_history_order}
         ORDER BY 1
         LIMIT {CLOSED_ORDER_CLIENT_IDS_MAX}"
    );
    let mut statement = conn
        .prepare(&sql)
        .map_err(|e| format!("prepare the window's order ids: {e}"))?;
    let ids = statement
        .query_map(
            params![
                period_start,
                period_end,
                branch_id,
                business_day::last_z_anchor_utc(conn)
            ],
            |row| row.get::<_, String>(0),
        )
        .map_err(|e| format!("query the window's order ids: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("read the window's order ids: {e}"))?;
    if ids.len() as i64 >= CLOSED_ORDER_CLIENT_IDS_MAX {
        warn!(
            count = ids.len(),
            "The Z lists the most order ids the server accepts; the rest close by window"
        );
    }
    Ok(ids)
}

/// One record of a Z's "not on the server" list.
#[derive(Clone, Debug)]
struct NotOnServerEntry {
    queue_id: String,
    value: Value,
}

fn set_aside_table_present(conn: &Connection) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table'
                        AND name = 'parity_sync_set_aside')",
        [],
        |row| row.get::<_, bool>(0),
    )
    .map_err(|e| format!("inspect parity_sync_set_aside: {e}"))
}

/// The set-aside records a Z lists (Ω4): the ones already attributed to
/// `z_report_id`, and every one not attributed yet whose queue row was made
/// at or before `period_end` (a record belongs to the first window that
/// closes after it). No customer data: table, record id, amount, reason.
fn load_not_on_server_entries(
    conn: &Connection,
    z_report_id: Option<&str>,
    period_end: &str,
) -> Result<Vec<NotOnServerEntry>, String> {
    if !set_aside_table_present(conn)? {
        return Ok(Vec::new());
    }
    let mut statement = conn
        .prepare(
            "SELECT sa.queue_id, sa.table_name, sa.record_id, sa.reason_code,
                    CASE WHEN json_valid(q.data) THEN COALESCE(
                        json_extract(q.data, '$.amount_cents'),
                        json_extract(q.data, '$.amountCents'),
                        CAST(ROUND(json_extract(q.data, '$.amount') * 100) AS INTEGER)) END
             FROM parity_sync_set_aside sa
             LEFT JOIN parity_sync_queue q ON q.id = sa.queue_id
             WHERE (?1 IS NOT NULL AND sa.z_report_id = ?1)
                OR (sa.z_report_id IS NULL
                    AND julianday(COALESCE(q.created_at, sa.set_aside_at)) <= julianday(?2))
             ORDER BY julianday(COALESCE(q.created_at, sa.set_aside_at)) ASC, sa.queue_id ASC",
        )
        .map_err(|e| format!("prepare the set-aside records of a Z: {e}"))?;
    let rows = statement
        .query_map(params![z_report_id, period_end], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<i64>>(4)?,
            ))
        })
        .map_err(|e| format!("query the set-aside records of a Z: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("read the set-aside records of a Z: {e}"))?;
    Ok(rows
        .into_iter()
        .map(|(queue_id, table, record_id, reason, amount_cents)| {
            let mut value = serde_json::json!({
                "table": table,
                "recordId": record_id,
                "reason": reason,
            });
            if let Some(amount_cents) = amount_cents {
                value["amountCents"] = serde_json::json!(amount_cents);
            }
            NotOnServerEntry { queue_id, value }
        })
        .collect())
}

fn attribute_not_on_server_entries(
    conn: &Connection,
    z_report_id: &str,
    entries: &[NotOnServerEntry],
) -> Result<(), String> {
    for entry in entries {
        conn.execute(
            "UPDATE parity_sync_set_aside SET z_report_id = ?1
              WHERE queue_id = ?2 AND z_report_id IS NULL",
            params![z_report_id, entry.queue_id],
        )
        .map_err(|e| format!("attribute a set-aside record to its Z: {e}"))?;
    }
    Ok(())
}

/// After a set-aside or its undo (Ω4), every Z the server has not confirmed
/// gets its current "not on the server" list, oldest window first, in its
/// stored report and in its queued submission (the stored Z is what the
/// server gets). A submission being sent right now keeps its body; the next
/// refresh corrects it. Answers how many Zs changed.
pub(crate) fn refresh_not_on_server_for_unconfirmed_zs(conn: &Connection) -> Result<usize, String> {
    if !set_aside_table_present(conn)? {
        return Ok(0);
    }
    let mut statement = conn
        .prepare(
            "SELECT id, report_json FROM z_reports
             WHERE COALESCE(sync_state, '') <> 'applied'
             ORDER BY julianday(COALESCE(window_cutoff, generated_at)) ASC, id ASC",
        )
        .map_err(|e| format!("prepare the unconfirmed Zs: {e}"))?;
    let zs = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| format!("query the unconfirmed Zs: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("read the unconfirmed Zs: {e}"))?;
    drop(statement);
    let mut changed = 0;
    for (z_report_id, report_json) in zs {
        let mut report: Value = serde_json::from_str(&report_json).unwrap_or_default();
        let Some(period_end) = extract_period_bounds_from_report_json(&report).1 else {
            continue;
        };
        let entries = load_not_on_server_entries(conn, Some(&z_report_id), &period_end)?;
        let listed = Value::Array(entries.iter().map(|entry| entry.value.clone()).collect());
        let current = report.get(NOT_ON_SERVER_REPORT_KEY).cloned();
        let unchanged = match &current {
            Some(current) => *current == listed,
            None => entries.is_empty(),
        };
        attribute_not_on_server_entries(conn, &z_report_id, &entries)?;
        if unchanged {
            continue;
        }
        let Some(object) = report.as_object_mut() else {
            continue;
        };
        if entries.is_empty() {
            object.remove(NOT_ON_SERVER_REPORT_KEY);
        } else {
            object.insert(NOT_ON_SERVER_REPORT_KEY.to_string(), listed);
        }
        conn.execute(
            "UPDATE z_reports SET report_json = ?2, updated_at = ?3 WHERE id = ?1",
            params![z_report_id, report.to_string(), Utc::now().to_rfc3339()],
        )
        .map_err(|e| format!("update the set-aside list of Z {z_report_id}: {e}"))?;
        let payload = stored_z_report_sync_payload(conn, &z_report_id)?;
        conn.execute(
            "UPDATE parity_sync_queue SET data = ?2
              WHERE table_name = 'z_reports' AND record_id = ?1 AND status <> 'processing'",
            params![z_report_id, payload],
        )
        .map_err(|e| format!("update the queued Z {z_report_id}: {e}"))?;
        changed += 1;
    }
    Ok(changed)
}

// ---------------------------------------------------------------------------
// Z-report HTML generation (used by print worker)
// ---------------------------------------------------------------------------

/// Generate a printable HTML file for a z_report.
///
/// Called by the print worker when processing a `z_report` print job.
/// Returns the absolute file path to the generated HTML.
#[allow(dead_code)]
pub fn generate_z_report_file(
    db: &DbState,
    z_report_id: &str,
    data_dir: &std::path::Path,
) -> Result<String, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;

    // Fetch the z_report
    let report = conn
        .query_row(
            "SELECT id, shift_id, terminal_id, report_date, generated_at,
                    gross_sales, net_sales, total_orders, cash_sales, card_sales,
                    refunds_total, voids_total, discounts_total, tips_total,
                    expenses_total, cash_variance, opening_cash, closing_cash,
                    expected_cash, payments_breakdown_json, report_json
             FROM z_reports WHERE id = ?1",
            params![z_report_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,  // id
                    row.get::<_, String>(1)?,  // shift_id
                    row.get::<_, String>(2)?,  // terminal_id
                    row.get::<_, String>(3)?,  // report_date
                    row.get::<_, String>(4)?,  // generated_at
                    row.get::<_, f64>(5)?,     // gross_sales
                    row.get::<_, f64>(6)?,     // net_sales
                    row.get::<_, i64>(7)?,     // total_orders
                    row.get::<_, f64>(8)?,     // cash_sales
                    row.get::<_, f64>(9)?,     // card_sales
                    row.get::<_, f64>(10)?,    // refunds_total
                    row.get::<_, f64>(11)?,    // voids_total
                    row.get::<_, f64>(12)?,    // discounts_total
                    row.get::<_, f64>(13)?,    // tips_total
                    row.get::<_, f64>(14)?,    // expenses_total
                    row.get::<_, f64>(15)?,    // cash_variance
                    row.get::<_, f64>(16)?,    // opening_cash
                    row.get::<_, f64>(17)?,    // closing_cash
                    row.get::<_, f64>(18)?,    // expected_cash
                    row.get::<_, String>(19)?, // payments_breakdown_json
                    row.get::<_, String>(20)?, // report_json
                ))
            },
        )
        .map_err(|_| format!("Z-report not found: {z_report_id}"))?;

    let (
        id,
        shift_id,
        _terminal_id,
        report_date,
        generated_at,
        gross_sales,
        net_sales,
        total_orders,
        cash_sales,
        card_sales,
        refunds_total,
        voids_total,
        discounts_total,
        tips_total,
        expenses_total,
        cash_variance,
        opening_cash,
        closing_cash,
        expected_cash,
        payments_breakdown_str,
        report_json_str,
    ) = report;

    // Store settings for header
    let store_name =
        db::get_setting(&conn, "terminal", "store_name").unwrap_or_else(|| "The Small".to_string());
    let store_address = db::get_setting(&conn, "terminal", "store_address").unwrap_or_default();
    let store_phone = db::get_setting(&conn, "terminal", "store_phone").unwrap_or_default();
    let terminal_display_name = resolve_terminal_display_name(&conn, None).unwrap_or_default();

    // Staff name from shift
    let staff_name: String = conn
        .query_row(
            "SELECT COALESCE(staff_name, staff_id) FROM staff_shifts WHERE id = ?1",
            params![shift_id],
            |row| row.get(0),
        )
        .unwrap_or_else(|_| "N/A".to_string());

    // Parse payments breakdown for display
    let _breakdown: Value =
        serde_json::from_str(&payments_breakdown_str).unwrap_or(serde_json::json!({}));
    let report_json: Value = serde_json::from_str(&report_json_str).unwrap_or_default();
    let currency = common_report_currency([report_json
        .get("currency")
        .and_then(Value::as_str)
        .map(str::to_owned)])
    .unwrap_or_else(|| "Unknown".to_string());
    let shift_count = report_json
        .pointer("/shifts/total")
        .and_then(Value::as_i64)
        .filter(|count| *count > 0);
    let shift_line = if let Some(count) = shift_count {
        let label = if count == 1 { "Shift" } else { "Shifts" };
        format!("{label}: {count}<br/>")
    } else if !shift_id.trim().is_empty() {
        "Shift: 1<br/>".to_string()
    } else {
        String::new()
    };
    let terminal_line = if terminal_display_name.is_empty() {
        String::new()
    } else {
        format!("Terminal: {}<br/>", terminal_display_name)
    };

    // Build address/phone lines
    let address_line = if store_address.is_empty() {
        String::new()
    } else {
        format!("{store_address}<br/>")
    };
    let phone_line = if store_phone.is_empty() {
        String::new()
    } else {
        format!("Tel: {store_phone}<br/>")
    };

    let payment_rows_html = if report_json["tenderReconciliation"]["version"] == 1
        && report_json["tenderReconciliation"]["lines"].is_array()
    {
        let language =
            db::get_setting(&conn, "general", "language").unwrap_or_else(|| "en".to_string());
        let doc = crate::receipt_renderer::ZReportDoc {
            tender_reconciliation: report_json["tenderReconciliation"].clone(),
            ..Default::default()
        };
        crate::receipt_renderer::z_report_payment_display_rows(&doc, &language)
            .into_iter()
            .map(|(label, amount)| {
                format!("<tr><td>{label}</td><td style=\"text-align:right;\">{amount:.2}</td></tr>")
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        format!("<tr><td>Cash</td><td style=\"text-align:right;\">{cash_sales:.2}</td></tr>\n<tr><td>Card</td><td style=\"text-align:right;\">{card_sales:.2}</td></tr>")
    };

    // Variance styling
    let variance_style = if cash_variance.abs() > 0.01 {
        "color:#c00;font-weight:bold;"
    } else {
        ""
    };

    let html = format!(
        r#"<div style="font-family:monospace;font-size:10px;line-height:1.4;width:100%;">
<div style="text-align:center;margin-bottom:8px;">
<strong style="font-size:14px;">{store_name}</strong><br/>
{address_line}{phone_line}</div>
<hr style="border:none;border-top:2px solid #000;"/>
<div style="text-align:center;font-size:14px;font-weight:bold;margin:8px 0;">
Z - R E P O R T</div>
<hr style="border:none;border-top:2px solid #000;"/>
<div style="margin:4px 0;">
{shift_line}Staff: {staff_name}<br/>
Date: {report_date}<br/>
Generated: {generated_at}<br/>
Currency: {currency}
</div>
<hr style="border:none;border-top:1px dashed #000;"/>
<div style="margin:4px 0;"><strong>SALES SUMMARY</strong></div>
<table style="width:100%;font-family:monospace;font-size:10px;">
<tr><td>Total Orders</td><td style="text-align:right;">{total_orders}</td></tr>
<tr><td>Gross Sales</td><td style="text-align:right;">{gross_sales:.2}</td></tr>
<tr><td>Discounts</td><td style="text-align:right;">-{discounts_total:.2}</td></tr>
<tr><td><strong>Net Sales</strong></td><td style="text-align:right;"><strong>{net_sales:.2}</strong></td></tr>
</table>
<hr style="border:none;border-top:1px dashed #000;"/>
<div style="margin:4px 0;"><strong>PAYMENT BREAKDOWN</strong></div>
<table style="width:100%;font-family:monospace;font-size:10px;">
{payment_rows_html}
</table>
<hr style="border:none;border-top:1px dashed #000;"/>
<div style="margin:4px 0;"><strong>ADJUSTMENTS</strong></div>
<table style="width:100%;font-family:monospace;font-size:10px;">
<tr><td>Refunds</td><td style="text-align:right;color:#c00;">-{refunds_total:.2}</td></tr>
<tr><td>Voids</td><td style="text-align:right;color:#c00;">-{voids_total:.2}</td></tr>
</table>
<hr style="border:none;border-top:1px dashed #000;"/>
<div style="margin:4px 0;"><strong>EXPENSES</strong></div>
<table style="width:100%;font-family:monospace;font-size:10px;">
<tr><td>Total</td><td style="text-align:right;">-{expenses_total:.2}</td></tr>
</table>
<hr style="border:none;border-top:1px dashed #000;"/>
<div style="margin:4px 0;"><strong>CASH DRAWER</strong></div>
<table style="width:100%;font-family:monospace;font-size:10px;">
<tr><td>Opening</td><td style="text-align:right;">{opening_cash:.2}</td></tr>
<tr><td>Expected</td><td style="text-align:right;">{expected_cash:.2}</td></tr>
<tr><td>Actual</td><td style="text-align:right;">{closing_cash:.2}</td></tr>
<tr><td><strong>Variance</strong></td><td style="text-align:right;{variance_style}"><strong>{cash_variance:.2}</strong></td></tr>
</table>
<hr style="border:none;border-top:1px dashed #000;"/>
<table style="width:100%;font-family:monospace;font-size:10px;">
<tr><td>Tips Total</td><td style="text-align:right;">{tips_total:.2}</td></tr>
</table>
<hr style="border:none;border-top:2px solid #000;"/>
<div style="text-align:center;margin-top:8px;font-size:9px;">
End of Report<br/>
{terminal_line}
ID: {id}
</div>
</div>"#,
    );

    // Wrap in standalone HTML document (same as generate_receipt_file)
    let full_html = format!(
        r#"<!DOCTYPE html>
<html><head><meta charset="utf-8"/><title>Z-Report {report_date}</title>
<style>
body {{ margin: 8px; padding: 0; }}
@media print {{ body {{ margin: 0; }} }}
</style></head><body>{html}</body></html>"#,
    );

    // Ensure receipts directory exists
    let receipts_dir = data_dir.join("receipts");
    std::fs::create_dir_all(&receipts_dir).map_err(|e| format!("create receipts dir: {e}"))?;

    let ts = Utc::now().timestamp_millis();
    let filename = format!("zreport_{id}_{ts}.html");
    let file_path = receipts_dir.join(&filename);

    std::fs::write(&file_path, full_html).map_err(|e| format!("write z-report file: {e}"))?;

    let abs_path = file_path
        .to_str()
        .ok_or("Invalid path encoding")?
        .to_string();

    info!(z_report_id = %z_report_id, path = %abs_path, "Z-report HTML generated");
    Ok(abs_path)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Fetch a z_report row by ID and return as JSON Value.
fn get_z_report_by_id(conn: &rusqlite::Connection, z_report_id: &str) -> Result<Value, String> {
    conn.query_row(
        "SELECT * FROM z_reports WHERE id = ?1",
        params![z_report_id],
        map_z_report_row,
    )
    .map_err(|_| format!("Z-report not found: {z_report_id}"))
}

/// Map a z_reports row to a JSON value.
fn map_z_report_row(row: &rusqlite::Row) -> rusqlite::Result<Value> {
    let report_json: String = row.get(21)?;
    let currency = serde_json::from_str::<Value>(&report_json)
        .ok()
        .and_then(|report| {
            report
                .get("currency")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    let currency = common_report_currency([currency]);
    Ok(serde_json::json!({
        "id": row.get::<_, String>(0)?,
        "shiftId": row.get::<_, String>(1)?,
        "branchId": row.get::<_, String>(2)?,
        "terminalId": row.get::<_, String>(3)?,
        "reportDate": row.get::<_, String>(4)?,
        "generatedAt": row.get::<_, String>(5)?,
        "grossSales": row.get::<_, f64>(6)?,
        "netSales": row.get::<_, f64>(7)?,
        "totalOrders": row.get::<_, i64>(8)?,
        "cashSales": row.get::<_, f64>(9)?,
        "cardSales": row.get::<_, f64>(10)?,
        "refundsTotal": row.get::<_, f64>(11)?,
        "voidsTotal": row.get::<_, f64>(12)?,
        "discountsTotal": row.get::<_, f64>(13)?,
        "tipsTotal": row.get::<_, f64>(14)?,
        "expensesTotal": row.get::<_, f64>(15)?,
        "cashVariance": row.get::<_, f64>(16)?,
        "openingCash": row.get::<_, f64>(17)?,
        "closingCash": row.get::<_, f64>(18)?,
        "expectedCash": row.get::<_, f64>(19)?,
        "paymentsBreakdown": row.get::<_, String>(20)?,
        "reportJson": report_json,
        "currency": currency,
        "syncState": row.get::<_, String>(22)?,
        "syncLastError": row.get::<_, Option<String>>(23)?,
        "syncRetryCount": row.get::<_, i64>(24)?,
        "syncNextRetryAt": row.get::<_, Option<String>>(25)?,
        "createdAt": row.get::<_, String>(26)?,
        "updatedAt": row.get::<_, String>(27)?,
    }))
}

fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(String::from)
}

#[allow(dead_code)]
fn num_field(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(Value::as_f64)
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    #[test]
    fn z_vat_breakdown_matches_every_shared_vector() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../shared/reports/__fixtures__/z-vat-breakdown-vectors.json"
        ))
        .unwrap();
        for case in fixture["cases"].as_array().unwrap() {
            assert_eq!(
                super::build_z_vat_breakdown(case["orders"].as_array().unwrap()),
                case["expected"],
                "{}",
                case["name"]
            );
        }
    }

    #[test]
    fn confirmed_edit_refund_pending_blocks_cleanup_before_any_deletion() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        conn.execute_batch("CREATE TABLE edit_settlement_attempts_v1(order_id TEXT,branch_id TEXT,state TEXT,request_json TEXT); INSERT INTO edit_settlement_attempts_v1 VALUES('held-order','branch','refused','{\"action\":{\"type\":\"refund\"}}');").unwrap();
        let error = super::finalize_end_of_day_counts(&conn, "2026-10-05T18:00:00Z").unwrap_err();
        assert!(error.contains("edit_settlement_not_saved"), "{error}");
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM edit_settlement_attempts_v1",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }
    use super::*;
    use crate::db;
    use chrono::{Local, LocalResult, TimeZone};
    use rusqlite::Connection;

    #[derive(Default)]
    struct CountingPrintQueueInvalidator(std::sync::atomic::AtomicUsize);

    impl crate::print::PrintQueueInvalidator for CountingPrintQueueInvalidator {
        fn invalidate_print_queue(&self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
    }

    impl CountingPrintQueueInvalidator {
        fn count(&self) -> usize {
            self.0.load(std::sync::atomic::Ordering::Acquire)
        }
    }

    // -----------------------------------------------------------------------
    // Gift-bound drawer close: frozen report projection and finalization gates
    // -----------------------------------------------------------------------

    const GC_ORG: &str = "6da1cebf-7a5f-4b62-9e4f-5a6b7c8d9eaf";
    const GC_BRANCH: &str = "7eb2dfc0-8b6a-4c73-8f5a-6b7c8d9eafb0";
    const GC_OTHER_BRANCH: &str = "9fc3e0d1-9c7b-4d84-8a6b-7c8d9eafb0c1";
    const GC_TERMINAL: &str = "terminal-main-01";
    const GC_STAFF: &str = "5c90bdae-6f4e-4a51-8d3e-4f5a6b7c8d9e";
    const GC_OWNER_DB: &str = "a1b2c3d4-e5f6-4789-8abc-def012345678";
    const GC_SOURCE_DB: &str = "b2c3d4e5-f6a7-4890-9bcd-ef0123456789";
    const GC_OPENING_KEY: &str = "1f2e3d4c-5b6a-4789-8abc-0123456789ab";
    const GC_OPENING_QUEUE_ID: &str = "0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";
    const GC_SHIFT: &str = "2a3b4c5d-6e7f-4a8b-9c0d-1e2f3a4b5c6d";
    const GC_DRAWER: &str = "3b4c5d6e-7f8a-4b9c-8d0e-2f3a4b5c6d7e";
    const GC_ACK: &str = "4c5d6e7f-8a9b-4c0d-9e1f-3a4b5c6d7e8f";
    const GC_CLOSING_KEY: &str = "5d6e7f8a-9b0c-4d1e-8f2a-4b5c6d7e8f9a";
    const GC_QUEUE_ID: &str = "6e7f8a9b-0c1d-4e2f-9a3b-5c6d7e8f9a0b";
    const GC_OPENED_AT: &str = "2026-09-30T08:00:00.000Z";
    const GC_CLOSED_AT: &str = "2026-09-30T18:00:00.000Z";
    const GC_CANONICAL_AT: &str = "2026-09-30T18:00:07.250Z";
    const GC_ADOPTED_AT: &str = "2026-09-30T18:02:00.000Z";

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum GiftCloseStage {
        /// Persisted opening refused as unusable, without a closing proof.
        RefusedUnusable,
        /// Opening confirmed usable, mirror closed locally, no closing journal.
        JournalMissing,
        /// Closing original captured; the hosted proof is not adopted.
        Pending,
        /// Canonical proof adopted onto both mirrors.
        Adopted,
    }

    #[derive(Clone, Copy, Debug)]
    enum GiftCloseTamper {
        Untouched,
        MirrorCount,
        MirrorBranch,
        OpeningOrganization,
    }

    fn gc_instant(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .expect("fixture instant")
            .with_timezone(&Utc)
    }

    fn gc_payload() -> Value {
        serde_json::json!({ "branchId": GC_BRANCH, "date": "2026-09-30" })
    }

    fn gc_execute(db: &DbState, sql: &str, values: &[&dyn rusqlite::ToSql]) {
        let conn = db.conn.lock().unwrap();
        conn.execute(sql, values).expect(sql);
    }

    fn gc_count(db: &DbState, sql: &str) -> i64 {
        let conn = db.conn.lock().unwrap();
        conn.query_row(sql, [], |row| row.get(0)).expect(sql)
    }

    fn gc_stored_report_text(db: &DbState, z_report_id: &str) -> String {
        let conn = db.conn.lock().unwrap();
        conn.query_row(
            "SELECT report_json FROM z_reports WHERE id = ?1",
            params![z_report_id],
            |row| row.get(0),
        )
        .expect("stored report_json")
    }

    fn gc_only_z_report_id(db: &DbState) -> String {
        let conn = db.conn.lock().unwrap();
        conn.query_row("SELECT id FROM z_reports", [], |row| row.get(0))
            .expect("one stored z-report")
    }

    /// Local approved preview the count is taken against: v3/ACK, 10000 + 2000.
    fn gc_preview_drawer() -> crate::gift_financial_opening::DrawerState {
        crate::gift_financial_opening::DrawerState {
            version: 3,
            acknowledgement_id: Some(GC_ACK.to_string()),
            gift_cash_cents: 2_000,
            ordinary_expected_cents: 10_000,
            expected_cents: 12_000,
        }
    }

    /// A cashier drawer opened through a persisted financial opening and taken
    /// through the accepted journal APIs up to `stage`: float 10000, ordinary
    /// cash sales 2345, the 14000 count closed locally against the preview and,
    /// when adopted, the hosted proof ordinary 12345 + gift 2000 = 14345.
    fn seed_gift_close(db: &DbState, stage: GiftCloseStage) {
        use crate::gift_financial_closing as closing;
        let conn = db.conn.lock().unwrap();
        let usable = stage != GiftCloseStage::RefusedUnusable;
        let drawer = if usable {
            gc_preview_drawer()
        } else {
            crate::gift_financial_opening::DrawerState {
                version: 0,
                acknowledgement_id: None,
                gift_cash_cents: 0,
                ordinary_expected_cents: 10_000,
                expected_cents: 10_000,
            }
        };
        let state = if usable {
            "confirmed_usable"
        } else {
            "confirmed_unusable"
        };
        conn.execute(
            "INSERT INTO gift_financial_openings (
                opening_key, organization_id, branch_id, terminal_id, staff_id, staff_name,
                shift_id, drawer_id, opening_cents, currency, checked_in_at, business_date,
                period_start_at, is_day_start, calculation_version, queue_item_id, state,
                owner_terminal_db_id, source_terminal_db_id, server_usable, drawer_version,
                drawer_acknowledgement_id, drawer_gift_cash_cents, drawer_ordinary_expected_cents,
                drawer_expected_cents, confirmation_json, confirmed_at, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, 'Maria', ?6, ?7, 10000, 'EUR', ?8, '2026-09-30', ?8, 1, 2,
                      ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?8, ?8, ?8)",
            params![
                GC_OPENING_KEY,
                GC_ORG,
                GC_BRANCH,
                GC_TERMINAL,
                GC_STAFF,
                GC_SHIFT,
                GC_DRAWER,
                GC_OPENED_AT,
                GC_OPENING_QUEUE_ID,
                state,
                GC_OWNER_DB,
                GC_SOURCE_DB,
                i64::from(usable),
                drawer.version,
                drawer.acknowledgement_id,
                drawer.gift_cash_cents,
                drawer.ordinary_expected_cents,
                drawer.expected_cents,
                r#"{"fixture":"stored opening proof"}"#,
            ],
        )
        .expect("seed the financial opening");
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                check_in_time, report_date, period_start_at,
                opening_cash_amount, opening_cash_amount_cents,
                status, calculation_version, transferred_to_cashier_shift_id,
                sync_status, created_at, updated_at, is_day_start
            ) VALUES (?1, ?2, 'Maria', ?3, ?4, 'cashier', ?5, '2026-09-30', ?5, 100, 10000,
                      'active', 2, NULL, 'pending', ?5, ?5, 1)",
            params![GC_SHIFT, GC_STAFF, GC_BRANCH, GC_TERMINAL, GC_OPENED_AT],
        )
        .expect("seed the cashier shift");
        conn.execute(
            "INSERT INTO cash_drawer_sessions (
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents, opened_at, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, 100, 10000, ?6, ?6, ?6)",
            params![
                GC_DRAWER,
                GC_SHIFT,
                GC_STAFF,
                GC_BRANCH,
                GC_TERMINAL,
                GC_OPENED_AT
            ],
        )
        .expect("seed the drawer");

        if matches!(stage, GiftCloseStage::Pending | GiftCloseStage::Adopted) {
            let tx = conn.unchecked_transaction().expect("begin the capture");
            closing::capture_original(
                &tx,
                &closing::ClosingCapture {
                    closing_key: GC_CLOSING_KEY.to_string(),
                    opening_key: GC_OPENING_KEY.to_string(),
                    queue_item_id: GC_QUEUE_ID.to_string(),
                    organization_id: GC_ORG.to_string(),
                    branch_id: GC_BRANCH.to_string(),
                    terminal_id: GC_TERMINAL.to_string(),
                    staff_id: GC_STAFF.to_string(),
                    shift_id: GC_SHIFT.to_string(),
                    drawer_id: GC_DRAWER.to_string(),
                    owner_terminal_db_id: GC_OWNER_DB.to_string(),
                    source_terminal_db_id: GC_SOURCE_DB.to_string(),
                    currency: "EUR".to_string(),
                    counted_cents: 14_000,
                    closed_at: GC_CLOSED_AT.to_string(),
                    confirmed_drawer: drawer.clone(),
                    drawer: drawer.clone(),
                    request_body: serde_json::json!({
                        "event": "shift_close",
                        "shift_id": GC_SHIFT,
                        "drawer_id": GC_DRAWER,
                        "closing_key": GC_CLOSING_KEY,
                        "closing_cash_cents": 14_000,
                        "closed_at": GC_CLOSED_AT
                    }),
                },
                gc_instant("2026-09-30T18:00:01.000Z"),
            )
            .expect("capture the closing original");
            tx.commit().expect("commit the capture");
        }

        let expected = drawer.expected_cents;
        let variance = 14_000 - expected;
        conn.execute(
            "UPDATE cash_drawer_sessions SET
                closing_amount = 140.0, closing_amount_cents = 14000,
                expected_amount = ?1, expected_amount_cents = ?2,
                variance_amount = ?3, variance_amount_cents = ?4,
                total_cash_sales = 23.45, total_cash_sales_cents = 2345,
                reconciled = 1, closed_at = ?5, reconciled_at = ?5, updated_at = ?5
             WHERE id = ?6",
            params![
                expected as f64 / 100.0,
                expected,
                variance as f64 / 100.0,
                variance,
                GC_CLOSED_AT,
                GC_DRAWER
            ],
        )
        .expect("close the drawer locally");
        conn.execute(
            "UPDATE staff_shifts SET
                closing_cash_amount = 140.0, closing_cash_amount_cents = 14000,
                expected_cash_amount = ?1, expected_cash_amount_cents = ?2,
                cash_variance = ?3, cash_variance_cents = ?4,
                check_out_time = ?5, status = 'closed', sync_status = 'pending', updated_at = ?5
             WHERE id = ?6",
            params![
                expected as f64 / 100.0,
                expected,
                variance as f64 / 100.0,
                variance,
                GC_CLOSED_AT,
                GC_SHIFT
            ],
        )
        .expect("close the shift locally");

        if stage == GiftCloseStage::Adopted {
            let proof = serde_json::json!({
                "contract": "gift_closing_v1",
                "state": "closed",
                "organization_id": GC_ORG,
                "branch_id": GC_BRANCH,
                "terminal_id": GC_TERMINAL,
                "source_terminal_id": GC_SOURCE_DB,
                "owner_terminal_id": GC_OWNER_DB,
                "shift_id": GC_SHIFT,
                "drawer_id": GC_DRAWER,
                "staff_id": GC_STAFF,
                "currency": "EUR",
                "counted_cents": 14_000,
                "variance_cents": -345,
                "closed_at": GC_CANONICAL_AT,
                "drawer": {
                    "contract": "gift_funding_v1",
                    "drawer_id": GC_DRAWER,
                    "shift_id": GC_SHIFT,
                    "owner_terminal_id": GC_OWNER_DB,
                    "currency": "EUR",
                    "gift_cash_cents": 2_000,
                    "ordinary_expected_cents": 12_345,
                    "expected_cents": 14_345,
                    "version": 3,
                    "acknowledgement_id": GC_ACK
                }
            });
            let reply = serde_json::json!({
                "success": true,
                "results": [{ "shift_id": GC_SHIFT, "status": "ok", "financial_closing": proof }]
            });
            let tx = conn.unchecked_transaction().expect("begin the adoption");
            match closing::adopt_closing_response(
                &tx,
                GC_CLOSING_KEY,
                Some(&reply),
                None,
                gc_instant(GC_ADOPTED_AT),
            )
            .expect("adopt the canonical close")
            {
                closing::ClosingAdoption::Adopted {
                    replayed: false, ..
                } => {}
                _ => panic!("expected the first adoption of the canonical close"),
            }
            tx.commit().expect("commit the adoption");
        }
    }

    #[test]
    fn gift_close_report_freezes_canonical_ordinary_plus_gift_and_replays_unchanged() {
        let db = test_db();
        seed_gift_close(&db, GiftCloseStage::Adopted);

        let built = build_z_report_for_date(&db, &gc_payload(), false).expect("build");
        assert_eq!(built.shift_count, 1);
        assert_eq!(
            Cents::round_half_even(built.total_expected).as_i64(),
            14_345
        );
        assert_eq!(Cents::round_half_even(built.total_variance).as_i64(), -345);
        // Gift liability cash is a drawer movement: no sale, tender or revenue.
        assert_eq!(built.cash_sales, 0.0);
        assert_eq!(built.gross_sales, 0.0);
        assert!(built.gift_close.is_ready());
        assert_eq!(built.gift_close.originals.len(), 1);

        let generated = generate_z_report_for_date(&db, &gc_payload()).expect("generate");
        assert_eq!(generated["existing"], false);
        let z_report_id = generated["zReportId"]
            .as_str()
            .expect("zReportId")
            .to_string();
        let stored = gc_stored_report_text(&db, &z_report_id);
        let report_json: Value = serde_json::from_str(&stored).expect("stored report_json");

        let drawer = &report_json["cashDrawer"];
        assert_eq!(drawer["expected_cents"], 14_345);
        assert_eq!(drawer["totalVariance_cents"], -345);
        assert_eq!(drawer["ordinaryExpected_cents"], 12_345);
        assert_eq!(drawer["giftLiabilityCash_cents"], 2_000);
        assert_eq!(drawer["ordinaryAdjustment_cents"], 0);

        let gift = &report_json[GIFT_CLOSE_REPORT_KEY];
        assert_eq!(gift["contract"], GIFT_CLOSE_REPORT_CONTRACT);
        assert_eq!(gift["ready"], true);
        assert_eq!(gift["giftLiabilityCash_cents"], 2_000);
        assert_eq!(gift["blockers"], serde_json::json!([]));
        assert_eq!(gift["originals"].as_array().map(Vec::len), Some(1));
        let original = &gift["originals"][0];
        assert_eq!(original["shiftId"], GC_SHIFT);
        assert_eq!(original["drawerId"], GC_DRAWER);
        assert_eq!(original["terminalId"], GC_TERMINAL);
        assert_eq!(original["currency"], "EUR");
        assert_eq!(original["ordinaryExpected_cents"], 12_345);
        assert_eq!(original["giftLiabilityCash_cents"], 2_000);
        assert_eq!(original["expected_cents"], 14_345);
        assert_eq!(original["counted_cents"], 14_000);
        assert_eq!(original["variance_cents"], -345);
        assert_eq!(original["ordinaryAdjustment_cents"], 0);
        assert_eq!(original["drawerVersion"], 3);
        assert_eq!(original["provenance"]["contract"], "gift_closing_v1");
        assert_eq!(original["provenance"]["localClosedAt"], GC_CLOSED_AT);
        assert_eq!(original["provenance"]["canonicalClosedAt"], GC_CANONICAL_AT);
        assert!(original["provenance"]["adoptedAt"].is_string());
        // Nonsecret: neither the acknowledgement nor the request body.
        assert!(!gift.to_string().contains(GC_ACK));
        assert!(!gift.to_string().contains("closing_cash_cents"));

        // A later local drawer edit never reaches the frozen report: replay
        // returns the stored row and nothing is added twice or duplicated.
        gc_execute(
            &db,
            "UPDATE cash_drawer_sessions SET total_cash_sales = 99.99, total_cash_sales_cents = 9999
              WHERE id = ?1",
            params![GC_DRAWER],
        );
        let replay = generate_z_report_for_date(&db, &gc_payload()).expect("replay");
        assert_eq!(replay["existing"], true);
        assert_eq!(
            extract_z_report_id(&replay).as_deref(),
            Some(z_report_id.as_str())
        );
        // A same-day preview rebuilds the live window and never persists.
        preview_z_report_for_date(&db, &gc_payload()).expect("live preview");
        assert_eq!(gc_count(&db, "SELECT COUNT(*) FROM z_reports"), 1);
        assert_eq!(gc_stored_report_text(&db, &z_report_id), stored);
    }

    #[test]
    fn gift_close_shift_report_freezes_the_adopted_close_once() {
        let db = test_db();
        seed_gift_close(&db, GiftCloseStage::Adopted);

        generate_z_report(&db, &serde_json::json!({ "shiftId": GC_SHIFT })).expect("shift report");
        let z_report_id = gc_only_z_report_id(&db);
        let stored = gc_stored_report_text(&db, &z_report_id);
        let report_json: Value = serde_json::from_str(&stored).expect("stored report_json");
        assert_eq!(report_json["cashDrawer"]["giftLiabilityCash_cents"], 2_000);
        assert_eq!(report_json["cashDrawer"]["ordinaryExpected_cents"], 12_345);
        assert_eq!(report_json["cashDrawer"]["ordinaryAdjustment_cents"], 0);
        let original = &report_json[GIFT_CLOSE_REPORT_KEY]["originals"][0];
        assert_eq!(original["expected_cents"], 14_345);
        assert_eq!(original["counted_cents"], 14_000);
        assert_eq!(original["variance_cents"], -345);

        let replay =
            generate_z_report(&db, &serde_json::json!({ "shiftId": GC_SHIFT })).expect("replay");
        assert_eq!(replay["existing"], true);
        assert_eq!(gc_count(&db, "SELECT COUNT(*) FROM z_reports"), 1);
        assert_eq!(gc_stored_report_text(&db, &z_report_id), stored);
    }

    #[test]
    fn gift_close_pending_missing_or_mismatched_proof_blocks_finalization_with_an_empty_queue() {
        for (stage, tamper, code) in [
            (
                GiftCloseStage::Pending,
                GiftCloseTamper::Untouched,
                GIFT_CLOSE_PROOF_PENDING,
            ),
            (
                GiftCloseStage::JournalMissing,
                GiftCloseTamper::Untouched,
                GIFT_CLOSE_JOURNAL_MISSING,
            ),
            (
                GiftCloseStage::Adopted,
                GiftCloseTamper::MirrorCount,
                GIFT_CLOSE_PROOF_MISMATCH,
            ),
            (
                GiftCloseStage::Adopted,
                GiftCloseTamper::MirrorBranch,
                GIFT_CLOSE_PROOF_MISMATCH,
            ),
            (
                GiftCloseStage::Adopted,
                GiftCloseTamper::OpeningOrganization,
                GIFT_CLOSE_PROOF_MISMATCH,
            ),
        ] {
            let case = format!("{stage:?}/{tamper:?}");
            let db = test_db();
            seed_gift_close(&db, stage);
            match tamper {
                GiftCloseTamper::Untouched => {}
                // An ordinary repair replaced the adopted count: never evidence.
                GiftCloseTamper::MirrorCount => gc_execute(
                    &db,
                    "UPDATE cash_drawer_sessions SET closing_amount = 120.0, closing_amount_cents = 12000
                      WHERE id = ?1",
                    params![GC_DRAWER],
                ),
                // The adopted drawer no longer sits in its original's branch.
                GiftCloseTamper::MirrorBranch => gc_execute(
                    &db,
                    "UPDATE cash_drawer_sessions SET branch_id = ?1 WHERE id = ?2",
                    params![GC_OTHER_BRANCH, GC_DRAWER],
                ),
                GiftCloseTamper::OpeningOrganization => gc_execute(
                    &db,
                    "UPDATE gift_financial_openings SET organization_id = ?1 WHERE opening_key = ?2",
                    params![GC_OTHER_BRANCH, GC_OPENING_KEY],
                ),
            }
            {
                // An already consumed queue: emptiness is never proof.
                let conn = db.conn.lock().unwrap();
                let _ = conn.execute("DELETE FROM sync_queue", []);
                let _ = conn.execute("DELETE FROM parity_sync_queue", []);
            }

            let readiness =
                get_closeout_readiness_snapshot(&db, &serde_json::json!({ "branchId": GC_BRANCH }))
                    .expect("readiness");
            assert_eq!(readiness["unsyncedSyncQueue"]["count"], 0, "{case}");
            let gift = &readiness["giftCloseProof"];
            assert_eq!(gift["ready"], false, "{case}");
            assert_eq!(gift["count"], 1, "{case}");
            assert_eq!(gift["confirmedCount"], 0, "{case}");
            assert_eq!(gift["details"][0]["code"], code, "{case}");
            assert_eq!(gift["details"][0]["shiftId"], GC_SHIFT, "{case}");

            let preview = preview_z_report_for_date(&db, &gc_payload()).expect("preview");
            assert_eq!(preview["giftCloseReadiness"]["ready"], false, "{case}");
            assert_eq!(
                preview["giftCloseReadiness"]["details"][0]["code"], code,
                "{case}"
            );

            for (seam, outcome) in [
                (
                    "prepare",
                    prepare_z_report_submission(&db, &gc_payload()).map(|_| ()),
                ),
                ("submit", submit_z_report(&db, &gc_payload()).map(|_| ())),
                (
                    "date",
                    generate_z_report_for_date(&db, &gc_payload()).map(|_| ()),
                ),
                (
                    "shift",
                    generate_z_report(&db, &serde_json::json!({ "shiftId": GC_SHIFT })).map(|_| ()),
                ),
            ] {
                let error = outcome.expect_err(&format!("{case}: {seam} must be blocked"));
                assert!(
                    error.starts_with(GIFT_CLOSE_PROOF_REQUIRED),
                    "{case} {seam}: {error}"
                );
                assert!(error.contains(code), "{case} {seam}: {error}");
            }
            assert_eq!(gc_count(&db, "SELECT COUNT(*) FROM z_reports"), 0, "{case}");
            assert_eq!(
                gc_count(&db, "SELECT COUNT(*) FROM staff_shifts"),
                1,
                "{case}"
            );
            assert_eq!(
                gc_count(&db, "SELECT COUNT(*) FROM cash_drawer_sessions"),
                1,
                "{case}"
            );

            if matches!(tamper, GiftCloseTamper::Untouched) {
                // Scope control: another branch's closeout is not held by it.
                let other = get_closeout_readiness_snapshot(
                    &db,
                    &serde_json::json!({ "branchId": GC_OTHER_BRANCH }),
                )
                .expect("other branch readiness");
                assert_eq!(other["giftCloseProof"]["ready"], true, "{case}");
                assert_eq!(other["giftCloseProof"]["count"], 0, "{case}");

                // Window control: only windows covering the drawer hold it.
                let conn = db.conn.lock().unwrap();
                let held = |start: &str, cutoff: Option<&str>| {
                    load_gift_close_report_for_window(
                        &conn,
                        GC_BRANCH,
                        start,
                        cutoff,
                        LowerBoundMode::Inclusive,
                    )
                    .expect("window gift report")
                    .blockers
                    .len()
                };
                assert_eq!(held("2026-09-30T00:00:00.000Z", None), 1, "{case}");
                assert_eq!(
                    held(GC_OPENED_AT, Some("2026-09-30T23:59:59.000Z")),
                    1,
                    "{case}"
                );
                assert_eq!(held("2026-09-30T08:00:00.001Z", None), 0, "{case}");
                assert_eq!(
                    held("2026-09-29T00:00:00.000Z", Some("2026-09-30T07:59:59.999Z")),
                    0,
                    "{case}"
                );
            }
        }
    }

    #[test]
    fn gift_close_stale_pre_proof_snapshot_cannot_finalize_or_be_rewritten() {
        let db = test_db();
        seed_gift_close(&db, GiftCloseStage::Adopted);
        let generated = generate_z_report_for_date(&db, &gc_payload()).expect("generate");
        let z_report_id = generated["zReportId"]
            .as_str()
            .expect("zReportId")
            .to_string();
        // Stand in for a report stored before the canonical close was adopted.
        gc_execute(
            &db,
            "UPDATE z_reports SET report_json = json_remove(report_json, '$.giftFinancialClose')
              WHERE id = ?1",
            params![z_report_id],
        );
        let stale = gc_stored_report_text(&db, &z_report_id);
        assert!(!stale.contains(GIFT_CLOSE_REPORT_KEY));

        for (seam, outcome) in [
            (
                "prepare",
                prepare_z_report_submission(&db, &gc_payload()).map(|_| ()),
            ),
            ("submit", submit_z_report(&db, &gc_payload()).map(|_| ())),
            (
                "date",
                generate_z_report_for_date(&db, &gc_payload()).map(|_| ()),
            ),
        ] {
            let error = outcome.expect_err(&format!("{seam} must refuse the stale snapshot"));
            assert!(
                error.starts_with(GIFT_CLOSE_SNAPSHOT_STALE),
                "{seam}: {error}"
            );
            assert!(error.contains(&z_report_id), "{seam}: {error}");
        }
        // Nothing was rewritten, discarded or rolled over.
        assert_eq!(gc_stored_report_text(&db, &z_report_id), stale);
        assert_eq!(gc_count(&db, "SELECT COUNT(*) FROM z_reports"), 1);
        assert_eq!(gc_count(&db, "SELECT COUNT(*) FROM staff_shifts"), 1);
        assert_eq!(
            gc_count(&db, "SELECT COUNT(*) FROM cash_drawer_sessions"),
            1
        );
    }

    #[test]
    fn gift_close_snapshot_with_same_drawer_requires_matching_confirmed_values() {
        for tamper in ["amount", "currency", "provenance", "pending", "duplicate"] {
            let db = test_db();
            seed_gift_close(&db, GiftCloseStage::Adopted);
            let generated = generate_z_report_for_date(&db, &gc_payload()).expect("generate");
            let id = generated["zReportId"].as_str().unwrap().to_string();
            let mut stored: Value = serde_json::from_str(&gc_stored_report_text(&db, &id)).unwrap();
            let projection = &mut stored[GIFT_CLOSE_REPORT_KEY];
            match tamper {
                "amount" => projection["originals"][0]["expected_cents"] = serde_json::json!(12000),
                "currency" => projection["originals"][0]["currency"] = serde_json::json!("USD"),
                "provenance" => {
                    projection["originals"][0]["provenance"]["status"] =
                        serde_json::json!("pending")
                }
                "pending" => projection["ready"] = serde_json::json!(false),
                "duplicate" => {
                    let duplicate = projection["originals"][0].clone();
                    projection["originals"]
                        .as_array_mut()
                        .unwrap()
                        .push(duplicate);
                }
                _ => unreachable!(),
            }
            let frozen = serde_json::to_string(&stored).unwrap();
            gc_execute(
                &db,
                "UPDATE z_reports SET report_json = ?1 WHERE id = ?2",
                params![frozen, id],
            );
            for result in [
                prepare_z_report_submission(&db, &gc_payload()).map(|_| ()),
                generate_z_report_for_date(&db, &gc_payload()).map(|_| ()),
            ] {
                let error = result.expect_err(tamper);
                assert!(
                    error.starts_with(GIFT_CLOSE_SNAPSHOT_STALE),
                    "{tamper}: {error}"
                );
            }
            assert_eq!(gc_stored_report_text(&db, &id), frozen, "{tamper}");
        }
    }

    #[test]
    fn gift_close_ordinary_is_unchanged_but_refused_opening_still_requires_proof() {
        // Ordinary control: no financial opening, no gift block.
        let db = test_db();
        seed_closed_shift(&db);
        let readiness =
            get_closeout_readiness_snapshot(&db, &serde_json::json!({ "branchId": "branch-1" }))
                .expect("readiness");
        assert_eq!(readiness["giftCloseProof"]["ready"], true);
        assert_eq!(readiness["giftCloseProof"]["count"], 0);
        assert_eq!(readiness["giftCloseProof"]["confirmedCount"], 0);
        let generated = generate_z_report_for_date(
            &db,
            &serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" }),
        )
        .expect("ordinary report");
        let id = generated["zReportId"]
            .as_str()
            .expect("zReportId")
            .to_string();
        let report_json: Value =
            serde_json::from_str(&gc_stored_report_text(&db, &id)).expect("stored report_json");
        assert!(report_json.get(GIFT_CLOSE_REPORT_KEY).is_none());
        assert!(report_json["cashDrawer"]
            .get("giftLiabilityCash_cents")
            .is_none());

        // Same persisted identity rule as native close capture. Neither zero
        // nor missing funding totals prove a successful ordinary closure.
        let db = test_db();
        seed_gift_close(&db, GiftCloseStage::RefusedUnusable);
        for cash in [Some(0_i64), None] {
            gc_execute(
                &db,
                "UPDATE gift_financial_openings SET drawer_gift_cash_cents = ?1",
                params![cash],
            );
            let built = build_z_report_for_date(&db, &gc_payload(), false).expect("build");
            assert!(!built.gift_close.is_ready());
            assert_eq!(
                built.gift_close.blockers[0].code,
                GIFT_CLOSE_JOURNAL_MISSING
            );
            let error =
                generate_z_report_for_date(&db, &gc_payload()).expect_err("missing original");
            assert!(error.starts_with(GIFT_CLOSE_PROOF_REQUIRED));
            assert_eq!(gc_count(&db, "SELECT COUNT(*) FROM z_reports"), 0);
        }
    }

    fn test_db() -> DbState {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )
        .expect("set pragmas");
        db::run_migrations_for_test(&conn);
        DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        }
    }

    fn seed_original_currency_report(db: &DbState) {
        let conn = db.conn.lock().unwrap();
        conn.execute_batch(
            "INSERT INTO staff_shifts (id,staff_id,staff_name,branch_id,terminal_id,role_type,
               opening_cash_amount,closing_cash_amount,expected_cash_amount,cash_variance,
               check_in_time,check_out_time,status,currency,created_at,updated_at)
             VALUES ('currency-shift','currency-staff','Cashier','branch-1','term-1','cashier',
               10,20,20,0,'2026-02-16T09:00:00Z','2026-02-16T18:00:00Z','closed','CHF',
               '2026-02-16T09:00:00Z','2026-02-16T18:00:00Z');
             INSERT INTO cash_drawer_sessions (id,staff_shift_id,cashier_id,branch_id,terminal_id,
               opening_amount,closing_amount,expected_amount,variance_amount,total_cash_sales,
               reconciled,opened_at,closed_at,currency,created_at,updated_at)
             VALUES ('currency-drawer','currency-shift','currency-staff','branch-1','term-1',
               10,20,20,0,10,1,'2026-02-16T09:00:00Z','2026-02-16T18:00:00Z','CHF',
               '2026-02-16T09:00:00Z','2026-02-16T18:00:00Z');
             INSERT INTO orders(id,order_number,items,total_amount,status,order_type,payment_status,
               staff_shift_id,branch_id,currency,created_at,updated_at)
             VALUES ('currency-order','C1','[]',10,'completed','pickup','paid','currency-shift','branch-1',
               'CHF','2026-02-16T12:00:00Z','2026-02-16T12:00:00Z');
             INSERT INTO order_payments(id,order_id,method,amount,status,staff_shift_id,currency,created_at,updated_at)
             VALUES ('currency-payment','currency-order','cash',10,'completed','currency-shift','CHF',
               '2026-02-16T12:00:00Z','2026-02-16T12:00:00Z');"
        ).expect("seed original CHF report");
    }

    /// «Υπηρεσίες» (founder 29/11/2026): a sale of services has its own Z line next to the pickups, in both
    /// builders, and the type lines still add up to the day.
    #[test]
    fn service_sales_have_their_own_z_line_next_to_pickups() {
        let db = test_db();
        seed_original_currency_report(&db);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch(
                "INSERT INTO orders(id,order_number,items,total_amount,total_amount_cents,status,order_type,payment_status,
                   staff_shift_id,branch_id,currency,created_at,updated_at)
                 VALUES ('service-order','S1','[{\"service_id\":\"svc-1\",\"quantity\":1,\"unit_price\":25,\"total_price\":25}]',
                   25,2500,'completed','service','paid','currency-shift','branch-1','CHF','2026-02-16T13:00:00Z','2026-02-16T13:00:00Z');
                 INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,staff_shift_id,currency,created_at,updated_at)
                 VALUES ('service-payment','service-order','cash',25,2500,'completed','currency-shift','CHF',
                   '2026-02-16T13:00:00Z','2026-02-16T13:00:00Z');",
            )
            .expect("seed a service sale");
        }
        let day = build_z_report_for_date(
            &db,
            &serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" }),
            false,
        )
        .unwrap();
        let shift =
            generate_z_report(&db, &serde_json::json!({ "shiftId": "currency-shift" })).unwrap();
        for sales in [
            &day.report_json["sales"],
            &shift["report"]["reportJson"]["sales"],
        ] {
            assert_eq!(sales["serviceOrders"], 1, "{sales}");
            assert_eq!(sales["serviceSales"].as_f64(), Some(25.0), "{sales}");
            assert_eq!(sales["serviceSales_cents"], 2500, "{sales}");
            assert_eq!(
                sales["takeawayOrders"], 1,
                "the pickup stays a pickup: {sales}"
            );
            assert_eq!(
                sales["takeawaySales"].as_f64().unwrap() + sales["serviceSales"].as_f64().unwrap(),
                35.0,
                "{sales}"
            );
        }
    }

    #[test]
    fn staff_tips_use_completed_ledger_rows_names_and_the_report_scope() {
        let _keyring = crate::tests::fake_keyring::install_seeded([
            ("terminal_id", "term-1"),
            ("branch_id", "branch-1"),
            ("organization_id", "org-test"),
        ]);
        let db = test_db();
        seed_original_currency_report(&db);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute("UPDATE orders SET items = ?1, total_amount = 14, total_amount_cents = 1400,
                tip_amount = 4, tip_amount_cents = 400 WHERE id = 'currency-order'", [
                serde_json::json!([{ "staff_id": "stylist", "metadata": { "staff_name": "Maria" } }]).to_string()
            ]).unwrap();
            for (id, staff, cents, status, origin, remote) in [
                ("tip-a", "stylist", 123, "completed", "manual", None),
                ("tip-b", "stylist", 77, "completed", "manual", None),
                ("tip-refunded", "stylist", 500, "refunded", "manual", None),
                ("tip-voided", "stylist", 600, "voided", "manual", None),
                (
                    "tip-unbacked",
                    "stylist",
                    700,
                    "completed",
                    "sync_reconstructed",
                    None,
                ),
                (
                    "tip-backed",
                    "stylist",
                    50,
                    "completed",
                    "sync_reconstructed",
                    Some("remote-tip"),
                ),
                (
                    "tip-fallback",
                    "cached-stylist",
                    150,
                    "completed",
                    "manual",
                    None,
                ),
                ("tip-zero", "zero-stylist", 0, "completed", "manual", None),
            ] {
                conn.execute("INSERT INTO order_payments (id, order_id, method, amount, amount_cents,
                    tip_amount, tip_amount_cents, tip_recipient_role, tip_recipient_staff_id,
                    status, payment_origin, remote_payment_id, currency, created_at, updated_at)
                    VALUES (?1, 'currency-order', 'cash', ?2 / 100.0, ?2, ?2 / 100.0, ?2, 'staff', ?3, ?4, ?5, ?6, 'CHF', 'now', 'now')",
                    params![id, cents, staff, status, origin, remote]).unwrap();
            }
            for (branch, name) in [("branch-1", "Ana"), ("other-branch", "Wrong branch")] {
                conn.execute("INSERT INTO branch_ops_cache (branch_id, cache_key, scope_key, payload_json, synced_at)
                    VALUES (?1, 'staff_schedule', 'all', ?2, '2026-02-16T19:00:00Z')",
                    params![branch, serde_json::json!({ "staff": [{ "id": "cached-stylist", "name": name }] }).to_string()]).unwrap();
            }
            let scoped = load_staff_tips(
                &conn,
                "FROM orders o WHERE o.branch_id = ?1",
                ["other-branch"],
            )
            .unwrap();
            assert!(scoped.is_empty());
        }
        // Both builders expose the exact same public shape, including a
        // stylist without a shift. Ordinary cashier tips are excluded.
        let expected = serde_json::json!([
            { "staffId": "cached-stylist", "staffName": "Ana", "amount": 1.5 },
            { "staffId": "stylist", "staffName": "Maria", "amount": 2.5 }
        ]);
        let day = build_z_report_for_date(
            &db,
            &serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" }),
            false,
        )
        .unwrap();
        assert_eq!(day.report_json["staffTips"], expected);
        let shift =
            generate_z_report(&db, &serde_json::json!({ "shiftId": "currency-shift" })).unwrap();
        assert_eq!(shift["report"]["reportJson"]["staffTips"], expected);
    }

    #[test]
    fn z_report_currency_is_frozen_and_never_relabelled_by_current_country() {
        let db = test_db();
        seed_original_currency_report(&db);
        let date_report = build_z_report_for_date(
            &db,
            &serde_json::json!({"branchId":"branch-1","date":"2026-02-16"}),
            false,
        )
        .unwrap();
        assert_eq!(date_report.report_json["currency"], "CHF");
        assert_eq!(date_report.report_json["dayOrders"][0]["currency"], "CHF");
        let payload = serde_json::json!({"shiftId":"currency-shift"});
        let first = generate_z_report(&db, &payload).unwrap();
        assert_eq!(first["report"]["currency"], "CHF");
        assert_eq!(first["report"]["reportJson"]["currency"], "CHF");
        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(&conn, "restaurant", "currency", "USD").unwrap();
            db::set_setting(&conn, "terminal", "store_country", "United States").unwrap();
        }
        let replay = generate_z_report(&db, &payload).unwrap();
        assert_eq!(replay["report"]["currency"], "CHF");
        let stored: Value =
            serde_json::from_str(replay["report"]["reportJson"].as_str().unwrap()).unwrap();
        assert_eq!(stored["currency"], "CHF");
        assert_eq!(replay["zReportId"], first["zReportId"]);
    }

    #[test]
    fn z_report_currency_checks_unassigned_orders_and_legacy_expenses() {
        let db = test_db();
        seed_original_currency_report(&db);
        let conn = db.conn.lock().unwrap();
        let currency = || {
            report_window_currency(
                &conn,
                "branch-1",
                "2026-02-16T00:00:00Z",
                Some("2026-02-16T23:59:59Z"),
                LowerBoundMode::Inclusive,
                vec![Some("CHF".to_string())],
            )
            .unwrap()
        };
        assert_eq!(currency(), Some("CHF".to_string()));
        conn.execute("INSERT INTO orders(id,order_number,items,total_amount,status,order_type,branch_id,currency,created_at,updated_at)
          VALUES ('unassigned-currency','C2','[]',5,'completed','pickup','branch-1','USD','2026-02-16T12:00:00Z','2026-02-16T12:00:00Z')",[]).unwrap();
        assert_eq!(currency(), None);
        conn.execute("DELETE FROM orders WHERE id='unassigned-currency'", [])
            .unwrap();
        conn.execute("INSERT INTO shift_expenses(id,staff_shift_id,staff_id,branch_id,expense_type,amount,description,created_at,updated_at)
          VALUES ('legacy-currency-expense','currency-shift','currency-staff','branch-1','supplies',2,'legacy unit','2026-02-16T12:00:00Z','2026-02-16T12:00:00Z')",[]).unwrap();
        assert_eq!(currency(), None);
    }

    #[test]
    fn z_report_currency_leaves_legacy_and_mixed_units_unknown() {
        assert_eq!(
            common_report_currency([Some("CHF".to_string()), None]),
            None
        );
        assert_eq!(
            common_report_currency([Some("CHF".to_string()), Some("USD".to_string())]),
            None
        );
        assert_eq!(common_report_currency([Some("EUR;bad".to_string())]), None);
        let db = test_db();
        let shift = seed_closed_shift(&db);
        let report = generate_z_report(&db, &serde_json::json!({"shiftId":shift})).unwrap();
        assert!(report["report"]["currency"].is_null());
        assert!(report["report"]["reportJson"]["currency"].is_null());
    }

    #[test]
    fn z_report_currency_checks_void_parent_without_adjustment_shift() {
        // Adjustment totals follow the original payment/order owner even when
        // legacy adjustments did not capture their own staff_shift_id.
        for payment_has_shift in [true, false] {
            let db = test_db();
            seed_original_currency_report(&db);
            {
                let conn = db.conn.lock().unwrap();
                conn.execute(
                    "UPDATE order_payments SET status='voided',currency='',staff_shift_id=?1
                     WHERE id='currency-payment'",
                    [payment_has_shift.then_some("currency-shift")],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,
                       amount,amount_cents,reason,sync_state,created_at,updated_at)
                     VALUES ('currency-void','currency-payment','currency-order','void',10,1000,
                       'legacy void','applied','2026-02-16T13:00:00Z','2026-02-16T13:00:00Z')",
                    [],
                )
                .unwrap();
                assert_eq!(
                    report_shift_currency(&conn, "currency-shift").unwrap(),
                    None
                );
            }
            let report =
                generate_z_report(&db, &serde_json::json!({"shiftId":"currency-shift"})).unwrap();
            assert_eq!(report["report"]["voidsTotal"], 10.0);
            assert!(report["report"]["currency"].is_null());
            assert!(report["report"]["reportJson"]["currency"].is_null());
        }
    }

    fn local_datetime(
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        second: u32,
    ) -> DateTime<Local> {
        match Local.with_ymd_and_hms(year, month, day, hour, minute, second) {
            LocalResult::Single(value) => value,
            LocalResult::Ambiguous(earliest, _) => earliest,
            LocalResult::None => panic!("invalid local datetime"),
        }
    }

    fn utc_rfc3339_from_local(
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        second: u32,
    ) -> String {
        local_datetime(year, month, day, hour, minute, second)
            .with_timezone(&Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    }

    #[test]
    fn print_z_report_invalidates_once_per_committed_job_insert() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);
        let generated = generate_z_report(&db, &serde_json::json!({ "shiftId": shift_id }))
            .expect("generate z-report");
        let z_report_id = generated["zReportId"].as_str().expect("z-report id");
        let invalidator = CountingPrintQueueInvalidator::default();
        let payload = serde_json::json!({ "zReportId": z_report_id });

        let first = print_z_report(&db, &payload, &invalidator).expect("enqueue z-report print");
        assert_eq!(first["success"], true);
        assert_eq!(invalidator.count(), 1);

        let duplicate =
            print_z_report(&db, &payload, &invalidator).expect("deduplicate z-report print");
        assert_eq!(duplicate["duplicate"], true);
        assert_eq!(invalidator.count(), 1);

        assert!(print_z_report(
            &db,
            &serde_json::json!({ "zReportId": "missing-z-report" }),
            &invalidator,
        )
        .is_err());
        assert_eq!(
            invalidator.count(),
            1,
            "lookup failure must not invalidate without a print INSERT"
        );
    }

    #[test]
    fn twint_z_uses_canonical_portions_and_persists_a_distinct_bucket() {
        let db = test_db();
        let shift = seed_closed_shift(&db);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE order_payments SET amount=10,amount_cents=1000 WHERE id='pay-1'",
                [],
            )
            .unwrap();
            conn.execute("UPDATE order_payments SET method='card',amount=20,amount_cents=2000,order_id='ord-3' WHERE id='pay-2'", []).unwrap();
            conn.execute("UPDATE order_payments SET method='twint',amount=25,amount_cents=2500,currency='CHF',idempotency_key='twint-original' WHERE id='pay-3'", []).unwrap();
            // A completed legacy/corrupt receipt is not a CHF TWINT tender
            // merely because its method is TWINT. Ordinary EUR rows above
            // keep their existing cash/card admission and amounts.
            for (id, currency) in [
                ("wrong-currency-twint", "EUR"),
                ("malformed-currency-twint", "chf"),
                ("empty-currency-twint", ""),
            ] {
                conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,staff_shift_id,currency,created_at,updated_at) VALUES(?1,'ord-3','twint',99,9900,'completed',?2,?3,'2026-02-16T18:00:00Z','2026-02-16T18:00:00Z')",params![id,shift,currency]).unwrap();
            }
            for (id, status) in [
                ("ignored-review", "duplicate_review"),
                ("ignored-refunded", "refunded"),
                ("ignored-void", "voided"),
            ] {
                conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,staff_shift_id,currency,created_at,updated_at) VALUES(?1,'ord-3','twint',99,9900,?2,?3,'CHF','2026-02-16T18:00:00Z','2026-02-16T18:00:00Z')",params![id,status,shift]).unwrap();
            }
            conn.execute("INSERT OR IGNORE INTO order_payments(id,order_id,method,amount,amount_cents,status,staff_shift_id,currency,idempotency_key,created_at,updated_at) VALUES('twint-replay','ord-3','twint',25,2500,'completed',?1,'CHF','twint-original','2026-02-16T18:00:00Z','2026-02-16T18:00:00Z')",params![shift]).unwrap();
        }
        let built = build_z_report_for_date(&db,&serde_json::json!({"branchId":"branch-1","date":"2026-02-16","cutoffAt":"2026-02-16T23:00:00Z"}), false).unwrap();
        assert_eq!(built.report_json["daySummary"]["total"], 55.0);
        assert_eq!(built.report_json["sales"]["cardSales"], 20.0);
        assert_eq!(built.report_json["sales"]["twintSales"], 25.0);
        assert_eq!(built.report_json["sales"]["twintPaymentCount"], 1);
        assert_eq!(built.report_json["sales"]["twintSalesCents"], 2500);
        assert_eq!(
            built.report_json["staffReports"][0]["orders"]["twintAmount"],
            25.0
        );
        assert_eq!(built.payments_breakdown["other"]["total"], 0.0);
        let generated = generate_z_report(&db, &serde_json::json!({"shiftId":shift})).unwrap();
        assert_eq!(
            generated["report"]["reportJson"]["daySummary"]["total"],
            55.0
        );
        assert_eq!(
            generated["report"]["reportJson"]["sales"]["twintPaymentCount"],
            1
        );
        assert_eq!(
            generated["report"]["reportJson"]["staffReports"][0]["orders"]["twintAmount"],
            25.0
        );
        let saved = get_z_report(
            &db,
            &serde_json::json!({"zReportId":generated["zReportId"]}),
        )
        .unwrap();
        let json: Value =
            serde_json::from_str(saved["report"]["reportJson"].as_str().unwrap()).unwrap();
        assert_eq!(json["sales"]["twintSales"], 25.0);
        assert!(json["presentation"].is_object());
        // Analytics reads the same completed portions, including a split order.
        let conn = db.conn.lock().unwrap();
        let analytics = crate::commands::analytics::load_payment_method_breakdown_for_day(
            &conn,
            "branch-1",
            "2026-02-16",
        )
        .unwrap();
        // Old fixture orders have no branch; scope must not treat them as current branch.
        assert_eq!(analytics["twint"]["total"], 0.0);
        conn.execute("UPDATE orders SET branch_id='branch-1'", [])
            .unwrap();
        let analytics = crate::commands::analytics::load_payment_method_breakdown_for_day(
            &conn,
            "branch-1",
            "2026-02-16",
        )
        .unwrap();
        assert_eq!(analytics["twint"]["total"], 25.0);
        assert_eq!(analytics["twint"]["count"], 1);
        assert_eq!(analytics["card"]["total"], 20.0);
        assert_eq!(analytics["other"]["total"], 0.0);
        assert_eq!(
            crate::commands::analytics::load_payment_method_breakdown_for_day(
                &conn,
                "foreign",
                "2026-02-16"
            )
            .unwrap()["twint"]["total"],
            0.0
        );
        assert_eq!(
            crate::commands::analytics::load_payment_method_breakdown_for_day(
                &conn,
                "branch-1",
                "2026-02-17"
            )
            .unwrap()["twint"]["total"],
            0.0
        );
        conn.execute("UPDATE orders SET status='cancelled' WHERE id='ord-3'", [])
            .unwrap();
        let retained = crate::commands::analytics::load_payment_method_breakdown_for_day(
            &conn,
            "branch-1",
            "2026-02-16",
        )
        .unwrap();
        assert_eq!(
            retained["twint"]["total"], 25.0,
            "cancelling fulfillment never returns TWINT money"
        );
        assert_eq!(
            retained["card"]["total"], 0.0,
            "ordinary cancellation semantics stay unchanged"
        );
        conn.execute("INSERT INTO orders(id,order_number,branch_id,items,total_amount,total_amount_cents,status,payment_status,order_type,staff_shift_id,created_at,updated_at) VALUES('partial-twint','#partial','branch-1','[]',30,3000,'completed','partially_paid','dine-in',?1,'2026-02-16T18:00:00Z','2026-02-16T18:00:00Z')",params![shift]).unwrap();
        conn.execute("INSERT INTO orders(id,order_number,branch_id,items,total_amount,total_amount_cents,status,payment_status,order_type,staff_shift_id,created_at,updated_at) VALUES('future-twint','#future','branch-1','[]',50,5000,'completed','paid','dine-in',?1,'2026-02-17T01:00:00Z','2026-02-17T01:00:00Z')",params![shift]).unwrap();
        for (id, date, amount) in [
            ("partial-5", "2026-02-16T18:00:00Z", 5),
            ("later-50", "2026-02-17T01:00:00Z", 50),
        ] {
            conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,staff_shift_id,currency,created_at,updated_at) VALUES(?1,CASE WHEN ?1='later-50' THEN 'future-twint' ELSE 'partial-twint' END,'twint',?2,?2*100,'completed',?3,'CHF',?4,?4)",params![id,amount,shift,date]).unwrap();
        }
        assert_eq!(
            crate::commands::analytics::load_payment_method_breakdown_for_day(
                &conn,
                "branch-1",
                "2026-02-16"
            )
            .unwrap()["twint"]["total"],
            30.0
        );
        // A Z issued at 23:00 (its window frozen there) closes before the
        // 01:00 TWINT payment.
        persist_pending_z_report_context(
            &conn,
            &PendingZReportContext {
                branch_id: "branch-1".into(),
                report_date: "2026-02-16".into(),
                cutoff_at: "2026-02-16T23:00:00Z".into(),
                period_start_at: business_day::EPOCH_RFC3339.into(),
                day_start_at: None,
                frozen: true,
            },
        )
        .unwrap();
        drop(conn);
        let retained_z=build_z_report_for_date(&db,&serde_json::json!({"branchId":"branch-1","date":"2026-02-16","cutoffAt":"2026-02-16T23:00:00Z"}),false).unwrap();
        assert_eq!(retained_z.report_json["sales"]["twintSales"], 30.0);
        assert_eq!(retained_z.report_json["sales"]["retainedTwintSales"], 25.0);
        assert_eq!(retained_z.payments_breakdown["other"]["total"], 0.0);
    }

    #[test]
    fn twint_presentation_cache_requires_scope_and_entitlement_but_not_qr_readiness() {
        let mut modules = serde_json::json!({"organizationId":"org","branchId":"branch","terminalId":"term","apiModules":[{"module_id":"plugin_integrations"}]});
        let mut integrations = serde_json::json!({"success":true,"integrations":[{"plugin_id":"twint","branch_id":"branch","is_purchased":true,"is_enabled":true,"settings":{"target_terminal_id":null},"payment_setup":{"configuration_state":"pending_verification","integration_mode":"worldline_terminal"}}]});
        let flags =
            z_report_presentation_from_cache(&modules, &integrations, "org", "branch", "term");
        assert_eq!(flags["twintPluginEnabled"], true);
        assert_eq!(flags["deliveryModuleEnabled"], false);
        assert_eq!(flags["tablesModuleEnabled"], false);
        let with_tables = serde_json::json!({"organizationId":"org","branchId":"branch","terminalId":"term","apiModules":[{"module_id":"tables"},{"module_id":"delivery"}]});
        let table_flags =
            z_report_presentation_from_cache(&with_tables, &Value::Null, "org", "branch", "term");
        assert_eq!(table_flags["tablesModuleEnabled"], true);
        assert_eq!(table_flags["deliveryModuleEnabled"], true);
        integrations["integrations"][0]["settings"]["target_terminal_id"] =
            serde_json::json!("other-term");
        assert_eq!(
            z_report_presentation_from_cache(&modules, &integrations, "org", "branch", "term")
                ["twintPluginEnabled"],
            false
        );
        integrations["integrations"][0]["settings"]["target_terminal_id"] = Value::Null;
        integrations["integrations"][0]["is_purchased"] = serde_json::json!(false);
        assert_eq!(
            z_report_presentation_from_cache(&modules, &integrations, "org", "branch", "term")
                ["twintPluginEnabled"],
            false
        );
        modules["terminalId"] = serde_json::json!("foreign");
        assert_eq!(
            z_report_presentation_from_cache(&modules, &integrations, "org", "branch", "term"),
            serde_json::json!({})
        );
        assert_eq!(
            z_report_presentation_from_cache(&Value::Null, &Value::Null, "org", "branch", "term"),
            serde_json::json!({})
        );
    }

    /// Insert a closed shift with associated data for testing.
    fn seed_closed_shift(db: &DbState) -> String {
        let conn = db.conn.lock().unwrap();
        let shift_id = "shift-zr-1";
        let now = "2026-02-16T18:00:00Z";

        // W4e Step 0: dual-populate every monetary column.
        // Insert shift (200/235/235/0 → 20000/23500/23500/0).
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                opening_cash_amount, opening_cash_amount_cents,
                closing_cash_amount, closing_cash_amount_cents,
                expected_cash_amount, expected_cash_amount_cents,
                cash_variance, cash_variance_cents,
                check_in_time, check_out_time, status, calculation_version,
                sync_status, created_at, updated_at
             ) VALUES (
                ?1, 'staff-1', 'John', 'branch-1', 'term-1', 'cashier',
                200.0, 20000, 235.0, 23500, 235.0, 23500, 0.0, 0,
                '2026-02-16T09:00:00Z', ?2, 'closed', 2,
                'pending', ?2, ?2
             )",
            params![shift_id, now],
        )
        .expect("insert shift");

        // Insert cash drawer session (every monetary column dual-populated).
        conn.execute(
            "INSERT INTO cash_drawer_sessions (
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents,
                closing_amount, closing_amount_cents,
                expected_amount, expected_amount_cents,
                variance_amount, variance_amount_cents,
                total_cash_sales, total_cash_sales_cents,
                total_card_sales, total_card_sales_cents,
                total_refunds, total_refunds_cents,
                total_expenses, total_expenses_cents,
                cash_drops, cash_drops_cents,
                driver_cash_given, driver_cash_given_cents,
                driver_cash_returned, driver_cash_returned_cents,
                total_staff_payments, total_staff_payments_cents,
                reconciled,
                opened_at, created_at, updated_at
             ) VALUES (
                'cds-1', ?1, 'staff-1', 'branch-1', 'term-1',
                200.0, 20000, 235.0, 23500, 235.0, 23500, 0.0, 0,
                60.0, 6000, 40.0, 4000, 10.0, 1000, 15.0, 1500,
                0.0, 0, 0.0, 0, 0.0, 0,
                0.0, 0,
                0,
                '2026-02-16T09:00:00Z', ?2, ?2
             )",
            params![shift_id, now],
        )
        .expect("insert drawer");

        // Insert 3 orders — dual-populate via Cents::round_half_even.
        for (i, total) in [(1, 25.0), (2, 35.0), (3, 40.0)] {
            let total_cents = Cents::round_half_even(total).as_i64();
            conn.execute(
                "INSERT INTO orders (
                    id, order_number, items, total_amount, total_amount_cents, status, order_type,
                    payment_status, staff_shift_id,
                    discount_amount, discount_amount_cents,
                    tip_amount, tip_amount_cents,
                    sync_status, created_at, updated_at
                 ) VALUES (?1, ?2, '[]', ?3, ?4, 'completed', 'dine-in',
                    'paid', ?5, 0.0, 0, 0.0, 0, 'pending', ?6, ?6)",
                params![
                    format!("ord-{i}"),
                    format!("#{i}"),
                    total,
                    total_cents,
                    shift_id,
                    now,
                ],
            )
            .expect("insert order");
        }

        // Insert payments: cash for orders 1+2, card for order 3.
        // Dual-populate amount + amount_cents (25/35/40 → 2500/3500/4000).
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status, staff_shift_id, currency, created_at, updated_at)
             VALUES ('pay-1', 'ord-1', 'cash', 25.0, 2500, 'completed', ?1, 'EUR', ?2, ?2)",
            params![shift_id, now],
        ).expect("insert payment 1");
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status, staff_shift_id, currency, created_at, updated_at)
             VALUES ('pay-2', 'ord-2', 'cash', 35.0, 3500, 'completed', ?1, 'EUR', ?2, ?2)",
            params![shift_id, now],
        ).expect("insert payment 2");
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status, staff_shift_id, currency, created_at, updated_at)
             VALUES ('pay-3', 'ord-3', 'card', 40.0, 4000, 'completed', ?1, 'EUR', ?2, ?2)",
            params![shift_id, now],
        ).expect("insert payment 3");

        // Insert a refund adjustment on payment 1 (10.0 → 1000).
        conn.execute(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, amount_cents, reason, sync_state, created_at, updated_at)
             VALUES ('adj-1', 'pay-1', 'ord-1', 'refund', 10.0, 1000, 'wrong item', 'pending', ?1, ?1)",
            params![now],
        ).expect("insert adjustment");

        // Insert an expense (15.0 → 1500).
        conn.execute(
            "INSERT INTO shift_expenses (id, staff_shift_id, staff_id, branch_id, expense_type, amount, amount_cents, description, sync_status, created_at, updated_at)
             VALUES ('exp-1', ?1, 'staff-1', 'branch-1', 'supplies', 15.0, 1500, 'Napkins', 'pending', ?2, ?2)",
            params![shift_id, now],
        ).expect("insert expense");

        shift_id.to_string()
    }

    fn rule10_staff_seed() -> DbState {
        let db = test_db();
        seed_closed_shift(&db);
        db.conn.lock().unwrap().execute_batch(
            "DELETE FROM payment_adjustments; DELETE FROM order_payments; DELETE FROM orders;
             INSERT INTO staff_shifts(id,staff_id,staff_name,branch_id,terminal_id,role_type,status,
               check_in_time,check_out_time,created_at,updated_at)
             VALUES('collector-b','staff-b','B','branch-1','term-1','cashier','closed',
               '2026-02-16T09:00:00Z','2026-02-16T18:00:00Z','now','now');
             INSERT INTO orders(id,order_number,items,total_amount,total_amount_cents,status,order_type,
               payment_status,staff_shift_id,branch_id,currency,created_at,updated_at)
             VALUES('split','split','[]',100,10000,'completed','dine-in','paid','shift-zr-1',
               'branch-1','EUR','2026-02-16T12:00:00Z','2026-02-16T12:00:00Z');
             INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,staff_shift_id,
               currency,created_at,updated_at)
             VALUES('a','split','cash',40,4000,'completed','shift-zr-1','EUR','2026-02-16T12:00:00Z','now'),
               ('b','split','card',60,6000,'completed','collector-b','EUR','2026-02-16T12:01:00Z','now');"
        ).unwrap();
        db
    }

    fn rule10_staff_block(report: &BuiltDateZReport, id: &str) -> Value {
        report.report_json["staffReports"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["staffShiftId"] == id)
            .unwrap()["netCollections"]
            .clone()
    }

    #[test]
    fn rule10_staff_split_check_belongs_to_each_collector() {
        let db = rule10_staff_seed();
        let report = rule8_report(&db, &rule5_window(false));
        assert_eq!(rule10_staff_block(&report, "shift-zr-1")["total"], 40.0);
        assert_eq!(rule10_staff_block(&report, "collector-b")["total"], 60.0);
        assert_eq!(report.gross_sales, 100.0);
    }

    #[test]
    fn rule10_staff_refund_uses_collector_and_payout_tender() {
        let db = rule10_staff_seed();
        let before = rule8_report(&db, &rule5_window(false));
        db.conn.lock().unwrap().execute_batch(
            "INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,amount_cents,
               reason,staff_shift_id,refund_method,created_at,updated_at)
             VALUES('return','b','split','refund',10,1000,'return','collector-b','cash',
               '2026-02-16T13:00:00Z','now');"
        ).unwrap();
        let after = rule8_report(&db, &rule5_window(false));
        let block = rule10_staff_block(&after, "collector-b");
        assert_eq!(block["refunded"], 10.0);
        assert_eq!(block["total"], 50.0);
        assert_eq!(block["tenders"][0]["tender"], "cash");
        assert_eq!(block["tenders"][0]["received"], 0.0);
        assert_eq!(rule10_staff_block(&after, "shift-zr-1")["total"], 40.0);
        assert_eq!(after.gross_sales, before.gross_sales);
        assert_eq!(after.cash_sales, before.cash_sales);
        assert_eq!(after.card_sales, before.card_sales);
        assert_eq!(
            after.report_json["cashDrawer"],
            before.report_json["cashDrawer"]
        );
    }

    #[test]
    fn rule10_staff_closed_shift_uses_exact_frozen_block() {
        let db = rule10_staff_seed();
        let frozen = serde_json::json!({"version":1,"tenders":[],"received":12.34,"receivedCents":1234,
            "refunded":0,"refundedCents":0,"total":12.34,"totalCents":1234,"tips":2,"tipsCents":200,
            "paymentCount":7,"refundCount":0});
        db::set_setting(
            &db.conn.lock().unwrap(),
            "shift_net_collections_v1",
            "collector-b",
            &frozen.to_string(),
        )
        .unwrap();
        let report = rule8_report(&db, &rule5_window(false));
        assert_eq!(rule10_staff_block(&report, "collector-b"), frozen);
    }

    #[test]
    fn rule10_staff_fallback_is_limited_to_the_z_window() {
        let db = rule10_staff_seed();
        db.conn
            .lock()
            .unwrap()
            .execute_batch("UPDATE staff_shifts SET status='active',check_out_time=NULL")
            .unwrap();
        let mut window = rule5_window(false);
        window.cutoff_at = Some("2026-02-16T12:00:30Z".into());
        let report = build_z_report_for_window(
            &db,
            &serde_json::json!({"branchId":"branch-1"}),
            true,
            Some(&window),
        )
        .unwrap();
        assert_eq!(rule10_staff_block(&report, "shift-zr-1")["total"], 40.0);
        assert_eq!(rule10_staff_block(&report, "collector-b")["total"], 0.0);
    }

    fn rule5_window(second: bool) -> EffectiveZReportWindow {
        let (date, start, end) = if second {
            (
                "2026-02-16",
                "2026-02-16T23:30:00+02:00",
                "2026-02-17T23:30:00+02:00",
            )
        } else {
            (
                "2026-02-15",
                "2026-02-15T23:30:00+02:00",
                "2026-02-16T23:30:00+02:00",
            )
        };
        EffectiveZReportWindow {
            report_date: date.to_string(),
            period_start_at: start.to_string(),
            cutoff_at: Some(end.to_string()),
            day_start_at: Some(start.to_string()),
            pending: false,
            frozen: false,
            lower_bound_mode: LowerBoundMode::Exclusive,
        }
    }

    fn rule5_seed_tab(db: &DbState) {
        seed_closed_shift(db);
        seed_table_tab_order_with(db, "2026-02-16T23:00:00+02:00", "active", None);
        let conn = db.conn.lock().unwrap();
        conn.execute_batch(
            "UPDATE orders SET total_amount=40,total_amount_cents=4000,currency='EUR',
               branch_id='branch-1' WHERE id='ord-open-tab';",
        )
        .unwrap();
    }

    fn rule5_settle_tab(db: &DbState) {
        let conn = db.conn.lock().unwrap();
        conn.execute_batch(
            "INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,
               currency,created_at,updated_at)
             VALUES('rule5-payment','ord-open-tab','cash',40,4000,'completed','EUR',
               '2026-02-17T09:00:00+02:00','2026-02-17T09:00:00+02:00');
             UPDATE orders SET status='completed',payment_status='paid',
               updated_at='2026-02-17T09:00:00+02:00' WHERE id='ord-open-tab';",
        )
        .unwrap();
    }

    fn rule5_has_order(report: &BuiltDateZReport, id: &str) -> bool {
        report.report_json["dayOrders"]
            .as_array()
            .unwrap()
            .iter()
            .any(|order| order["id"] == id)
    }

    #[test]
    fn rule5_tab_opened_before_z_is_reported_only_where_paid() {
        let db = test_db();
        rule5_seed_tab(&db);
        let unpaid = rule8_report(&db, &rule5_window(false));
        assert!(!rule5_has_order(&unpaid, "ord-open-tab"));
        rule5_settle_tab(&db);
        let first = rule8_report(&db, &rule5_window(false));
        let second = rule8_report(&db, &rule5_window(true));
        assert!(!rule5_has_order(&first, "ord-open-tab"));
        assert!(rule5_has_order(&second, "ord-open-tab"));
        assert_eq!(
            first.report_json["sales"]["grossSales"],
            unpaid.report_json["sales"]["grossSales"]
        );
        assert_eq!(second.report_json["sales"]["grossSales"], 40.0);
    }

    #[test]
    fn rule5_status_edit_after_z_does_not_move_a_paid_order() {
        let db = test_db();
        seed_closed_shift(&db);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch(
                "UPDATE orders SET status='delivered',updated_at='2026-02-17T09:00:00+02:00'
                 WHERE id='ord-3';",
            )
            .unwrap();
        }
        let first = rule8_report(&db, &rule5_window(false));
        let second = rule8_report(&db, &rule5_window(true));
        assert!(rule5_has_order(&first, "ord-3"));
        assert!(!rule5_has_order(&second, "ord-3"));
        assert_eq!(first.report_json["sales"]["grossSales"], 100.0);
        assert_eq!(second.report_json["sales"]["grossSales"], 0.0);
    }

    #[test]
    fn rule5_live_tab_survives_cleanup_and_is_reported_when_settled() {
        let db = test_db();
        rule5_seed_tab(&db);
        let first = rule8_report(&db, &rule5_window(false));
        assert!(!rule5_has_order(&first, "ord-open-tab"));
        apply_local_day_rollover(&db, "2026-02-15", "2026-02-16T23:30:00+02:00").unwrap();
        {
            let conn = db.conn.lock().unwrap();
            let remaining: String = conn
                .query_row("SELECT id FROM orders", [], |row| row.get(0))
                .unwrap();
            assert_eq!(remaining, "ord-open-tab");
            db::set_setting(
                &conn,
                "system",
                "last_z_report_timestamp",
                "2026-02-16T23:30:00+02:00",
            )
            .unwrap();
        }
        rule5_settle_tab(&db);
        let second = rule8_report(&db, &rule5_window(true));
        assert!(rule5_has_order(&second, "ord-open-tab"));
        assert_eq!(second.report_json["sales"]["grossSales"], 40.0);
    }

    #[test]
    fn rule5_same_window_orders_keep_their_totals() {
        let db = test_db();
        seed_closed_shift(&db);
        let first = rule8_report(&db, &rule5_window(false));
        assert_eq!(first.report_json["sales"]["grossSales"], 100.0);
        assert_eq!(first.report_json["sales"]["totalOrders"], 3);
        for id in ["ord-1", "ord-2", "ord-3"] {
            assert!(rule5_has_order(&first, id));
        }
    }

    #[test]
    fn rule5_first_part_payment_dates_the_whole_check() {
        let db = test_db();
        rule5_seed_tab(&db);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch(
                "INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,
                   currency,created_at,updated_at)
                 VALUES('rule5-part','ord-open-tab','cash',10,1000,'completed','EUR',
                   '2026-02-16T23:15:00+02:00','2026-02-16T23:15:00+02:00');",
            )
            .unwrap();
        }
        rule5_settle_tab(&db);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch(
                "UPDATE order_payments SET amount=30,amount_cents=3000 WHERE id='rule5-payment';",
            )
            .unwrap();
        }
        let first = rule8_report(&db, &rule5_window(false));
        let second = rule8_report(&db, &rule5_window(true));
        assert!(rule5_has_order(&first, "ord-open-tab"));
        assert!(!rule5_has_order(&second, "ord-open-tab"));
        assert_eq!(first.report_json["sales"]["grossSales"], 140.0);
        assert_eq!(second.report_json["sales"]["grossSales"], 0.0);
    }

    fn rule8_window(second: bool, lower_bound_mode: LowerBoundMode) -> EffectiveZReportWindow {
        let (date, start, end) = if second {
            ("2026-02-16", "2026-02-16T09:00:00Z", "2026-02-17T09:00:00Z")
        } else {
            ("2026-02-15", "2026-02-15T09:00:00Z", "2026-02-16T09:00:00Z")
        };
        EffectiveZReportWindow {
            report_date: date.to_string(),
            period_start_at: start.to_string(),
            cutoff_at: Some(end.to_string()),
            day_start_at: Some(start.to_string()),
            pending: false,
            frozen: false,
            lower_bound_mode,
        }
    }

    fn rule8_report(db: &DbState, window: &EffectiveZReportWindow) -> BuiltDateZReport {
        build_z_report_for_window(
            db,
            &serde_json::json!({"branchId":"branch-1"}),
            false,
            Some(window),
        )
        .unwrap()
    }

    fn rule8_seed() -> DbState {
        let db = test_db();
        seed_closed_shift(&db);
        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(&conn, "terminal", "terminal_id", "term-1").unwrap();
            conn.execute_batch(
                "DELETE FROM payment_adjustments;
                 UPDATE orders SET branch_id='branch-1',currency='EUR';
                 UPDATE orders SET total_amount=100,total_amount_cents=10000,
                   created_at='2026-02-15T12:00:00Z',updated_at='2026-02-15T12:00:00Z'
                   WHERE id='ord-1';
                 UPDATE order_payments SET amount=100,amount_cents=10000,
                   created_at='2026-02-15T12:00:00Z',updated_at='2026-02-15T12:00:00Z'
                   WHERE id='pay-1';
                 UPDATE cash_drawer_sessions SET total_cash_sales=35,total_cash_sales_cents=3500,
                   total_refunds=0,total_refunds_cents=0,opened_at='2026-02-16T09:00:01Z';
                 UPDATE staff_shifts SET check_in_time='2026-02-16T09:00:01Z';",
            )
            .unwrap();
        }
        db
    }

    fn rule8_adjustment(db: &DbState, kind: &str, cents: i64, at: &str, imported: bool) {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,
               amount,amount_cents,reason,staff_shift_id,refund_method,cash_handler,
               imported_remote,created_at,updated_at)
             VALUES(?1,'pay-1','ord-1',?2,?3,?4,'customer return','shift-zr-1',
               'cash','cashier_drawer',?5,?6,?6)",
            params![
                format!("rule8-{at}"),
                kind,
                Cents::new(cents).to_f64_dp2(),
                cents,
                imported,
                at
            ],
        )
        .unwrap();
    }

    fn rule7_line(report: &Value, tender: &str) -> Value {
        report["tenderReconciliation"]["lines"]
            .as_array()
            .expect("Rule 7 reconciliation lines")
            .iter()
            .find(|line| line["tender"] == tender)
            .cloned()
            .expect("tender line")
    }

    #[test]
    fn rule7_same_window_card_returns_preserve_existing_fields() {
        for (status, returned, old_card, gross, net) in [
            ("refunded", 10000, 0.0, 0.0, 0.0),
            ("completed", 2000, 100.0, 100.0, 80.0),
        ] {
            let db = rule8_seed();
            {
                let conn = db.conn.lock().unwrap();
                conn.execute_batch(
                    "DELETE FROM orders WHERE id<>'ord-1';
                    UPDATE orders SET created_at='2026-02-16T12:00:00Z';
                    UPDATE order_payments SET method='card',created_at='2026-02-16T12:00:00Z';",
                )
                .unwrap();
                conn.execute("UPDATE orders SET status=?1", [status])
                    .unwrap();
                conn.execute("UPDATE order_payments SET status=?1", [status])
                    .unwrap();
            }
            rule8_adjustment(&db, "refund", returned, "2026-02-16T13:00:00Z", false);
            db.conn
                .lock()
                .unwrap()
                .execute("UPDATE payment_adjustments SET refund_method=NULL", [])
                .unwrap();
            let report = rule8_report(&db, &rule8_window(true, LowerBoundMode::Exclusive));
            assert_eq!(
                (report.card_sales, report.gross_sales, report.net_sales),
                (old_card, gross, net)
            );
            let line = rule7_line(&report.report_json, "card");
            assert_eq!(
                line,
                serde_json::json!({"tender":"card","received":100.0,"receivedCents":10000,"receivedCount":1,
                "refunded":returned as f64/100.0,"refundedCents":returned,"refundedCount":1,
                "kept":(10000-returned) as f64/100.0,"keptCents":10000-returned})
            );
            assert_eq!(
                report.report_json["tenderReconciliation"]["totals"]["keptCents"],
                10000 - returned
            );
        }
    }

    #[test]
    fn rule7_late_cash_return_keeps_stored_first_window_frozen() {
        let db = rule8_seed();
        db.conn.lock().unwrap().execute_batch("DELETE FROM orders WHERE id<>'ord-1'; UPDATE staff_shifts SET check_in_time='2026-02-15T10:00:00Z',check_out_time='2026-02-15T18:00:00Z';").unwrap();
        let first = rule8_window(false, LowerBoundMode::Exclusive);
        let generated = generate_z_report_for_window(
            &db,
            &serde_json::json!({"branchId":"branch-1"}),
            Some(&first),
            None,
        )
        .unwrap();
        let id = generated["zReportId"].as_str().unwrap();
        let lookup = serde_json::json!({"zReportId":id});
        let saved = get_z_report(&db, &lookup).unwrap();
        let synced = stored_z_report_sync_payload(&db.conn.lock().unwrap(), id).unwrap();
        let original = rule7_line(&generated["report"]["reportJson"], "cash");
        assert_eq!(original["receivedCents"], 10000);
        rule8_adjustment(&db, "refund", 10000, "2026-02-16T13:00:00Z", false);
        db.conn
            .lock()
            .unwrap()
            .execute_batch(
                "UPDATE order_payments SET status='refunded';
            UPDATE orders SET status='refunded',updated_at='2026-02-16T13:00:00Z';",
            )
            .unwrap();
        let current = rule8_report(&db, &rule8_window(true, LowerBoundMode::Exclusive));
        let line = rule7_line(&current.report_json, "cash");
        assert_eq!(
            (
                line["receivedCents"].as_i64(),
                line["refundedCents"].as_i64(),
                line["keptCents"].as_i64()
            ),
            (Some(0), Some(10000), Some(-10000))
        );
        assert_eq!(get_z_report(&db, &lookup).unwrap(), saved);
        assert_eq!(
            stored_z_report_sync_payload(&db.conn.lock().unwrap(), id).unwrap(),
            synced
        );
        print_z_report(&db, &lookup, &CountingPrintQueueInvalidator::default()).unwrap();
        assert_eq!(get_z_report(&db, &lookup).unwrap(), saved);
    }

    #[test]
    fn rule7_card_return_paid_out_in_cash_and_voids_use_payout_tender() {
        for kind in ["refund", "void"] {
            let db = rule8_seed();
            db.conn
                .lock()
                .unwrap()
                .execute_batch(
                    "DELETE FROM orders WHERE id<>'ord-1';
                UPDATE order_payments SET method='card',created_at='2026-02-16T12:00:00Z';
                UPDATE orders SET created_at='2026-02-16T12:00:00Z';",
                )
                .unwrap();
            rule8_adjustment(&db, kind, 2000, "2026-02-16T13:00:00Z", false);
            let report = rule8_report(&db, &rule8_window(true, LowerBoundMode::Exclusive));
            let cash = rule7_line(&report.report_json, "cash");
            let card = rule7_line(&report.report_json, "card");
            assert_eq!(cash["receivedCents"], 0);
            assert_eq!(cash["refundedCents"], 2000);
            assert_eq!(cash["keptCents"], -2000);
            assert_eq!(card["receivedCents"], 10000);
            assert_eq!(card["refundedCents"], 0);
        }
    }

    #[test]
    fn rule8_late_partial_refund_belongs_to_its_own_window() {
        let db = rule8_seed();
        let first = rule8_window(false, LowerBoundMode::Exclusive);
        let second = rule8_window(true, LowerBoundMode::Exclusive);
        let before = rule8_report(&db, &first);
        assert_eq!(before.gross_sales, 100.0);
        rule8_adjustment(&db, "refund", 2000, "2026-02-17T01:00:00+02:00", false);
        let rebuilt = rule8_report(&db, &first);
        assert_eq!(rebuilt.refunds_total, 0.0);
        assert_eq!(rebuilt.net_sales, before.net_sales);
        let current = rule8_report(&db, &second);
        assert_eq!(current.refunds_total, 20.0);
        assert_eq!(current.net_sales, 55.0);
        assert_eq!(current.report_json["sales"]["refundsTotal_cents"], 2000);
        assert_eq!(current.report_json["sales"]["revenueRefundsTotal"], 20.0);
    }

    #[test]
    fn rule8_late_full_refund_counts_a_refunded_order() {
        let db = rule8_seed();
        rule8_adjustment(&db, "refund", 10000, "2026-02-16T13:00:00Z", false);
        db.conn.lock().unwrap().execute_batch(
            "UPDATE orders SET status='refunded',updated_at='2026-02-16T13:00:00Z' WHERE id='ord-1';
             UPDATE order_payments SET status='refunded',updated_at='2026-02-16T13:00:00Z' WHERE id='pay-1';"
        ).unwrap();
        let report = rule8_report(&db, &rule8_window(true, LowerBoundMode::Exclusive));
        assert_eq!(report.refunds_total, 100.0);
        assert_eq!(report.net_sales, report.gross_sales - 100.0);
    }

    #[test]
    fn rule8_late_void_counts_a_cancelled_order() {
        let db = rule8_seed();
        rule8_adjustment(&db, "void", 10000, "2026-02-16T13:00:00Z", false);
        db.conn.lock().unwrap().execute_batch(
            "UPDATE orders SET status='cancelled',updated_at='2026-02-16T13:00:00Z' WHERE id='ord-1';
             UPDATE order_payments SET status='voided',updated_at='2026-02-16T13:00:00Z' WHERE id='pay-1';"
        ).unwrap();
        let report = rule8_report(&db, &rule8_window(true, LowerBoundMode::Exclusive));
        assert_eq!(report.voids_total, 100.0);
        assert_eq!(report.refunds_total, 0.0);
        assert_eq!(report.net_sales, -25.0);
    }

    #[test]
    fn rule8_same_window_refunds_keep_existing_netting() {
        for status in ["completed", "refunded", "cancelled"] {
            let db = rule8_seed();
            db.conn.lock().unwrap().execute_batch(
                "UPDATE orders SET created_at='2026-02-16T12:00:00Z',updated_at='2026-02-16T12:00:00Z' WHERE id='ord-1';
                 UPDATE order_payments SET created_at='2026-02-16T12:00:00Z' WHERE id='pay-1';"
            ).unwrap();
            db.conn
                .lock()
                .unwrap()
                .execute("UPDATE orders SET status=?1 WHERE id='ord-1'", [status])
                .unwrap();
            let window = rule8_window(true, LowerBoundMode::Exclusive);
            let before = rule8_report(&db, &window);
            rule8_adjustment(&db, "refund", 2000, "2026-02-16T13:00:00Z", false);
            let after = rule8_report(&db, &window);
            let expected = if status == "completed" { 20.0 } else { 0.0 };
            assert_eq!(after.refunds_total, expected, "{status}");
            assert_eq!(after.net_sales, before.net_sales - expected, "{status}");
        }
    }

    #[test]
    fn rule8_imported_remote_adjustments_stay_excluded() {
        for kind in ["refund", "void"] {
            let db = rule8_seed();
            rule8_adjustment(&db, kind, 2000, "2026-02-16T13:00:00Z", true);
            let report = rule8_report(&db, &rule8_window(true, LowerBoundMode::Exclusive));
            assert_eq!(report.refunds_total, 0.0);
            assert_eq!(report.voids_total, 0.0);
            assert_eq!(report.net_sales, 75.0);
        }
    }

    #[test]
    fn rule8_adjustment_boundaries_compare_instants() {
        for mode in [LowerBoundMode::Inclusive, LowerBoundMode::Exclusive] {
            let db = rule8_seed();
            rule8_adjustment(&db, "refund", 700, "2026-02-16T11:00:00+02:00", false);
            rule8_adjustment(&db, "refund", 2000, "2026-02-17T11:00:00+02:00", false);
            rule8_adjustment(&db, "refund", 300, "2026-02-17T09:00:01Z", false);
            let report = rule8_report(&db, &rule8_window(true, mode));
            assert_eq!(
                report.refunds_total,
                if mode == LowerBoundMode::Inclusive {
                    27.0
                } else {
                    20.0
                }
            );
        }
    }

    #[test]
    fn rule8_non_date_adjustment_exclusions_stay_intact() {
        for exclusion in [
            "is_ghost=1",
            "is_test=1",
            "order_context='repair_settlement'",
            "branch_id='other-branch'",
        ] {
            let db = rule8_seed();
            db.conn
                .lock()
                .unwrap()
                .execute(
                    &format!("UPDATE orders SET {exclusion} WHERE id='ord-1'"),
                    [],
                )
                .unwrap();
            rule8_adjustment(&db, "refund", 2000, "2026-02-16T13:00:00Z", false);
            let report = rule8_report(&db, &rule8_window(true, LowerBoundMode::Exclusive));
            assert_eq!(report.refunds_total, 0.0, "{exclusion}");
            assert_eq!(report.net_sales, 75.0, "{exclusion}");
        }
    }

    #[test]
    fn rule8_hotel_transfer_refunds_follow_the_adjustment_window() {
        let db = rule8_seed();
        db.conn.lock().unwrap().execute(
            "UPDATE orders SET order_context='folio_settlement',items=?1 WHERE id='ord-1'",
            [serde_json::json!([{"folio_line_kind":"transfer","total_price":60},{"total_price":40}]).to_string()]
        ).unwrap();
        let first = rule8_window(false, LowerBoundMode::Exclusive);
        let before = rule8_report(&db, &first);
        rule8_adjustment(&db, "refund", 2000, "2026-02-16T13:00:00Z", false);
        let rebuilt = rule8_report(&db, &first);
        assert_eq!(rebuilt.report_json["hotel"], before.report_json["hotel"]);
        assert_eq!(rebuilt.net_sales, before.net_sales);
        let current = rule8_report(&db, &rule8_window(true, LowerBoundMode::Exclusive));
        assert_eq!(current.refunds_total, 20.0);
        assert_eq!(current.report_json["hotel"]["transferRefundsTotal"], 12.0);
        assert_eq!(current.report_json["sales"]["revenueRefundsTotal"], 8.0);
        assert_eq!(current.net_sales, 67.0);
    }

    #[test]
    fn rule8_same_window_hotel_returns_keep_existing_netting() {
        for (status, amount) in [("completed", 2000), ("refunded", 10000)] {
            let db = rule8_seed();
            {
                let conn = db.conn.lock().unwrap();
                conn.execute_batch(
                    "UPDATE orders SET created_at='2026-02-16T12:00:00Z',updated_at='2026-02-16T13:00:00Z' WHERE id='ord-1';
                     UPDATE order_payments SET created_at='2026-02-16T12:00:00Z' WHERE id='pay-1';"
                ).unwrap();
                conn.execute("UPDATE orders SET status=?1,order_context='folio_settlement',items=?2 WHERE id='ord-1'",
                    params![status,serde_json::json!([{"folio_line_kind":"transfer","total_price":60},{"total_price":40}]).to_string()]).unwrap();
                conn.execute(
                    "UPDATE order_payments SET status=?1 WHERE id='pay-1'",
                    [status],
                )
                .unwrap();
            }
            rule8_adjustment(&db, "refund", amount, "2026-02-16T13:00:00Z", false);
            // The unchanged shift helper pins the existing same-window split.
            let legacy = hotel_report_totals(
                &db.conn.lock().unwrap(),
                "FROM orders o WHERE o.id='ord-1'",
                [],
            )
            .unwrap();
            let report = rule8_report(&db, &rule8_window(true, LowerBoundMode::Exclusive));
            assert_eq!(report.report_json["hotel"], legacy, "{status}");
        }
    }

    #[test]
    fn rule8_local_refund_of_restored_history_reaches_next_z() {
        let db = rule8_seed();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute("DELETE FROM orders WHERE id='ord-1'", [])
                .unwrap();
            assert_eq!(
                conn.query_row(
                    "SELECT COUNT(*) FROM order_payments WHERE id='pay-1'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                0
            );
            conn.execute_batch(
                "INSERT INTO orders(id,supabase_id,items,total_amount,total_amount_cents,status,
                   payment_status,branch_id,currency,created_at,updated_at)
                 VALUES('restored-order','remote-history','[]',100,10000,'completed','paid',
                   'branch-1','EUR','2026-02-15T12:00:00Z','2026-02-16T12:00:00Z');",
            )
            .unwrap();
            let remote = serde_json::json!({"id":"restored-payment","order_id":"remote-history",
                "payment_method":"cash","amount":100,"currency":"EUR","status":"completed",
                "created_at":"2026-02-15T12:00:00Z","updated_at":"2026-02-15T12:00:00Z","adjustments":[]});
            crate::sync::sync_remote_payment_into_local_for_test(&conn, &remote).unwrap();
        }
        let payment_id: String = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT id FROM order_payments WHERE remote_payment_id='restored-payment'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        crate::refunds::refund_payment(
            &db,
            &serde_json::json!({"paymentId":payment_id,
                "amount":20,"reason":"customer return","refundMethod":"cash",
                "cashHandler":"cashier_drawer","staffShiftId":"shift-zr-1"}),
        )
        .unwrap();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute("UPDATE payment_adjustments SET created_at='2026-02-16T13:00:00Z' WHERE order_id='restored-order'", []).unwrap();
            assert_eq!(
                conn.query_row(
                    "SELECT imported_remote FROM payment_adjustments WHERE order_id='restored-order'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                0
            );
        }
        let report = rule8_report(&db, &rule8_window(true, LowerBoundMode::Exclusive));
        assert_eq!(report.refunds_total, 20.0);
        assert_eq!(report.net_sales, 55.0);
        assert_eq!(report.report_json["cashDrawer"]["totalRefunds"], 20.0);
    }

    #[test]
    fn rule8_stored_z_and_rebuilt_cutoff_ignore_later_refunds() {
        let db = rule8_seed();
        db.conn.lock().unwrap().execute_batch(
            "UPDATE orders SET created_at='2026-02-16T12:00:00Z',updated_at='2026-02-16T12:00:00Z' WHERE id='ord-1';
             UPDATE order_payments SET created_at='2026-02-16T12:00:00Z' WHERE id='pay-1';"
        ).unwrap();
        let window = rule8_window(true, LowerBoundMode::Exclusive);
        let payload = serde_json::json!({"branchId":"branch-1"});
        let generated = generate_z_report_for_window(&db, &payload, Some(&window), None).unwrap();
        let id = generated["zReportId"].as_str().unwrap();
        let lookup = serde_json::json!({"zReportId":id});
        let stored_before = get_z_report(&db, &lookup).unwrap();
        let queued_before = stored_z_report_sync_payload(&db.conn.lock().unwrap(), id).unwrap();
        rule8_adjustment(&db, "refund", 2000, "2026-02-17T10:00:00Z", false);
        // A stored report and its sync copy keep the exact original snapshot.
        assert_eq!(get_z_report(&db, &lookup).unwrap(), stored_before);
        let retried = generate_z_report_for_window(&db, &payload, Some(&window), None).unwrap();
        assert_eq!(retried["zReportId"], id);
        assert_eq!(get_z_report(&db, &lookup).unwrap(), stored_before);
        assert_eq!(
            stored_z_report_sync_payload(&db.conn.lock().unwrap(), id).unwrap(),
            queued_before
        );
        let invalidator = CountingPrintQueueInvalidator::default();
        assert_eq!(
            print_z_report(&db, &lookup, &invalidator).unwrap()["success"],
            true
        );
        assert_eq!(get_z_report(&db, &lookup).unwrap(), stored_before);
        let rebuilt = rule8_report(&db, &window);
        assert_eq!(rebuilt.refunds_total, 0.0);
        assert_eq!(rebuilt.net_sales, 175.0);
    }

    #[test]
    fn restored_returned_receipt_never_invents_z_tender() {
        for status in ["refunded", "voided"] {
            let db = test_db();
            let shift = seed_closed_shift(&db);
            {
                let conn = db.conn.lock().unwrap();
                conn.execute_batch("DELETE FROM payment_adjustments WHERE payment_id='pay-1'; DELETE FROM order_payments WHERE id='pay-1'; UPDATE orders SET supabase_id='returned-order' WHERE id='ord-1';").unwrap();
                let remote = serde_json::json!({"id":"returned-mirror","order_id":"returned-order","payment_method":"cash","amount":25,"currency":"EUR","status":status,"created_at":"2026-02-16T12:00:00Z","updated_at":"2026-02-16T13:00:00Z","adjustments":[{"id":"remote-return","adjustment_type":if status=="refunded" {"refund"} else {"void"},"amount_cents":2500,"currency":"EUR","created_at":"2026-02-16T13:00:00Z"}]});
                crate::sync::sync_remote_payment_into_local_for_test(&conn, &remote).unwrap();
            }
            let result = generate_z_report(&db, &serde_json::json!({"shiftId":shift})).unwrap();
            assert_eq!(result["report"]["cashSales"], 35.0);
            assert_eq!(result["report"]["cardSales"], 40.0);
            assert_eq!(result["report"]["refundsTotal"], 0.0);
            assert_eq!(result["report"]["voidsTotal"], 0.0);
            assert_eq!(result["report"]["grossSales"], 75.0);
            assert_eq!(result["report"]["netSales"], 75.0);
        }
    }

    fn assert_returned_reconstructed_receipt_z_totals(returned_cents: i64) {
        for pulled_before_return in [false, true] {
            let db = test_db();
            let shift = seed_closed_shift(&db);
            {
                let conn = db.conn.lock().unwrap();
                conn.execute_batch("DELETE FROM payment_adjustments; DELETE FROM order_payments WHERE id='pay-1';
                    UPDATE orders SET total_amount=10,total_amount_cents=1000,supabase_id='remote-order' WHERE id='ord-1';
                    UPDATE orders SET branch_id='branch-1',currency='CHF';
                    UPDATE order_payments SET currency='CHF';
                    UPDATE staff_shifts SET currency='CHF';
                    UPDATE cash_drawer_sessions SET currency='CHF';").unwrap();
                db::set_setting(&conn, "terminal", "terminal_id", "term-1").unwrap();
                let mut remote = serde_json::json!({"id":"remote-receipt","order_id":"remote-order","payment_method":"cash","amount":10,"currency":"CHF","status":"completed","created_at":"2026-02-16T12:00:00Z","updated_at":"2026-02-16T13:00:00Z","adjustments":[]});
                if pulled_before_return {
                    crate::sync::sync_remote_payment_into_local_for_test(&conn, &remote).unwrap();
                }
                remote["status"] = serde_json::json!(if returned_cents == 1000 {
                    "refunded"
                } else {
                    "completed"
                });
                remote["adjustments"] = serde_json::json!([{"id":"remote-return","adjustment_type":"refund","amount_cents":returned_cents,"currency":"CHF","terminal_id":"other-till","created_at":"2026-02-16T13:00:00Z"}]);
                crate::sync::sync_remote_payment_into_local_for_test(&conn, &remote).unwrap();
                crate::sync::sync_remote_payment_into_local_for_test(&conn, &remote).unwrap();
                let balance =
                    crate::payments::load_order_payment_balance_snapshot(&conn, "ord-1").unwrap();
                assert_eq!(
                    balance.net_paid,
                    Cents::new(1000 - returned_cents).to_f64_dp2()
                );
                assert_eq!(
                    balance.outstanding_amount,
                    Cents::new(returned_cents).to_f64_dp2()
                );
            }
            let day = build_z_report_for_date(&db, &serde_json::json!({"branchId":"branch-1","date":"2026-02-16","cutoffAt":"2026-02-16T23:00:00Z"}), false).unwrap();
            let single = generate_z_report(&db, &serde_json::json!({"shiftId":shift})).unwrap();
            let single_json = &single["report"]["reportJson"];
            for report in [&day.report_json, single_json] {
                for (key, expected) in [
                    ("cashSales", 35.0),
                    ("cardSales", 40.0),
                    ("twintSales", 0.0),
                    ("grossSales", 75.0),
                    ("netSales", 75.0),
                    ("totalSales", 75.0),
                    ("refundsTotal", 0.0),
                    ("voidsTotal", 0.0),
                ] {
                    assert_eq!(
                        report["sales"][key], expected,
                        "{key}; prior pull={pulled_before_return}"
                    );
                }
                assert_eq!(report["daySummary"]["total"], 75.0);
                assert_eq!(report["sales"]["dineInSales"], 75.0);
                assert_eq!(report["sales"]["byType"]["instore"]["cash"]["total"], 35.0);
                for tender in ["other", "twint", "platform_online", "platform_cod"] {
                    assert_eq!(report["paymentsBreakdown"][tender]["total"], 0.0);
                }
            }
        }
    }

    #[test]
    fn partial_remote_refund_on_reconstructed_receipt_never_enters_z_totals() {
        assert_returned_reconstructed_receipt_z_totals(600);
    }

    #[test]
    fn full_remote_refund_on_reconstructed_receipt_never_enters_z_totals() {
        assert_returned_reconstructed_receipt_z_totals(1000);
    }

    #[test]
    fn retained_canonical_payment_for_closing_order_blocks_z() {
        let db = test_db();
        seed_closed_shift(&db);
        let conn = db.conn.lock().unwrap();
        conn.execute("INSERT INTO unresolved_remote_payments(id,payload,last_error,updated_at,next_retry_at) VALUES('canonical-unapplied',?1,'mirror failed',datetime('now'),datetime('now'))",
            [serde_json::json!({"id":"canonical-unapplied","order_id":"ord-1"}).to_string()]).unwrap();
        let rows = load_unsynced_money_for_cutoff(&conn, "2026-02-16T18:00:00Z").unwrap();
        assert!(rows
            .iter()
            .any(|r| r.queue_id == "canonical-pull:canonical-unapplied"
                && r.order_id.as_deref() == Some("ord-1")));
    }

    #[test]
    fn local_and_imported_refunds_match_master_financials_with_separate_z_custody() {
        for amount in [6.0, 10.0] {
            let local = test_db();
            let imported = test_db();
            let local_shift = seed_closed_shift(&local);
            let imported_shift = seed_closed_shift(&imported);
            for db in [&local, &imported] {
                let conn = db.conn.lock().unwrap();
                conn.execute_batch("DELETE FROM payment_adjustments;
                    UPDATE orders SET total_amount=10,total_amount_cents=1000,supabase_id='canonical-order' WHERE id='ord-1';
                    UPDATE order_payments SET amount=10,amount_cents=1000 WHERE id='pay-1';
                    UPDATE cash_drawer_sessions SET total_cash_sales=45,total_cash_sales_cents=4500,total_refunds=0,total_refunds_cents=0;").unwrap();
            }
            crate::refunds::refund_payment(&local, &serde_json::json!({"paymentId":"pay-1","amount":amount,"reason":"customer return","refundMethod":"cash"})).unwrap();
            {
                let conn = local.conn.lock().unwrap();
                // Keep the real native return inside this historical fixture's
                // report window; its money and custody come from refund_payment.
                conn.execute("UPDATE payment_adjustments SET created_at='2026-02-16T13:00:00Z',updated_at='2026-02-16T13:00:00Z',staff_shift_id=?1", [&local_shift]).unwrap();
            }
            {
                let conn = imported.conn.lock().unwrap();
                let remote = serde_json::json!({"id":"canonical-payment","order_id":"canonical-order","amount":10,"payment_method":"cash","currency":"EUR","status":if amount == 10.0 {"refunded"} else {"completed"},"metadata":{"local_payment_id":"pay-1"},"created_at":"2026-02-16T12:00:00Z","updated_at":"2026-02-16T13:00:00Z","adjustments":[{"id":"canonical-refund","adjustment_type":"refund","amount_cents":Cents::round_half_even(amount).as_i64(),"currency":"EUR","terminal_id":"other-till","created_at":"2026-02-16T13:00:00Z"}]});
                crate::sync::sync_remote_payment_into_local_for_test(&conn, &remote).unwrap();
                // Exact replay preserves master financial state and original custody.
                crate::sync::sync_remote_payment_into_local_for_test(&conn, &remote).unwrap();
            }
            for db in [&local, &imported] {
                let conn = db.conn.lock().unwrap();
                let balance =
                    crate::payments::load_order_payment_balance_snapshot(&conn, "ord-1").unwrap();
                assert_eq!(balance.net_paid, 10.0 - amount);
                assert_eq!(balance.outstanding_amount, amount);
                assert_eq!(
                    conn.query_row(
                        "SELECT payment_status FROM orders WHERE id='ord-1'",
                        [],
                        |r| r.get::<_, String>(0)
                    )
                    .unwrap(),
                    // Ω12: a customer return keeps the sale paid; a full
                    // return still reads pending (D4).
                    if amount == 10.0 { "pending" } else { "paid" }
                );
                assert_eq!(
                    crate::payments::ledger_backs_claimed_status(&conn, "ord-1", "paid").unwrap(),
                    amount != 10.0
                );
            }
            let local_z =
                generate_z_report(&local, &serde_json::json!({"shiftId":local_shift})).unwrap();
            let imported_z =
                generate_z_report(&imported, &serde_json::json!({"shiftId":imported_shift}))
                    .unwrap();
            assert_eq!(local_z["report"]["refundsTotal"], amount);
            assert_eq!(imported_z["report"]["refundsTotal"], 0.0);
            assert_eq!(imported_z["report"]["cashSales"], 45.0);
            let imported_conn = imported.conn.lock().unwrap();
            assert_eq!(
                imported_conn
                    .query_row(
                        "SELECT total_refunds_cents FROM cash_drawer_sessions",
                        [],
                        |r| r.get::<_, i64>(0)
                    )
                    .unwrap(),
                0
            );
            let local_conn = local.conn.lock().unwrap();
            assert_eq!(
                local_conn
                    .query_row(
                        "SELECT total_refunds_cents FROM cash_drawer_sessions",
                        [],
                        |r| r.get::<_, i64>(0)
                    )
                    .unwrap(),
                Cents::round_half_even(amount).as_i64()
            );
        }
    }

    #[test]
    fn imported_ordinary_refund_does_not_change_this_tills_z_figures() {
        let baseline_db = test_db();
        let baseline_shift = seed_closed_shift(&baseline_db);
        let baseline =
            generate_z_report(&baseline_db, &serde_json::json!({"shiftId":baseline_shift}))
                .unwrap();
        let db = test_db();
        let shift = seed_closed_shift(&db);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE orders SET supabase_id='remote-order-1' WHERE id='ord-1'",
                [],
            )
            .unwrap();
            let remote = serde_json::json!({"id":"remote-payment-1","order_id":"remote-order-1","amount":25,"payment_method":"cash","currency":"EUR","status":"completed","metadata":{"local_payment_id":"pay-1"},"created_at":"2026-02-16T12:00:00Z","updated_at":"2026-02-16T13:00:00Z","adjustments":[{"id":"foreign-refund","adjustment_type":"refund","amount_cents":600,"currency":"EUR","terminal_id":"other-till","created_at":"2026-02-16T13:00:00Z"}]});
            crate::sync::sync_remote_payment_into_local_for_test(&conn, &remote).unwrap();
        }
        let result = generate_z_report(&db, &serde_json::json!({"shiftId":shift})).unwrap();
        for key in [
            "grossSales",
            "netSales",
            "cashSales",
            "cardSales",
            "refundsTotal",
            "voidsTotal",
            "cashVariance",
            "openingCash",
            "closingCash",
        ] {
            assert_eq!(result["report"][key], baseline["report"][key], "{key}");
        }
        for key in ["drawers", "sales"] {
            assert_eq!(
                result["report"]["reportJson"][key], baseline["report"]["reportJson"][key],
                "{key}"
            );
        }

        fn without_financial_status(value: &Value) -> Value {
            match value {
                Value::Object(fields) => Value::Object(
                    fields
                        .iter()
                        .filter(|(key, _)| key.as_str() != "paymentStatus")
                        .map(|(key, value)| (key.clone(), without_financial_status(value)))
                        .collect(),
                ),
                Value::Array(rows) => {
                    Value::Array(rows.iter().map(without_financial_status).collect())
                }
                other => other.clone(),
            }
        }
        assert_eq!(
            without_financial_status(&result["report"]["reportJson"]["staffReports"]),
            without_financial_status(&baseline["report"]["reportJson"]["staffReports"])
        );
        assert_eq!(
            db.conn
                .lock()
                .unwrap()
                .query_row(
                    "SELECT payment_status FROM orders WHERE id='ord-1'",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            // Ω12: a customer return keeps the sale paid.
            "paid"
        );
    }

    #[test]
    fn test_generate_z_report_basic() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO orders (
                    id, order_number, items, total_amount, total_amount_cents, status, order_type,
                    payment_status, staff_shift_id, integration_environment, is_test,
                    sync_status, created_at, updated_at
                 ) VALUES (
                    'ord-sandbox-z', 'TEST-Z', '[]', 500.0, 50000, 'completed', 'delivery',
                    'paid', ?1, 'sandbox', 1, 'pending',
                    '2026-02-16T18:00:00Z', '2026-02-16T18:00:00Z'
                 )",
                params![shift_id],
            )
            .expect("insert sandbox order");
            conn.execute(
                "INSERT INTO order_payments (
                    id, order_id, method, amount, amount_cents, status,
                    staff_shift_id, currency, created_at, updated_at
                 ) VALUES (
                    'pay-sandbox-z', 'ord-sandbox-z', 'cash', 500.0, 50000, 'completed',
                    ?1, 'EUR', '2026-02-16T18:00:00Z', '2026-02-16T18:00:00Z'
                 )",
                params![shift_id],
            )
            .expect("insert sandbox payment");
        }

        let payload = serde_json::json!({ "shiftId": shift_id });
        {
            let conn = db.conn.lock().unwrap();
            assert!(
                crate::business_day::stored_period_start(&conn).is_none(),
                "no day has closed yet — the marker must be absent before the first Z"
            );
        }
        let result = generate_z_report(&db, &payload).expect("generate should succeed");

        assert_eq!(result["success"], true);
        assert_eq!(result["existing"], false);

        // Generating a Z row must NOT close the day: previews generate and
        // discard, and the submission flow can still fail after generation.
        // The retention marker advances only inside
        // `apply_local_day_rollover`'s transaction (pinned below in
        // `test_apply_local_day_rollover_advances_day_close_marker`).
        {
            let conn = db.conn.lock().unwrap();
            assert!(
                crate::business_day::stored_period_start(&conn).is_none(),
                "Z generation alone must never advance the day-close marker"
            );
        }

        let report = &result["report"];
        assert_eq!(report["grossSales"], 100.0);
        assert_eq!(report["cashSales"], 60.0);
        assert_eq!(report["cardSales"], 40.0);
        assert_eq!(report["refundsTotal"], 10.0);
        assert_eq!(report["voidsTotal"], 0.0);
        assert_eq!(report["expensesTotal"], 15.0);
        assert_eq!(report["totalOrders"], 3);
        // net_sales = 100 - 10 - 0 - 0 = 90
        assert_eq!(report["netSales"], 90.0);
        assert_eq!(report["cashVariance"], 0.0);
        assert_eq!(report["openingCash"], 200.0);
        assert_eq!(report["closingCash"], 235.0);
        assert_eq!(report["reportDate"], "2026-02-16");
        assert_eq!(report["syncState"], "pending");

        let report_json = report["reportJson"].as_object().expect("reportJson object");
        assert_eq!(report_json["period"]["start"], "2026-02-16T09:00:00Z");
        assert_eq!(report_json["period"]["end"], "2026-02-16T18:00:00Z");
        assert_eq!(report_json["periodStart"], "2026-02-16T09:00:00Z");
        assert_eq!(report_json["periodEnd"], "2026-02-16T18:00:00Z");
        assert_eq!(
            report_json["sales"]["byType"]["instore"]["cash"]["count"],
            2
        );
        assert_eq!(
            report_json["sales"]["byType"]["instore"]["card"]["total"],
            40.0
        );
        assert_eq!(report_json["expenses"]["staffPaymentsTotal"], 0.0);
        assert_eq!(report_json["expenses"]["pendingCount"], 1);
        assert_eq!(report_json["drawers"].as_array().unwrap().len(), 1);
        let staff_reports = report_json["staffReports"].as_array().unwrap();
        assert_eq!(staff_reports.len(), 1);
        assert_eq!(staff_reports[0]["orders"]["cashAmount"], 60.0);
        assert_eq!(staff_reports[0]["orders"]["cardAmount"], 40.0);
        assert_eq!(staff_reports[0]["returnedToDrawerAmount"], 235.0);

        // Verify z_reports table has 1 row
        let conn = db.conn.lock().unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM z_reports", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);

        // Wave 5 Session 6: verify parity_sync_queue has entry
        let sq_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue WHERE table_name = 'z_reports'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sq_count, 1);
    }

    #[test]
    fn test_generate_z_report_prefers_stored_shift_report_date() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);

        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE staff_shifts
                 SET report_date = '2026-02-15',
                     period_start_at = '2026-02-15T16:00:00Z'
                 WHERE id = ?1",
                params![shift_id],
            )
            .expect("store business-day metadata");
        }

        let result = generate_z_report(&db, &serde_json::json!({ "shiftId": shift_id }))
            .expect("generate should succeed");

        let report = &result["report"];
        assert_eq!(report["reportDate"], "2026-02-15");
        assert_eq!(report["reportJson"]["date"], "2026-02-15");
        assert_eq!(
            report["reportJson"]["period"]["start"],
            "2026-02-16T09:00:00Z"
        );
        assert_eq!(
            report["reportJson"]["period"]["end"],
            "2026-02-16T18:00:00Z"
        );
        assert_eq!(report["reportJson"]["periodStart"], "2026-02-16T09:00:00Z");
    }

    #[test]
    fn test_extract_period_bounds_prefers_nested_period() {
        let report_json = serde_json::json!({
            "period": {
                "start": "2026-02-16T08:00:00Z",
                "end": "2026-02-16T18:00:00Z",
            },
            "periodStart": "2026-02-16T09:00:00Z",
            "periodEnd": "2026-02-16T19:00:00Z",
        });

        let (start, end) = extract_period_bounds_from_report_json(&report_json);
        assert_eq!(start.as_deref(), Some("2026-02-16T08:00:00Z"));
        assert_eq!(end.as_deref(), Some("2026-02-16T18:00:00Z"));
    }

    #[test]
    fn test_generate_z_report_idempotent() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);

        let payload = serde_json::json!({ "shiftId": shift_id });

        let result1 = generate_z_report(&db, &payload).expect("first generate");
        let result2 = generate_z_report(&db, &payload).expect("second generate");

        assert_eq!(result1["existing"], false);
        assert_eq!(result2["existing"], true);
        assert_eq!(result1["zReportId"], result2["zReportId"]);

        // Only 1 row in z_reports
        let conn = db.conn.lock().unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM z_reports", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_generate_z_report_requires_closed_shift() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let now = "2026-02-16T18:00:00Z";

        // Insert an active (not closed) shift — W4e Step 0: dual-populate (200.0 → 20000).
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, branch_id, terminal_id, role_type,
                opening_cash_amount, opening_cash_amount_cents,
                check_in_time, status,
                sync_status, created_at, updated_at
             ) VALUES (
                'shift-active', 'staff-1', 'branch-1', 'term-1', 'cashier',
                200.0, 20000, ?1, 'active', 'pending', ?1, ?1
             )",
            params![now],
        )
        .expect("insert active shift");
        drop(conn);

        let payload = serde_json::json!({ "shiftId": "shift-active" });
        let result = generate_z_report(&db, &payload);

        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Shift must be closed"));
    }

    #[test]
    fn test_get_z_report() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);

        let gen_result =
            generate_z_report(&db, &serde_json::json!({ "shiftId": shift_id })).unwrap();
        let z_report_id = gen_result["zReportId"].as_str().unwrap();

        let get_result =
            get_z_report(&db, &serde_json::json!({ "zReportId": z_report_id })).unwrap();

        assert_eq!(get_result["success"], true);
        assert_eq!(get_result["report"]["id"], z_report_id);
        assert_eq!(get_result["report"]["grossSales"], 100.0);
    }

    #[test]
    fn test_list_z_reports_by_shift() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);

        generate_z_report(&db, &serde_json::json!({ "shiftId": shift_id })).unwrap();

        let list_result = list_z_reports(&db, &serde_json::json!({ "shiftId": shift_id })).unwrap();

        assert_eq!(list_result["success"], true);
        assert_eq!(list_result["count"], 1);
        assert_eq!(list_result["reports"][0]["grossSales"], 100.0);
    }

    #[test]
    fn test_list_z_reports_by_date_range() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);

        generate_z_report(&db, &serde_json::json!({ "shiftId": shift_id })).unwrap();

        let list_result = list_z_reports(
            &db,
            &serde_json::json!({
                "startDate": "2026-02-01",
                "endDate": "2026-02-28",
            }),
        )
        .unwrap();

        assert_eq!(list_result["success"], true);
        assert_eq!(list_result["count"], 1);
    }

    // ---------------------------------------------------------------
    // Gap 9: Period filtering
    // ---------------------------------------------------------------

    #[test]
    fn test_period_start_defaults_to_epoch() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let period = get_period_start(&conn);
        assert_eq!(period, "1970-01-01T00:00:00Z");
    }

    #[test]
    fn test_period_start_reads_from_settings() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        db::set_setting(
            &conn,
            "system",
            "last_z_report_timestamp",
            "2026-02-16T22:00:00Z",
        )
        .expect("set timestamp");
        let period = get_period_start(&conn);
        assert_eq!(period, "2026-02-16T22:00:00Z");
    }

    // ---------------------------------------------------------------
    // Gap 7: Multi-shift aggregation
    // ---------------------------------------------------------------

    /// Insert a second closed shift with different data for multi-shift testing.
    fn seed_second_closed_shift(db: &DbState) {
        let conn = db.conn.lock().unwrap();
        let shift_id = "shift-zr-2";
        let now = "2026-02-16T22:00:00Z";

        // W4e Step 0: dual-populate every monetary column (300/350/350/0 → 30000/35000/35000/0).
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                opening_cash_amount, opening_cash_amount_cents,
                closing_cash_amount, closing_cash_amount_cents,
                expected_cash_amount, expected_cash_amount_cents,
                cash_variance, cash_variance_cents,
                check_in_time, check_out_time, status, calculation_version,
                sync_status, created_at, updated_at
             ) VALUES (
                ?1, 'staff-2', 'Jane', 'branch-1', 'term-1', 'cashier',
                300.0, 30000, 350.0, 35000, 350.0, 35000, 0.0, 0,
                '2026-02-16T14:00:00Z', ?2, 'closed', 2,
                'pending', ?2, ?2
             )",
            params![shift_id, now],
        )
        .expect("insert shift 2");

        // 2 more orders for shift 2 — dual-populate via Cents::round_half_even.
        for (i, total) in [(4, 50.0), (5, 70.0)] {
            let total_cents = Cents::round_half_even(total).as_i64();
            conn.execute(
                "INSERT INTO orders (
                    id, order_number, items, total_amount, total_amount_cents, status, order_type,
                    payment_status, staff_shift_id,
                    discount_amount, discount_amount_cents,
                    tip_amount, tip_amount_cents,
                    sync_status, created_at, updated_at
                 ) VALUES (?1, ?2, '[]', ?3, ?4, 'completed', 'dine-in',
                    'paid', ?5, 0.0, 0, 0.0, 0, 'pending', ?6, ?6)",
                params![
                    format!("ord-{i}"),
                    format!("#{i}"),
                    total,
                    total_cents,
                    shift_id,
                    now
                ],
            )
            .expect("insert order");
        }

        // Payments for shift 2: cash + card. Dual-populate (50/70 → 5000/7000).
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status, staff_shift_id, currency, created_at, updated_at)
             VALUES ('pay-4', 'ord-4', 'cash', 50.0, 5000, 'completed', ?1, 'EUR', ?2, ?2)",
            params![shift_id, now],
        ).expect("insert payment 4");
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status, staff_shift_id, currency, created_at, updated_at)
             VALUES ('pay-5', 'ord-5', 'card', 70.0, 7000, 'completed', ?1, 'EUR', ?2, ?2)",
            params![shift_id, now],
        ).expect("insert payment 5");
    }

    fn seed_window_cashier_shift(
        db: &DbState,
        shift_id: &str,
        staff_name: &str,
        check_in_time: &str,
        check_out_time: Option<&str>,
    ) {
        let conn = db.conn.lock().unwrap();
        let status = if check_out_time.is_some() {
            "closed"
        } else {
            "active"
        };
        let closing_amount = check_out_time.map(|_| 10.0_f64);
        let closing_amount_cents = check_out_time.map(|_| 1000_i64);
        let updated_at = check_out_time.unwrap_or(check_in_time);

        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                opening_cash_amount, opening_cash_amount_cents,
                closing_cash_amount, closing_cash_amount_cents,
                expected_cash_amount, expected_cash_amount_cents,
                cash_variance, cash_variance_cents,
                check_in_time, check_out_time, status, calculation_version,
                sync_status, created_at, updated_at
             ) VALUES (
                ?1, ?1, ?2, 'branch-1', 'term-1', 'cashier',
                10.0, 1000, ?3, ?4, 10.0, 1000, 0.0, 0,
                ?5, ?6, ?7, 2, 'pending', ?5, ?8
             )",
            params![
                shift_id,
                staff_name,
                closing_amount,
                closing_amount_cents,
                check_in_time,
                check_out_time,
                status,
                updated_at,
            ],
        )
        .expect("insert window cashier shift");

        conn.execute(
            "INSERT INTO cash_drawer_sessions (
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents,
                closing_amount, closing_amount_cents,
                expected_amount, expected_amount_cents,
                variance_amount, variance_amount_cents,
                reconciled, opened_at, closed_at, created_at, updated_at
             ) VALUES (
                ?1, ?2, ?2, 'branch-1', 'term-1',
                10.0, 1000, ?3, ?4, 10.0, 1000, 0.0, 0,
                ?5, ?6, ?7, ?6, ?8
             )",
            params![
                format!("drawer-{shift_id}"),
                shift_id,
                closing_amount,
                closing_amount_cents,
                i64::from(check_out_time.is_some()),
                check_in_time,
                check_out_time,
                updated_at,
            ],
        )
        .expect("insert window cashier drawer");
    }

    fn seed_late_day_order(db: &DbState, created_at: &str) {
        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (80.0 → 8000).
        conn.execute(
            "INSERT INTO orders (
                id, order_number, items, total_amount, total_amount_cents, status, order_type,
                payment_status, staff_shift_id,
                discount_amount, discount_amount_cents,
                tip_amount, tip_amount_cents,
                sync_status, created_at, updated_at
             ) VALUES (
                'ord-late', '#late', '[]', 80.0, 8000, 'completed', 'dine-in',
                'paid', 'shift-zr-1', 0.0, 0, 0.0, 0, 'pending', ?1, ?1
             )",
            params![created_at],
        )
        .expect("insert late order");
        conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, status, staff_shift_id, currency, created_at, updated_at
             ) VALUES (
                'pay-late', 'ord-late', 'cash', 80.0, 8000, 'completed', 'shift-zr-1', 'EUR', ?1, ?1
             )",
            params![created_at],
        )
        .expect("insert late payment");
    }

    fn seed_next_day_active_shift(db: &DbState, check_in_time: &str) {
        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (100.0 → 10000).
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                opening_cash_amount, opening_cash_amount_cents,
                check_in_time, status, calculation_version,
                sync_status, created_at, updated_at
             ) VALUES (
                'shift-next-day-active', 'staff-next', 'Next Day', 'branch-1', 'term-1', 'cashier',
                100.0, 10000, ?1, 'active', 2, 'pending', ?1, ?1
             )",
            params![check_in_time],
        )
        .expect("insert next day active shift");
    }

    fn seed_other_branch_unpaid_order(db: &DbState, created_at: &str) {
        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (22.0 → 2200).
        conn.execute(
            "INSERT INTO orders (
                id, order_number, items, total_amount, total_amount_cents, status, order_type,
                payment_status, staff_shift_id, branch_id,
                discount_amount, discount_amount_cents,
                tip_amount, tip_amount_cents,
                sync_status, created_at, updated_at
             ) VALUES (
                'ord-other-branch-unpaid', '#other-branch', '[]', 22.0, 2200, 'completed', 'dine-in',
                'pending', 'shift-other-branch', 'branch-2', 0.0, 0, 0.0, 0, 'pending', ?1, ?1
             )",
            params![created_at],
        )
        .expect("insert other branch unpaid order");
    }

    fn seed_paid_order_with_stale_payment_status(db: &DbState, created_at: &str) {
        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (22.0 → 2200).
        conn.execute(
            "INSERT INTO orders (
                id, order_number, items, total_amount, total_amount_cents, status, order_type,
                payment_status, staff_shift_id, branch_id,
                discount_amount, discount_amount_cents,
                tip_amount, tip_amount_cents,
                sync_status, created_at, updated_at
             ) VALUES (
                'ord-stale-paid-status', '#stale-paid', '[]', 22.0, 2200, 'completed', 'pickup',
                'pending', 'shift-zr-1', 'branch-1', 0.0, 0, 0.0, 0, 'pending', ?1, ?1
             )",
            params![created_at],
        )
        .expect("insert stale payment-status order");
        conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, status, staff_shift_id, currency, created_at, updated_at
             ) VALUES (
                'pay-stale-paid-status', 'ord-stale-paid-status', 'cash', 22.0, 2200, 'completed',
                'shift-zr-1', 'EUR', ?1, ?1
             )",
            params![created_at],
        )
        .expect("insert settled payment for stale payment-status order");
    }

    fn seed_paid_order_missing_local_payment_rows(db: &DbState, created_at: &str) {
        let conn = db.conn.lock().unwrap();
        // W4e Step 0: dual-populate (18.0 → 1800).
        conn.execute(
            "INSERT INTO orders (
                id, order_number, items, total_amount, total_amount_cents, status, order_type,
                payment_status, staff_shift_id, branch_id,
                discount_amount, discount_amount_cents,
                tip_amount, tip_amount_cents,
                sync_status, created_at, updated_at
             ) VALUES (
                'ord-missing-local-payment', '#missing-local', '[]', 18.0, 1800, 'completed', 'pickup',
                'paid', 'shift-zr-1', 'branch-1', 0.0, 0, 0.0, 0, 'synced', ?1, ?1
             )",
            params![created_at],
        )
        .expect("insert paid order missing local payment rows");
    }

    /// 1.4.119 placeholder rows (guessed from a pulled order's own label and
    /// total, no server id) are no drawer money: the Z's sales by tender,
    /// for the period and for the shift, count only real rows. Before, the
    /// 7.00 guess counted as cash the drawer never held.
    #[test]
    fn z_sales_never_count_a_placeholder_payment_row() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        for (order_id, cents) in [("ord-real-cash", 1000_i64), ("ord-guessed-cash", 700)] {
            conn.execute(
                "INSERT INTO orders (
                    id, order_number, items, total_amount, total_amount_cents, status,
                    order_type, payment_status, staff_shift_id, branch_id, sync_status,
                    created_at, updated_at
                 ) VALUES (?1, ?1, '[]', ?2, ?3, 'completed', 'pickup', 'paid',
                           'shift-placeholder', 'branch-1', 'synced',
                           '2026-09-30T10:00:00Z', '2026-09-30T10:00:00Z')",
                params![order_id, cents as f64 / 100.0, cents],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, status, payment_origin,
                staff_shift_id, sync_status, sync_state, created_at, updated_at
             ) VALUES
                ('pay-real', 'ord-real-cash', 'cash', 10.0, 1000, 'completed', 'manual',
                 'shift-placeholder', 'synced', 'applied',
                 '2026-09-30T10:01:00Z', '2026-09-30T10:01:00Z'),
                ('pay-guess', 'ord-guessed-cash', 'cash', 7.0, 700, 'completed',
                 'sync_reconstructed', 'shift-placeholder', 'synced', 'applied',
                 '2026-09-30T10:01:00Z', '2026-09-30T10:01:00Z')",
            [],
        )
        .unwrap();

        let period = load_sales_by_type_for_period(
            &conn,
            "branch-1",
            "2026-09-30T00:00:00Z",
            None,
            LowerBoundMode::Inclusive,
        )
        .unwrap();
        assert_eq!(
            period["instore"]["cash"]["total"],
            serde_json::json!(10.0),
            "{period}"
        );
        assert_eq!(
            period["instore"]["cash"]["count"],
            serde_json::json!(1),
            "{period}"
        );
        let shift = load_sales_by_type_for_shift(&conn, "shift-placeholder").unwrap();
        assert_eq!(
            shift["instore"]["cash"]["total"],
            serde_json::json!(10.0),
            "{shift}"
        );

        // The server's real payment adopts the placeholder (it gets the
        // server's id): from then on it is money like any other row.
        conn.execute(
            "UPDATE order_payments SET remote_payment_id = 'remote-pay-guess' WHERE id = 'pay-guess'",
            [],
        )
        .unwrap();
        let adopted = load_sales_by_type_for_shift(&conn, "shift-placeholder").unwrap();
        assert_eq!(
            adopted["instore"]["cash"]["total"],
            serde_json::json!(17.0),
            "{adopted}"
        );
    }

    fn seed_cashier_driver_zreport_day(db: &DbState) {
        let conn = db.conn.lock().unwrap();
        let cashier_shift_id = "cashier-zr-day";
        let driver_shift_id = "driver-zr-day";
        let now = "2026-03-06T19:05:40Z";

        // The cashier shift mirrors the physical drawer. Driver float remains
        // in the driver wallet and must not be added to these closing totals.
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                opening_cash_amount, opening_cash_amount_cents,
                closing_cash_amount, closing_cash_amount_cents,
                expected_cash_amount, expected_cash_amount_cents,
                cash_variance, cash_variance_cents,
                check_in_time, check_out_time, status, calculation_version,
                sync_status, created_at, updated_at
             ) VALUES (
                ?1, 'cashier-11', 'Alexandra Evaggelou', 'branch-1', 'term-1', 'cashier',
                100.0, 10000, 144.5, 14450, 144.5, 14450, 0.0, 0,
                '2026-03-06T12:10:16Z', ?2, 'closed', 2,
                'pending', ?2, ?2
             )",
            params![cashier_shift_id, now],
        )
        .unwrap();
        // W4e Step 0: dual-populate (every monetary column).
        conn.execute(
            "INSERT INTO cash_drawer_sessions (
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents,
                closing_amount, closing_amount_cents,
                expected_amount, expected_amount_cents,
                variance_amount, variance_amount_cents,
                total_cash_sales, total_cash_sales_cents,
                total_card_sales, total_card_sales_cents,
                total_refunds, total_refunds_cents,
                total_expenses, total_expenses_cents,
                cash_drops, cash_drops_cents,
                driver_cash_given, driver_cash_given_cents,
                driver_cash_returned, driver_cash_returned_cents,
                total_staff_payments, total_staff_payments_cents,
                reconciled, opened_at, created_at, updated_at
             ) VALUES (
                'drawer-zr-day', ?1, 'cashier-11', 'branch-1', 'term-1',
                100.0, 10000, 144.5, 14450, 144.5, 14450, 0.0, 0,
                12.0, 1200, 18.0, 1800, 0.0, 0, 0.0, 0,
                0.0, 0, 20.0, 2000, 52.5, 5250, 0.0, 0,
                1, '2026-03-06T12:10:16Z', ?2, ?2
             )",
            params![cashier_shift_id, now],
        )
        .unwrap();

        // W4e Step 0: dual-populate (20/52.5/52.5/0 → 2000/5250/5250/0).
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                opening_cash_amount, opening_cash_amount_cents,
                closing_cash_amount, closing_cash_amount_cents,
                expected_cash_amount, expected_cash_amount_cents,
                cash_variance, cash_variance_cents,
                check_in_time, check_out_time, status, calculation_version,
                sync_status, created_at, updated_at
             ) VALUES (
                ?1, 'driver-11', 'Endrit Bashi', 'branch-1', 'term-1', 'driver',
                20.0, 2000, 52.5, 5250, 52.5, 5250, 0.0, 0,
                '2026-03-06T14:07:42Z', ?2, 'closed', 2,
                'pending', ?2, ?2
             )",
            params![driver_shift_id, now],
        )
        .unwrap();

        for (order_id, total_amount, method) in [
            ("cashier-order-1", 12.0, "cash"),
            ("cashier-order-2", 18.0, "card"),
        ] {
            // W4e Step 0: dual-populate via Cents::round_half_even.
            let total_amount_cents = Cents::round_half_even(total_amount).as_i64();
            conn.execute(
                "INSERT INTO orders (
                    id, order_number, items, total_amount, total_amount_cents, status, order_type,
                    payment_status, staff_shift_id, staff_id,
                    sync_status, created_at, updated_at
                 ) VALUES (
                    ?1, ?1, '[]', ?2, ?3, 'completed', 'dine-in',
                    'paid', ?4, 'cashier-11',
                    'pending', '2026-03-06T15:00:00Z', '2026-03-06T15:00:00Z'
                 )",
                params![order_id, total_amount, total_amount_cents, cashier_shift_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO order_payments (
                    id, order_id, method, amount, amount_cents, status, staff_shift_id, currency, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 'completed', ?6, 'EUR', '2026-03-06T15:00:00Z', '2026-03-06T15:00:00Z')",
                params![format!("pay-{order_id}"), order_id, method, total_amount, total_amount_cents, cashier_shift_id],
            )
            .unwrap();
        }

        for (suffix, total_amount, cash_collected, order_tip) in
            [("1", 13.0, 13.0, 1.5), ("2", 19.5, 19.5, 0.0)]
        {
            let order_id = format!("delivery-order-{suffix}");
            // W4e Step 0: dual-populate via Cents::round_half_even.
            let total_amount_cents = Cents::round_half_even(total_amount).as_i64();
            let cash_collected_cents = Cents::round_half_even(cash_collected).as_i64();
            let order_tip_cents = Cents::round_half_even(order_tip).as_i64();
            conn.execute(
                "INSERT INTO orders (
                    id, order_number, items, total_amount, total_amount_cents, status, order_type,
                    payment_status, staff_shift_id, staff_id, driver_id,
                    tip_amount, tip_amount_cents,
                    sync_status, created_at, updated_at
                 ) VALUES (
                    ?1, ?1, '[]', ?2, ?3, 'completed', 'delivery',
                    'paid', ?4, 'cashier-11', 'driver-11',
                    ?5, ?6,
                    'pending', '2026-03-06T16:00:00Z', '2026-03-06T16:00:00Z'
                 )",
                params![
                    order_id,
                    total_amount,
                    total_amount_cents,
                    cashier_shift_id,
                    order_tip,
                    order_tip_cents
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO order_payments (
                    id, order_id, method, amount, amount_cents, status, staff_shift_id, currency, created_at, updated_at
                 ) VALUES (?1, ?2, 'cash', ?3, ?4, 'completed', ?5, 'EUR', '2026-03-06T16:00:00Z', '2026-03-06T16:00:00Z')",
                params![format!("pay-{order_id}"), order_id, total_amount, total_amount_cents, cashier_shift_id],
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
                    ?1, 'driver-11', ?2, ?3, 'branch-1',
                    2.5, 250, 0.0, 0, 2.5, 250, 'cash',
                    ?4, ?5, 0.0, 0, ?4, ?5,
                    0, '2026-03-06T16:00:00Z', '2026-03-06T16:00:00Z'
                 )",
                params![
                    format!("de-{suffix}"),
                    driver_shift_id,
                    order_id,
                    cash_collected,
                    cash_collected_cents
                ],
            )
            .unwrap();
        }
    }

    #[test]
    fn test_date_z_report_breaks_platform_orders_down_by_fleet() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);
        {
            let conn = db.conn.lock().unwrap();
            // efood, platform fleet: one count+amount line, no drawer money.
            conn.execute(
                "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents, status, order_type, payment_status, staff_shift_id, plugin, ghost_metadata, sync_status, created_at, updated_at)
                 VALUES ('ord-efood-fleet', 'EF-1', '[]', 12.10, 1210, 'delivered', 'delivery', 'paid', ?1, 'efood', '{\"food_delivery\":{\"delivery_provider\":\"platform_delivery\",\"payment_method\":\"online\",\"prepaid\":true}}', 'pending', '2026-02-16T12:00:00Z', '2026-02-16T12:00:00Z')",
                params![shift_id],
            )
            .unwrap();
            // efood, own driver: cash 8 + card 5 across two orders — this
            // money reconciles with the drawer/terminal, so the Z splits it.
            for (id, num, total, cents, method) in [
                ("ord-efood-vc", "EF-2", 8.0_f64, 800_i64, "cash"),
                ("ord-efood-vk", "EF-3", 5.0, 500, "card"),
            ] {
                conn.execute(
                    "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents, status, order_type, payment_status, staff_shift_id, plugin, ghost_metadata, sync_status, created_at, updated_at)
                     VALUES (?1, ?2, '[]', ?3, ?4, 'delivered', 'delivery', 'paid', ?5, 'efood', '{\"food_delivery\":{\"delivery_provider\":\"vendor_delivery\",\"payment_method\":\"cash\"}}', 'pending', '2026-02-16T13:00:00Z', '2026-02-16T13:00:00Z')",
                    params![id, num, total, cents, shift_id],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status, sync_status, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'completed', 'pending', '2026-02-16T13:05:00Z', '2026-02-16T13:05:00Z')",
                    params![format!("pay-{id}"), id, method, total, cents],
                )
                .unwrap();
            }
        }

        let payload = serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" });
        let result = generate_z_report_for_date(&db, &payload).expect("generate with platforms");
        let platforms = result["report"]["reportJson"]["sales"]["platforms"]
            .as_array()
            .expect("platforms array");
        assert_eq!(platforms.len(), 1, "one platform expected: {platforms:?}");
        let efood = &platforms[0];
        assert_eq!(efood["platform"], "efood");
        assert_eq!(efood["fleetOrders"], 1);
        assert_eq!(efood["fleetAmount"], 12.10);
        assert_eq!(efood["vendorOrders"], 2);
        assert_eq!(efood["vendorCash"], 8.0);
        assert_eq!(efood["vendorCard"], 5.0);
    }

    #[test]
    fn test_date_z_report_lists_every_order_of_the_day_including_platform_orders() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);
        {
            let conn = db.conn.lock().unwrap();
            // efood, platform fleet, prepaid online: no staff shift anywhere
            // (ingested without a cashier assignment, settled with a
            // NULL-shift `other` payment) — invisible to every staff list.
            conn.execute(
                "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents, status, order_type, payment_status, plugin, ghost_metadata, delivery_address, sync_status, created_at, updated_at)
                 VALUES ('ord-efood-online', 'EF-ONLINE', '[]', 12.10, 1210, 'delivered', 'delivery', 'paid', 'efood', '{\"food_delivery\":{\"delivery_provider\":\"platform_delivery\",\"payment_method\":\"online\",\"prepaid\":true}}', 'Εγνατία 1', 'pending', '2026-02-16T12:00:00Z', '2026-02-16T12:00:00Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status, transaction_ref, sync_status, created_at, updated_at)
                 VALUES ('pay-efood-online', 'ord-efood-online', 'other', 12.10, 1210, 'completed', 'platform_settlement:online:ord-efood-online', 'pending', '2026-02-16T12:00:30Z', '2026-02-16T12:00:30Z')",
                [],
            )
            .unwrap();
            // efood COD carried by the platform's own rider.
            conn.execute(
                "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents, status, order_type, payment_status, plugin, ghost_metadata, delivery_address, sync_status, created_at, updated_at)
                 VALUES ('ord-efood-cod', 'EF-COD', '[]', 9.50, 950, 'delivered', 'delivery', 'paid', 'efood', '{\"food_delivery\":{\"delivery_provider\":\"platform_delivery\",\"payment_method\":\"cash\",\"prepaid\":false}}', 'Τσιμισκή 2', 'pending', '2026-02-16T12:30:00Z', '2026-02-16T12:30:00Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status, transaction_ref, sync_status, created_at, updated_at)
                 VALUES ('pay-efood-cod', 'ord-efood-cod', 'other', 9.50, 950, 'completed', 'platform_settlement:cod:ord-efood-cod', 'pending', '2026-02-16T12:30:30Z', '2026-02-16T12:30:30Z')",
                [],
            )
            .unwrap();
        }

        let payload = serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" });
        let result = generate_z_report_for_date(&db, &payload).expect("generate with day orders");
        let report = &result["report"]["reportJson"];
        let day_orders = report["dayOrders"].as_array().expect("dayOrders array");
        assert_eq!(report["dayOrdersTruncated"], false);

        // The list is exactly what the headline counts.
        let total_orders = report["daySummary"]["totalOrders"]
            .as_i64()
            .expect("daySummary.totalOrders");
        let repair_orders = report["sales"]["repairOrders"].as_i64().unwrap_or(0);
        assert_eq!(
            day_orders.len() as i64 + repair_orders,
            total_orders,
            "day list must match the day count: {day_orders:?}"
        );

        // Chronological.
        let created: Vec<&str> = day_orders
            .iter()
            .map(|order| order["createdAt"].as_str().expect("createdAt"))
            .collect();
        let mut sorted = created.clone();
        sorted.sort_unstable();
        assert_eq!(created, sorted, "dayOrders must be in created_at order");

        // Platform orders are listed with the paymentsBreakdown tender names.
        let online = day_orders
            .iter()
            .find(|order| order["id"] == "ord-efood-online")
            .expect("platform online order listed");
        assert_eq!(online["paymentMethod"], "platform_online");
        assert_eq!(online["platform"], "efood");
        assert_eq!(online["platformFleet"], true);
        assert_eq!(online["amount"], 12.10);
        assert_eq!(online["orderType"], "delivery");
        assert_eq!(online["deliveryAddress"], "Εγνατία 1");
        assert!(online["staffShiftId"].is_null());
        assert!(online["staffName"].is_null());
        let cod = day_orders
            .iter()
            .find(|order| order["id"] == "ord-efood-cod")
            .expect("platform COD order listed");
        assert_eq!(cod["paymentMethod"], "platform_cod");

        // Store orders keep their staff attribution.
        let store = day_orders
            .iter()
            .find(|order| order["staffShiftId"] == shift_id.as_str())
            .expect("a cashier order is listed too");
        assert_eq!(store["staffName"], "John");
        assert!(store["platform"].is_null());
        assert_eq!(store["platformFleet"], false);

        // …and the platform orders still sit in no staff list (that is the gap
        // the day list closes).
        for staff in report["staffReports"].as_array().expect("staffReports") {
            for detail in staff["ordersDetails"].as_array().expect("ordersDetails") {
                assert_ne!(detail["id"], "ord-efood-online");
                assert_ne!(detail["id"], "ord-efood-cod");
            }
        }
    }

    #[test]
    fn test_generate_z_report_for_date_multi_shift() {
        let db = test_db();
        seed_closed_shift(&db);
        seed_second_closed_shift(&db);

        let payload = serde_json::json!({
            "branchId": "branch-1",
            "date": "2026-02-16",
        });
        let result = generate_z_report_for_date(&db, &payload).expect("multi-shift generate");

        assert_eq!(result["success"], true);
        let report = &result["report"];

        // Combined: 3 orders from shift 1 + 2 orders from shift 2 = 5 orders
        assert_eq!(report["totalOrders"], 5);
        // Gross: 25+35+40 + 50+70 = 220
        assert_eq!(report["grossSales"], 220.0);
        // Cash: 25+35+50 = 110
        assert_eq!(report["cashSales"], 110.0);
        // Card: 40+70 = 110
        assert_eq!(report["cardSales"], 110.0);
        // Refunds: 10 (from shift 1 only)
        assert_eq!(report["refundsTotal"], 10.0);
        // Expenses: 15 (from shift 1 only)
        assert_eq!(report["expensesTotal"], 15.0);

        // Parse report_json to verify staffReports has 2 entries
        let report_json_str = report["reportJson"].as_object().unwrap();
        let staff_reports = report_json_str
            .get("staffReports")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(staff_reports.len(), 2, "should have 2 staff reports");
        assert_eq!(
            report_json_str["sales"]["byType"]["instore"]["cash"]["count"],
            3
        );
        assert_eq!(report_json_str["expenses"]["staffPaymentsTotal"], 0.0);
        assert_eq!(report_json_str["expenses"]["pendingCount"], 1);
        assert_eq!(report_json_str["drawers"].as_array().unwrap().len(), 1);
    }

    /// A discount on order 2 and a void on order 3 of the seeded day, so
    /// gross, net, refunds and voids all differ.
    fn seed_discount_and_void(db: &DbState) {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "UPDATE orders SET discount_amount = 5.0, discount_amount_cents = 500 WHERE id = 'ord-2'",
            [],
        )
        .expect("discount order 2");
        conn.execute(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, amount_cents, reason, sync_state, created_at, updated_at)
             VALUES ('adj-void-1', 'pay-3', 'ord-3', 'void', 4.25, 425, 'wrong card', 'pending', '2026-02-16T18:00:00Z', '2026-02-16T18:00:00Z')",
            [],
        )
        .expect("insert void adjustment");
    }

    /// The copy the server keeps of a stored Z (`report_json`, and the
    /// `report_data` queued for it) carries the gross, net, refunds and voids
    /// of its z_reports row, which the printed Z reads, as decimals and as
    /// half-even cents (founder, 14/10/2026).
    fn assert_server_copy_carries_the_row_totals(db: &DbState, z_report_id: &str) -> Value {
        let conn = db.conn.lock().unwrap();
        let (columns, stored): ([(f64, i64); 4], String) = conn
            .query_row(
                "SELECT gross_sales, gross_sales_cents, net_sales, net_sales_cents,
                        refunds_total, refunds_total_cents, voids_total, voids_total_cents,
                        report_json
                 FROM z_reports WHERE id = ?1",
                params![z_report_id],
                |row| {
                    Ok((
                        [
                            (row.get(0)?, row.get(1)?),
                            (row.get(2)?, row.get(3)?),
                            (row.get(4)?, row.get(5)?),
                            (row.get(6)?, row.get(7)?),
                        ],
                        row.get(8)?,
                    ))
                },
            )
            .expect("stored z_reports row");
        let queued: String = conn
            .query_row(
                "SELECT data FROM parity_sync_queue WHERE table_name = 'z_reports' AND record_id = ?1",
                params![z_report_id],
                |row| row.get(0),
            )
            .expect("queued z_report payload");
        let report_json: Value = serde_json::from_str(&stored).expect("report_json parses");
        let queued: Value = serde_json::from_str(&queued).expect("queued payload parses");
        for (copy, sales) in [
            ("report_json", &report_json["sales"]),
            ("report_data", &queued["report_data"]["sales"]),
        ] {
            for (key, (column, column_cents)) in
                ["grossSales", "netSales", "refundsTotal", "voidsTotal"]
                    .into_iter()
                    .zip(columns)
            {
                assert_eq!(sales[key].as_f64(), Some(column), "{copy}.sales.{key}");
                assert_eq!(
                    sales[format!("{key}_cents").as_str()].as_i64(),
                    Some(column_cents),
                    "{copy}.sales.{key}_cents"
                );
                assert_eq!(
                    column_cents,
                    Cents::round_half_even(column).as_i64(),
                    "{key}"
                );
            }
        }
        report_json
    }

    #[test]
    fn stored_day_z_server_copy_carries_gross_net_refunds_and_voids() {
        let db = test_db();
        seed_closed_shift(&db);
        seed_second_closed_shift(&db);
        seed_discount_and_void(&db);
        let result = generate_z_report_for_date(
            &db,
            &serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" }),
        )
        .expect("multi-shift generate");
        let z_report_id = result["zReportId"].as_str().expect("persisted Z id");
        let report_json = assert_server_copy_carries_the_row_totals(&db, z_report_id);
        let sales = &report_json["sales"];
        // 220 of orders plus the 5 discount; net = 225 - 10 - 4.25 - 5.
        assert_eq!(sales["grossSales_cents"], 22_500);
        assert_eq!(sales["netSales_cents"], 20_575);
        assert_eq!(sales["refundsTotal_cents"], 1_000);
        assert_eq!(sales["voidsTotal_cents"], 425);
        // Additive: the figures the Z already carried are unchanged.
        assert_eq!(sales["totalSales_cents"], 22_000);
        assert_eq!(sales["discountsTotal_cents"], 500);
        assert_eq!(result["report"]["grossSales"], 225.0);
        assert_eq!(result["report"]["netSales"], 205.75);
    }

    #[test]
    fn stored_shift_z_server_copy_carries_gross_net_refunds_and_voids() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);
        seed_discount_and_void(&db);
        let result = generate_z_report(&db, &serde_json::json!({ "shiftId": shift_id }))
            .expect("single-shift generate");
        let z_report_id = result["zReportId"].as_str().expect("persisted Z id");
        let report_json = assert_server_copy_carries_the_row_totals(&db, z_report_id);
        let sales = &report_json["sales"];
        // 100 of orders plus the 5 discount; net = 105 - 10 - 4.25 - 5.
        assert_eq!(sales["grossSales_cents"], 10_500);
        assert_eq!(sales["netSales_cents"], 8_575);
        assert_eq!(sales["refundsTotal_cents"], 1_000);
        assert_eq!(sales["voidsTotal_cents"], 425);
        assert_eq!(sales["totalSales_cents"], 10_000);
        assert_eq!(sales["discountsTotal_cents"], 500);
    }

    #[test]
    fn z_line_discount_matches_every_shared_vector() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../shared/reports/__fixtures__/z-line-discount-vectors.json"
        ))
        .unwrap();
        for case in fixture["cases"].as_array().unwrap() {
            assert_eq!(
                super::z_line_discount_cents(&case["items"]),
                case["expectedCents"].as_i64().unwrap(),
                "{}",
                case["name"]
            );
        }
    }

    /// The seeded day's lines as the till stores them. `discounted` gives
    /// order 1 a table-check «Έκπτωση» (server shape, 11.00 → 10.00) and
    /// order 3 a cart line discount (camelCase, 2 × 10.50 → 17.00); without
    /// it the same money is stored as plain lines. Totals stay 25 / 40.
    fn seed_line_items(db: &DbState, discounted: bool) {
        let conn = db.conn.lock().unwrap();
        let order_1 = serde_json::json!([
            { "menu_item_name": "Μουσακάς", "quantity": "1.000", "unit_price": "10.00", "total_price": "10",
              "original_unit_price": if discounted { "11.00" } else { "10.00" },
              "is_price_overridden": discounted, "is_voided": false },
            { "menu_item_name": "Κρασί", "quantity": "1.000", "unit_price": "15.00", "total_price": "15",
              "original_unit_price": "15.00", "is_price_overridden": false, "is_voided": false }
        ]);
        let order_3 = serde_json::json!([
            { "name": "Σουβλάκι", "quantity": 2, "unitPrice": 8.5, "totalPrice": 17.0,
              "originalUnitPrice": if discounted { 10.5 } else { 8.5 }, "isPriceOverridden": discounted },
            { "name": "Σαλάτα", "quantity": 1, "unitPrice": 23.0, "totalPrice": 23.0,
              "originalUnitPrice": 23.0, "isPriceOverridden": false }
        ]);
        for (id, items) in [("ord-1", order_1), ("ord-3", order_3)] {
            conn.execute(
                "UPDATE orders SET items = ?1 WHERE id = ?2",
                params![items.to_string(), id],
            )
            .expect("seed order lines");
        }
    }

    /// The sales of a Z without the two figures a line discount moves.
    fn sales_without_gross_and_discounts(sales: &Value) -> Value {
        let mut rest = sales.clone();
        let object = rest.as_object_mut().expect("sales object");
        for key in [
            "grossSales",
            "grossSales_cents",
            "discountsTotal",
            "discountsTotal_cents",
        ] {
            object.remove(key);
        }
        rest
    }

    /// Founder, 28/11/2026 («Ναι να μετρούν και αυτές στο Ζ»): the stored day
    /// Z counts the line discounts under «Εκπτώσεις», and only the gross and
    /// the discounts move.
    #[test]
    fn day_z_counts_line_discounts_and_moves_only_gross_and_discounts() {
        let build = |discounted: bool| {
            let db = test_db();
            seed_closed_shift(&db);
            seed_second_closed_shift(&db);
            seed_line_items(&db, discounted);
            generate_z_report_for_date(
                &db,
                &serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" }),
            )
            .expect("multi-shift generate")
        };
        let plain = build(false);
        let discounted = build(true);
        let sales = &discounted["report"]["reportJson"]["sales"];
        // 1.00 on order 1 and 2 × 2.00 on order 3.
        assert_eq!(sales["discountsTotal_cents"], 500);
        assert_eq!(sales["grossSales_cents"], 22_500);
        assert_eq!(sales["totalSales_cents"], 22_000);
        assert_eq!(discounted["report"]["discountsTotal"], 5.0);
        assert_eq!(discounted["report"]["grossSales"], 225.0);
        let plain_sales = &plain["report"]["reportJson"]["sales"];
        assert_eq!(plain_sales["discountsTotal_cents"], 0);
        assert_eq!(plain_sales["grossSales_cents"], 22_000);
        assert_eq!(
            sales_without_gross_and_discounts(sales),
            sales_without_gross_and_discounts(plain_sales)
        );
        for key in [
            "netSales",
            "cashSales",
            "cardSales",
            "refundsTotal",
            "voidsTotal",
            "totalOrders",
        ] {
            assert_eq!(discounted["report"][key], plain["report"][key], "{key}");
        }
        assert_eq!(
            discounted["report"]["reportJson"]["vatBreakdown"],
            plain["report"]["reportJson"]["vatBreakdown"]
        );
    }

    #[test]
    fn shift_z_counts_line_discounts_and_moves_only_gross_and_discounts() {
        let build = |discounted: bool| {
            let db = test_db();
            let shift_id = seed_closed_shift(&db);
            seed_line_items(&db, discounted);
            let result = generate_z_report(&db, &serde_json::json!({ "shiftId": shift_id }))
                .expect("single-shift generate");
            let z_report_id = result["zReportId"]
                .as_str()
                .expect("persisted Z id")
                .to_string();
            assert_server_copy_carries_the_row_totals(&db, &z_report_id)
        };
        let plain = build(false);
        let discounted = build(true);
        assert_eq!(discounted["sales"]["discountsTotal_cents"], 500);
        assert_eq!(discounted["sales"]["grossSales_cents"], 10_500);
        assert_eq!(discounted["sales"]["totalSales_cents"], 10_000);
        assert_eq!(plain["sales"]["discountsTotal_cents"], 0);
        assert_eq!(
            sales_without_gross_and_discounts(&discounted["sales"]),
            sales_without_gross_and_discounts(&plain["sales"])
        );
    }

    /// Both stored-Z builders freeze the store's modules in `presentation`,
    /// including the tables flag the printed Z reads for dine-in (#359).
    #[test]
    fn both_z_builders_freeze_the_tables_module_flag() {
        let _fake = crate::tests::fake_keyring::install_seeded([
            ("organization_id", "org-z"),
            ("branch_id", "branch-1"),
            ("terminal_id", "term-1"),
            ("admin_dashboard_url", "https://admin.test"),
        ]);
        let dir = std::env::temp_dir().join(format!("z-presentation-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create module cache dir");
        // The module cache lives beside the database file.
        let mut db = test_db();
        db.db_path = dir.join("pos.db");
        {
            // Every identity key read from settings, so the keyring is never asked.
            let conn = db.conn.lock().unwrap();
            for (key, value) in [
                ("organization_id", "org-z"),
                ("admin_dashboard_url", "https://admin.test"),
                ("branch_id", "branch-1"),
                ("terminal_id", "term-1"),
                ("pos_api_key", "not-a-connection-string"),
                ("api_key", "not-a-connection-string"),
            ] {
                db::set_setting(&conn, "terminal", key, value).unwrap();
            }
        }
        crate::core_helpers::write_module_cache(
            &db,
            &serde_json::json!({
                "storeScopeVersion": 3,
                "adminDashboardUrl": "https://admin.test",
                "organizationId": "org-z",
                "branchId": "branch-1",
                "terminalId": "term-1",
                "apiModules": [{ "module_id": "tables" }],
            }),
        )
        .expect("write module cache");
        let shift_id = seed_closed_shift(&db);

        let built = build_z_report_for_date(
            &db,
            &serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" }),
            false,
        )
        .expect("day Z builds");
        let shift_z = generate_z_report(&db, &serde_json::json!({ "shiftId": shift_id }))
            .expect("shift Z generates");
        let _ = std::fs::remove_dir_all(&dir);

        for presentation in [
            &built.report_json["presentation"],
            &shift_z["report"]["reportJson"]["presentation"],
        ] {
            assert_eq!(presentation["tablesModuleEnabled"], true, "{presentation}");
            assert_eq!(
                presentation["deliveryModuleEnabled"], false,
                "{presentation}"
            );
        }
    }

    /// Founder (21/10/2026), as Android's `sales.taxTotal`: the Z's VAT is
    /// the sum of the VAT every counted order carries, over the orders of
    /// `sales.totalSales`, in both stored-Z builders, whatever the slips
    /// print. Slips print the same number only when the owner's «VAT on
    /// receipts» switch is on.
    #[test]
    #[serial_test::serial]
    fn z_tax_total_is_the_stored_vat_of_the_days_orders_whatever_the_slips_print() {
        crate::fiscal::active_cache::reset_for_tests();
        let db = test_db();
        let shift_id = seed_closed_shift(&db);
        {
            let conn = db.conn.lock().unwrap();
            // Tomikro: the switch is off; the old owner rate no longer counts.
            db::set_setting(&conn, "tax", "vat_print_on_receipt", "false").unwrap();
            db::set_setting(&conn, "tax", "default_tax_rate", "8.1").unwrap();
            // The cents column wins over a stale REAL value; a row written
            // before the cents existed counts its REAL value; ord-3 has none.
            conn.execute(
                "UPDATE orders SET tax_amount = 9.99, tax_amount_cents = 484 WHERE id = 'ord-1'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE orders SET tip_amount = 2.0, tip_amount_cents = 200,
                        tax_amount = 6.39, tax_amount_cents = NULL
                 WHERE id = 'ord-2'",
                [],
            )
            .unwrap();
            // A cancelled order is no sale: its VAT is not the day's.
            conn.execute(
                "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                    tax_amount, tax_amount_cents,
                    status, order_type, payment_status, staff_shift_id, sync_status, created_at, updated_at)
                 VALUES ('ord-cancelled', '#9', '[]', 18.0, 1800, 3.48, 348, 'cancelled', 'dine-in', 'paid',
                    ?1, 'pending', '2026-02-16T18:00:00Z', '2026-02-16T18:00:00Z')",
                params![shift_id],
            )
            .unwrap();
        }
        let slip_vat_cents = |order_id: &str| {
            crate::print::build_order_receipt_doc(&db, order_id)
                .expect("order slip")
                .totals
                .iter()
                .find(|line| line.label == "Tax")
                .map(|line| Cents::round_half_even(line.amount).as_i64())
                .unwrap_or(0)
        };
        let day_slips_vat = || -> i64 {
            ["ord-1", "ord-2", "ord-3"]
                .into_iter()
                .map(slip_vat_cents)
                .sum()
        };
        assert_eq!(day_slips_vat(), 0, "the switch is off: no slip prints VAT");

        let z_vat = |db: &DbState| {
            let built = build_z_report_for_date(
                db,
                &serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" }),
                false,
            )
            .expect("day Z builds");
            let shift_z = generate_z_report(db, &serde_json::json!({ "shiftId": shift_id }))
                .expect("shift Z generates");
            // A fresh shift response carries an object; an idempotent retry
            // carries the frozen SQLite JSON string. Verify the same stored
            // VAT in both shapes, without rebuilding the saved Z.
            let shift_report = &shift_z["report"]["reportJson"];
            let shift_report: Value = match shift_report.as_str() {
                Some(raw) => serde_json::from_str(raw).expect("stored shift Z JSON"),
                None => shift_report.clone(),
            };
            [
                built.report_json["sales"].clone(),
                shift_report["sales"].clone(),
            ]
        };
        for sales in z_vat(&db) {
            assert_eq!(sales["taxTotal_cents"], 484 + 639, "{sales}");
            assert_eq!(sales["taxTotal"], 11.23, "{sales}");
        }

        // The owner turns the switch on: the slips print the same VAT the Z
        // totals, and the Z does not change.
        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(&conn, "tax", "vat_print_on_receipt", "true").unwrap();
        }
        assert_eq!(day_slips_vat(), 484 + 639);
        assert_eq!(slip_vat_cents("ord-cancelled"), 348);
        for sales in z_vat(&db) {
            assert_eq!(sales["taxTotal_cents"], 484 + 639, "{sales}");
        }

        // A store whose orders carry no VAT (not VAT-registered) records none.
        let untaxed = test_db();
        seed_closed_shift(&untaxed);
        let built = build_z_report_for_date(
            &untaxed,
            &serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" }),
            false,
        )
        .expect("untaxed day Z builds");
        assert_eq!(built.report_json["sales"]["taxTotal_cents"], 0);
        assert_eq!(built.report_json["sales"]["taxTotal"], 0.0);
        crate::fiscal::active_cache::reset_for_tests();
    }

    #[test]
    fn cash_drawer_formula_z_report_period_staff_payments_are_branch_scoped() {
        let db = test_db();
        seed_closed_shift(&db);

        {
            let conn = db.conn.lock().unwrap();
            ensure_staff_payments_table(&conn);
            conn.execute(
                "INSERT INTO staff_shifts (
                    id, staff_id, staff_name, branch_id, terminal_id, role_type,
                    opening_cash_amount, opening_cash_amount_cents,
                    closing_cash_amount, closing_cash_amount_cents,
                    expected_cash_amount, expected_cash_amount_cents,
                    cash_variance, cash_variance_cents,
                    check_in_time, check_out_time, status, calculation_version,
                    sync_status, created_at, updated_at
                 ) VALUES (
                    'branch-2-cashier', 'staff-branch-2', 'Other Branch', 'branch-2', 'term-2', 'cashier',
                    100.0, 10000, 100.0, 10000, 100.0, 10000, 0.0, 0,
                    '2026-02-16T09:00:00Z', '2026-02-16T18:00:00Z', 'closed', 2,
                    'pending', '2026-02-16T09:00:00Z', '2026-02-16T18:00:00Z'
                 )",
                [],
            )
            .expect("insert branch 2 shift");
            conn.execute(
                "INSERT INTO staff_payments (
                    id, cashier_shift_id, paid_to_staff_id, amount, payment_type, created_at, updated_at
                 ) VALUES
                    ('branch-1-staff-payment', 'shift-zr-1', 'staff-paid-1', 12.0, 'wage', '2026-02-16T10:00:00Z', '2026-02-16T10:00:00Z'),
                    ('branch-2-staff-payment', 'branch-2-cashier', 'staff-paid-2', 40.0, 'wage', '2026-02-16T10:00:00Z', '2026-02-16T10:00:00Z')",
                [],
            )
            .expect("insert branch-scoped staff payments");
        }

        let result = generate_z_report_for_date(
            &db,
            &serde_json::json!({
                "branchId": "branch-1",
                "date": "2026-02-16",
            }),
        )
        .expect("generate branch 1 z-report");

        let report_json = result["report"]["reportJson"]
            .as_object()
            .expect("reportJson object");
        assert_eq!(report_json["expenses"]["staffPaymentsTotal"], 12.0);
        assert_eq!(report_json["staffPayments"]["total"], 12.0);
    }

    #[test]
    fn cash_drawer_formula_z_report_drawer_rows_are_branch_scoped() {
        let db = test_db();

        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO staff_shifts (
                    id, staff_id, staff_name, branch_id, terminal_id, role_type,
                    opening_cash_amount, opening_cash_amount_cents,
                    closing_cash_amount, closing_cash_amount_cents,
                    expected_cash_amount, expected_cash_amount_cents,
                    cash_variance, cash_variance_cents,
                    check_in_time, check_out_time, status, calculation_version,
                    sync_status, created_at, updated_at
                 ) VALUES
                    ('shift-branch-1', 'cashier-1', 'Cashier One', 'branch-1', 'term-1', 'cashier',
                     10.0, 1000, 10.0, 1000, 10.0, 1000, 0.0, 0,
                     '2026-02-16T09:00:00Z', '2026-02-16T10:00:00Z', 'closed', 2,
                     'pending', '2026-02-16T09:00:00Z', '2026-02-16T10:00:00Z'),
                    ('shift-branch-2', 'cashier-2', 'Cashier Two', 'branch-2', 'term-2', 'cashier',
                     20.0, 2000, 20.0, 2000, 20.0, 2000, 0.0, 0,
                     '2026-02-16T09:00:00Z', '2026-02-16T10:00:00Z', 'closed', 2,
                     'pending', '2026-02-16T09:00:00Z', '2026-02-16T10:00:00Z')",
                [],
            )
            .expect("insert drawer staff shifts");
            conn.execute(
                "INSERT INTO cash_drawer_sessions (
                    id, staff_shift_id, cashier_id, branch_id, terminal_id,
                    opening_amount, opening_amount_cents,
                    expected_amount, expected_amount_cents,
                    closing_amount, closing_amount_cents,
                    variance_amount, variance_amount_cents,
                    opened_at, closed_at, reconciled, created_at, updated_at
                 ) VALUES
                    ('drawer-branch-1', 'shift-branch-1', 'cashier-1', 'branch-1', 'term-1',
                     10.0, 1000, 10.0, 1000, 10.0, 1000, 0.0, 0,
                     '2026-02-16T09:00:00Z', '2026-02-16T10:00:00Z', 1, '2026-02-16T09:00:00Z', '2026-02-16T10:00:00Z'),
                    ('drawer-branch-2', 'shift-branch-2', 'cashier-2', 'branch-2', 'term-2',
                     20.0, 2000, 20.0, 2000, 20.0, 2000, 0.0, 0,
                     '2026-02-16T09:00:00Z', '2026-02-16T10:00:00Z', 1, '2026-02-16T09:00:00Z', '2026-02-16T10:00:00Z')",
                [],
            )
            .expect("insert branch drawer rows");

            let rows = load_drawer_rows_for_period(
                &conn,
                "2026-02-16T00:00:00Z",
                None,
                LowerBoundMode::Inclusive,
                "branch-1",
            )
            .expect("load drawer rows for branch");

            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["id"], "drawer-branch-1");
        }
    }

    #[test]
    fn test_preview_z_report_for_date_does_not_persist_or_enqueue() {
        let db = test_db();
        seed_closed_shift(&db);
        seed_second_closed_shift(&db);

        let payload = serde_json::json!({
            "branchId": "branch-1",
            "date": "2026-02-16",
        });
        let result = preview_z_report_for_date(&db, &payload).expect("preview should succeed");

        assert_eq!(result["success"], true);
        assert_eq!(result["preview"], true);

        let conn = db.conn.lock().unwrap();
        let z_reports_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM z_reports", [], |row| row.get(0))
            .unwrap();
        let queue_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_queue WHERE entity_type = 'z_report'",
                [],
                |row| row.get(0),
            )
            .unwrap();

        assert_eq!(
            z_reports_count, 0,
            "preview should not persist local z_reports"
        );
        assert_eq!(
            queue_count, 0,
            "preview should not enqueue z_report sync rows"
        );
    }

    #[test]
    fn test_preview_z_report_for_date_includes_active_shift_orders_and_open_drawer() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO staff_shifts (
                    id, staff_id, staff_name, branch_id, terminal_id, role_type,
                    opening_cash_amount, opening_cash_amount_cents,
                    check_in_time, status, calculation_version,
                    sync_status, created_at, updated_at
                 ) VALUES (
                    'active-zr-shift', 'staff-active', 'Active Cashier', 'branch-1', 'term-1',
                    'cashier', 100.0, 10000, '2026-05-21T07:00:00Z', 'active', 2,
                    'pending', '2026-05-21T07:00:00Z', '2026-05-21T07:00:00Z'
                 )",
                [],
            )
            .expect("insert active shift");

            conn.execute(
                "INSERT INTO cash_drawer_sessions (
                    id, staff_shift_id, cashier_id, branch_id, terminal_id,
                    opening_amount, opening_amount_cents,
                    total_cash_sales, total_cash_sales_cents,
                    total_card_sales, total_card_sales_cents,
                    total_refunds, total_refunds_cents,
                    total_expenses, total_expenses_cents,
                    cash_drops, cash_drops_cents,
                    driver_cash_given, driver_cash_given_cents,
                    driver_cash_returned, driver_cash_returned_cents,
                    total_staff_payments, total_staff_payments_cents,
                    reconciled, opened_at, created_at, updated_at
                 ) VALUES (
                    'active-zr-drawer', 'active-zr-shift', 'staff-active', 'branch-1', 'term-1',
                    100.0, 10000, 13.0, 1300, 0.0, 0, 0.0, 0, 0.0, 0,
                    0.0, 0, 0.0, 0, 0.0, 0, 0.0, 0, 0,
                    '2026-05-21T07:00:00Z', '2026-05-21T07:00:00Z', '2026-05-21T07:00:00Z'
                 )",
                [],
            )
            .expect("insert active drawer");

            conn.execute(
                "INSERT INTO orders (
                    id, order_number, branch_id, items,
                    total_amount, total_amount_cents, status, order_type,
                    payment_status, staff_shift_id, table_number,
                    discount_amount, discount_amount_cents,
                    tip_amount, tip_amount_cents,
                    sync_status, created_at, updated_at
                 ) VALUES (
                    'active-zr-order', 'ORD-ACTIVE-1', 'branch-1', '[]',
                    22.0, 2200, 'completed', 'dine-in',
                    'partially_paid', 'active-zr-shift', 'T1',
                    0.0, 0, 0.0, 0,
                    'pending', '2026-05-21T08:00:00Z', '2026-05-21T08:00:00Z'
                 )",
                [],
            )
            .expect("insert active order");

            conn.execute(
                "INSERT INTO order_payments (
                    id, order_id, method, amount, amount_cents, status,
                    staff_shift_id, currency, created_at, updated_at
                 ) VALUES (
                    'active-zr-payment', 'active-zr-order', 'cash', 13.0, 1300, 'completed',
                    'active-zr-shift', 'EUR', '2026-05-21T08:05:00Z', '2026-05-21T08:05:00Z'
                 )",
                [],
            )
            .expect("insert active payment");
        }

        let payload = serde_json::json!({
            "branchId": "branch-1",
            "date": "2026-05-21",
        });
        let result = preview_z_report_for_date(&db, &payload)
            .expect("live preview should include active shift data");

        assert_eq!(result["success"], true);
        assert_eq!(result["preview"], true);
        let report_json = result["report"]["reportJson"]
            .as_object()
            .expect("preview reportJson object");
        assert_eq!(report_json["shifts"]["total"], 1);
        assert_eq!(report_json["sales"]["totalOrders"], 1);
        assert_eq!(report_json["sales"]["totalSales"], 22.0);
        assert_eq!(report_json["sales"]["cashSales"], 13.0);
        assert_eq!(report_json["cashDrawer"]["expected"], 113.0);
        assert_eq!(report_json["cashDrawer"]["moneyInDrawer"], 113.0);

        let drawers = report_json["drawers"].as_array().expect("drawer rows");
        assert_eq!(drawers.len(), 1);
        assert_eq!(drawers[0]["expected"], 113.0);
        assert_eq!(drawers[0]["cashSales"], 13.0);

        let staff_reports = report_json["staffReports"]
            .as_array()
            .expect("staffReports");
        assert_eq!(staff_reports.len(), 1);
        assert_eq!(staff_reports[0]["shiftStatus"], "active");
        assert_eq!(staff_reports[0]["orders"]["count"], 1);
        assert_eq!(staff_reports[0]["orders"]["cashAmount"], 13.0);
        assert_eq!(staff_reports[0]["orders"]["totalAmount"], 22.0);
        assert_eq!(staff_reports[0]["drawer"]["expected"], 113.0);
        assert_eq!(
            staff_reports[0]["ordersDetails"][0]["orderNumber"],
            "ORD-ACTIVE-1"
        );

        let generate_result = generate_z_report_for_date(&db, &payload)
            .expect("final generation should not persist active-only preview");
        assert_eq!(generate_result["preview"], true);
        assert_eq!(
            generate_result["report"]["reportJson"]["shifts"]["total"],
            0
        );

        let conn = db.conn.lock().unwrap();
        let z_reports_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM z_reports", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            z_reports_count, 0,
            "active live preview must not materialize a final z_report"
        );
    }

    #[test]
    fn test_preview_z_report_for_date_reuses_existing_local_report_for_historical_day() {
        let db = test_db();
        seed_closed_shift(&db);
        seed_second_closed_shift(&db);

        let payload = serde_json::json!({
            "branchId": "branch-1",
            "date": "2026-02-16",
        });

        let generated =
            generate_z_report_for_date(&db, &payload).expect("historical generate should persist");
        let existing_id = generated["report"]["id"]
            .as_str()
            .expect("generated z-report id")
            .to_string();

        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(
                &conn,
                "system",
                "last_z_report_timestamp",
                "2026-02-17T08:00:00Z",
            )
            .expect("advance active period");
        }

        let result = preview_z_report_for_date(&db, &payload)
            .expect("historical preview should reuse local z-report");

        assert_eq!(result["success"], true);
        assert_eq!(result["preview"], false);
        assert_eq!(result["existing"], true);
        assert_eq!(result["report"]["id"], existing_id);
        assert_eq!(result["report"]["reportDate"], "2026-02-16");

        let report_json_str = result["report"]["reportJson"]
            .as_str()
            .expect("stored reportJson string");
        let report_json: Value =
            serde_json::from_str(report_json_str).expect("parse stored reportJson");
        assert_eq!(report_json["shifts"]["total"], 2);
    }

    #[test]
    fn test_preview_same_business_date_uses_live_window_after_prior_z_report() {
        let db = test_db();
        seed_closed_shift(&db);

        let payload = serde_json::json!({
            "branchId": "branch-1",
            "date": "2026-02-16",
        });
        let prior = generate_z_report_for_date(&db, &payload).expect("generate prior report");
        let prior_id = prior["report"]["id"]
            .as_str()
            .expect("prior report id")
            .to_string();

        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(
                &conn,
                "system",
                "last_z_report_timestamp",
                "2026-02-16T19:00:00Z",
            )
            .expect("advance to second same-date window");
        }
        seed_window_cashier_shift(
            &db,
            "shift-zr-live-2",
            "Evening Cashier",
            "2026-02-16T20:00:00Z",
            None,
        );

        let result = preview_z_report_for_date(&db, &payload)
            .expect("same-date preview should use current live window");

        assert_eq!(result["success"], true);
        assert_eq!(result["preview"], true);
        assert_eq!(result["existing"], false);
        assert_ne!(result["report"]["id"], prior_id);
        assert_eq!(result["report"]["reportJson"]["shifts"]["total"], 1);
        assert_eq!(
            result["report"]["reportJson"]["staffReports"][0]["staffShiftId"],
            "shift-zr-live-2"
        );
        assert_eq!(
            result["report"]["reportJson"]["staffReports"][0]["shiftStatus"],
            "active"
        );
        assert_eq!(
            result["report"]["reportJson"]["cashDrawer"]["totalVariance"],
            0.0
        );
    }

    #[test]
    fn test_submit_same_business_date_creates_new_window_report() {
        let db = test_db();
        seed_closed_shift(&db);

        let payload = serde_json::json!({
            "branchId": "branch-1",
            "date": "2026-02-16",
        });
        let prior = generate_z_report_for_date(&db, &payload).expect("generate prior report");
        let prior_id = prior["report"]["id"]
            .as_str()
            .expect("prior report id")
            .to_string();

        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(
                &conn,
                "system",
                "last_z_report_timestamp",
                "2026-02-16T19:00:00Z",
            )
            .expect("advance to second same-date window");
        }
        seed_window_cashier_shift(
            &db,
            "shift-zr-closed-2",
            "Evening Cashier",
            "2026-02-16T20:00:00Z",
            Some("2026-02-16T22:00:00Z"),
        );

        let result = submit_z_report(&db, &payload)
            .expect("second same-date closeout should create its own report");
        let new_id = result["zReportId"]
            .as_str()
            .expect("new same-date report id");

        assert_ne!(new_id, prior_id);
        assert_eq!(result["data"]["existing"], false);
        assert_eq!(
            result["data"]["report"]["reportJson"]["periodStart"],
            "2026-02-16T19:00:00Z"
        );

        let conn = db.conn.lock().unwrap();
        let same_date_reports: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM z_reports WHERE report_date = '2026-02-16'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(same_date_reports, 2);
    }

    #[test]
    fn test_prepare_submission_ignores_historical_picker_date_for_live_window() {
        let db = test_db();
        seed_closed_shift(&db);

        let historical_payload = serde_json::json!({
            "branchId": "branch-1",
            "date": "2026-02-16",
        });
        let prior = generate_z_report_for_date(&db, &historical_payload)
            .expect("generate historical report");
        let prior_id = prior["report"]["id"]
            .as_str()
            .expect("historical report id")
            .to_string();

        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(
                &conn,
                "system",
                "last_z_report_timestamp",
                "2026-02-17T08:00:00Z",
            )
            .expect("advance live business window");
        }
        seed_window_cashier_shift(
            &db,
            "shift-zr-next-day",
            "Next Day Cashier",
            "2026-02-17T09:00:00Z",
            Some("2026-02-17T10:00:00Z"),
        );

        let prepared = prepare_z_report_submission(&db, &historical_payload)
            .expect("submission should target the live business window");
        let prepared_id = prepared.z_report_id.as_deref().expect("live report id");

        assert_ne!(prepared_id, prior_id);
        assert_eq!(prepared.report_date, "2026-02-17");
        assert_eq!(prepared.generated["report"]["reportDate"], "2026-02-17");
        assert_eq!(
            prepared.generated["report"]["reportJson"]["periodStart"],
            "2026-02-17T08:00:00Z"
        );
    }

    #[test]
    fn test_prepare_z_report_submission_reuses_existing_multi_shift_row_for_same_window() {
        let db = test_db();
        seed_closed_shift(&db);
        seed_second_closed_shift(&db);

        let payload = serde_json::json!({
            "branchId": "branch-1",
            "date": "2026-02-16",
        });

        let first = prepare_z_report_submission(&db, &payload).expect("first prepare");
        let first_id = first
            .z_report_id
            .clone()
            .expect("first prepare should persist z-report");
        assert!(first.created_new_z_report);

        let second = prepare_z_report_submission(&db, &payload).expect("second prepare");
        let second_id = second
            .z_report_id
            .clone()
            .expect("second prepare should reuse z-report");
        assert_eq!(second_id, first_id);
        assert!(!second.created_new_z_report);

        let conn = db.conn.lock().unwrap();
        let z_reports_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM z_reports", [], |row| row.get(0))
            .unwrap();
        // Wave 5 Session 6: z-report mutations now enqueue on parity.
        let queue_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue WHERE table_name = 'z_reports'",
                [],
                |row| row.get(0),
            )
            .unwrap();

        assert_eq!(
            z_reports_count, 1,
            "should keep a single canonical local z-report row"
        );
        assert_eq!(queue_count, 1, "should keep a single z-report queue row");
    }

    /// Every column of a stored z_reports row, the `_cents` siblings included.
    fn z_report_row_snapshot(db: &DbState, z_report_id: &str) -> Vec<rusqlite::types::Value> {
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT * FROM z_reports WHERE id = ?1")
            .expect("prepare the z_reports snapshot");
        let columns = stmt.column_count();
        stmt.query_row(params![z_report_id], |row| {
            (0..columns).map(|index| row.get(index)).collect()
        })
        .expect("stored z_reports row")
    }

    /// The one submission queued for a Z, with the stored row it must carry:
    /// (queued payload, stored report_json, stored terminal/branch/date).
    fn queued_and_stored_z_report(db: &DbState, z_report_id: &str) -> (Value, Value, Value) {
        let conn = db.conn.lock().unwrap();
        let queued = conn
            .prepare(
                "SELECT data FROM parity_sync_queue
                 WHERE table_name = 'z_reports' AND record_id = ?1",
            )
            .unwrap()
            .query_map(params![z_report_id], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(queued.len(), 1, "one queued submission for {z_report_id}");
        let (terminal_id, branch_id, report_date, report_json): (String, String, String, String) =
            conn.query_row(
                "SELECT terminal_id, branch_id, report_date, report_json
                 FROM z_reports WHERE id = ?1",
                params![z_report_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        (
            serde_json::from_str(&queued[0]).unwrap(),
            serde_json::from_str(&report_json).unwrap(),
            serde_json::json!({
                "terminal_id": terminal_id,
                "branch_id": branch_id,
                "report_date": report_date,
            }),
        )
    }

    /// Another till's cash sale on the first seeded shift, inside the Z
    /// window, reaching this till only after the Z was issued.
    fn seed_late_synced_sale(db: &DbState) {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO orders (
                id, order_number, items, total_amount, total_amount_cents, status, order_type,
                payment_status, staff_shift_id,
                discount_amount, discount_amount_cents,
                tip_amount, tip_amount_cents,
                sync_status, created_at, updated_at
             ) VALUES ('ord-late', '#6', '[]', 30.0, 3000, 'completed', 'dine-in',
                'paid', 'shift-zr-1', 0.0, 0, 0.0, 0, 'synced',
                '2026-02-16T17:30:00Z', '2026-02-16T17:30:00Z')",
            [],
        )
        .expect("insert the late-synced order");
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status, staff_shift_id, currency, created_at, updated_at)
             VALUES ('pay-late', 'ord-late', 'cash', 30.0, 3000, 'completed', 'shift-zr-1', 'EUR',
                     '2026-02-16T17:30:00Z', '2026-02-16T17:30:00Z')",
            [],
        )
        .expect("insert the late-synced payment");
    }

    /// Founder rule 14/10/2026: the copy the server keeps of a Z is the Z the
    /// till stored and printed. A retried submission (the Z issued and
    /// queued, its day not finalized) reuses the stored row: a payment synced
    /// late or an order edited inside the window since then changes a rebuild
    /// of the window, never the stored row nor what is queued for it.
    #[test]
    fn retried_z_submission_queues_the_stored_z_not_the_rebuilt_window() {
        for change in ["late_synced_payment", "order_edited_inside_window"] {
            let _fake = crate::tests::fake_keyring::install_empty();
            crate::storage::seed_terminal_credential_for_test("terminal_id", "term-1")
                .expect("seed the terminal identity");
            let db = test_db();
            seed_closed_shift(&db);
            seed_second_closed_shift(&db);
            let payload = serde_json::json!({ "branchId": "branch-1" });

            let first = prepare_z_report_submission(&db, &payload).expect("issue the Z");
            let z_report_id = first.z_report_id.clone().expect("persisted Z");
            assert!(first.created_new_z_report, "{change}");
            let stored_row = z_report_row_snapshot(&db, &z_report_id);
            let (first_queued, stored_report, stored_identity) =
                queued_and_stored_z_report(&db, &z_report_id);
            assert_eq!(first_queued["report_data"], stored_report, "{change}");
            assert_eq!(stored_identity["terminal_id"], "term-1", "{change}");

            match change {
                "late_synced_payment" => seed_late_synced_sale(&db),
                _ => {
                    // Order 2 of the window corrected from 35 to 45, with its payment.
                    let conn = db.conn.lock().unwrap();
                    conn.execute(
                        "UPDATE orders SET total_amount = 45.0, total_amount_cents = 4500
                         WHERE id = 'ord-2'",
                        [],
                    )
                    .unwrap();
                    conn.execute(
                        "UPDATE order_payments SET amount = 45.0, amount_cents = 4500
                         WHERE id = 'pay-2'",
                        [],
                    )
                    .unwrap();
                }
            }

            // The window read now differs from the stored Z: the retry used
            // to queue this rebuild in its place.
            let window = {
                let conn = db.conn.lock().unwrap();
                resolve_current_z_report_window(&conn, "branch-1")
            };
            assert!(window.frozen, "{change}: the issued Z froze its window");
            let rebuilt = build_z_report_for_window(&db, &payload, false, Some(&window))
                .expect("rebuild the window");
            assert_ne!(
                rebuilt.report_json["sales"], stored_report["sales"],
                "{change}"
            );
            let drift = {
                let conn = db.conn.lock().unwrap();
                z_report_window_drift(&conn, &z_report_id, &rebuilt).expect("compare")
            };
            for column in ["gross_sales_cents 22000->", "cash_sales_cents "] {
                assert!(
                    drift.iter().any(|field| field.starts_with(column)),
                    "{change}: {column} in {drift:?}"
                );
            }

            let retry = prepare_z_report_submission(&db, &payload).expect("retry the issued Z");
            assert_eq!(
                retry.z_report_id.as_deref(),
                Some(z_report_id.as_str()),
                "{change}"
            );
            assert!(!retry.created_new_z_report, "{change}");
            assert_eq!(retry.generated["existing"], true, "{change}");
            assert_eq!(
                retry.generated["zReportId"],
                z_report_id.as_str(),
                "{change}"
            );
            let answered: Value = serde_json::from_str(
                retry.generated["report"]["reportJson"]
                    .as_str()
                    .expect("the stored reportJson text"),
            )
            .unwrap();
            assert_eq!(
                answered, stored_report,
                "{change}: the retry answers with the stored Z"
            );
            assert_eq!(
                z_report_row_snapshot(&db, &z_report_id),
                stored_row,
                "{change}: the stored Z is untouched"
            );

            let (queued, stored_after, identity_after) =
                queued_and_stored_z_report(&db, &z_report_id);
            assert_eq!(stored_after, stored_report, "{change}");
            assert_eq!(
                queued["report_data"], stored_report,
                "{change}: the stored Z is what the server gets"
            );
            for key in ["terminal_id", "branch_id", "report_date"] {
                assert_eq!(queued[key], identity_after[key], "{change}: {key}");
            }
            assert_eq!(
                queued, first_queued,
                "{change}: the first attempt's submission"
            );
            let z_reports: i64 = {
                let conn = db.conn.lock().unwrap();
                conn.query_row("SELECT COUNT(*) FROM z_reports", [], |row| row.get(0))
                    .unwrap()
            };
            assert_eq!(z_reports, 1, "{change}");
        }
    }

    /// The single-shift Z answers a retry with its stored row and queues
    /// nothing new: its submission stays the stored Z (pins the same rule).
    #[test]
    fn retried_shift_z_keeps_the_stored_z_queued() {
        let _fake = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let shift_id = seed_closed_shift(&db);
        let payload = serde_json::json!({ "shiftId": shift_id });
        let first = generate_z_report(&db, &payload).expect("shift Z");
        let z_report_id = first["zReportId"]
            .as_str()
            .expect("persisted Z")
            .to_string();
        let stored_row = z_report_row_snapshot(&db, &z_report_id);
        let (first_queued, stored_report, _) = queued_and_stored_z_report(&db, &z_report_id);
        assert_eq!(first_queued["report_data"], stored_report);

        seed_late_synced_sale(&db);
        let retry = generate_z_report(&db, &payload).expect("retry the shift Z");
        assert_eq!(retry["existing"], true);
        assert_eq!(retry["zReportId"], z_report_id.as_str());
        assert_eq!(z_report_row_snapshot(&db, &z_report_id), stored_row);
        let (queued, stored_after, _) = queued_and_stored_z_report(&db, &z_report_id);
        assert_eq!(stored_after, stored_report);
        assert_eq!(queued, first_queued);
    }

    #[test]
    fn test_generate_z_report_for_date_includes_first_shift_at_inferred_period_start() {
        let db = test_db();
        seed_closed_shift(&db);

        let payload = serde_json::json!({
            "branchId": "branch-1",
            "date": "2026-02-16",
        });
        let result =
            generate_z_report_for_date(&db, &payload).expect("inferred-period-start generate");

        assert_eq!(result["success"], true);
        let report_json = result["report"]["reportJson"]
            .as_object()
            .expect("reportJson object");
        let staff_reports = report_json["staffReports"]
            .as_array()
            .expect("staffReports array");
        assert_eq!(
            staff_reports.len(),
            1,
            "should include the first closed shift at inferred period start"
        );
        assert_eq!(staff_reports[0]["staffShiftId"], "shift-zr-1");
        assert_eq!(report_json["cashDrawer"]["openingTotal"], 200.0);
        assert_eq!(report_json["cashDrawer"]["cashSales"], 60.0);
        assert_eq!(report_json["drawers"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn fix_win6_released_driver_z_uses_saved_amounts_without_live_tips() {
        let db = test_db();
        seed_cashier_driver_zreport_day(&db);
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE staff_shifts SET expected_cash_amount = 27.75, expected_cash_amount_cents = 2775,
                    closing_cash_amount = 27.50, closing_cash_amount_cents = 2750,
                    cash_variance = -0.25, cash_variance_cents = -25
                 WHERE id = 'driver-zr-day'",
                [],
            )
            .unwrap();
        let report = generate_z_report_for_date(
            &db,
            &serde_json::json!({"branchId": "branch-1", "date": "2026-03-06"}),
        )
        .unwrap();
        let driver = report["report"]["reportJson"]["staffReports"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["staffShiftId"] == "driver-zr-day")
            .unwrap();
        assert_eq!(driver["driver"]["cashToReturn"], 27.75);
        assert_eq!(driver["returnedToDrawerAmount"], 27.50);
        assert_eq!(driver["drawer"]["variance"], -0.25);
        assert!(driver["driver"].get("keptTips").is_none());
        assert!(driver["driver"].get("drawerPayout").is_none());
    }

    #[test]
    fn driver_earnings_are_outstanding_only_on_their_open_shift() {
        let db = test_db();
        seed_cashier_driver_zreport_day(&db);
        let conn = db.conn.lock().unwrap();
        conn.execute_batch(
            "INSERT INTO staff_shifts (
                id, staff_id, branch_id, terminal_id, role_type, status,
                check_in_time, created_at, updated_at
             ) VALUES (
                'driver-open', 'driver-11', 'branch-1', 'term-1', 'driver', 'active',
                '2026-03-06T19:10:00Z', '2026-03-06T19:10:00Z', '2026-03-06T19:10:00Z'
             );
             UPDATE driver_earnings SET staff_shift_id = 'driver-open', created_at = '2026-03-06T19:20:00Z'
             WHERE id = 'de-2';",
        )
        .unwrap();

        let period_counts = || {
            load_driver_unsettled_counts_for_period(
                &conn,
                "2026-03-06T00:00:00Z",
                Some("2026-03-06T23:00:00Z"),
                LowerBoundMode::Inclusive,
            )
            .unwrap()
        };
        assert_eq!(
            period_counts(),
            HashMap::from([("driver-11".to_string(), 1)])
        );

        let closed = ReportStaffShift {
            id: "driver-zr-day".to_string(),
            staff_id: "driver-11".to_string(),
            staff_name: None,
            role_type: "driver".to_string(),
            status: "closed".to_string(),
            opening_cash: 0.0,
            closing_cash: None,
            expected_cash: None,
            cash_variance: None,
            check_in_time: None,
            check_out_time: Some("2026-03-06T19:05:40Z".to_string()),
        };
        let open = ReportStaffShift {
            id: "driver-open".to_string(),
            status: "active".to_string(),
            check_out_time: None,
            ..closed.clone()
        };
        let shift_count = |shift: &ReportStaffShift| {
            load_driver_unsettled_counts_for_shift(&conn, shift).unwrap()["driver-11"]
        };
        assert_eq!(shift_count(&closed), 0);
        assert_eq!(shift_count(&open), 1);

        conn.execute(
            "UPDATE orders SET is_ghost = 1 WHERE id = 'delivery-order-2'",
            [],
        )
        .unwrap();
        assert!(period_counts().is_empty());
        assert_eq!(shift_count(&open), 0);

        conn.execute(
            "UPDATE orders SET is_ghost = 0, status = 'cancelled' WHERE id = 'delivery-order-2'",
            [],
        )
        .unwrap();
        assert!(period_counts().is_empty());
        assert_eq!(shift_count(&open), 0);
    }

    #[test]
    fn test_generate_z_report_for_date_enriches_driver_and_cashier_metrics() {
        let db = test_db();
        seed_cashier_driver_zreport_day(&db);

        let payload = serde_json::json!({
            "branchId": "branch-1",
            "date": "2026-03-06",
        });
        let result = generate_z_report_for_date(&db, &payload).expect("driver/cashier z-report");

        assert_eq!(result["success"], true);
        let report_json = result["report"]["reportJson"]
            .as_object()
            .expect("reportJson object");
        let staff_reports = report_json["staffReports"].as_array().unwrap();
        assert_eq!(staff_reports.len(), 2);

        let cashier = staff_reports
            .iter()
            .find(|row| row["role"] == "cashier")
            .expect("cashier row");
        let driver = staff_reports
            .iter()
            .find(|row| row["role"] == "driver")
            .expect("driver row");

        assert_eq!(cashier["orders"]["count"], 2);
        assert_eq!(cashier["orders"]["cashAmount"], 12.0);
        assert_eq!(cashier["orders"]["cardAmount"], 18.0);
        assert_eq!(cashier["orders"]["totalAmount"], 30.0);

        assert_eq!(driver["driver"]["deliveries"], 2);
        assert_eq!(driver["driver"]["earnings"], 6.5);
        assert_eq!(driver["driver"]["tips"], 1.5);
        assert_eq!(driver["driver"]["cashCollected"], 32.5);
        assert_eq!(driver["driver"]["cardAmount"], 0.0);
        assert_eq!(driver["driver"]["cashToReturn"], 52.5);
        assert_eq!(driver["returnedToDrawerAmount"], 52.5);

        assert_eq!(
            report_json["sales"]["byType"]["delivery"]["cash"]["count"],
            2
        );
        assert_eq!(
            report_json["sales"]["byType"]["delivery"]["cash"]["total"],
            32.5
        );
        assert_eq!(report_json["driverEarnings"]["totalDeliveries"], 2);
        assert_eq!(report_json["driverEarnings"]["totalEarnings"], 6.5);
        assert_eq!(report_json["driverEarnings"]["totalTips"], 1.5);
        assert_eq!(report_json["tips"]["total"], 1.5);
        assert_eq!(report_json["driverEarnings"]["cashCollectedTotal"], 32.5);
        assert_eq!(report_json["driverEarnings"]["cashToReturnTotal"], 52.5);
        assert_eq!(
            report_json["cashDrawer"]["driverCashBreakdown"][0]["cashCollected"],
            32.5
        );
        assert_eq!(
            report_json["cashDrawer"]["driverCashBreakdown"][0]["cashToReturn"],
            52.5
        );
        assert_eq!(
            result["report"]["openingCash"], 100.0,
            "driver starting cash is a driver wallet, not physical till opening"
        );
        assert_eq!(
            result["report"]["expectedCash"], 144.5,
            "persisted expected cash must match the physical drawer"
        );
        assert_eq!(
            result["report"]["closingCash"], 144.5,
            "driver checkout cash must not be added to the counted till"
        );
        assert_eq!(result["report"]["cashVariance"], 0.0);
    }

    #[test]
    fn money_in_drawer_uses_each_terminal_latest_count_instead_of_summing_handoffs() {
        let drawer_rows = vec![
            serde_json::json!({
                "terminalId": "terminal-1",
                "closing": 200.0,
                "expected": 198.0,
                "variance": 2.0
            }),
            serde_json::json!({
                "terminalId": "terminal-1",
                "closing": 250.0,
                "expected": 249.0,
                "variance": 1.0
            }),
            serde_json::json!({
                "terminalId": "terminal-2",
                "closing": 80.0,
                "expected": 80.0,
                "variance": 0.0
            }),
        ];

        assert_eq!(money_in_drawer_from_rows(&drawer_rows), 330.0);
    }

    #[test]
    fn test_generate_z_report_for_date_respects_period_start() {
        let db = test_db();
        seed_closed_shift(&db);
        seed_second_closed_shift(&db);

        // Set period start to AFTER shift 1 but BEFORE shift 2
        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(
                &conn,
                "system",
                "last_z_report_timestamp",
                "2026-02-16T13:00:00Z",
            )
            .expect("set period");
        }

        let payload = serde_json::json!({
            "branchId": "branch-1",
            "date": "2026-02-16",
        });
        let result = generate_z_report_for_date(&db, &payload).expect("period-filtered generate");

        let report = &result["report"];

        // Only shift 2 data should appear (check_in_time > period_start)
        // But orders created_at after period_start: ord-4 and ord-5 only
        // However, payment timestamps of shift-1 orders are "2026-02-16T18:00:00Z" which is > 13:00
        // This is expected because period start filters by created_at not by shift
        // In the actual scenario the period start would be set AFTER all shift-1 data
        // Since shift-1 orders have created_at = 18:00 > 13:00 they DO appear
        // The real filtering happens at the shift level: shift 2 check_in = 14:00 > 13:00 OK
        // But shift 1 check_in = 09:00 < 13:00 so shift 1 is excluded from shift count
        // Note: orders are queried by created_at > period_start (not by shift assignment)

        // Shift 1 check_in 09:00 < 13:00 → excluded
        // Shift 2 check_in 14:00 > 13:00 → included
        // staffReports should only have 1 entry (shift 2)
        let report_json_val = report["reportJson"].as_object().unwrap();
        let staff_reports = report_json_val
            .get("staffReports")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(
            staff_reports.len(),
            1,
            "only shift 2 should be in staff reports"
        );
        assert_eq!(
            staff_reports[0]["staffName"], "Jane",
            "shift 2 staff is Jane"
        );
    }

    #[test]
    fn test_generate_single_shift_z_report_includes_driver_breakdown_starting_amount() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();

        // W4e Step 0: dual-populate (100/170/170/0 → 10000/17000/17000/0).
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                opening_cash_amount, opening_cash_amount_cents,
                closing_cash_amount, closing_cash_amount_cents,
                expected_cash_amount, expected_cash_amount_cents,
                cash_variance, cash_variance_cents,
                check_in_time, check_out_time, status, calculation_version,
                sync_status, created_at, updated_at
             ) VALUES (
                'cashier-zr', 'cashier-1', 'Cashier One', 'branch-1', 'term-1', 'cashier',
                100.0, 10000, 170.0, 17000, 170.0, 17000, 0.0, 0,
                '2026-03-05T09:00:00Z', '2026-03-05T17:00:00Z', 'closed', 2,
                'pending', '2026-03-05T17:00:00Z', '2026-03-05T17:00:00Z'
             )",
            [],
        )
        .unwrap();
        // W4e Step 0: dual-populate every monetary column.
        conn.execute(
            "INSERT INTO cash_drawer_sessions (
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents,
                closing_amount, closing_amount_cents,
                expected_amount, expected_amount_cents,
                variance_amount, variance_amount_cents,
                total_cash_sales, total_cash_sales_cents,
                total_card_sales, total_card_sales_cents,
                total_refunds, total_refunds_cents,
                total_expenses, total_expenses_cents,
                cash_drops, cash_drops_cents,
                driver_cash_given, driver_cash_given_cents,
                driver_cash_returned, driver_cash_returned_cents,
                total_staff_payments, total_staff_payments_cents,
                reconciled, opened_at, created_at, updated_at
             ) VALUES (
                'drawer-zr', 'cashier-zr', 'cashier-1', 'branch-1', 'term-1',
                100.0, 10000, 170.0, 17000, 170.0, 17000, 0.0, 0,
                0.0, 0, 0.0, 0, 0.0, 0, 0.0, 0,
                0.0, 0, 20.0, 2000, 70.0, 7000, 0.0, 0,
                1, '2026-03-05T09:00:00Z', '2026-03-05T17:00:00Z', '2026-03-05T17:00:00Z'
             )",
            [],
        )
        .unwrap();

        // W4e Step 0: dual-populate (20/70/70/0 → 2000/7000/7000/0).
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                opening_cash_amount, opening_cash_amount_cents,
                closing_cash_amount, closing_cash_amount_cents,
                expected_cash_amount, expected_cash_amount_cents,
                cash_variance, cash_variance_cents,
                check_in_time, check_out_time, status, calculation_version,
                sync_status, created_at, updated_at
             ) VALUES (
                'driver-zr', 'driver-1', 'Driver One', 'branch-1', 'term-1', 'driver',
                20.0, 2000, 70.0, 7000, 70.0, 7000, 0.0, 0,
                '2026-03-05T10:00:00Z', '2026-03-05T16:00:00Z', 'closed', 2,
                'pending', '2026-03-05T16:00:00Z', '2026-03-05T16:00:00Z'
             )",
            [],
        )
        .unwrap();

        for (order_id, order_type, total_amount) in [
            ("delivery-order", "delivery", 50.0),
            ("pickup-order", "pickup", 40.0),
        ] {
            // W4e Step 0: dual-populate via Cents::round_half_even.
            let total_amount_cents = Cents::round_half_even(total_amount).as_i64();
            conn.execute(
                "INSERT INTO orders (
                    id, order_number, items, total_amount, total_amount_cents, status, order_type,
                    payment_status, staff_shift_id, sync_status, created_at, updated_at
                 ) VALUES (?1, ?1, '[]', ?2, ?3, 'completed', ?4,
                    'paid', 'driver-zr', 'pending', '2026-03-05T12:00:00Z', '2026-03-05T12:00:00Z')",
                params![order_id, total_amount, total_amount_cents, order_type],
            )
            .unwrap();

            conn.execute(
                "INSERT INTO order_payments (
                    id, order_id, method, amount, amount_cents, status, staff_shift_id, currency, created_at, updated_at
                 ) VALUES (?1, ?2, 'cash', ?3, ?4, 'completed', 'driver-zr', 'EUR', '2026-03-05T12:00:00Z', '2026-03-05T12:00:00Z')",
                params![format!("pay-{order_id}"), order_id, total_amount, total_amount_cents],
            )
            .unwrap();

            if order_type == "delivery" {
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
                        ?1, 'driver-1', 'driver-zr', ?2, 'branch-1',
                        0.0, 0, 0.0, 0, ?3, ?4, 'cash',
                        ?3, ?4, 0.0, 0, ?3, ?4,
                        0, '2026-03-05T12:00:00Z', '2026-03-05T12:00:00Z'
                     )",
                    params![
                        format!("earning-{order_id}"),
                        order_id,
                        total_amount,
                        total_amount_cents
                    ],
                )
                .unwrap();
            }
        }
        drop(conn);

        let result = generate_z_report(&db, &serde_json::json!({ "shiftId": "cashier-zr" }))
            .expect("single-shift z-report");

        let breakdown = result["report"]["reportJson"]["cashDrawer"]["driverCashBreakdown"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert_eq!(breakdown.len(), 1);
        assert_eq!(breakdown[0]["driverName"], "Driver One");
        assert_eq!(breakdown[0]["startingAmount"], 20.0);
        assert_eq!(breakdown[0]["cashCollected"], 50.0);
        assert_eq!(breakdown[0]["cashToReturn"], 70.0);
    }

    #[test]
    fn test_generate_driver_shift_z_report_includes_starting_amount_without_cash_drawer() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();

        // W4e Step 0: dual-populate (20/65/65/0 → 2000/6500/6500/0).
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                opening_cash_amount, opening_cash_amount_cents,
                closing_cash_amount, closing_cash_amount_cents,
                expected_cash_amount, expected_cash_amount_cents,
                cash_variance, cash_variance_cents,
                check_in_time, check_out_time, status, calculation_version,
                sync_status, created_at, updated_at
             ) VALUES (
                'driver-zr-single', 'driver-9', 'Driver Nine', 'branch-9', 'term-9', 'driver',
                20.0, 2000, 65.0, 6500, 65.0, 6500, 0.0, 0,
                '2026-03-05T10:00:00Z', '2026-03-05T16:00:00Z', 'closed', 2,
                'pending', '2026-03-05T16:00:00Z', '2026-03-05T16:00:00Z'
             )",
            [],
        )
        .unwrap();
        // W4e Step 0: dual-populate (45.0 → 4500).
        conn.execute(
            "INSERT INTO orders (
                id, order_number, items, total_amount, total_amount_cents, status, order_type,
                payment_status, staff_shift_id, staff_id, driver_id,
                sync_status, created_at, updated_at
             ) VALUES (
                'delivery-zr-single', 'ORD-DRIVER-1', '[]', 45.0, 4500, 'completed', 'delivery',
                'paid', 'driver-zr-single', 'driver-9', 'driver-9',
                'pending', '2026-03-05T12:00:00Z', '2026-03-05T12:00:00Z'
             )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, status, staff_shift_id, currency, created_at, updated_at
             ) VALUES (
                'pay-driver-zr-single', 'delivery-zr-single', 'cash', 45.0, 4500, 'completed',
                'driver-zr-single', 'EUR', '2026-03-05T12:00:00Z', '2026-03-05T12:00:00Z'
             )",
            [],
        )
        .unwrap();
        drop(conn);

        let result = generate_z_report(&db, &serde_json::json!({ "shiftId": "driver-zr-single" }))
            .expect("driver single-shift z-report");

        let breakdown = result["report"]["reportJson"]["cashDrawer"]["driverCashBreakdown"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert_eq!(breakdown.len(), 1);
        assert_eq!(breakdown[0]["driverName"], "Driver Nine");
        assert_eq!(breakdown[0]["startingAmount"], 20.0);
        assert_eq!(breakdown[0]["cashCollected"], 45.0);
        assert_eq!(breakdown[0]["cashToReturn"], 65.0);
    }

    // ---------------------------------------------------------------
    // Gap 8: Data clearing (local day rollover)
    // ---------------------------------------------------------------

    #[test]
    fn test_apply_local_day_rollover_advances_day_close_marker() {
        // The founder's law: the day closes at the Z — and "at the Z" means
        // this transaction, the atomic rollover. Retention (orders view +
        // prune via `business_day::retention_cutoff_utc`) anchors to the
        // marker this writes.
        let db = test_db();
        seed_closed_shift(&db);
        {
            let conn = db.conn.lock().unwrap();
            assert!(crate::business_day::stored_period_start(&conn).is_none());
        }

        apply_local_day_rollover(&db, "2026-02-16", "2026-02-16T23:59:59Z")
            .expect("rollover should succeed");

        let conn = db.conn.lock().unwrap();
        assert_eq!(
            crate::business_day::stored_period_start(&conn).as_deref(),
            Some("2026-02-16T23:59:59Z"),
            "the rollover transaction is the one and only day-close marker writer"
        );
    }

    #[test]
    fn test_preview_generate_and_discard_leaves_day_close_marker_untouched() {
        // `report_generate_z_report` previews a single shift by generating a
        // real Z row and discarding it. That round trip must leave retention
        // completely untouched — a preview that advanced the marker would
        // hide (and later prune) orders no Z has settled.
        let db = test_db();
        let shift_id = seed_closed_shift(&db);

        let result = generate_z_report(&db, &serde_json::json!({ "shiftId": shift_id }))
            .expect("generate should succeed");
        let z_report_id = result["report"]["id"].as_str().unwrap().to_string();
        discard_generated_z_report_by_id(&db, &z_report_id).expect("discard should succeed");

        let conn = db.conn.lock().unwrap();
        assert!(
            crate::business_day::stored_period_start(&conn).is_none(),
            "a generate-and-discard preview must never advance the day-close marker"
        );
        let rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM z_reports WHERE id = ?1",
                params![z_report_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0, "the previewed Z row must be gone after discard");
    }

    #[test]
    fn test_apply_local_day_rollover_clears_operational_data() {
        let db = test_db();
        seed_closed_shift(&db);

        // Verify data exists before cleanup
        {
            let conn = db.conn.lock().unwrap();
            let orders: i64 = conn
                .query_row("SELECT COUNT(*) FROM orders", [], |row| row.get(0))
                .unwrap();
            assert_eq!(orders, 3, "should have 3 orders before cleanup");
            let payments: i64 = conn
                .query_row("SELECT COUNT(*) FROM order_payments", [], |row| row.get(0))
                .unwrap();
            assert_eq!(payments, 3, "should have 3 payments before cleanup");
        }

        let result = apply_local_day_rollover(&db, "2026-02-16", "2026-02-16T23:59:59Z")
            .expect("cleanup should succeed");

        // Verify counts returned
        assert_eq!(result["orders"], 3, "should clear 3 orders");
        assert_eq!(result["order_payments"], 3, "should clear 3 payments");
        assert_eq!(
            result["payment_adjustments"], 1,
            "should clear 1 adjustment"
        );
        assert_eq!(result["shift_expenses"], 1, "should clear 1 expense");
        assert_eq!(result["staff_shifts"], 1, "should clear 1 shift");
        assert_eq!(result["cash_drawer_sessions"], 1, "should clear 1 drawer");

        // Verify tables are empty after cleanup
        let conn = db.conn.lock().unwrap();
        let orders: i64 = conn
            .query_row("SELECT COUNT(*) FROM orders", [], |row| row.get(0))
            .unwrap();
        assert_eq!(orders, 0, "orders should be empty after cleanup");
        let shifts: i64 = conn
            .query_row("SELECT COUNT(*) FROM staff_shifts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(shifts, 0, "staff_shifts should be empty after cleanup");
    }

    #[test]
    fn test_apply_local_day_rollover_preserves_z_reports() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);

        // Generate a Z-report first
        generate_z_report(&db, &serde_json::json!({ "shiftId": shift_id })).unwrap();

        // Verify z_report exists
        {
            let conn = db.conn.lock().unwrap();
            let count: i64 = conn
                .query_row("SELECT COUNT(*) FROM z_reports", [], |row| row.get(0))
                .unwrap();
            assert_eq!(count, 1);
        }

        // Cleanup
        apply_local_day_rollover(&db, "2026-02-16", "2026-02-16T23:59:59Z").expect("cleanup");

        // z_reports should still be there
        let conn = db.conn.lock().unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM z_reports", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1, "z_reports must be preserved after cleanup");

        // local_settings should still be there
        let settings: i64 = conn
            .query_row("SELECT COUNT(*) FROM local_settings", [], |row| row.get(0))
            .unwrap();
        // We didn't explicitly seed local_settings, but schema creates the table
        assert!(settings >= 0, "local_settings table should exist");
    }

    #[test]
    fn test_apply_local_day_rollover_preserves_rows_after_cutoff() {
        let db = test_db();
        seed_closed_shift(&db);
        seed_late_day_order(&db, "2026-02-16T19:00:00Z");
        seed_next_day_active_shift(&db, "2026-02-17T08:00:00Z");

        let result = apply_local_day_rollover(&db, "2026-02-16", "2026-02-16T18:00:00Z")
            .expect("cleanup should succeed");

        assert_eq!(
            result["orders"], 3,
            "only pre-cutoff orders should be cleared"
        );
        assert_eq!(
            result["order_payments"], 3,
            "only pre-cutoff payments should be cleared"
        );
        assert_eq!(
            result["staff_shifts"], 1,
            "only the closed business-day shift should be cleared"
        );

        let conn = db.conn.lock().unwrap();
        let remaining_orders: i64 = conn
            .query_row("SELECT COUNT(*) FROM orders", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remaining_orders, 1, "post-cutoff order must remain locally");

        let remaining_order_id: String = conn
            .query_row("SELECT id FROM orders LIMIT 1", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remaining_order_id, "ord-late");

        let remaining_active_shifts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM staff_shifts WHERE status = 'active'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            remaining_active_shifts, 1,
            "next-day active shift must remain"
        );
    }

    /// An open dine-in tab: unpaid (payment_status 'pending'), linked to a
    /// table, created inside the business day being closed. The closeout gate
    /// (payment_integrity) deliberately exempts this shape so a tavern can
    /// close the day with a tab still running.
    fn seed_open_table_tab_order(db: &DbState, created_at: &str) {
        seed_table_tab_order_with(db, created_at, "active", None);
    }

    /// Variant seeder for the open-tab protection tests: `status` controls
    /// whether the tab is live ('active') or dead ('cancelled'), and
    /// `staff_shift_id` attaches it to a shift for the per-shift aggregates.
    fn seed_table_tab_order_with(
        db: &DbState,
        created_at: &str,
        status: &str,
        staff_shift_id: Option<&str>,
    ) {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO orders (
                id, order_number, items, total_amount, total_amount_cents, status, order_type,
                payment_status, table_number, staff_shift_id,
                discount_amount, discount_amount_cents,
                tip_amount, tip_amount_cents,
                sync_status, created_at, updated_at
             ) VALUES (
                'ord-open-tab', '#tab', '[]', 55.0, 5500, ?2, 'dine-in',
                'pending', '7', ?3, 0.0, 0, 0.0, 0, 'pending', ?1, ?1
             )",
            params![created_at, status, staff_shift_id],
        )
        .expect("insert table tab order");
    }

    // Gap review 2026-07-10 P0-03: the rollover's order selector filtered only on
    // the financial timestamp — for an unpaid order that falls back to created_at —
    // so an open tab from 19:00 was hard-deleted by the 23:59 rollover and its
    // (uncollected) total was counted as revenue by the Z aggregate.
    #[test]
    fn test_apply_local_day_rollover_preserves_open_unpaid_table_tab() {
        let db = test_db();
        seed_closed_shift(&db);
        seed_open_table_tab_order(&db, "2026-02-16T19:00:00Z");

        let result = apply_local_day_rollover(&db, "2026-02-16", "2026-02-16T23:59:59Z")
            .expect("cleanup should succeed");

        assert_eq!(
            result["orders"], 3,
            "only the settled orders are cleared; the open tab is not part of the closed day"
        );

        let conn = db.conn.lock().unwrap();
        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM orders", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remaining, 1, "the open tab must survive the rollover");
        let remaining_id: String = conn
            .query_row("SELECT id FROM orders LIMIT 1", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remaining_id, "ord-open-tab");
    }

    #[test]
    fn test_generate_z_report_for_date_excludes_open_unpaid_table_tab_from_sales() {
        let db = test_db();
        seed_closed_shift(&db);
        // Attach the tab to the closed shift so the per-staff section is
        // exercised too (review round 2: staff rows must agree with gross).
        seed_table_tab_order_with(&db, "2026-02-16T12:00:00Z", "active", Some("shift-zr-1"));

        let payload = serde_json::json!({
            "branchId": "branch-1",
            "date": "2026-02-16",
        });
        let result = generate_z_report_for_date(&db, &payload).expect("generate");
        let report = &result["report"];

        // seed_closed_shift's settled orders: 25 + 35 + 40 = 100. The 55.00 open
        // tab was never collected, so it must appear in neither count nor gross.
        assert_eq!(
            report["totalOrders"], 3,
            "open unpaid tab must not count as an order of the closed day"
        );
        assert_eq!(
            report["grossSales"], 100.0,
            "uncollected tab money must not be reported as revenue"
        );

        // The per-staff section must reconcile with the headline gross.
        let staff_reports = report["reportJson"]["staffReports"]
            .as_array()
            .expect("staffReports array");
        assert_eq!(
            staff_reports[0]["orders"]["totalAmount"], 100.0,
            "staff order totals must exclude the uncollected tab"
        );
        assert_eq!(staff_reports[0]["orders"]["count"], 3);
    }

    // Review round 2: the single-shift Z path aggregates orders by
    // staff_shift_id directly and was missed by the first fix pass.
    #[test]
    fn test_generate_z_report_excludes_open_unpaid_table_tab_from_shift_gross() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);
        seed_table_tab_order_with(&db, "2026-02-16T12:00:00Z", "active", Some("shift-zr-1"));

        let payload = serde_json::json!({ "shiftId": shift_id });
        let result = generate_z_report(&db, &payload).expect("generate");
        let report = &result["report"];

        assert_eq!(
            report["grossSales"], 100.0,
            "single-shift gross must exclude the uncollected tab"
        );
        assert_eq!(report["totalOrders"], 3);
    }

    // Review round 2: a CANCELLED unpaid table order is dead history, not a
    // live tab — it must remain deletable or it accumulates forever.
    #[test]
    fn test_apply_local_day_rollover_clears_cancelled_unpaid_table_order() {
        let db = test_db();
        seed_closed_shift(&db);
        seed_table_tab_order_with(&db, "2026-02-16T19:00:00Z", "cancelled", None);

        let result = apply_local_day_rollover(&db, "2026-02-16", "2026-02-16T23:59:59Z")
            .expect("cleanup should succeed");

        assert_eq!(
            result["orders"], 4,
            "the cancelled tab is not a live order and must be cleared with the day"
        );
        let conn = db.conn.lock().unwrap();
        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM orders", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remaining, 0, "no immortal cancelled tabs may survive");
    }

    // Review round 2: a fully-refunded order can recompute back to
    // payment_status 'pending', but its money WAS collected and returned —
    // gross must still include it (the refund line subtracts it) and the
    // rollover must still clear it.
    #[test]
    fn test_settled_order_with_pending_payment_status_is_still_reported_and_rolled_over() {
        let db = test_db();
        seed_closed_shift(&db);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO orders (
                    id, order_number, items, total_amount, total_amount_cents, status, order_type,
                    payment_status, table_number,
                    discount_amount, discount_amount_cents,
                    tip_amount, tip_amount_cents,
                    sync_status, created_at, updated_at
                 ) VALUES (
                    'ord-refunded-tab', '#rtab', '[]', 55.0, 5500, 'completed', 'dine-in',
                    'pending', '7', 0.0, 0, 0.0, 0, 'pending', ?1, ?1
                 )",
                params!["2026-02-16T12:00:00Z"],
            )
            .expect("insert refund-shaped order");
            conn.execute(
                "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status, staff_shift_id, currency, created_at, updated_at)
                 VALUES ('pay-rtab', 'ord-refunded-tab', 'card', 55.0, 5500, 'completed', 'shift-zr-1', 'EUR', ?1, ?1)",
                params!["2026-02-16T12:05:00Z"],
            )
            .expect("insert settled payment");
        }

        let payload = serde_json::json!({
            "branchId": "branch-1",
            "date": "2026-02-16",
        });
        let result = generate_z_report_for_date(&db, &payload).expect("generate");
        let report = &result["report"];
        assert_eq!(
            report["grossSales"], 155.0,
            "an order with settled payment activity is collected money and must stay in gross"
        );
        assert_eq!(report["totalOrders"], 4);

        let cleanup = apply_local_day_rollover(&db, "2026-02-16", "2026-02-16T23:59:59Z")
            .expect("cleanup should succeed");
        assert_eq!(
            cleanup["orders"], 4,
            "a settled order is closed-day history and must be cleared"
        );
    }

    #[test]
    fn test_local_day_rollover_preserves_unsynced_sync_queue() {
        let db = test_db();
        seed_closed_shift(&db);

        // Add a synced entry and a pending entry to sync_queue
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status, created_at)
                 VALUES ('order', 'ord-1', 'insert', '{}', 'key-synced', 'synced', '2026-02-16T10:00:00Z')",
                [],
            ).expect("insert synced entry");
            conn.execute(
                "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status, created_at)
                 VALUES ('order', 'ord-2', 'insert', '{}', 'key-pending', 'pending', '2026-02-16T10:00:00Z')",
                [],
            ).expect("insert pending entry");
        }

        let result =
            apply_local_day_rollover(&db, "2026-02-16", "2026-02-16T23:59:59Z").expect("cleanup");

        // Only synced entry should be deleted
        assert_eq!(
            result["sync_queue"], 1,
            "only synced entry should be cleared"
        );

        // Pending entry should remain
        let conn = db.conn.lock().unwrap();
        let pending: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_queue WHERE status = 'pending'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pending, 1, "pending sync_queue entry should be preserved");
    }

    fn seed_print_job(
        conn: &Connection,
        id: &str,
        status: &str,
        created_at: &str,
        reprint_of: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO print_jobs
             (id, entity_type, entity_id, status, created_at, updated_at, reprint_of_job_id)
             VALUES (?1, 'order_receipt', ?1, ?2, ?3, ?3, ?4)",
            params![id, status, created_at, reprint_of],
        )
        .expect("insert print job");
    }

    fn seed_print_attempt(conn: &Connection, attempt_id: &str, job_id: &str, state: &str) {
        conn.execute(
            "INSERT INTO print_job_attempts
             (id, print_job_id, attempt_number, transport, resolved_target, document_name,
              state, bytes_requested, bytes_written, started_at, last_seen_at)
             VALUES (?1, ?2,
                     (SELECT COALESCE(MAX(attempt_number), 0) + 1
                      FROM print_job_attempts WHERE print_job_id = ?2),
                     'raw_tcp', 'host:12:192.168.1.19:9100', 'receipt', ?3,
                     100, 0, '2026-02-16T20:00:00.000Z', '2026-02-16T20:00:00.000Z')",
            params![attempt_id, job_id, state],
        )
        .expect("insert print attempt");
    }

    fn print_job_ids(conn: &Connection) -> Vec<String> {
        let mut statement = conn
            .prepare("SELECT id FROM print_jobs ORDER BY id")
            .unwrap();
        let ids = statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        ids
    }

    fn print_attempt_ids(conn: &Connection) -> Vec<String> {
        let mut statement = conn
            .prepare("SELECT id FROM print_job_attempts ORDER BY id")
            .unwrap();
        let ids = statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        ids
    }

    fn orphaned_print_attempts(conn: &Connection) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM print_job_attempts a
             WHERE NOT EXISTS (SELECT 1 FROM print_jobs j WHERE j.id = a.print_job_id)",
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    /// Tomikro Parisi, 30/09/2026 (desktop 1.4.119): the closing Z deleted
    /// every print job created before the cutoff, including one whose raw_tcp
    /// attempt was still `submitting`. Foreign keys are off during the
    /// rollover, so that attempt survived with no job above it and blocked
    /// the printer until a manual repair. The day close now keeps every job
    /// that is printing or holds a printer, and deletes the rest of the
    /// closed day's jobs (finished or pending) always together with their
    /// attempts. Pending jobs go because the same rollover deletes the orders
    /// and shifts they would print: kept, they would fail later and could
    /// raise a false `printer.critical_failure`.
    #[test]
    fn test_local_day_rollover_clears_the_days_print_jobs_but_never_one_holding_a_printer() {
        let db = test_db();
        let before = "2026-02-16T20:00:00Z";
        {
            let conn = db.conn.lock().unwrap();
            // Stay: printing, or an attempt still holds the printer.
            seed_print_job(&conn, "pj-printing", "printing", before, None);
            seed_print_attempt(&conn, "pa-printing", "pj-printing", "submitting");
            seed_print_job(&conn, "pj-printing-no-attempt", "printing", before, None);
            seed_print_job(&conn, "pj-pending-blocked", "pending", before, None);
            seed_print_attempt(&conn, "pa-pending-blocked", "pj-pending-blocked", "unknown");
            seed_print_job(&conn, "pj-failed-unresolved", "failed", before, None);
            seed_print_attempt(
                &conn,
                "pa-failed-unknown",
                "pj-failed-unresolved",
                "unknown",
            );
            // Go: pending with nothing holding a printer, with their finished
            // attempts.
            seed_print_job(&conn, "pj-pending", "pending", before, None);
            seed_print_job(&conn, "pj-pending-retry", "pending", before, None);
            seed_print_attempt(
                &conn,
                "pa-pending-retry",
                "pj-pending-retry",
                "transport_error",
            );
            // Go: finished, with the attempts that must leave with them.
            seed_print_job(&conn, "pj-dispatched", "dispatched", before, None);
            seed_print_attempt(&conn, "pa-dispatched", "pj-dispatched", "sent");
            seed_print_job(&conn, "pj-failed", "failed", before, None);
            seed_print_attempt(&conn, "pa-failed-1", "pj-failed", "transport_error");
            seed_print_attempt(&conn, "pa-failed-2", "pj-failed", "transport_error");
            seed_print_job(&conn, "pj-cancelled", "cancelled", before, None);
            seed_print_attempt(&conn, "pa-cancelled", "pj-cancelled", "cancelled");
            // A reprint that stays keeps its source; one that goes does not.
            seed_print_job(&conn, "pj-source-kept", "printed", before, None);
            seed_print_job(
                &conn,
                "pj-reprint-printing",
                "printing",
                before,
                Some("pj-source-kept"),
            );
            seed_print_job(&conn, "pj-source-cleared", "printed", before, None);
            seed_print_job(
                &conn,
                "pj-reprint-cleared",
                "dispatched",
                before,
                Some("pj-source-cleared"),
            );
            seed_print_job(&conn, "pj-source-of-pending", "printed", before, None);
            seed_print_job(
                &conn,
                "pj-reprint-pending",
                "pending",
                before,
                Some("pj-source-of-pending"),
            );
            // After the cutoff: the next day's work.
            seed_print_job(
                &conn,
                "pj-next-day",
                "dispatched",
                "2026-02-17T08:00:00Z",
                None,
            );
            seed_print_attempt(&conn, "pa-next-day", "pj-next-day", "sent");
            seed_print_job(
                &conn,
                "pj-next-day-pending",
                "pending",
                "2026-02-17T08:00:00Z",
                None,
            );
        }

        let result = apply_local_day_rollover(&db, "2026-02-16", "2026-02-16T23:59:59Z")
            .expect("rollover should succeed");

        let conn = db.conn.lock().unwrap();
        assert_eq!(
            print_job_ids(&conn),
            vec![
                "pj-failed-unresolved",
                "pj-next-day",
                "pj-next-day-pending",
                "pj-pending-blocked",
                "pj-printing",
                "pj-printing-no-attempt",
                "pj-reprint-printing",
                "pj-source-kept",
            ],
            "only jobs that are printing, hold a printer, or are the source of a kept reprint outlive the day"
        );
        assert_eq!(
            print_attempt_ids(&conn),
            vec![
                "pa-failed-unknown",
                "pa-next-day",
                "pa-pending-blocked",
                "pa-printing"
            ],
            "the attempts of deleted jobs leave with them"
        );
        assert_eq!(
            orphaned_print_attempts(&conn),
            0,
            "no attempt without a job"
        );
        assert_eq!(result["print_jobs"], 9);
        assert_eq!(result["print_job_attempts"], 5);
        assert_eq!(result["print_jobs_kept_live"], 6);
        let foreign_keys: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        assert_eq!(foreign_keys, 1, "the rollover restores foreign keys");
    }

    /// A partial repair schema without `print_job_attempts`: nothing can hold
    /// a printer, so the closed day's pending and finished jobs go by status
    /// alone, as before 1.4.120, and a printing job stays.
    #[test]
    fn test_local_day_rollover_clears_print_jobs_by_status_without_the_attempt_table() {
        let db = test_db();
        let before = "2026-02-16T20:00:00Z";
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch("DROP TABLE print_job_attempts").unwrap();
            seed_print_job(&conn, "pj-pending", "pending", before, None);
            seed_print_job(&conn, "pj-printed", "printed", before, None);
            seed_print_job(&conn, "pj-failed", "failed", before, None);
            seed_print_job(&conn, "pj-printing", "printing", before, None);
            seed_print_job(
                &conn,
                "pj-next-day",
                "pending",
                "2026-02-17T08:00:00Z",
                None,
            );
        }

        let result = apply_local_day_rollover(&db, "2026-02-16", "2026-02-16T23:59:59Z")
            .expect("rollover should succeed without the attempt table");

        let conn = db.conn.lock().unwrap();
        assert_eq!(print_job_ids(&conn), vec!["pj-next-day", "pj-printing"]);
        assert_eq!(result["print_jobs"], 3);
        assert_eq!(result["print_job_attempts"], 0);
        assert_eq!(result["print_jobs_kept_live"], 1);
    }

    /// Databases that closed a day on 1.4.119 or earlier may already hold
    /// orphans. A finished one is deleted here. A blocking one is left to the
    /// dispatcher's lane sweep, which closes it under the printer lane lock
    /// (`print_dispatch::DispatchManager::sweep_orphaned_lanes`); the next
    /// day close then deletes it.
    #[test]
    fn test_local_day_rollover_clears_finished_legacy_orphans_and_leaves_blocking_ones() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
            seed_print_attempt(&conn, "pa-legacy-sent", "pj-long-gone", "sent");
            seed_print_attempt(&conn, "pa-legacy-cancelled", "pj-repaired", "cancelled");
            seed_print_attempt(&conn, "pa-legacy-submitting", "pj-tomikro", "submitting");
            conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        }

        let result = apply_local_day_rollover(&db, "2026-02-16", "2026-02-16T23:59:59Z")
            .expect("rollover should succeed");

        let conn = db.conn.lock().unwrap();
        assert_eq!(print_attempt_ids(&conn), vec!["pa-legacy-submitting"]);
        assert_eq!(result["print_job_attempts"], 2);
    }

    /// Every `recovery_action_log` row, as one JSON array per row.
    fn recovery_log_rows(conn: &Connection) -> Vec<String> {
        let mut statement = conn
            .prepare(
                "SELECT json_array(id, action_id, issue_code, recipe_id, recipe_version,
                                   entity_type, entity_id, success, message, payload_json,
                                   created_at)
                 FROM recovery_action_log
                 ORDER BY rowid",
            )
            .unwrap();
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        rows
    }

    /// The lane sweep closes a legacy orphan and audits the close. The next
    /// day close deletes the closed attempt (now a finished orphan), so the
    /// audit row is the only trail left: it must survive that day close
    /// unchanged, with the attempt's ids and previous state.
    #[test]
    fn test_orphan_close_audit_row_survives_the_next_day_close() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
            seed_print_attempt(&conn, "pa-tomikro", "pj-deleted-at-z", "submitting");
            conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();

            let manager =
                crate::print_dispatch::DispatchManager::hydrate_isolated_for_test(&conn).unwrap();
            // Real order of events: the sweep closes the orphan during the day,
            // BEFORE the next Z's cutoff. Dating the audit row before the cutoff
            // makes this test catch a day close that ever starts deleting audit
            // rows by date (a row dated after the cutoff would survive that).
            let swept_at = chrono::DateTime::parse_from_rfc3339("2026-02-16T21:00:00Z")
                .unwrap()
                .with_timezone(&Utc);
            let released = manager.sweep_orphaned_lanes(&conn, swept_at).unwrap();
            assert_eq!(released.len(), 1, "the sweep releases the orphan's printer");
        }
        let audit = {
            let conn = db.conn.lock().unwrap();
            let rows = recovery_log_rows(&conn);
            assert_eq!(rows.len(), 1, "one audit row for the one closed orphan");
            let before_cutoff: bool = conn
                .query_row(
                    "SELECT julianday(created_at) < julianday('2026-02-16T23:59:59Z')
                     FROM recovery_action_log",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(
                before_cutoff,
                "the audit row is dated before the next day close's cutoff"
            );
            let (action_id, entity_id, payload): (String, String, String) = conn
                .query_row(
                    "SELECT action_id, entity_id, payload_json FROM recovery_action_log",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            assert_eq!(action_id, "print_orphan_attempt_closed");
            assert_eq!(entity_id, "pa-tomikro");
            let payload: Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(payload["attemptId"], "pa-tomikro");
            assert_eq!(payload["printJobId"], "pj-deleted-at-z");
            assert_eq!(payload["previousState"], "submitting");
            assert_eq!(payload["transport"], "raw_tcp");
            assert_eq!(payload["target"], "host:12:192.168.1.19:9100");
            assert_eq!(payload["bytesWritten"], 0);
            assert_eq!(payload["previousLastError"], Value::Null);
            assert_eq!(payload["outcome"], "resolved");
            rows
        };

        apply_local_day_rollover(&db, "2026-02-16", "2026-02-16T23:59:59Z")
            .expect("rollover should succeed");

        let conn = db.conn.lock().unwrap();
        assert!(
            print_attempt_ids(&conn).is_empty(),
            "the day close deletes the closed orphan"
        );
        assert_eq!(
            recovery_log_rows(&conn),
            audit,
            "the audit row outlives the attempt it describes"
        );
    }

    #[test]
    fn test_active_staff_blockers_are_visible_when_branch_id_is_unresolved() {
        // Regression: the gate filtered `(branch_id = ?1 OR branch_id IS NULL)`
        // without the `?1 = ''` wildcard every sibling query uses. branch_id
        // falls back to storage::get_credential("branch_id").unwrap_or_default(),
        // so on a terminal with a missing keyring credential or a drifted branch
        // cache it is "" — and the gate then matched nothing and declared the day
        // clean, while the branch-blind step-9 sweep could still reach those rows.
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                opening_cash_amount, opening_cash_amount_cents,
                check_in_time, check_out_time, status, calculation_version,
                sync_status, created_at, updated_at
             ) VALUES (
                'shift-other-branch', 'staff-7', 'Still In', 'branch-1', 'term-1', 'cashier',
                0.0, 0,
                '2026-02-16T09:00:00Z', NULL, 'active', 2,
                'pending', '2026-02-16T09:00:00Z', '2026-02-16T09:00:00Z'
             )",
            [],
        )
        .expect("insert active shift");

        let unresolved = load_active_staff_closeout_blockers(&conn, "", None)
            .expect("blocker scan with an unresolved branch should succeed");
        assert_eq!(
            unresolved.len(),
            1,
            "an unresolved branch must mean ALL rows, not just NULL-branch rows"
        );

        // A resolved branch still scopes normally.
        let scoped = load_active_staff_closeout_blockers(&conn, "branch-1", None)
            .expect("blocker scan for the real branch should succeed");
        assert_eq!(scoped.len(), 1, "the shift's own branch still matches");

        let other = load_active_staff_closeout_blockers(&conn, "branch-2", None)
            .expect("blocker scan for a different branch should succeed");
        assert_eq!(other.len(), 0, "a different resolved branch must not match");
    }

    #[test]
    fn test_local_day_rollover_closes_shift_left_open_before_sweeping_it() {
        // Regression: the sweep matched on timestamp alone, so a shift still
        // status='active' was erased locally while the Supabase row kept
        // check_out_time NULL forever. pos-tauri never pulls staff_shifts back
        // from the server, so nothing could ever close it again — and the
        // staff_shifts_one_open_per_staff unique index then blocked that
        // person's check-ins on every other terminal.
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO staff_shifts (
                    id, staff_id, staff_name, branch_id, terminal_id, role_type,
                    opening_cash_amount, opening_cash_amount_cents,
                    check_in_time, check_out_time, status, calculation_version,
                    sync_status, created_at, updated_at
                 ) VALUES (
                    'shift-left-open', 'staff-9', 'Left Open', 'branch-1', 'term-1', 'cashier',
                    0.0, 0,
                    '2026-02-16T09:00:00Z', NULL, 'active', 2,
                    'pending', '2026-02-16T09:00:00Z', '2026-02-16T09:00:00Z'
                 )",
                [],
            )
            .expect("insert shift left open");
        }

        let result = apply_local_day_rollover(&db, "2026-02-16", "2026-02-16T23:59:59Z")
            .expect("rollover should succeed");

        assert_eq!(
            result["staff_shifts_closed_at_rollover"], 1,
            "the shift left open must be closed by the rollover, not silently dropped"
        );

        let conn = db.conn.lock().unwrap();

        // The local row is still swept — but only after its closure was queued.
        let remaining: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM staff_shifts WHERE id = 'shift-left-open'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0, "row is swept once it has been closed");

        // The closure has to reach the server, or the row there stays open forever.
        let (queued, payload): (i64, String) = conn
            .query_row(
                "SELECT COUNT(*), COALESCE(MAX(data), '')
                   FROM parity_sync_queue
                  WHERE table_name = 'staff_shifts' AND record_id = 'shift-left-open'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            queued, 1,
            "closure must be queued so the server learns the shift ended"
        );
        assert!(
            payload.contains("2026-02-16T23:59:59Z"),
            "queued closure should carry the rollover cutoff as the check-out time, got: {payload}"
        );
    }

    #[test]
    fn test_local_day_rollover_preserves_parent_shift_for_unsynced_staff_payment() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);

        {
            let conn = db.conn.lock().unwrap();
            ensure_staff_payments_table(&conn);
            conn.execute(
                "INSERT INTO staff_payments (
                    id, cashier_shift_id, paid_to_staff_id, amount, payment_type, notes, created_at
                 ) VALUES (
                    'payment-orphan-risk', ?1, 'staff-2', 15.0, 'wage', 'late wage', '2026-02-16T18:30:38Z'
                 )",
                params![shift_id.clone()],
            )
            .expect("insert staff payment");
            conn.execute(
                "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key, status, created_at)
                 VALUES (
                    'staff_payment',
                    'payment-orphan-risk',
                    'insert',
                    ?1,
                    'staff-payment-pending',
                    'pending',
                    '2026-02-16T18:30:38Z'
                 )",
                params![serde_json::json!({
                    "id": "payment-orphan-risk",
                    "cashierShiftId": shift_id.clone(),
                    "paidByCashierShiftId": shift_id.clone(),
                    "paidToStaffId": "staff-2",
                    "amount": 15.0,
                    "paymentType": "wage",
                    "createdAt": "2026-02-16T18:30:38Z",
                    "updatedAt": "2026-02-16T18:30:38Z"
                })
                .to_string()],
            )
            .expect("insert pending staff payment sync row");
        }

        let result = apply_local_day_rollover(&db, "2026-02-16", "2026-02-16T23:59:59Z")
            .expect("cleanup should succeed");

        assert_eq!(
            result["staff_payments"], 0,
            "unsynced staff payment should remain locally"
        );
        assert_eq!(
            result["staff_shifts"], 0,
            "parent cashier shift should remain locally while payment is unsynced"
        );
        assert_eq!(
            result["cash_drawer_sessions"], 0,
            "cash drawer should remain locally while parent shift is protected"
        );

        let conn = db.conn.lock().unwrap();
        let remaining_payment: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM staff_payments WHERE id = 'payment-orphan-risk'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining_payment, 1, "staff payment should remain");

        let remaining_shift: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM staff_shifts WHERE id = ?1",
                params![shift_id.clone()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining_shift, 1, "parent shift should remain");

        let remaining_drawer: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM cash_drawer_sessions WHERE staff_shift_id = ?1",
                params![shift_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining_drawer, 1, "parent drawer should remain");
    }

    // ---------------------------------------------------------------
    // Submit Z-report (full flow)
    // ---------------------------------------------------------------

    #[test]
    fn test_submit_z_report_stores_timestamp_and_cleans() {
        let db = test_db();
        seed_closed_shift(&db);
        seed_second_closed_shift(&db);

        let payload = serde_json::json!({
            "branchId": "branch-1",
            "date": "2026-02-16",
        });
        let result = submit_z_report(&db, &payload).expect("submit should succeed");

        assert_eq!(result["success"], true);
        assert_eq!(result["localDayClosed"], true);
        assert_eq!(result["syncQueued"], true);
        assert_eq!(result["syncState"], "pending");
        assert!(result["cleanup"].is_object(), "should have cleanup counts");
        assert!(
            result["lastZReportTimestamp"].as_str().is_some(),
            "should have timestamp"
        );

        // Verify last_z_report_timestamp was stored
        let conn = db.conn.lock().unwrap();
        let stored = db::get_setting(&conn, "system", "last_z_report_timestamp");
        assert!(stored.is_some(), "timestamp should be stored in settings");
        let orders_since = db::get_setting(&conn, "sync", "orders_since");
        assert_eq!(
            orders_since, stored,
            "orders_since cursor should advance with z-report submit"
        );
        assert!(
            db::get_setting(&conn, "system", PENDING_Z_REPORT_CONTEXT_KEY).is_none(),
            "pending z-report context should be cleared after local close"
        );

        // Verify operational data was cleared
        let orders: i64 = conn
            .query_row("SELECT COUNT(*) FROM orders", [], |row| row.get(0))
            .unwrap();
        assert_eq!(orders, 0, "orders should be cleared after submit");

        // Verify z_reports persisted (the generated report + sync entry)
        let z_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM z_reports", [], |row| row.get(0))
            .unwrap();
        assert_eq!(z_count, 1, "z_report should be persisted");

        // Wave 5 Session 6: z-report sync queue entries live on parity now.
        let queued_z_reports: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE table_name = 'z_reports' AND status = 'pending'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            queued_z_reports, 1,
            "z_report sync queue entry should be preserved for later admin sync"
        );
    }

    #[test]
    fn test_get_end_of_day_status_synthesizes_pending_context_from_closed_shifts() {
        let db = test_db();
        seed_closed_shift(&db);

        let status = get_end_of_day_status(
            &db,
            &serde_json::json!({
                "branchId": "branch-1",
            }),
        )
        .expect("status should load");

        assert_eq!(status["status"], "pending_local_submit");
        assert_eq!(status["pendingReportDate"], "2026-02-16");
        assert_eq!(status["cutoffAt"], "2026-02-16T18:00:00Z");
        assert_eq!(status["canOpenPendingZReport"], true);
    }

    /// A shift row for the day-lifecycle tests (founder rules 13/10/2026).
    fn insert_day_shift(
        conn: &Connection,
        id: &str,
        staff_name: &str,
        role_type: &str,
        check_in: &str,
        check_out: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                opening_cash_amount, opening_cash_amount_cents,
                closing_cash_amount, closing_cash_amount_cents,
                expected_cash_amount, expected_cash_amount_cents,
                cash_variance, cash_variance_cents,
                check_in_time, check_out_time, status, calculation_version,
                sync_status, created_at, updated_at
             ) VALUES (
                ?1, ?1, ?2, 'branch-1', 'term-1', ?3,
                100.0, 10000, ?5, ?6, ?5, ?6, 0.0, 0,
                ?4, ?7, CASE WHEN ?7 IS NULL THEN 'active' ELSE 'closed' END, 2,
                'pending', ?4, COALESCE(?7, ?4)
             )",
            params![
                id,
                staff_name,
                role_type,
                check_in,
                check_out.map(|_| 100.0_f64),
                check_out.map(|_| 10000_i64),
                check_out,
            ],
        )
        .expect("insert day shift");
    }

    fn status_at(db: &DbState, now: DateTime<Local>) -> Value {
        get_end_of_day_status_at(
            db,
            &serde_json::json!({ "branchId": "branch-1" }),
            now.with_timezone(&Utc),
        )
        .expect("status should load")
    }

    /// R1 + R2 (13/10/2026): the Z is offered the moment the last shift
    /// checks out, at any hour; 06:31 is no longer "before 07:00". R5: it is
    /// dated by the day start (opened 13/10 17:00, closed 14/10 06:30).
    #[test]
    fn test_get_end_of_day_status_pending_right_after_last_checkout_dated_by_day_start() {
        let db = test_db();
        let check_in = utc_rfc3339_from_local(2026, 10, 13, 17, 0, 0);
        let check_out = utc_rfc3339_from_local(2026, 10, 14, 6, 30, 0);
        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(
                &conn,
                "system",
                "last_z_report_timestamp",
                &utc_rfc3339_from_local(2026, 10, 13, 6, 0, 0),
            )
            .unwrap();
            insert_day_shift(
                &conn,
                "night-cashier",
                "Night",
                "cashier",
                &check_in,
                Some(&check_out),
            );
        }

        for (hour, minute) in [(6, 31), (6, 59), (7, 0), (12, 0), (23, 59)] {
            let status = status_at(&db, local_datetime(2026, 10, 14, hour, minute, 0));
            assert_eq!(
                status["status"], "pending_local_submit",
                "the Z is offered at {hour:02}:{minute:02}, not after a clock boundary"
            );
            assert_eq!(status["pendingReportDate"], "2026-10-13");
            assert_eq!(status["cutoffAt"], check_out);
            assert_eq!(status["dayStartAt"], check_in);
            assert_eq!(status["canOpenPendingZReport"], true);
        }
    }

    /// R5: the date is the day start's, even when the last Z ran on the
    /// previous evening's date (Z at 23:30 on 12/10, opening 13/10 17:00).
    #[test]
    fn test_pending_z_report_date_is_the_day_start_not_the_last_z_date() {
        let db = test_db();
        let check_in = utc_rfc3339_from_local(2026, 10, 13, 17, 0, 0);
        let check_out = utc_rfc3339_from_local(2026, 10, 14, 6, 30, 0);
        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(
                &conn,
                "system",
                "last_z_report_timestamp",
                &utc_rfc3339_from_local(2026, 10, 12, 23, 30, 0),
            )
            .unwrap();
            insert_day_shift(
                &conn,
                "evening",
                "Evening",
                "cashier",
                &check_in,
                Some(&check_out),
            );
        }

        let status = status_at(&db, local_datetime(2026, 10, 14, 6, 31, 0));
        assert_eq!(status["status"], "pending_local_submit");
        assert_eq!(status["pendingReportDate"], "2026-10-13");
    }

    /// R3: while any shift of any role is checked in, no Z is pending; the
    /// live window is still dated by its day start. The driver's checkout
    /// then offers the Z at once.
    #[test]
    fn test_get_end_of_day_status_not_pending_while_any_shift_is_active() {
        let db = test_db();
        let cashier_in = utc_rfc3339_from_local(2026, 10, 13, 17, 0, 0);
        let cashier_out = utc_rfc3339_from_local(2026, 10, 14, 6, 0, 0);
        let driver_in = utc_rfc3339_from_local(2026, 10, 13, 18, 0, 0);
        let driver_out = utc_rfc3339_from_local(2026, 10, 14, 6, 20, 0);
        {
            let conn = db.conn.lock().unwrap();
            insert_day_shift(
                &conn,
                "cashier",
                "Cashier",
                "cashier",
                &cashier_in,
                Some(&cashier_out),
            );
            insert_day_shift(&conn, "driver", "Driver", "driver", &driver_in, None);
        }

        let status = status_at(&db, local_datetime(2026, 10, 14, 6, 10, 0));
        assert_eq!(status["status"], "idle", "an active driver holds the Z");
        assert_eq!(status["activeReportDate"], "2026-10-13");
        // Item 7: the open day's start rides on the status for the Health
        // "open too long" warning.
        assert_eq!(status["dayStartAt"], cashier_in);
        assert_eq!(status["zIssued"], false);

        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE staff_shifts SET status = 'closed', check_out_time = ?1 WHERE id = 'driver'",
                params![driver_out],
            )
            .unwrap();
        }
        let status = status_at(&db, local_datetime(2026, 10, 14, 6, 21, 0));
        assert_eq!(status["status"], "pending_local_submit");
        assert_eq!(status["cutoffAt"], driver_out);
        assert_eq!(status["pendingReportDate"], "2026-10-13");
    }

    #[test]
    fn test_get_end_of_day_status_idle_exposes_active_business_window() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let check_in = utc_rfc3339_from_local(2026, 2, 16, 15, 0, 0);

        // W4e Step 0: dual-populate (200.0 → 20000).
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                opening_cash_amount, opening_cash_amount_cents,
                check_in_time, status, calculation_version,
                sync_status, created_at, updated_at
             ) VALUES (
                'shift-active-overnight', 'staff-1', 'John', 'branch-1', 'term-1', 'cashier',
                200.0, 20000, ?1, 'active', 2,
                'pending', ?1, ?1
             )",
            params![check_in],
        )
        .expect("insert active overnight shift");
        drop(conn);

        let status = get_end_of_day_status_at(
            &db,
            &serde_json::json!({
                "branchId": "branch-1",
            }),
            local_datetime(2026, 2, 17, 0, 30, 0).with_timezone(&Utc),
        )
        .expect("status should load");

        // Dated by the day start (the 15:00 check-in), not by the clock.
        assert_eq!(status["status"], "idle");
        assert_eq!(status["activeReportDate"], "2026-02-16");
        assert_eq!(status["activePeriodStartAt"], check_in);
    }

    /// R2/R3: a check-in after the stored cutoff reopened the day, so the
    /// stored pending Z is dropped; the next last checkout computes it again
    /// with the cutoff moved forward.
    #[test]
    fn test_check_in_after_cutoff_drops_stored_pending_z_and_next_checkout_recomputes() {
        let db = test_db();
        let first_in = utc_rfc3339_from_local(2026, 10, 13, 9, 0, 0);
        let first_out = utc_rfc3339_from_local(2026, 10, 13, 15, 0, 0);
        let second_in = utc_rfc3339_from_local(2026, 10, 13, 15, 10, 0);
        let second_out = utc_rfc3339_from_local(2026, 10, 13, 23, 0, 0);
        {
            let conn = db.conn.lock().unwrap();
            insert_day_shift(
                &conn,
                "morning",
                "Morning",
                "cashier",
                &first_in,
                Some(&first_out),
            );
            ensure_pending_z_report_context_for_branch(&conn, "branch-1", &first_out)
                .expect("last checkout offers the Z");
            let stored = load_stored_pending_z_report_context(&conn, "branch-1")
                .expect("pending context stored at the last checkout");
            assert_eq!(stored.cutoff_at, first_out);
            assert_eq!(stored.report_date, "2026-10-13");
            assert!(!stored.frozen);

            insert_day_shift(&conn, "evening", "Evening", "cashier", &second_in, None);
        }

        let status = status_at(&db, local_datetime(2026, 10, 13, 15, 11, 0));
        assert_eq!(
            status["status"], "idle",
            "the evening shift reopened the day"
        );
        {
            let conn = db.conn.lock().unwrap();
            assert!(
                db::get_setting(&conn, "system", PENDING_Z_REPORT_CONTEXT_KEY).is_none(),
                "the stale pending Z is dropped"
            );
            conn.execute(
                "UPDATE staff_shifts SET status = 'closed', check_out_time = ?1 WHERE id = 'evening'",
                params![second_out],
            )
            .unwrap();
            ensure_pending_z_report_context_for_branch(&conn, "branch-1", &second_out)
                .expect("the next last checkout offers the Z again");
            let stored = load_stored_pending_z_report_context(&conn, "branch-1")
                .expect("pending context stored again");
            assert_eq!(stored.cutoff_at, second_out, "the cutoff moved forward");
            assert_eq!(stored.day_start_at.as_deref(), Some(first_in.as_str()));
        }

        let status = status_at(&db, local_datetime(2026, 10, 13, 23, 1, 0));
        assert_eq!(status["status"], "pending_local_submit");
        assert_eq!(status["cutoffAt"], second_out);
        assert_eq!(status["pendingReportDate"], "2026-10-13");
    }

    /// A stored pending Z whose checkout is still the last one stays
    /// actionable; no clock suppresses it (R1).
    #[test]
    fn test_load_pending_z_report_context_is_never_suppressed_by_the_clock() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let check_in = utc_rfc3339_from_local(2026, 2, 16, 15, 0, 0);
        let check_out = utc_rfc3339_from_local(2026, 2, 16, 23, 15, 0);
        insert_day_shift(
            &conn,
            "overnight",
            "John",
            "cashier",
            &check_in,
            Some(&check_out),
        );
        db::set_setting(&conn, "system", "business_day_start_hour", "7").unwrap();
        persist_pending_z_report_context(
            &conn,
            &PendingZReportContext {
                branch_id: "branch-1".to_string(),
                report_date: "2026-02-16".to_string(),
                cutoff_at: check_out.clone(),
                period_start_at: check_in.clone(),
                day_start_at: None,
                frozen: false,
            },
        )
        .expect("persist pending context");

        let loaded = load_pending_z_report_context(&conn, "branch-1")
            .expect("the pending Z stays actionable");
        assert_eq!(loaded.cutoff_at, check_out);
        assert_eq!(loaded.report_date, "2026-02-16");
        assert_eq!(loaded.day_start_at.as_deref(), Some(check_in.as_str()));
        assert!(db::get_setting(&conn, "system", PENDING_Z_REPORT_CONTEXT_KEY).is_some());
    }

    /// POS audit K5: the terminal moved to branch-2 while branch-1's issued Z
    /// was still pending. A branch-2 checkout keeps branch-1's frozen window
    /// in the single slot and still offers branch-2's Z.
    #[test]
    fn test_another_branch_checkout_never_overwrites_a_frozen_pending_z() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let issued = PendingZReportContext {
            branch_id: "branch-1".to_string(),
            report_date: "2026-10-20".to_string(),
            cutoff_at: utc_rfc3339_from_local(2026, 10, 20, 23, 0, 0),
            period_start_at: utc_rfc3339_from_local(2026, 10, 20, 9, 0, 0),
            day_start_at: Some(utc_rfc3339_from_local(2026, 10, 20, 9, 0, 0)),
            frozen: true,
        };
        persist_pending_z_report_context(&conn, &issued).expect("persist issued Z window");
        let stored_raw = db::get_setting(&conn, "system", PENDING_Z_REPORT_CONTEXT_KEY)
            .expect("issued Z window stored");

        let check_in = utc_rfc3339_from_local(2026, 10, 21, 9, 0, 0);
        let check_out = utc_rfc3339_from_local(2026, 10, 21, 17, 0, 0);
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                opening_cash_amount, opening_cash_amount_cents,
                check_in_time, check_out_time, status, calculation_version,
                sync_status, created_at, updated_at
             ) VALUES (
                'b2-shift', 'b2-staff', 'Maria', 'branch-2', 'term-1', 'cashier',
                100.0, 10000, ?1, ?2, 'closed', 2, 'pending', ?1, ?2
             )",
            params![check_in, check_out],
        )
        .expect("insert branch-2 shift");

        let offered = ensure_pending_z_report_context_for_branch(&conn, "branch-2", &check_out)
            .expect("the checkout never fails on the guard");
        assert!(offered.is_none(), "branch-2's offer is not stored");
        assert_eq!(
            db::get_setting(&conn, "system", PENDING_Z_REPORT_CONTEXT_KEY).as_deref(),
            Some(stored_raw.as_str()),
            "branch-1's issued Z window is untouched"
        );

        // Branch-2's Z is still offered, computed on demand, and loading it
        // does not clear branch-1's slot either.
        let branch_2 = load_pending_z_report_context(&conn, "branch-2")
            .expect("branch-2's Z is still offered");
        assert_eq!(branch_2.branch_id, "branch-2");
        assert_eq!(branch_2.cutoff_at, check_out);
        assert!(!branch_2.frozen);
        assert_eq!(
            db::get_setting(&conn, "system", PENDING_Z_REPORT_CONTEXT_KEY).as_deref(),
            Some(stored_raw.as_str())
        );
        let branch_1 = load_pending_z_report_context(&conn, "branch-1")
            .expect("branch-1's issued Z is still pending");
        assert!(branch_1.frozen);
        assert_eq!(branch_1.cutoff_at, issued.cutoff_at);

        // An offer that was never issued is not protected: it is replaced.
        persist_pending_z_report_context(
            &conn,
            &PendingZReportContext {
                frozen: false,
                ..issued.clone()
            },
        )
        .unwrap();
        ensure_pending_z_report_context_for_branch(&conn, "branch-2", &check_out)
            .expect("branch-2 offer");
        let replaced = load_stored_pending_z_report_context(&conn, "branch-2")
            .expect("branch-2 took the unissued slot");
        assert_eq!(replaced.cutoff_at, check_out);
    }

    /// K5: an issued Z of another branch that a later Z already closed is
    /// stale and does not hold the slot.
    #[test]
    fn test_a_closed_other_branch_z_window_does_not_hold_the_slot() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let cutoff = utc_rfc3339_from_local(2026, 10, 20, 23, 0, 0);
        persist_pending_z_report_context(
            &conn,
            &PendingZReportContext {
                branch_id: "branch-1".to_string(),
                report_date: "2026-10-20".to_string(),
                cutoff_at: cutoff.clone(),
                period_start_at: utc_rfc3339_from_local(2026, 10, 20, 9, 0, 0),
                day_start_at: None,
                frozen: true,
            },
        )
        .unwrap();
        assert!(other_branch_issued_z_context(&conn, "branch-2").is_some());
        assert!(other_branch_issued_z_context(&conn, "branch-1").is_none());

        db::set_setting(
            &conn,
            "system",
            "last_z_report_timestamp",
            &utc_rfc3339_from_local(2026, 10, 21, 1, 0, 0),
        )
        .unwrap();
        assert!(other_branch_issued_z_context(&conn, "branch-2").is_none());
    }

    /// POS audit Π8: the store's zone dates the Z (its `report_date` label);
    /// the window instants stay exactly the same.
    #[test]
    fn test_store_zone_dates_the_z_without_moving_its_window() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        // Auckland (UTC+13): the shift opens 14/10 01:30 and closes 14/10 09:00.
        let check_in = "2026-10-13T12:30:00Z";
        let check_out = "2026-10-13T20:00:00Z";
        insert_day_shift(
            &conn,
            "zone-shift",
            "Ana",
            "cashier",
            check_in,
            Some(check_out),
        );

        let device = build_pending_z_report_context(&conn, "branch-1", check_out);
        db::set_setting(&conn, "terminal", "branch_id", "branch-1").unwrap();
        db::set_setting(&conn, "terminal", "hotel_timezone", "Pacific/Auckland").unwrap();
        db::set_setting(&conn, "terminal", "hotel_timezone_branch_id", "branch-1").unwrap();
        let store = build_pending_z_report_context(&conn, "branch-1", check_out);

        assert_eq!(store.report_date, "2026-10-14");
        assert_eq!(
            device.report_date,
            business_day::local_report_date_from_timestamp(check_in, None)
        );
        assert_eq!(store.period_start_at, device.period_start_at);
        assert_eq!(store.day_start_at, device.day_start_at);
        assert_eq!(store.day_start_at.as_deref(), Some(check_in));
        assert_eq!(store.cutoff_at, device.cutoff_at);

        // Another branch's retained zone is not this store's: device zone.
        db::set_setting(&conn, "terminal", "hotel_timezone_branch_id", "branch-9").unwrap();
        let other = build_pending_z_report_context(&conn, "branch-1", check_out);
        assert_eq!(other.report_date, device.report_date);
    }

    #[test]
    fn test_pos_day_report_date_falls_back_to_period_start_local_date() {
        let period_start = utc_rfc3339_from_local(2026, 4, 2, 0, 44, 47);
        let fallback_now = utc_rfc3339_from_local(2026, 4, 2, 1, 38, 24);

        assert_eq!(
            business_day::report_date_for_pos_day(None, &period_start, &fallback_now, None),
            "2026-04-02",
            "with no day start the report date follows the local date implied by periodStart"
        );
    }

    #[test]
    fn test_repair_retryable_z_report_business_dates_requeues_failed_rows() {
        let db = test_db();
        seed_closed_shift(&db);
        let expected_report_date = business_day::report_date_for_business_window(
            "2026-04-01T22:44:47.248Z",
            "2026-04-01T23:38:24.403Z",
            None,
        );

        let generated = generate_z_report_for_date(
            &db,
            &serde_json::json!({
                "branchId": "branch-1",
                "date": "2026-02-16",
            }),
        )
        .expect("generate should persist z-report");

        let z_report_id = generated["zReportId"]
            .as_str()
            .or_else(|| generated["report"]["id"].as_str())
            .expect("z_report_id should be present")
            .to_string();

        let conn = db.conn.lock().unwrap();
        let report_json_str: String = conn
            .query_row(
                "SELECT report_json FROM z_reports WHERE id = ?1",
                params![z_report_id.as_str()],
                |row| row.get(0),
            )
            .expect("load report_json");
        let mut report_json: Value =
            serde_json::from_str(&report_json_str).expect("report_json should parse");
        canonicalize_report_json_period(
            &mut report_json,
            "2026-04-01T22:44:47.248Z",
            "2026-04-01T23:38:24.403Z",
        );
        canonicalize_report_json_report_date(&mut report_json, "2026-03-31");
        // A report generated before 1.4.128 carries no POS day start; it is
        // dated by its period start.
        report_json
            .as_object_mut()
            .expect("report_json object")
            .remove(BUSINESS_DAY_START_REPORT_KEY);

        conn.execute(
            "UPDATE z_reports
             SET report_date = '2026-03-31',
                 report_json = ?2,
                 sync_state = 'failed',
                 sync_retry_count = 5,
                 sync_last_error = 'report_date must match the branch business date for periodStart (2026-04-02)'
             WHERE id = ?1",
            params![z_report_id.as_str(), report_json.to_string()],
        )
        .expect("poison z_report");

        let poisoned_payload = serde_json::json!({
            "terminal_id": "term-1",
            "branch_id": "branch-1",
            "report_date": "2026-03-31",
            "report_data": report_json,
        });
        // Wave 5 Session 6: generate_z_report now enqueues on parity, so
        // the failed-state poison targets parity columns (data, attempts,
        // error_message, last_attempt) instead of their legacy siblings.
        conn.execute(
            "UPDATE parity_sync_queue
             SET data = ?2,
                 status = 'failed',
                 attempts = 5,
                 error_message = 'report_date must match the branch business date for periodStart (2026-04-02)',
                 next_retry_at = '2026-04-02T00:00:00Z'
             WHERE table_name = 'z_reports'
               AND record_id = ?1",
            params![z_report_id.as_str(), poisoned_payload.to_string()],
        )
        .expect("poison z_report parity queue row");
        drop(conn);

        let repaired =
            repair_retryable_z_report_business_dates(&db).expect("repair should succeed");
        assert_eq!(repaired, 1);

        let conn = db.conn.lock().unwrap();
        let (report_date, sync_state, sync_retry_count, sync_last_error, repaired_report_json): (
            String,
            String,
            i64,
            Option<String>,
            String,
        ) = conn
            .query_row(
                "SELECT report_date, sync_state, sync_retry_count, sync_last_error, report_json
                 FROM z_reports
                 WHERE id = ?1",
                params![z_report_id.as_str()],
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
            .expect("load repaired z_report");
        // Wave 5 Session 6: repair target is parity, so the post-repair
        // state check reads parity columns (attempts, error_message, data).
        let (queue_status, queue_retry_count, queue_last_error, queue_payload): (
            String,
            i64,
            Option<String>,
            String,
        ) = conn
            .query_row(
                "SELECT status, attempts, error_message, data
                 FROM parity_sync_queue
                 WHERE table_name = 'z_reports'
                   AND record_id = ?1",
                params![z_report_id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("load repaired parity queue row");

        assert_eq!(report_date, expected_report_date);
        assert_eq!(sync_state, "pending");
        assert_eq!(sync_retry_count, 0);
        assert!(sync_last_error.is_none());

        assert_eq!(queue_status, "pending");
        assert_eq!(queue_retry_count, 0);
        assert!(queue_last_error.is_none());

        let repaired_report_json: Value =
            serde_json::from_str(&repaired_report_json).expect("repaired report_json should parse");
        assert_eq!(repaired_report_json["date"], expected_report_date);
        assert_eq!(repaired_report_json["reportDate"], expected_report_date);
        assert_eq!(repaired_report_json["report_date"], expected_report_date);
        assert_eq!(
            repaired_report_json["periodStart"],
            "2026-04-01T22:44:47.248Z"
        );
        assert_eq!(
            repaired_report_json["periodEnd"],
            "2026-04-01T23:38:24.403Z"
        );

        let repaired_queue_payload: Value =
            serde_json::from_str(&queue_payload).expect("repaired queue payload should parse");
        assert_eq!(repaired_queue_payload["report_date"], expected_report_date);
        assert_eq!(repaired_queue_payload["terminal_id"], "term-1");
        assert_eq!(repaired_queue_payload["branch_id"], "branch-1");
        assert_eq!(
            repaired_queue_payload["report_data"]["date"],
            expected_report_date
        );
        assert_eq!(
            repaired_queue_payload["report_data"]["periodStart"],
            "2026-04-01T22:44:47.248Z"
        );
        assert_eq!(
            repaired_queue_payload["report_data"]["periodEnd"],
            "2026-04-01T23:38:24.403Z"
        );
    }

    /// R1: the synced `business_day_start` / `business_day_start_hour`
    /// settings no longer hold or date the Z.
    #[test]
    fn test_get_end_of_day_status_ignores_configured_business_day_start() {
        let db = test_db();
        let check_in = utc_rfc3339_from_local(2026, 2, 16, 15, 0, 0);
        let check_out = utc_rfc3339_from_local(2026, 2, 16, 23, 15, 0);
        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(&conn, "system", "business_day_start", "06:00").unwrap();
            db::set_setting(&conn, "system", "business_day_start_hour", "9").unwrap();
            insert_day_shift(
                &conn,
                "configured",
                "John",
                "cashier",
                &check_in,
                Some(&check_out),
            );
        }

        for (hour, minute) in [(5, 59), (6, 30), (8, 59), (9, 0)] {
            let status = status_at(&db, local_datetime(2026, 2, 17, hour, minute, 0));
            assert_eq!(status["status"], "pending_local_submit");
            assert_eq!(status["pendingReportDate"], "2026-02-16");
        }
    }

    fn issued_window_db_for_phone_shifts() -> DbState {
        let db = test_db();
        seed_closed_shift(&db);
        let conn = db.conn.lock().unwrap();
        persist_pending_z_report_context(
            &conn,
            &PendingZReportContext {
                branch_id: "branch-1".to_string(),
                report_date: "2026-02-16".to_string(),
                cutoff_at: "2026-02-16T18:00:00Z".to_string(),
                period_start_at: "2026-02-16T06:00:00Z".to_string(),
                day_start_at: None,
                frozen: true,
            },
        )
        .expect("persist frozen context");
        drop(conn);
        db
    }

    fn closed_phone_shift(id: &str, check_out: &str) -> Value {
        serde_json::json!({
            "id": id,
            "staff_id": format!("staff-{id}"),
            "staff_name": "Maria",
            "role_type": "waiter",
            "terminal_id": "phone-1",
            "terminal_name": "Phone 1",
            "terminal_active": true,
            "check_in_time": "2026-02-16T09:00:00Z",
            "check_out_time": check_out,
            "status": "closed",
            "currency": "EUR",
            "opening_cash_amount": 0,
            "closing_cash_amount": 42.5,
            "expected_cash_amount": 42.5,
            "cash_variance": 0,
            "total_orders_count": 6,
            "total_sales_amount": 97.4,
            "total_cash_sales": 42.5,
            "total_card_sales": 54.9,
            "handover": "pending",
            "closed_by": "phone",
            "received_at": null,
            "receivable": true,
        })
    }

    /// Founder rule 13/10/2026: the stored and queued Z carries the phone
    /// shifts that closed inside its window (`phoneShifts`, its phone staff
    /// section), read from the server by the Z's readiness check. The till's
    /// own `staffReports` and every total stay exactly as without them; a
    /// skipped check (a server without readiness) leaves the key absent.
    #[test]
    fn test_prepared_z_carries_the_phone_shifts_of_its_window_and_nothing_else_changes() {
        let payload = serde_json::json!({ "branchId": "branch-1" });
        let closed = vec![
            closed_phone_shift("phone-before", "2026-02-16T05:00:00Z"),
            closed_phone_shift("phone-inside", "2026-02-16T12:00:00Z"),
            closed_phone_shift("phone-next-day", "2026-02-16T19:00:00Z"),
        ];

        let with_phones = issued_window_db_for_phone_shifts();
        let prepared =
            prepare_z_report_submission_with_phone_shifts(&with_phones, &payload, Some(&closed))
                .expect("prepare the Z with its phone shifts");
        let without_phones = issued_window_db_for_phone_shifts();
        let skipped =
            prepare_z_report_submission_with_phone_shifts(&without_phones, &payload, None)
                .expect("prepare the Z without the check");

        let stored = |db: &DbState, prepared: &PreparedZReportSubmission| -> (Value, Value) {
            let conn = db.conn.lock().unwrap();
            let id = prepared.z_report_id.clone().expect("a stored Z");
            let report_json: String = conn
                .query_row(
                    "SELECT report_json FROM z_reports WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .unwrap();
            let queued: String = conn
                .query_row(
                    "SELECT data FROM parity_sync_queue
                     WHERE table_name = 'z_reports' AND record_id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .unwrap();
            (
                serde_json::from_str(&report_json).unwrap(),
                serde_json::from_str::<Value>(&queued).unwrap()["report_data"].clone(),
            )
        };
        let (report, queued) = stored(&with_phones, &prepared);
        let phone_shifts = report[PHONE_SHIFTS_REPORT_KEY]
            .as_array()
            .expect("phoneShifts on the stored Z");
        assert_eq!(
            phone_shifts.len(),
            1,
            "only the shift that closed inside the window"
        );
        assert_eq!(phone_shifts[0]["staffShiftId"], "phone-inside");
        assert_eq!(phone_shifts[0]["staffName"], "Maria");
        assert_eq!(phone_shifts[0]["ordersCount"], 6);
        assert_eq!(phone_shifts[0]["salesTotal_cents"], 9740);
        assert_eq!(phone_shifts[0]["handover"], "pending");
        assert_eq!(
            queued[PHONE_SHIFTS_REPORT_KEY], report[PHONE_SHIFTS_REPORT_KEY],
            "the queued Z is the stored Z"
        );

        let (skipped_report, skipped_queued) = stored(&without_phones, &skipped);
        assert!(skipped_report.get(PHONE_SHIFTS_REPORT_KEY).is_none());
        assert!(skipped_queued.get(PHONE_SHIFTS_REPORT_KEY).is_none());
        for key in [
            "staffReports",
            "sales",
            "cashDrawer",
            "daySummary",
            "expenses",
            "drawers",
            "period",
        ] {
            assert_eq!(report[key], skipped_report[key], "{key} is the till's own");
        }
    }

    /// A Z issued at 18:00 (its window frozen there) reports exactly that
    /// window; the 19:00 order belongs to the next day.
    #[test]
    fn test_generate_z_report_for_date_honors_an_issued_frozen_window() {
        let db = test_db();
        seed_closed_shift(&db);
        seed_late_day_order(&db, "2026-02-16T19:00:00Z");

        {
            let conn = db.conn.lock().unwrap();
            // Keep the late receipt's branch consistent with its original
            // cashier shift, so custody remains valid even outside the cutoff.
            conn.execute(
                "UPDATE orders SET branch_id = 'branch-1' WHERE id = 'ord-late'",
                [],
            )
            .expect("scope late order to its cashier branch");
            persist_pending_z_report_context(
                &conn,
                &PendingZReportContext {
                    branch_id: "branch-1".to_string(),
                    report_date: "2026-02-16".to_string(),
                    cutoff_at: "2026-02-16T18:00:00Z".to_string(),
                    period_start_at: "1970-01-01T00:00:00Z".to_string(),
                    day_start_at: None,
                    frozen: true,
                },
            )
            .expect("persist frozen context");
        }

        let result = generate_z_report_for_date(
            &db,
            &serde_json::json!({
                "branchId": "branch-1",
                "date": "2026-02-17",
            }),
        )
        .expect("generate should succeed");

        let report = &result["report"];
        assert_eq!(report["reportDate"], "2026-02-16");
        assert_eq!(report["totalOrders"], 3);
        assert_eq!(report["grossSales"], 100.0);
        assert_eq!(
            report["reportJson"]["period"]["start"],
            "2026-02-16T09:00:00Z"
        );
        assert_eq!(
            report["reportJson"]["period"]["end"],
            "2026-02-16T18:00:00Z"
        );
        assert_eq!(report["reportJson"]["periodStart"], "2026-02-16T09:00:00Z");
        assert_eq!(report["reportJson"]["periodEnd"], "2026-02-16T18:00:00Z");
    }

    /// R4 (13/10/2026): "executing the Z clears everything". The pending Z
    /// computed at the 18:00 checkout does not freeze the day there: the Z
    /// at 02:00 reports the 19:00 order too, and the rollover leaves nothing
    /// of the closed day (shift, drawer, order) behind.
    #[test]
    fn test_submit_z_report_window_ends_at_the_z_moment() {
        let db = test_db();
        seed_closed_shift(&db);
        seed_late_day_order(&db, "2026-02-16T19:00:00Z");
        {
            let conn = db.conn.lock().unwrap();
            // Keep the late receipt's branch consistent with its original
            // cashier shift, so custody stays valid after that checkout.
            conn.execute(
                "UPDATE orders SET branch_id = 'branch-1' WHERE id = 'ord-late'",
                [],
            )
            .expect("scope late order to its cashier branch");
        }
        let z_moment = DateTime::parse_from_rfc3339("2026-02-17T02:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let status = status_at(&db, z_moment.with_timezone(&Local));
        assert_eq!(status["status"], "pending_local_submit");
        assert_eq!(status["cutoffAt"], "2026-02-16T18:00:00Z");

        let payload = serde_json::json!({ "branchId": "branch-1" });
        let prepared =
            prepare_z_report_submission_at(&db, &payload, z_moment).expect("prepare the Z");
        assert_eq!(prepared.rollover_timestamp, z_moment.to_rfc3339());
        assert_eq!(prepared.report_date, "2026-02-16");
        let report = &prepared.generated["report"];
        assert_eq!(report["totalOrders"], 4, "the 19:00 order is in the day");
        assert_eq!(report["reportJson"]["periodEnd"], z_moment.to_rfc3339());
        assert_eq!(
            report["reportJson"][BUSINESS_DAY_START_REPORT_KEY],
            "2026-02-16T09:00:00Z"
        );

        let result = finalize_prepared_z_report_submission(&db, &prepared).expect("finalize the Z");
        assert_eq!(result["localDayClosed"], true);
        assert_eq!(result["lastZReportTimestamp"], z_moment.to_rfc3339());

        let conn = db.conn.lock().unwrap();
        for table in [
            "orders",
            "order_payments",
            "staff_shifts",
            "cash_drawer_sessions",
        ] {
            let remaining: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(
                remaining, 0,
                "{table} of the closed day must not survive the Z"
            );
        }
    }

    /// R3: a shift that checked in after the pending Z's last-checkout cutoff
    /// reopened the day: starting the Z is refused naming it, nothing is
    /// rolled over, and the shift is never closed for the cashier.
    #[test]
    fn test_submit_z_report_blocks_on_an_active_shift_after_the_cutoff() {
        let db = test_db();
        seed_closed_shift(&db);
        seed_next_day_active_shift(&db, "2026-02-17T08:00:00Z");
        {
            let conn = db.conn.lock().unwrap();
            persist_pending_z_report_context(
                &conn,
                &PendingZReportContext {
                    branch_id: "branch-1".to_string(),
                    report_date: "2026-02-16".to_string(),
                    cutoff_at: "2026-02-16T18:00:00Z".to_string(),
                    period_start_at: "1970-01-01T00:00:00Z".to_string(),
                    day_start_at: None,
                    frozen: false,
                },
            )
            .expect("persist pending context");
        }

        let error = submit_z_report(&db, &serde_json::json!({ "branchId": "branch-1" }))
            .expect_err("an active shift blocks starting the Z");
        assert!(
            error.contains("1 staff still checked in: Next Day"),
            "the blocker names the shift: {error}"
        );

        let readiness =
            get_closeout_readiness_snapshot(&db, &serde_json::json!({ "branchId": "branch-1" }))
                .expect("readiness");
        assert_eq!(readiness["activeStaffBlockers"]["count"], 1);
        assert_eq!(
            readiness["activeStaffBlockers"]["details"][0]["shiftId"],
            "shift-next-day-active"
        );
        let status = get_end_of_day_status(&db, &serde_json::json!({ "branchId": "branch-1" }))
            .expect("status");
        assert_eq!(status["status"], "idle", "the check-in reopened the day");

        let conn = db.conn.lock().unwrap();
        assert!(db::get_setting(&conn, "system", "last_z_report_timestamp").is_none());
        let active: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM staff_shifts WHERE status = 'active'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(active, 1, "the shift is never closed for the cashier");
        let orders: i64 = conn
            .query_row("SELECT COUNT(*) FROM orders", [], |row| row.get(0))
            .unwrap();
        assert_eq!(orders, 3, "nothing is rolled over");
    }

    /// Item 1(i) (founder decision 13/10/2026): finishing a Z already ISSUED
    /// is not held by the next day's shifts. The issued window still owns
    /// only the closed day, and that shift survives the rollover untouched.
    #[test]
    fn test_issued_z_finalizes_while_a_next_day_shift_is_active() {
        let db = test_db();
        seed_closed_shift(&db);
        seed_next_day_active_shift(&db, "2026-02-17T08:00:00Z");
        {
            let conn = db.conn.lock().unwrap();
            persist_pending_z_report_context(
                &conn,
                &PendingZReportContext {
                    branch_id: "branch-1".to_string(),
                    report_date: "2026-02-16".to_string(),
                    cutoff_at: "2026-02-16T18:00:00Z".to_string(),
                    period_start_at: "2026-02-16T09:00:00Z".to_string(),
                    day_start_at: None,
                    frozen: true,
                },
            )
            .expect("persist the issued context");
        }
        let payload = serde_json::json!({ "branchId": "branch-1" });

        let status = get_end_of_day_status(&db, &payload).expect("status");
        assert_eq!(status["status"], "pending_local_submit");
        assert_eq!(status["zIssued"], true);
        let readiness = get_closeout_readiness_snapshot(&db, &payload).expect("readiness");
        assert_eq!(
            readiness["activeStaffBlockers"]["count"], 0,
            "the next day's shift does not hold the issued Z"
        );

        let result = submit_z_report(&db, &payload).expect("the issued Z finalizes");
        assert_eq!(result["localDayClosed"], true);
        assert_eq!(result["lastZReportTimestamp"], "2026-02-16T18:00:00Z");

        let conn = db.conn.lock().unwrap();
        let survivors: Vec<(String, String)> = conn
            .prepare("SELECT id, status FROM staff_shifts ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            survivors,
            vec![("shift-next-day-active".to_string(), "active".to_string())]
        );
    }

    /// Upgrade path: a context stored by 1.4.127 has no `frozen` flag. When a
    /// local Z already closes its window (prepared, not finalized), it is the
    /// issued Z: a later check-in does not drop it, it is marked frozen, and
    /// it finalizes at its own cutoff while that later shift carries on.
    #[test]
    fn test_legacy_context_with_a_persisted_local_z_stays_issued() {
        let db = test_db();
        seed_closed_shift(&db);
        let legacy = PendingZReportContext {
            branch_id: "branch-1".to_string(),
            report_date: "2026-02-16".to_string(),
            cutoff_at: "2026-02-16T18:00:00Z".to_string(),
            period_start_at: "2026-02-16T09:00:00Z".to_string(),
            day_start_at: None,
            frozen: true,
        };
        {
            let conn = db.conn.lock().unwrap();
            persist_pending_z_report_context(&conn, &legacy).unwrap();
        }
        generate_z_report_for_date(&db, &serde_json::json!({ "branchId": "branch-1" }))
            .expect("the Z of the legacy window is persisted");
        {
            let conn = db.conn.lock().unwrap();
            // What 1.4.127 stored: no flag (serde default false).
            db::set_setting(
                &conn,
                "system",
                PENDING_Z_REPORT_CONTEXT_KEY,
                r#"{"branchId":"branch-1","reportDate":"2026-02-16","cutoffAt":"2026-02-16T18:00:00Z","periodStartAt":"2026-02-16T09:00:00Z"}"#,
            )
            .unwrap();
            insert_day_shift(
                &conn,
                "later",
                "Later",
                "cashier",
                "2026-02-17T08:00:00Z",
                None,
            );

            let loaded = load_pending_z_report_context(&conn, "branch-1")
                .expect("the issued legacy Z is kept");
            assert!(loaded.frozen);
            assert_eq!(loaded.cutoff_at, "2026-02-16T18:00:00Z");
            assert!(
                load_stored_pending_z_report_context(&conn, "branch-1")
                    .expect("stored")
                    .frozen
            );
        }
        let result = submit_z_report(&db, &serde_json::json!({ "branchId": "branch-1" }))
            .expect("the issued legacy Z finalizes at its own cutoff");
        assert_eq!(result["lastZReportTimestamp"], "2026-02-16T18:00:00Z");
        let conn = db.conn.lock().unwrap();
        let later_active: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM staff_shifts WHERE id = 'later' AND status = 'active'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(later_active, 1, "the next day's shift is untouched");
    }

    /// Item 5: 1.4.127 deleted the local report after a failed rollover but
    /// left its queued submission. That submission still closes the window
    /// on the server, so the window stays issued (no second, overlapping Z
    /// recomputed to now).
    #[test]
    fn test_legacy_context_with_only_a_queued_submission_stays_issued() {
        let db = test_db();
        seed_closed_shift(&db);
        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(
                &conn,
                "system",
                PENDING_Z_REPORT_CONTEXT_KEY,
                r#"{"branchId":"branch-1","reportDate":"2026-02-16","cutoffAt":"2026-02-16T18:00:00Z","periodStartAt":"2026-02-16T09:00:00Z"}"#,
            )
            .unwrap();
            let queued = serde_json::json!({
                "terminal_id": "term-1",
                "branch_id": "branch-1",
                "report_date": "2026-02-16",
                "report_data": {
                    "periodStart": "2026-02-16T09:00:00Z",
                    "periodEnd": "2026-02-16T18:00:00Z",
                    "period": { "start": "2026-02-16T09:00:00Z", "end": "2026-02-16T18:00:00Z" },
                },
            });
            conn.execute(
                "INSERT INTO parity_sync_queue (id, table_name, record_id, operation, data,
                                                organization_id, status)
                 VALUES ('legacy-z-row', 'z_reports', 'discarded-z', 'INSERT', ?1, 'org-1', 'failed')",
                params![queued.to_string()],
            )
            .unwrap();
            let z_reports: i64 = conn
                .query_row("SELECT COUNT(*) FROM z_reports", [], |row| row.get(0))
                .unwrap();
            assert_eq!(z_reports, 0, "the local report row is gone");

            let loaded = load_pending_z_report_context(&conn, "branch-1")
                .expect("the queued submission keeps the window issued");
            assert!(loaded.frozen);
            assert_eq!(loaded.cutoff_at, "2026-02-16T18:00:00Z");
        }
        let prepared = prepare_z_report_submission_at(
            &db,
            &serde_json::json!({ "branchId": "branch-1" }),
            utc("2026-02-17T10:00:00Z"),
        )
        .expect("retry the issued legacy Z");
        assert_eq!(prepared.rollover_timestamp, "2026-02-16T18:00:00Z");
    }

    /// Item 4: the report window, the money gates and the rollover compare one
    /// cutoff as instants. An order paid and a shift checked in 0.5 s after the
    /// Z moment, in the same second, are outside the report AND survive the
    /// rollover; `datetime()` truncation used to delete the order (and abandon
    /// the shift) while the report's string comparison left them out.
    #[test]
    fn test_rows_in_the_same_second_after_the_cutoff_are_neither_reported_nor_deleted() {
        let db = test_db();
        seed_closed_shift(&db);
        let z_moment = utc("2026-02-17T02:00:00.200Z");
        let payload = serde_json::json!({ "branchId": "branch-1" });
        let prepared =
            prepare_z_report_submission_at(&db, &payload, z_moment).expect("prepare the Z");
        let cutoff = prepared.rollover_timestamp.clone();
        assert_eq!(cutoff, z_moment.to_rfc3339());

        let after = "2026-02-17T02:00:00.700Z";
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                                     status, order_type, payment_status, branch_id,
                                     sync_status, created_at, updated_at)
                 VALUES ('ord-same-second', '#9', '[]', 9.0, 900, 'completed', 'pickup',
                         'paid', 'branch-1', 'synced', ?1, ?1)",
                params![after],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                                             currency, created_at, updated_at)
                 VALUES ('pay-same-second', 'ord-same-second', 'cash', 9.0, 900, 'completed',
                         'EUR', ?1, ?1)",
                params![after],
            )
            .unwrap();
            insert_day_shift(&conn, "same-second", "Same Second", "cashier", after, None);
            assert!(
                load_unsynced_money_for_cutoff(&conn, &cutoff)
                    .unwrap()
                    .is_empty(),
                "nothing after the cutoff is in the closing window"
            );
        }

        let preview = build_z_report_for_date(&db, &payload, true).expect("preview");
        assert_eq!(
            preview.total_orders, 3,
            "the report window ends at the cutoff instant"
        );
        assert!(preview.report_json["staffReports"]
            .as_array()
            .unwrap()
            .iter()
            .all(|staff| staff["staffShiftId"] != "same-second"));

        finalize_prepared_z_report_submission(&db, &prepared).expect("finalize");
        let conn = db.conn.lock().unwrap();
        let kept: (i64, i64, String) = conn
            .query_row(
                "SELECT
                    (SELECT COUNT(*) FROM orders WHERE id = 'ord-same-second'),
                    (SELECT COUNT(*) FROM order_payments WHERE id = 'pay-same-second'),
                    (SELECT status FROM staff_shifts WHERE id = 'same-second')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(kept, (1, 1, "active".to_string()));
        let closed_day_orders: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM orders WHERE id IN ('ord-1', 'ord-2', 'ord-3')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(closed_day_orders, 0, "the closed day is cleared");
    }

    /// The business-date repair keeps a report dated by its POS day start
    /// (R5): it never rewrites it to the date of its period start.
    #[test]
    fn test_repair_retryable_z_report_business_dates_keeps_the_pos_day_date() {
        let db = test_db();
        let last_z = utc_rfc3339_from_local(2026, 10, 12, 23, 30, 0);
        let check_in = utc_rfc3339_from_local(2026, 10, 13, 17, 0, 0);
        let check_out = utc_rfc3339_from_local(2026, 10, 14, 6, 30, 0);
        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(&conn, "system", "last_z_report_timestamp", &last_z).unwrap();
            insert_day_shift(
                &conn,
                "evening",
                "Evening",
                "cashier",
                &check_in,
                Some(&check_out),
            );
        }
        let z_moment = local_datetime(2026, 10, 14, 6, 40, 0).with_timezone(&Utc);
        let prepared = prepare_z_report_submission_at(
            &db,
            &serde_json::json!({ "branchId": "branch-1" }),
            z_moment,
        )
        .expect("prepare");
        assert_eq!(prepared.report_date, "2026-10-13");
        let z_report_id = prepared.z_report_id.clone().expect("persisted");
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE z_reports SET sync_state = 'failed' WHERE id = ?1",
                params![z_report_id],
            )
            .unwrap();
            conn.execute(
                "UPDATE parity_sync_queue SET status = 'failed'
                 WHERE table_name = 'z_reports' AND record_id = ?1",
                params![z_report_id],
            )
            .unwrap();
        }

        assert_eq!(repair_retryable_z_report_business_dates(&db).unwrap(), 0);
        let conn = db.conn.lock().unwrap();
        let (report_date, queued): (String, String) = conn
            .query_row(
                "SELECT zr.report_date, q.data FROM z_reports zr
                 JOIN parity_sync_queue q ON q.table_name = 'z_reports' AND q.record_id = zr.id
                 WHERE zr.id = ?1",
                params![z_report_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(report_date, "2026-10-13");
        let queued: Value = serde_json::from_str(&queued).unwrap();
        assert_eq!(queued["report_date"], "2026-10-13");
        assert_eq!(
            queued["report_data"][BUSINESS_DAY_START_REPORT_KEY],
            check_in.as_str()
        );
    }

    fn insert_day_drawer(
        conn: &Connection,
        shift_id: &str,
        opening: f64,
        opened_at: &str,
        closed_at: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO cash_drawer_sessions (
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents,
                closing_amount, closing_amount_cents,
                expected_amount, expected_amount_cents,
                variance_amount, variance_amount_cents,
                reconciled, opened_at, closed_at, created_at, updated_at
             ) VALUES (
                ?1, ?2, ?2, 'branch-1', 'term-1',
                ?3, ?4, ?3, ?4, ?3, ?4, 0.0, 0,
                ?5, ?6, ?7, ?6, COALESCE(?7, ?6)
             )",
            params![
                format!("drawer-{shift_id}"),
                shift_id,
                opening,
                Cents::round_half_even(opening).as_i64(),
                i64::from(closed_at.is_some()),
                opened_at,
                closed_at,
            ],
        )
        .expect("insert day drawer");
    }

    /// The Tomikro day of 12-13/10/2026 (terminal-d80762ac, Greece UTC+3):
    /// previous Z 12/10 04:04Z; the night cashier checked out 03:30Z, then two
    /// short shifts 03:40:32→03:40:53Z and 03:43:17→03:44:10Z.
    fn seed_tomikro_13_10_day(db: &DbState) {
        let conn = db.conn.lock().unwrap();
        db::set_setting(
            &conn,
            "system",
            "last_z_report_timestamp",
            "2026-10-12T04:04:00Z",
        )
        .unwrap();
        for (id, name, check_in, check_out) in [
            (
                "night",
                "Night Cashier",
                "2026-10-12T14:00:00Z",
                "2026-10-13T03:30:00Z",
            ),
            (
                "short-1",
                "Cashier A",
                "2026-10-13T03:40:32Z",
                "2026-10-13T03:40:53Z",
            ),
            (
                "short-2",
                "Cashier B",
                "2026-10-13T03:43:17Z",
                "2026-10-13T03:44:10Z",
            ),
        ] {
            insert_day_shift(&conn, id, name, "cashier", check_in, Some(check_out));
            insert_day_drawer(&conn, id, 100.0, check_in, Some(check_out));
        }
        conn.execute(
            "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents, status,
                                 order_type, payment_status, staff_shift_id, branch_id,
                                 sync_status, created_at, updated_at)
             VALUES ('tomikro-night-order', '#1', '[]', 12.5, 1250, 'completed', 'pickup', 'paid',
                     'night', 'branch-1', 'synced', '2026-10-12T20:00:00Z', '2026-10-12T20:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                                         staff_shift_id, currency, created_at, updated_at)
             VALUES ('tomikro-night-payment', 'tomikro-night-order', 'cash', 12.5, 1250,
                     'completed', 'night', 'EUR', '2026-10-12T20:00:00Z', '2026-10-12T20:00:00Z')",
            [],
        )
        .unwrap();
    }

    fn utc(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .unwrap()
            .with_timezone(&Utc)
    }

    /// Incident replay (Tomikro, desktop 1.4.127, 13/10/2026). Before: at
    /// 06:45 local no Z was pending (the clock said 07:00), the sidebar Z
    /// opened the check-in, a cashier checked in at 03:45:32Z, and the Z at
    /// 04:05Z closed a window frozen at 03:44:10Z while that shift and its
    /// drawer survived. Now: the Z is offered right after the 03:44:10Z
    /// checkout, dated 12/10 (the day started with the night cashier), and at
    /// 03:45Z it closes the whole day: no shift, drawer or order survives.
    #[test]
    fn test_tomikro_13_10_incident_z_is_offered_after_last_checkout_and_clears_the_day() {
        let db = test_db();
        seed_tomikro_13_10_day(&db);
        let payload = serde_json::json!({ "branchId": "branch-1" });

        let status =
            get_end_of_day_status_at(&db, &payload, utc("2026-10-13T03:45:00Z")).expect("status");
        assert_eq!(status["status"], "pending_local_submit");
        assert_eq!(status["pendingReportDate"], "2026-10-12");
        assert_eq!(status["cutoffAt"], "2026-10-13T03:44:10Z");

        let prepared = prepare_z_report_submission_at(&db, &payload, utc("2026-10-13T03:45:00Z"))
            .expect("the Z is possible at 03:45Z");
        assert_eq!(prepared.report_date, "2026-10-12");
        assert_eq!(
            prepared.rollover_timestamp,
            utc("2026-10-13T03:45:00Z").to_rfc3339()
        );
        let z_report_id = prepared.z_report_id.clone().expect("Z persisted");
        let result = finalize_prepared_z_report_submission(&db, &prepared).expect("finalize");
        assert_eq!(result["localDayClosed"], true);

        let conn = db.conn.lock().unwrap();
        for (table, predicate) in [
            ("staff_shifts", "1 = 1"),
            ("staff_shifts", "status = 'active'"),
            ("cash_drawer_sessions", "1 = 1"),
            ("orders", "1 = 1"),
        ] {
            let remaining: i64 = conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE {predicate}"),
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(remaining, 0, "{table} ({predicate}) must not survive the Z");
        }
        let (report_date, report_json, queued): (String, String, String) = conn
            .query_row(
                "SELECT zr.report_date, zr.report_json, q.data FROM z_reports zr
                 JOIN parity_sync_queue q ON q.table_name = 'z_reports' AND q.record_id = zr.id
                 WHERE zr.id = ?1",
                params![z_report_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(report_date, "2026-10-12");
        let report_json: Value = serde_json::from_str(&report_json).unwrap();
        assert_eq!(report_json["date"], "2026-10-12");
        assert_eq!(
            report_json[BUSINESS_DAY_START_REPORT_KEY],
            "2026-10-12T14:00:00Z"
        );
        assert_eq!(report_json["periodStart"], "2026-10-12T04:04:00Z");
        let queued: Value = serde_json::from_str(&queued).unwrap();
        assert_eq!(
            queued["report_date"], "2026-10-12",
            "the server submission keeps the date"
        );
        assert!(db::get_setting(&conn, "system", PENDING_Z_REPORT_CONTEXT_KEY).is_none());
    }

    /// Incident, second half: a cashier checked in at 03:45:32Z (opening
    /// 133.95) before the Z. No Z is pending while that shift is active, and
    /// a Z attempt at 04:05Z is refused naming it; the shift and its drawer
    /// are left exactly as they are.
    #[test]
    fn test_tomikro_13_10_check_in_before_the_z_blocks_it_naming_the_shift() {
        let db = test_db();
        seed_tomikro_13_10_day(&db);
        {
            let conn = db.conn.lock().unwrap();
            insert_day_shift(
                &conn,
                "morning",
                "Morning Cashier",
                "cashier",
                "2026-10-13T03:45:32Z",
                None,
            );
            insert_day_drawer(&conn, "morning", 133.95, "2026-10-13T03:45:32Z", None);
        }
        let payload = serde_json::json!({ "branchId": "branch-1" });

        let status =
            get_end_of_day_status_at(&db, &payload, utc("2026-10-13T04:00:00Z")).expect("status");
        assert_eq!(status["status"], "idle", "no Z while a shift is checked in");

        let error = prepare_z_report_submission_at(&db, &payload, utc("2026-10-13T04:05:00Z"))
            .err()
            .expect("the Z is refused");
        assert!(
            error.contains("1 staff still checked in: Morning Cashier"),
            "{error}"
        );
        let readiness = get_closeout_readiness_snapshot(&db, &payload).expect("readiness");
        assert_eq!(readiness["activeStaffBlockers"]["count"], 1);
        assert_eq!(
            readiness["activeStaffBlockers"]["details"][0]["shiftId"],
            "morning"
        );

        let conn = db.conn.lock().unwrap();
        let (status, check_out): (String, Option<String>) = conn
            .query_row(
                "SELECT status, check_out_time FROM staff_shifts WHERE id = 'morning'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "active");
        assert!(
            check_out.is_none(),
            "the shift is never closed for the cashier"
        );
        let drawer_closed: Option<String> = conn
            .query_row(
                "SELECT closed_at FROM cash_drawer_sessions WHERE staff_shift_id = 'morning'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(drawer_closed.is_none());
        assert_eq!(
            db::get_setting(&conn, "system", "last_z_report_timestamp").as_deref(),
            Some("2026-10-12T04:04:00Z")
        );
    }

    #[test]
    fn test_get_end_of_day_status_clears_stale_pending_context_after_local_rollover() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);

        generate_z_report(&db, &serde_json::json!({ "shiftId": shift_id })).unwrap();

        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(
                &conn,
                "system",
                "last_z_report_timestamp",
                "2026-02-16T18:00:00Z",
            )
            .unwrap();
            persist_pending_z_report_context(
                &conn,
                &PendingZReportContext {
                    branch_id: "branch-1".to_string(),
                    report_date: "2026-02-16".to_string(),
                    cutoff_at: "2026-02-16T18:00:00Z".to_string(),
                    period_start_at: "1970-01-01T00:00:00Z".to_string(),
                    day_start_at: None,
                    frozen: true,
                },
            )
            .unwrap();
        }

        let status = get_end_of_day_status(
            &db,
            &serde_json::json!({
                "branchId": "branch-1",
            }),
        )
        .expect("status should load");

        assert_eq!(status["status"], "submitted_pending_admin");

        let conn = db.conn.lock().unwrap();
        assert!(
            db::get_setting(&conn, "system", PENDING_Z_REPORT_CONTEXT_KEY).is_none(),
            "stale pending context should be cleared once last_z_report_timestamp covers cutoff"
        );
    }

    #[test]
    fn test_submit_z_report_ignores_unpaid_orders_from_other_branch() {
        let db = test_db();
        seed_closed_shift(&db);
        seed_other_branch_unpaid_order(&db, "2026-02-16T17:00:00Z");

        let result = submit_z_report(
            &db,
            &serde_json::json!({
                "branchId": "branch-1",
                "date": "2026-02-16",
            }),
        )
        .expect("submit should ignore other-branch unpaid orders");

        assert_eq!(result["success"], true);
        assert_eq!(result["localDayClosed"], true);
    }

    #[test]
    fn test_submit_z_report_ignores_stale_payment_status_when_settled_payments_exist() {
        let db = test_db();
        seed_closed_shift(&db);
        seed_paid_order_with_stale_payment_status(&db, "2026-02-16T17:00:00Z");

        let result = submit_z_report(
            &db,
            &serde_json::json!({
                "branchId": "branch-1",
                "date": "2026-02-16",
            }),
        )
        .expect("submit should treat settled payment rows as paid even if payment_status is stale");

        assert_eq!(result["success"], true);
        assert_eq!(result["localDayClosed"], true);
    }

    /// Item D7 (round 2, founder rule 30/09 and 01/10/2026): a cancelled
    /// order of the period still labelled paid with no payment record used to
    /// vanish from the Z (every Z query skips cancelled orders). It is now a
    /// WARNING finding `cancelled_order_claims_payment` (Android: the same
    /// name and wording): listed, never blocking the close, and never in the
    /// totals. A cancelled pending order and a platform-held one are not.
    #[test]
    fn z_lists_a_cancelled_order_still_claiming_a_payment_as_a_warning() {
        let db = test_db();
        seed_closed_shift(&db);
        {
            let conn = db.conn.lock().unwrap();
            for (id, label, metadata) in [
                ("ord-cancelled-paid", "paid", None),
                ("ord-cancelled-partial", "Partially_Paid", None),
                ("ord-cancelled-pending", "pending", None),
                (
                    "ord-cancelled-efood",
                    "paid",
                    Some(
                        r#"{"food_delivery":{"prepaid":true,"payment_method":"online","delivery_provider":"platform_delivery"}}"#,
                    ),
                ),
            ] {
                conn.execute(
                    "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                        status, order_type, payment_status, branch_id, ghost_metadata,
                        sync_status, created_at, updated_at)
                     VALUES (?1, ?1, '[]', 8.0, 800, 'cancelled', 'pickup', ?2, 'branch-1', ?3,
                             'synced', '2026-02-16T13:00:00Z', '2026-02-16T13:30:00Z')",
                    params![id, label, metadata],
                )
                .unwrap();
            }
        }

        let payload = serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" });
        let result = generate_z_report_for_date(&db, &payload).expect("generate");
        let integrity = &result["report"]["reportJson"]["integrity"];
        let findings: Vec<(String, String, String)> = integrity["findings"]
            .as_array()
            .expect("findings")
            .iter()
            .filter(|finding| finding["reasonCode"] == "cancelled_order_claims_payment")
            .map(|finding| {
                (
                    finding["orderId"].as_str().unwrap_or("").to_string(),
                    finding["severity"].as_str().unwrap_or("").to_string(),
                    finding["reasonText"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect();
        assert_eq!(
            findings.iter().map(|f| f.0.as_str()).collect::<Vec<_>>(),
            vec!["ord-cancelled-paid", "ord-cancelled-partial"],
            "{integrity}"
        );
        assert!(findings.iter().all(|finding| finding.1 == "warning"));
        assert!(findings[0].2.contains("This does not hold the day."));
        assert_eq!(integrity["warningFindings"], 2, "{integrity}");
        assert_eq!(integrity["blockingFindings"], 0, "{integrity}");
        assert_eq!(integrity["reconciled"], true, "never in the totals");

        // The close is never held by it.
        let gate = unsettled_payment_blockers(&db, &payload).expect("gate");
        assert!(
            gate.iter()
                .all(|blocker| blocker.reason_code != "cancelled_order_claims_payment"),
            "{gate:?}"
        );
    }

    #[test]
    fn test_unsettled_payment_blockers_treat_paid_split_order_without_local_rows_as_missing() {
        let db = test_db();
        seed_closed_shift(&db);
        seed_paid_order_missing_local_payment_rows(&db, "2026-02-16T17:00:00Z");

        let blockers = unsettled_payment_blockers(
            &db,
            &serde_json::json!({
                "branchId": "branch-1",
                "date": "2026-02-16",
            }),
        )
        .expect("blocking orders should load");

        assert_eq!(blockers.len(), 1);
        assert_eq!(blockers[0].order_id, "ord-missing-local-payment");
        assert!(!blockers[0].order_number.is_empty());
        assert!(blockers[0].missing_local_payment_row());

        let message =
            unsettled_payment_blocker_message(&blockers).expect("message should be present");
        assert!(message.contains(&blockers[0].order_number));
        assert!(message.contains(&blockers[0].reason_text));
    }

    #[test]
    fn test_submit_z_report_discards_generated_report_when_local_rollover_fails() {
        let db = test_db();
        seed_closed_shift(&db);

        {
            let conn = db.conn.lock().unwrap();
            conn.execute("DROP TABLE local_settings", [])
                .expect("drop local_settings to force rollover failure");
        }

        let payload = serde_json::json!({
            "branchId": "branch-1",
            "date": "2026-02-16",
        });
        let result = submit_z_report(&db, &payload);
        assert!(
            result.is_err(),
            "submit should fail if rollover metadata cannot be written"
        );

        let conn = db.conn.lock().unwrap();

        let orders: i64 = conn
            .query_row("SELECT COUNT(*) FROM orders", [], |row| row.get(0))
            .unwrap();
        assert_eq!(orders, 3, "orders should remain when rollover fails");

        let shifts: i64 = conn
            .query_row("SELECT COUNT(*) FROM staff_shifts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(shifts, 1, "staff shifts should remain when rollover fails");

        let z_reports: i64 = conn
            .query_row("SELECT COUNT(*) FROM z_reports", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            z_reports, 0,
            "generated z_report should be discarded if the local rollover fails"
        );

        let queued_z_reports: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_queue WHERE entity_type = 'z_report'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            queued_z_reports, 0,
            "z_report sync queue entry should be discarded with its generated report"
        );
    }

    /// Wave 10 medium regression: a shift with a EUR 20 cash refund must
    /// have that refund deducted from `cashToReturn` so the drawer
    /// reconciliation matches the physical till.
    ///
    /// Before the fix, `cashToReturn` was `opening + cashCollected -
    /// expenses`; after the fix it also subtracts `cashRefunds`. Card
    /// refunds must NOT be deducted (they do not touch the drawer).
    #[test]
    fn test_build_staff_cash_breakdown_row_subtracts_cash_refunds() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let shift_id = "shift-cashref";
        let now = "2026-02-16T18:00:00Z";

        // W4e Step 0: dual-populate every monetary column.
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                opening_cash_amount, opening_cash_amount_cents,
                check_in_time, status, calculation_version,
                sync_status, created_at, updated_at
             ) VALUES (
                ?1, 'staff-1', 'Maria', 'branch-1', 'term-1', 'cashier',
                100.0, 10000, '2026-02-16T09:00:00Z', 'closed', 2,
                'pending', ?2, ?2
             )",
            params![shift_id, now],
        )
        .expect("insert shift");

        // One paid-in-cash order, EUR 50 → 5000.
        conn.execute(
            "INSERT INTO orders (
                id, order_number, items, total_amount, total_amount_cents, status, order_type,
                payment_status, staff_shift_id,
                discount_amount, discount_amount_cents,
                tip_amount, tip_amount_cents,
                sync_status, created_at, updated_at
             ) VALUES ('ord-cashref', '#1', '[]', 50.0, 5000, 'completed', 'dine-in',
                'paid', ?1, 0.0, 0, 0.0, 0, 'pending', ?2, ?2)",
            params![shift_id, now],
        )
        .expect("insert order");
        conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, status, staff_shift_id,
                currency, created_at, updated_at
             ) VALUES ('pay-cashref', 'ord-cashref', 'cash', 50.0, 5000, 'completed',
                ?1, 'EUR', ?2, ?2)",
            params![shift_id, now],
        )
        .expect("insert payment");

        // The cash refund the drawer must give back to the customer (20.0 → 2000).
        conn.execute(
            "INSERT INTO payment_adjustments (
                id, payment_id, order_id, adjustment_type, amount, amount_cents, reason,
                staff_shift_id, refund_method, sync_state, created_at, updated_at
             ) VALUES ('adj-cash', 'pay-cashref', 'ord-cashref', 'refund', 20.0, 2000,
                'too cold', ?1, 'cash', 'pending', ?2, ?2)",
            params![shift_id, now],
        )
        .expect("insert cash refund");

        // A card refund on the same shift (7.5 → 750) — must NOT be deducted
        // from the cash drawer return amount.
        conn.execute(
            "INSERT INTO payment_adjustments (
                id, payment_id, order_id, adjustment_type, amount, amount_cents, reason,
                staff_shift_id, refund_method, sync_state, created_at, updated_at
             ) VALUES ('adj-card', 'pay-cashref', 'ord-cashref', 'refund', 7.5, 750,
                'late delivery', ?1, 'card', 'pending', ?2, ?2)",
            params![shift_id, now],
        )
        .expect("insert card refund");

        // EUR 5 staff expense (5.0 → 500) for completeness — should also reduce
        // cashToReturn.
        conn.execute(
            "INSERT INTO shift_expenses (
                id, staff_shift_id, staff_id, branch_id, expense_type, amount, amount_cents,
                description, sync_status, created_at, updated_at
             ) VALUES ('exp-cashref', ?1, 'staff-1', 'branch-1', 'supplies',
                5.0, 500, 'Receipt rolls', 'pending', ?2, ?2)",
            params![shift_id, now],
        )
        .expect("insert expense");

        let row = build_staff_cash_breakdown_row(&conn, shift_id, Some("Maria"), "cashier", 100.0)
            .expect("build_staff_cash_breakdown_row");

        // 100 opening + 50 cash collected - 5 expenses - 20 cash refund = 125.
        // The 7.5 card refund must NOT factor into the drawer return.
        assert_eq!(row["cashToReturn"].as_f64(), Some(125.0));
        assert_eq!(row["cashRefunds"].as_f64(), Some(20.0));
        assert_eq!(row["cashCollected"].as_f64(), Some(50.0));
        assert_eq!(row["expenses"].as_f64(), Some(5.0));
        assert_eq!(row["startingAmount"].as_f64(), Some(100.0));
    }

    /// Round 3 review (01/10/2026, shared rule R2): a courier row read from
    /// the courier's earnings took the refunds the courier handed back off
    /// AGAIN when they were booked under the driver's own shift: the earning
    /// is already net of them (the refund lowers it, every recount reads it
    /// net). The driver's own checkout subtracts none.
    #[test]
    fn a_courier_row_takes_the_cash_the_courier_handed_back_off_once() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let now = "2026-10-01T18:00:00Z";
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                opening_cash_amount, opening_cash_amount_cents,
                check_in_time, status, calculation_version,
                sync_status, created_at, updated_at
             ) VALUES (
                'shift-courier-z', 'driver-z', 'Nikos', 'branch-1', 'term-1', 'driver',
                20.0, 2000, '2026-10-01T09:00:00Z', 'active', 2, 'pending', ?1, ?1
             )",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orders (
                id, order_number, items, total_amount, total_amount_cents, status, order_type,
                payment_status, staff_shift_id, driver_id, sync_status, created_at, updated_at
             ) VALUES ('ord-courier-z', '#7', '[]', 13.0, 1300, 'delivered', 'delivery',
                'paid', 'shift-courier-z', 'driver-z', 'pending', ?1, ?1)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, status, staff_shift_id,
                currency, created_at, updated_at
             ) VALUES ('pay-courier-z', 'ord-courier-z', 'cash', 13.0, 1300, 'completed',
                'shift-courier-z', 'EUR', ?1, ?1)",
            params![now],
        )
        .unwrap();
        // The earning after the courier handed 5.00 back: 13.00 - 5.00.
        conn.execute(
            "INSERT INTO driver_earnings (
                id, driver_id, staff_shift_id, order_id, branch_id, delivery_fee, tip_amount,
                total_earning, payment_method, cash_collected, cash_collected_cents,
                card_amount, card_amount_cents, cash_to_return, cash_to_return_cents,
                settled, created_at, updated_at
             ) VALUES ('earning-courier-z', 'driver-z', 'shift-courier-z', 'ord-courier-z',
                'branch-1', 0, 0, 0, 'cash', 8.0, 800, 0, 0, 8.0, 800, 0, ?1, ?1)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO payment_adjustments (
                id, payment_id, order_id, adjustment_type, amount, amount_cents, reason,
                staff_shift_id, refund_method, cash_handler, sync_state, created_at, updated_at
             ) VALUES ('adj-courier-z', 'pay-courier-z', 'ord-courier-z', 'refund', 5.0, 500,
                'Synthetic', 'shift-courier-z', 'cash', 'driver_shift', 'pending', ?1, ?1)",
            params![now],
        )
        .unwrap();

        let row =
            build_staff_cash_breakdown_row(&conn, "shift-courier-z", Some("Nikos"), "driver", 20.0)
                .expect("courier row");
        assert_eq!(row["cashCollected"].as_f64(), Some(8.0));
        assert_eq!(row["cashRefunds"].as_f64(), Some(0.0), "{row}");
        assert_eq!(row["cashToReturn"].as_f64(), Some(28.0), "{row}");
    }

    #[test]
    fn server_repair_projection_covers_cross_day_refund_and_fails_closed_without_evidence() {
        let state = test_db();
        let conn = state.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                check_in_time, check_out_time, status, sync_status, created_at, updated_at,
                repair_tender_sales, repair_cash_sales, repair_card_sales,
                repair_orders_count, repair_projection_version, repair_projection_synced_at
             ) VALUES (
                'repair-pay', 'staff-1', 'Alex', 'branch-1', 'term-1', 'cashier',
                '2026-05-01T08:00:00Z', '2026-05-01T18:00:00Z', 'closed', 'synced',
                '2026-05-01T08:00:00Z', '2026-05-01T18:01:00Z',
                100.0, 100.0, 0.0, 1, 1, '2026-05-01T18:01:00Z'
             )",
            [],
        )
        .expect("insert payment projection");
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                check_in_time, check_out_time, status, sync_status, created_at, updated_at,
                repair_tender_sales, repair_cash_sales, repair_card_sales,
                repair_orders_count, repair_projection_version, repair_projection_synced_at
             ) VALUES (
                'repair-refund', 'staff-1', 'Alex', 'branch-1', 'term-1', 'cashier',
                '2026-05-02T08:00:00Z', '2026-05-02T12:00:00Z', 'closed', 'synced',
                '2026-05-02T08:00:00Z', '2026-05-02T12:01:00Z',
                -20.0, -20.0, 0.0, 1, 1, '2026-05-02T12:01:00Z'
             )",
            [],
        )
        .expect("insert refund projection");

        let projection = load_server_repair_projection(
            &conn,
            "branch-1",
            "2026-05-01T00:00:00Z",
            "2026-05-03T00:00:00Z",
        )
        .expect("authoritative projection");
        assert_eq!(projection["repairOrders"], 2);
        assert_eq!(projection["repairSales"], 80.0);
        assert_eq!(projection["repairCashSales"], 80.0);

        conn.execute(
            "UPDATE staff_shifts SET repair_projection_synced_at=NULL WHERE id='repair-refund'",
            [],
        )
        .unwrap();
        assert_eq!(
            load_server_repair_projection(
                &conn,
                "branch-1",
                "2026-05-01T00:00:00Z",
                "2026-05-03T00:00:00Z",
            )
            .unwrap_err(),
            "REPAIR_REPORTING_EVIDENCE_REQUIRED",
        );
    }

    #[test]
    fn repair_reporting_projection_apply_is_replay_safe_and_collision_safe() {
        let state = test_db();
        let shift_id = "11111111-1111-4111-8111-111111111111";
        {
            let conn = state.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO staff_shifts (
                    id, staff_id, staff_name, branch_id, terminal_id, role_type,
                    check_in_time, status, sync_status, created_at, updated_at
                 ) VALUES (
                    ?1, 'staff-1', 'Alex', 'branch-1', 'term-1', 'cashier',
                    '2026-08-25T08:00:00Z', 'active', 'synced',
                    '2026-08-25T08:00:00Z', '2026-08-25T08:00:00Z'
                 )",
                params![shift_id],
            )
            .expect("insert reporting shift");
        }
        let projection = RepairReportingProjection {
            source: "repair_canonical_tender_projection_v1".to_string(),
            staff_shift_id: shift_id.to_string(),
            projection_version: 3,
            projected_at: "2026-08-25T10:11:12Z".to_string(),
            overall_tender: 178.0,
            overall_cash: 88.0,
            overall_card: 70.0,
            overall_orders_count: 4,
            repair_tender: 78.0,
            repair_cash: 28.0,
            repair_card: 50.0,
            repair_orders_count: 2,
        };
        assert_eq!(
            apply_repair_reporting_projection(&state, &projection).unwrap()["applied"],
            true
        );
        assert_eq!(
            apply_repair_reporting_projection(&state, &projection).unwrap()["wasReplay"],
            true
        );
        let mut stale = projection.clone();
        stale.projection_version = 2;
        stale.projected_at = "2026-08-25T10:10:00Z".to_string();
        assert_eq!(
            apply_repair_reporting_projection(&state, &stale).unwrap()["stale"],
            true
        );
        let mut collision = projection.clone();
        collision.overall_tender = 179.0;
        assert_eq!(
            apply_repair_reporting_projection(&state, &collision).unwrap_err(),
            "REPAIR_REPORTING_EVIDENCE_COLLISION"
        );
        let mut invalid = projection;
        invalid.source = "local_projection".to_string();
        assert_eq!(
            apply_repair_reporting_projection(&state, &invalid).unwrap_err(),
            "REPAIR_REPORTING_EVIDENCE_INVALID"
        );
    }

    #[test]
    fn z_repair_vat_merge_matches_every_shared_vector() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../shared/reports/__fixtures__/z-vat-repair-merge-vectors.json"
        ))
        .unwrap();
        for case in fixture["cases"].as_array().unwrap() {
            let table = super::build_z_vat_breakdown(case["orders"].as_array().unwrap());
            let repair = Some(&case["repair"]).filter(|value| !value.is_null());
            assert_eq!(
                super::merge_repair_vat_into_z_breakdown(&table, repair),
                case["expected"],
                "{}",
                case["name"]
            );
        }
    }

    /// #180: the repair VAT is kept only next to the tender projection of the
    /// same version, and never fails the call that carries it.
    #[test]
    fn repair_vat_projection_is_kept_at_its_tender_version_and_never_fails_the_apply() {
        let state = test_db();
        let shift_id = "11111111-1111-4111-8111-111111111111";
        {
            let conn = state.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO staff_shifts (
                    id, staff_id, staff_name, branch_id, terminal_id, role_type,
                    check_in_time, status, sync_status, created_at, updated_at
                 ) VALUES (
                    ?1, 'staff-1', 'Alex', 'branch-1', 'term-1', 'cashier',
                    '2026-12-03T08:00:00Z', 'active', 'synced',
                    '2026-12-03T08:00:00Z', '2026-12-03T08:00:00Z'
                 )",
                params![shift_id],
            )
            .expect("insert reporting shift");
        }
        let projection = RepairReportingProjection {
            source: "repair_canonical_tender_projection_v1".to_string(),
            staff_shift_id: shift_id.to_string(),
            projection_version: 2,
            projected_at: "2026-12-03T10:00:00Z".to_string(),
            overall_tender: 252.26,
            overall_cash: 252.26,
            overall_card: 0.0,
            overall_orders_count: 3,
            repair_tender: 209.56,
            repair_cash: 209.56,
            repair_card: 0.0,
            repair_orders_count: 1,
        };
        let vat = |version: i64, shift: &str| {
            serde_json::json!({
                "source": "repair_vat_by_rate_v1",
                "staff_shift_id": shift,
                "projection_version": version,
                "by_rate": [{
                    "vat_category_code": "gr_standard_24",
                    "vat_rate_percent": 24,
                    "gross_minor": 20956,
                    "vat_minor": 4056,
                    "a_field_a_later_server_adds": true
                }],
                "another_later_field": 1
            })
        };
        let stored = |state: &DbState| {
            let conn = state.conn.lock().unwrap();
            db::get_setting(&conn, REPAIR_VAT_SETTING_CATEGORY, shift_id)
        };

        let absent = apply_repair_reporting_projection_with_vat(&state, &projection, None).unwrap();
        assert_eq!(
            (absent["applied"].clone(), absent["vat"].clone()),
            (serde_json::json!(true), serde_json::json!("absent"))
        );
        let null =
            apply_repair_reporting_projection_with_vat(&state, &projection, Some(&Value::Null))
                .unwrap();
        assert_eq!(null["vat"], "absent");
        assert_eq!(stored(&state), None);

        for (label, raw) in [
            ("another version", vat(1, shift_id)),
            (
                "another shift",
                vat(2, "22222222-2222-4222-8222-222222222222"),
            ),
            (
                "not a projection",
                serde_json::json!({ "source": "repair_vat_by_rate_v1" }),
            ),
            ("a rate over 100", {
                let mut raw = vat(2, shift_id);
                raw["by_rate"][0]["vat_rate_percent"] = serde_json::json!(240);
                raw
            }),
        ] {
            let result =
                apply_repair_reporting_projection_with_vat(&state, &projection, Some(&raw))
                    .expect(label);
            assert_eq!(result["wasReplay"], true, "{label}");
            assert_eq!(result["vat"], "invalid", "{label}");
        }
        assert_eq!(stored(&state), None);

        // A replay of the same answer still keeps the VAT the first apply missed.
        let kept = apply_repair_reporting_projection_with_vat(
            &state,
            &projection,
            Some(&vat(2, shift_id)),
        )
        .unwrap();
        assert_eq!(kept["vat"], "stored");
        let value: Value = serde_json::from_str(&stored(&state).expect("stored VAT")).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "version": 2,
                "byRate": [{ "vatCategoryCode": "gr_standard_24", "vatRatePercent": 24.0, "grossCents": 20956, "vatCents": 4056 }]
            })
        );

        // A stale tender projection keeps the newer one, and its VAT is not kept.
        let mut stale = projection.clone();
        stale.projection_version = 1;
        let stale_result =
            apply_repair_reporting_projection_with_vat(&state, &stale, Some(&vat(1, shift_id)))
                .unwrap();
        assert_eq!(
            (stale_result["stale"].clone(), stale_result["vat"].clone()),
            (serde_json::json!(true), serde_json::json!("skipped"))
        );

        // The tender projection's own errors are unchanged.
        let mut collision = projection.clone();
        collision.overall_tender = 999.0;
        assert_eq!(
            apply_repair_reporting_projection_with_vat(&state, &collision, Some(&vat(2, shift_id)))
                .unwrap_err(),
            "REPAIR_REPORTING_EVIDENCE_COLLISION"
        );
    }

    /// #180 regression (repair simulation, 03/12/2026): the Z showed a repair
    /// settlement of 209,56 in its sales with none of its 40,56 VAT.
    #[test]
    fn z_counts_repair_vat_of_its_shifts_in_both_builders() {
        // A shift Z is stored once, so every case builds its own database.
        let scenario = |kept_vat_version: Option<i64>| {
            let db = test_db();
            seed_original_currency_report(&db);
            if let Some(version) = kept_vat_version {
                {
                    let conn = db.conn.lock().unwrap();
                    conn.execute(
                        "UPDATE staff_shifts SET repair_projection_version=?1 WHERE id='currency-shift'",
                        params![version],
                    )
                    .unwrap();
                }
                let projection = RepairVatProjection {
                    source: "repair_vat_by_rate_v1".to_string(),
                    staff_shift_id: "currency-shift".to_string(),
                    projection_version: version,
                    by_rate: vec![RepairVatRate {
                        vat_category_code: "gr_standard_24".to_string(),
                        vat_rate_percent: Some(24.0),
                        gross_minor: 20956,
                        vat_minor: 4056,
                    }],
                };
                assert!(store_repair_vat_projection(&db, &projection).unwrap());
            }
            {
                let conn = db.conn.lock().unwrap();
                conn.execute(
                    "UPDATE staff_shifts
                        SET repair_tender_sales=209.56, repair_cash_sales=209.56, repair_card_sales=0,
                            repair_orders_count=1, repair_projection_version=2,
                            repair_projection_synced_at='2026-02-16T12:30:00Z'
                      WHERE id='currency-shift'",
                    [],
                )
                .unwrap();
            }
            let day = build_z_report_for_date(
                &db,
                &serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" }),
                false,
            )
            .unwrap()
            .report_json;
            let shift = generate_z_report(&db, &serde_json::json!({ "shiftId": "currency-shift" }))
                .unwrap()["report"]["reportJson"]
                .clone();
            [day, shift]
        };

        let without = scenario(None);
        for report in &without {
            assert!(
                report["vatBreakdown"]["byRate"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|row| row["vatCategoryCode"] != "gr_standard_24"),
                "a shift without its repair VAT is left out: {report}"
            );
        }
        assert_eq!(
            super::with_repair_vat_cents(
                1234,
                &serde_json::json!({ "vatCents": 900 }),
                &serde_json::json!({ "vatCents": 900 })
            ),
            1234,
            "no repair VAT kept: the Z keeps its own VAT to the cent"
        );
        // VAT kept at version 1, before the tender projection moved on to 2: left out.
        let older = scenario(Some(1));
        for (report, before) in older.iter().zip(&without) {
            assert_eq!(report["vatBreakdown"], before["vatBreakdown"]);
            assert_eq!(
                report["sales"]["taxTotal_cents"],
                before["sales"]["taxTotal_cents"]
            );
        }

        for (report, before) in scenario(Some(2)).iter().zip(&without) {
            let table = &report["vatBreakdown"];
            assert!(
                table["byRate"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!({
                        "vatCategoryCode": "gr_standard_24", "vatRatePercent": 24,
                        "grossCents": 20956, "netCents": 16900, "vatCents": 4056
                    })),
                "{table}"
            );
            let channel = |table: &Value| {
                table["byChannel"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|row| row["channel"] == "other")
                    .cloned()
                    .unwrap_or_else(
                        || serde_json::json!({ "orders": 0, "grossCents": 0, "vatCents": 0 }),
                    )
            };
            let (other, other_before) = (channel(table), channel(&before["vatBreakdown"]));
            assert_eq!(
                other["orders"].as_i64().unwrap(),
                other_before["orders"].as_i64().unwrap() + 1
            );
            assert_eq!(
                other["grossCents"].as_i64().unwrap(),
                other_before["grossCents"].as_i64().unwrap() + 20956
            );
            assert_eq!(
                other["vatCents"].as_i64().unwrap(),
                other_before["vatCents"].as_i64().unwrap() + 4056
            );
            assert_eq!(
                table["vatCents"].as_i64().unwrap(),
                before["vatBreakdown"]["vatCents"].as_i64().unwrap() + 4056
            );
            assert_eq!(
                report["sales"]["taxTotal_cents"].as_i64().unwrap(),
                before["sales"]["taxTotal_cents"].as_i64().unwrap() + 4056,
                "the Z's VAT includes the repair VAT"
            );
        }
    }

    #[test]
    fn repair_reporting_projection_invalidation_marks_stale_evidence_fail_closed() {
        let state = test_db();
        let conn = state.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, role_type, check_in_time, status,
                branch_id, repair_projection_version, repair_projection_synced_at,
                created_at, updated_at
             ) VALUES (
                'repair-invalidate', 'staff-1', 'Tech', 'cashier',
                '2026-08-25T09:00:00Z', 'active', 'branch-1', 4,
                '2026-08-25T10:00:00Z', '2026-08-25T09:00:00Z',
                '2026-08-25T10:00:00Z'
             )",
            [],
        )
        .unwrap();
        drop(conn);

        assert!(invalidate_repair_reporting_projection(&state, Some("repair-invalidate")).unwrap());
        let conn = state.conn.lock().unwrap();
        let evidence: (i64, Option<String>) = conn
            .query_row(
                "SELECT repair_projection_version, repair_projection_synced_at
                   FROM staff_shifts WHERE id='repair-invalidate'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(evidence, (4, None));
    }

    // ------------------------------------------------------------------
    // 16/09/2026 incident regressions.
    //
    // Two bugs, one Z slip: «POS x37» printed inside ΠΛΑΤΦΟΡΜΕΣ, and
    // order-level turnover of €1.636,16 against payment-level €1.105,73 with
    // the report closing without a word.
    // ------------------------------------------------------------------

    #[test]
    fn test_plugin_pos_is_not_reported_as_an_external_platform() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);
        {
            let conn = db.conn.lock().unwrap();
            // 3 in-store orders that the till itself took. `plugin = 'pos'`
            // is an order SOURCE, not a marketplace: these used to print as
            // «POS ×3» next to efood.
            for (index, total_cents) in [(1_i64, 1000_i64), (2, 1500), (3, 2000)] {
                let order_id = format!("ord-pos-{index}");
                conn.execute(
                    "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                        status, order_type, payment_status, staff_shift_id, plugin, sync_status,
                        created_at, updated_at)
                     VALUES (?1, ?1, '[]', ?2, ?3, 'completed', 'takeaway', 'paid', ?4, 'pos',
                             'pending', '2026-02-16T12:00:00Z', '2026-02-16T12:00:00Z')",
                    params![order_id, total_cents as f64 / 100.0, total_cents, shift_id],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                        staff_shift_id, sync_status, created_at, updated_at)
                     VALUES (?1, ?2, 'cash', ?3, ?4, 'completed', ?5, 'pending',
                             '2026-02-16T12:05:00Z', '2026-02-16T12:05:00Z')",
                    params![
                        format!("pay-{order_id}"),
                        order_id,
                        total_cents as f64 / 100.0,
                        total_cents,
                        shift_id
                    ],
                )
                .unwrap();
            }
            // One real platform order, so the section is not merely empty.
            conn.execute(
                "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                    status, order_type, payment_status, plugin, ghost_metadata, sync_status,
                    created_at, updated_at)
                 VALUES ('ord-efood-1', 'EF-1', '[]', 12.10, 1210, 'delivered', 'delivery', 'paid',
                         'efood', '{\"food_delivery\":{\"delivery_provider\":\"platform_delivery\",\"payment_method\":\"online\",\"prepaid\":true}}',
                         'pending', '2026-02-16T12:10:00Z', '2026-02-16T12:10:00Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                    transaction_ref, sync_status, created_at, updated_at)
                 VALUES ('pay-efood-1', 'ord-efood-1', 'other', 12.10, 1210, 'completed',
                         'platform_settlement:online:ord-efood-1', 'pending',
                         '2026-02-16T12:10:30Z', '2026-02-16T12:10:30Z')",
                [],
            )
            .unwrap();
        }

        let payload = serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" });
        let result = generate_z_report_for_date(&db, &payload).expect("generate");
        let report = &result["report"]["reportJson"];

        let platforms = report["sales"]["platforms"]
            .as_array()
            .expect("platforms array");
        let names: Vec<&str> = platforms
            .iter()
            .map(|entry| entry["platform"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(names, vec!["efood"], "only external platforms belong here");
        assert!(
            !names.contains(&"pos"),
            "«POS x37»: the store's own till is not a platform"
        );

        // Same rule in the Orders tab: a POS order carries no platform, so
        // the modal's «Platforms» filter cannot sweep the whole till in.
        let day_orders = report["dayOrders"].as_array().expect("dayOrders");
        for order in day_orders {
            let id = order["id"].as_str().unwrap_or("");
            if id.starts_with("ord-pos-") {
                assert!(
                    order["platform"].is_null(),
                    "POS order {id} must have no platform: {order:?}"
                );
            }
        }
        let efood_row = day_orders
            .iter()
            .find(|order| order["id"] == "ord-efood-1")
            .expect("efood order listed");
        assert_eq!(efood_row["platform"], "efood");
    }

    #[test]
    fn test_unknown_order_source_is_reported_not_filed_under_platforms() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);
        {
            let conn = db.conn.lock().unwrap();
            // `plugin` shares its namespace with payment gateways, analytics
            // and e-commerce integrations. `woocommerce` is catalogued with
            // `supports_order_sync`, so it is the realistic near-term case:
            // a web-shop order must NOT print inside ΠΛΑΤΦΟΡΜΕΣ as though a
            // delivery marketplace had carried it.
            conn.execute(
                "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                    status, order_type, payment_status, staff_shift_id, plugin, sync_status,
                    created_at, updated_at)
                 VALUES ('ord-woo', 'WOO-1', '[]', 24.0, 2400, 'completed', 'takeaway', 'paid', ?1,
                         'woocommerce', 'pending', '2026-02-16T12:00:00Z', '2026-02-16T12:00:00Z')",
                params![shift_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                    staff_shift_id, sync_status, created_at, updated_at)
                 VALUES ('pay-woo', 'ord-woo', 'card', 24.0, 2400, 'completed', ?1, 'pending',
                         '2026-02-16T12:05:00Z', '2026-02-16T12:05:00Z')",
                params![shift_id],
            )
            .unwrap();
            // A real marketplace alongside it, so the section is not just empty.
            conn.execute(
                "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                    status, order_type, payment_status, plugin, ghost_metadata, sync_status,
                    created_at, updated_at)
                 VALUES ('ord-ef', 'EF-1', '[]', 12.10, 1210, 'delivered', 'delivery', 'paid',
                         'efood', '{\"food_delivery\":{\"delivery_provider\":\"platform_delivery\",\"payment_method\":\"online\",\"prepaid\":true}}',
                         'pending', '2026-02-16T12:10:00Z', '2026-02-16T12:10:00Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                    transaction_ref, sync_status, created_at, updated_at)
                 VALUES ('pay-ef', 'ord-ef', 'other', 12.10, 1210, 'completed',
                         'platform_settlement:online:ord-ef', 'pending',
                         '2026-02-16T12:10:30Z', '2026-02-16T12:10:30Z')",
                [],
            )
            .unwrap();
        }

        let payload = serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" });
        let result = generate_z_report_for_date(&db, &payload).expect("generate");
        let report = &result["report"]["reportJson"];

        // Only the marketplace is a platform.
        let names: Vec<&str> = report["sales"]["platforms"]
            .as_array()
            .expect("platforms array")
            .iter()
            .map(|entry| entry["platform"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(names, vec!["efood"]);

        // The unknown source is NAMED, not swallowed.
        let unclassified = report["integrity"]["unclassifiedPlatforms"]
            .as_array()
            .expect("unclassifiedPlatforms array");
        assert_eq!(unclassified.len(), 1, "{unclassified:?}");
        assert_eq!(unclassified[0]["source"], "woocommerce");
        assert_eq!(unclassified[0]["orders"], 1);
        assert_eq!(unclassified[0]["amount"], 24.0);

        // …and it keeps its full weight in BOTH totals: the platform block is
        // a breakdown, never a total. 100.00 fixture + 24.00 + 12.10.
        assert_eq!(report["integrity"]["orderTurnover"], 136.10);
        assert_eq!(report["integrity"]["paymentCoverage"], 136.10);
        assert_eq!(report["integrity"]["reconciled"], true);

        // The Orders tab shows it with no platform, so the «Platforms» filter
        // cannot sweep it in.
        let woo_row = report["dayOrders"]
            .as_array()
            .expect("dayOrders")
            .iter()
            .find(|order| order["id"] == "ord-woo")
            .expect("woocommerce order listed");
        assert!(woo_row["platform"].is_null());
    }

    #[test]
    fn test_z_report_carries_a_reconciliation_block() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                    status, order_type, payment_status, staff_shift_id, plugin, sync_status,
                    created_at, updated_at)
                 VALUES ('ord-clean', 'C-1', '[]', 20.0, 2000, 'completed', 'takeaway', 'paid', ?1,
                         'pos', 'pending', '2026-02-16T12:00:00Z', '2026-02-16T12:00:00Z')",
                params![shift_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                    staff_shift_id, sync_status, created_at, updated_at)
                 VALUES ('pay-clean', 'ord-clean', 'cash', 20.0, 2000, 'completed', ?1, 'pending',
                         '2026-02-16T12:05:00Z', '2026-02-16T12:05:00Z')",
                params![shift_id],
            )
            .unwrap();
        }

        let payload = serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" });
        let result = generate_z_report_for_date(&db, &payload).expect("generate");
        let integrity = &result["report"]["reportJson"]["integrity"];

        // `seed_closed_shift` already seeds 3 fully covered orders worth
        // EUR 100.00 in this window; this test adds EUR 20.00 on top.
        assert_eq!(integrity["reconciled"], true);
        assert_eq!(integrity["blockingFindings"], 0);
        assert_eq!(integrity["orderTurnover"], 120.0);
        assert_eq!(integrity["paymentCoverage"], 120.0);
        assert_eq!(integrity["difference"], 0.0);
        assert_eq!(integrity["uncoveredAmount"], 0.0);
        assert_eq!(integrity["excessAmount"], 0.0);
        // The two sides are reported separately and never summed: efood
        // turnover already sits inside both.
        assert_eq!(
            integrity["orderTurnover"],
            result["report"]["reportJson"]["sales"]["totalSales"]
        );
        assert_eq!(
            integrity["paymentCoverage"],
            result["report"]["reportJson"]["daySummary"]["total"]
        );
    }

    #[test]
    fn test_turnover_and_coverage_agree_on_the_reportable_population() {
        // Review item E (founder, 16/09/2026): the turnover aggregate carries
        // `z_report_reportable_order_expr`; the payment aggregate does NOT.
        // That asymmetry is only safe because both halves of the predicate
        // require the order to have no completed payment row, and the payment
        // aggregate counts only completed rows — so a hidden order contributes
        // zero to both sides.
        //
        // This is the executable proof of that reasoning. Relax either half and
        // coverage starts outrunning turnover (a negative `difference` with no
        // finding behind it), so this test fails first and says what to do.
        // The end-to-end behaviour it protects is pinned by
        // `test_z_report_turnover_excludes_orders_an_earlier_z_already_closed`.
        let open_tab = crate::business_day::open_unsettled_table_tab_expr("o");
        let swept = crate::business_day::paid_order_swept_by_last_z_expr("o", "?4");
        for (name, half) in [
            ("open unsettled tab", &open_tab),
            ("swept by last Z", &swept),
        ] {
            assert!(
                half.contains("NOT EXISTS")
                    && (half.contains("op_tab.status IN ('completed', 'refunded')")
                        || half.contains("op_swept.status = 'completed'")),
                "`{name}` must require \"no completed payment row\", or the payment \
                 aggregate needs the reportable clause (and a ?4 anchor) too: {half}"
            );
        }
        // …and those two really are the whole predicate.
        let expr = crate::business_day::z_report_reportable_order_expr("o", "?4");
        assert_eq!(
            expr,
            format!("(NOT {open_tab} AND NOT {swept})"),
            "a third exclusion would need its own review against the payment side"
        );
        // And the payment aggregate must keep counting only completed rows —
        // the other side of the same argument.
        let zreport_src = include_str!("zreport.rs");
        assert!(
            zreport_src.contains("AND op.status = 'completed'"),
            "the payment aggregate must count only completed rows"
        );
    }

    fn seed_restaurant_refund_reconciliation() -> DbState {
        let db = test_db();
        let shift = seed_closed_shift(&db);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch(
                "DELETE FROM payment_adjustments; DELETE FROM order_payments;
                DELETE FROM orders; DELETE FROM shift_expenses;
                UPDATE staff_shifts SET currency='CHF';
                UPDATE cash_drawer_sessions SET opening_amount=100, opening_amount_cents=10000,
                total_cash_sales=206, total_cash_sales_cents=20600,
                total_card_sales=0, total_card_sales_cents=0,
                total_refunds=87, total_refunds_cents=8700,
                total_expenses=0, total_expenses_cents=0,
                driver_cash_returned=52.5, driver_cash_returned_cents=5250,
                closing_amount=271.5, closing_amount_cents=27150,
                expected_amount=271.5, expected_amount_cents=27150;",
            )
            .unwrap();
            // Same ledger shape and amounts as the two-waiter restaurant run.
            // Five returned checks, six retained checks, thirteen receipts.
            for (index, amounts) in [
                vec![1050],
                vec![4500],
                vec![1050],
                vec![1050],
                vec![1050],
                vec![600, 2550],
                vec![1050],
                vec![1050, 5600],
                vec![4200],
                vec![1050],
                vec![1050],
            ]
            .iter()
            .enumerate()
            {
                let order = format!("restaurant-{index}");
                let total: i64 = amounts.iter().sum();
                conn.execute("INSERT INTO orders(id,order_number,items,total_amount,total_amount_cents,
                    status,order_type,payment_status,staff_shift_id,branch_id,currency,sync_status,created_at,updated_at)
                    VALUES(?1,?1,'[]',?2,?3,'completed','dine-in',?4,?5,'branch-1','CHF','synced',
                    '2026-02-16T12:00:00Z','2026-02-16T12:00:00Z')",
                    params![order,total as f64/100.0,total,if index<5 {"pending"}else{"paid"},shift]).unwrap();
                for (part, cents) in amounts.iter().enumerate() {
                    let payment = format!("receipt-{index}-{part}");
                    conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,
                        staff_shift_id,currency,created_at,updated_at) VALUES(?1,?2,'cash',?3,?4,?5,?6,'CHF',
                        '2026-02-16T12:05:00Z','2026-02-16T12:05:00Z')",
                        params![payment,order,*cents as f64/100.0,cents,if index<5 {"refunded"}else{"completed"},shift]).unwrap();
                    if index < 5 {
                        let returns = if index == 0 {
                            vec![400, 650]
                        } else {
                            vec![*cents]
                        };
                        for (refund_part, returned) in returns.iter().enumerate() {
                            conn.execute("INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,
                                amount,amount_cents,reason,sync_state,created_at,updated_at)
                                VALUES(?1,?2,?3,'refund',?4,?5,'restaurant regression','applied','2026-02-16T13:00:00Z','2026-02-16T13:00:00Z')",
                                params![format!("refund-{index}-{refund_part}"),payment,order,*returned as f64/100.0,returned]).unwrap();
                        }
                    }
                }
            }
            // These are settled table checks, like the captured restaurant run.
            conn.execute(
                "UPDATE orders SET table_number=id WHERE id LIKE 'restaurant-%'",
                [],
            )
            .unwrap();
        }
        db
    }

    fn restaurant_refund_explanation(db: &DbState) -> (i64, i64) {
        load_reconciliation_explanations(
            &db.conn.lock().unwrap(),
            "branch-1",
            "2026-02-16T00:00:00Z",
            Some("2026-02-16T23:59:59Z"),
            LowerBoundMode::Inclusive,
            None,
        )
        .unwrap()
    }

    #[test]
    fn test_restaurant_refunded_receipts_explain_87_without_changing_money() {
        let db = seed_restaurant_refund_reconciliation();
        let result = generate_z_report_for_date(
            &db,
            &serde_json::json!({"branchId":"branch-1","date":"2026-02-16"}),
        )
        .unwrap();
        let report = &result["report"]["reportJson"];
        assert_eq!(report["sales"]["totalSales_cents"], 25850);
        assert_eq!(report["daySummary"]["total_cents"], 17150);
        assert_eq!(result["report"]["refundsTotal"], 87.0);
        assert_eq!(report["cashDrawer"]["expected_cents"], 27150);
        assert_eq!(report["integrity"]["refundedOrders"]["orders"], 5);
        assert_eq!(report["integrity"]["explainedDifference_cents"], 8700);
        assert_eq!(report["integrity"]["unexplainedDifference_cents"], 0);
        assert_eq!(
            report["integrity"]["reconciled"], true,
            "{}",
            report["integrity"]
        );
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*),SUM(amount_cents) FROM order_payments",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            )
            .unwrap(),
            (13, 25850)
        );
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*),SUM(amount_cents) FROM payment_adjustments",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            )
            .unwrap(),
            (6, 8700)
        );
    }

    #[test]
    fn test_restaurant_refunded_receipt_explanation_keeps_missing_money_visible() {
        let db = seed_restaurant_refund_reconciliation();
        // A missing CHF 6 split portion must not disappear behind other refunds.
        db.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM order_payments WHERE id='receipt-5-0'", [])
            .unwrap();
        let result = generate_z_report_for_date(
            &db,
            &serde_json::json!({"branchId":"branch-1","date":"2026-02-16"}),
        )
        .unwrap();
        let integrity = &result["report"]["reportJson"]["integrity"];
        assert_eq!(integrity["explainedDifference_cents"], 8700);
        assert_eq!(integrity["unexplainedDifference_cents"], 600);
        assert_eq!(integrity["reconciled"], false);
        assert!(integrity["blockingFindings"].as_i64().unwrap() > 0);
    }

    #[test]
    fn test_restaurant_refunded_receipt_explanation_requires_linked_money_proof() {
        let db = seed_restaurant_refund_reconciliation();
        // A status alone cannot explain a receipt's missing portion.
        db.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM payment_adjustments WHERE id='refund-0-1'", [])
            .unwrap();
        assert_eq!(restaurant_refund_explanation(&db), (5, 8050));
        // Nor can a local fabricated reconstructed receipt act as canonical proof.
        db.conn.lock().unwrap().execute("UPDATE order_payments SET payment_origin='sync_reconstructed',remote_payment_id=NULL WHERE id='receipt-1-0'",[]).unwrap();
        assert_eq!(restaurant_refund_explanation(&db), (4, 3550));
    }

    #[test]
    fn test_restaurant_refunded_receipt_explanation_does_not_double_count() {
        let db = seed_restaurant_refund_reconciliation();
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE orders SET status='refunded' WHERE id='restaurant-0'",
                [],
            )
            .unwrap();
        assert_eq!(restaurant_refund_explanation(&db), (5, 8700));
        // Partial adjustment on a still-completed receipt is still in gross coverage.
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE order_payments SET status='completed' WHERE id='receipt-1-0'",
                [],
            )
            .unwrap();
        assert_eq!(restaurant_refund_explanation(&db), (4, 4200));
    }

    #[test]
    fn test_restaurant_refunded_receipt_explanation_uses_report_scope() {
        for mutation in [
            "branch_id='foreign'",
            "is_ghost=1",
            "is_test=1",
            "order_context='repair_settlement'",
            "status='cancelled'",
            "created_at='2026-02-17T12:00:00Z',updated_at='2026-02-17T12:00:00Z'",
        ] {
            let db = seed_restaurant_refund_reconciliation();
            db.conn
                .lock()
                .unwrap()
                .execute(
                    &format!("UPDATE orders SET {mutation} WHERE id='restaurant-1'"),
                    [],
                )
                .unwrap();
            assert_eq!(restaurant_refund_explanation(&db), (4, 4200), "{mutation}");
        }
    }

    #[test]
    fn test_a_legitimate_refund_is_not_a_financial_integrity_gap() {
        // Review item C (founder, 16/09/2026): «order fully paid -> refund
        // €0,70 -> otherwise completely healthy day». A normal refund must not
        // be presented as a financial-integrity gap.
        let db = test_db();
        let shift_id = seed_closed_shift(&db);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                    status, order_type, payment_status, staff_shift_id, plugin, sync_status,
                    created_at, updated_at)
                 VALUES ('ord-refund-070', 'R-070', '[]', 12.00, 1200, 'completed', 'takeaway',
                         'paid', ?1, 'pos', 'pending',
                         '2026-02-16T12:00:00Z', '2026-02-16T12:00:00Z')",
                params![shift_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                    staff_shift_id, sync_status, created_at, updated_at)
                 VALUES ('pay-refund-070', 'ord-refund-070', 'card', 12.00, 1200, 'completed', ?1,
                         'pending', '2026-02-16T12:05:00Z', '2026-02-16T12:05:00Z')",
                params![shift_id],
            )
            .unwrap();
            // The €0,70 refund, as a payment adjustment — the normal shape.
            conn.execute(
                "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type,
                    amount, amount_cents, reason, sync_state, created_at, updated_at)
                 VALUES ('adj-070', 'pay-refund-070', 'ord-refund-070', 'refund', 0.70, 70,
                         'wrong side order', 'pending',
                         '2026-02-16T12:30:00Z', '2026-02-16T12:30:00Z')",
                [],
            )
            .unwrap();
        }

        let payload = serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" });
        let result = generate_z_report_for_date(&db, &payload).expect("generate");
        let integrity = &result["report"]["reportJson"]["integrity"];

        // The day is healthy: no finding, nothing unexplained, not red.
        assert_eq!(integrity["reconciled"], true);
        assert_eq!(integrity["blockingFindings"], 0);
        assert_eq!(integrity["unexplainedDifference"], 0.0);
        assert_eq!(
            integrity["findings"].as_array().map(Vec::len),
            Some(0),
            "a refund is not a payment-integrity finding: {:?}",
            integrity["findings"]
        );

        // The refund itself is still reported — on the refunds line, where it
        // belongs — so nothing is hidden. €10,00 is `seed_closed_shift`'s own
        // refund adjustment; €0,70 is this fixture's.
        assert_eq!(result["report"]["refundsTotal"], 10.70);
    }

    #[test]
    fn test_a_refunded_order_is_explained_not_reported_as_missing_money() {
        // The other refund shape: the ORDER's status becomes 'refunded'. Such
        // an order stays in turnover (gross) but is excluded from the payment
        // side on purpose, which used to leave a non-zero difference painted
        // red with no finding behind it.
        let db = test_db();
        let shift_id = seed_closed_shift(&db);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                    status, order_type, payment_status, staff_shift_id, plugin, sync_status,
                    created_at, updated_at)
                 VALUES ('ord-fully-refunded', 'FR-1', '[]', 15.00, 1500, 'refunded', 'takeaway',
                         'refunded', ?1, 'pos', 'pending',
                         '2026-02-16T12:00:00Z', '2026-02-16T12:00:00Z')",
                params![shift_id],
            )
            .unwrap();
        }

        let payload = serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" });
        let result = generate_z_report_for_date(&db, &payload).expect("generate");
        let integrity = &result["report"]["reportJson"]["integrity"];

        // The raw arithmetic still shows the €15 …
        assert_eq!(integrity["difference"], 15.0);
        // … but it is ACCOUNTED FOR, not a gap.
        assert_eq!(integrity["explainedDifference"], 15.0);
        assert_eq!(integrity["unexplainedDifference"], 0.0);
        assert_eq!(integrity["refundedOrders"]["orders"], 1);
        assert_eq!(integrity["refundedOrders"]["amount"], 15.0);
        assert_eq!(integrity["reconciled"], true);
        assert_eq!(integrity["blockingFindings"], 0);
    }

    #[test]
    fn test_a_real_missing_payment_is_still_unexplained_and_blocking() {
        // The guard rail on the two tests above: explaining refunds must not
        // become a way to excuse a genuine gap.
        let db = test_db();
        let shift_id = seed_closed_shift(&db);
        {
            let conn = db.conn.lock().unwrap();
            // One legitimately refunded order …
            conn.execute(
                "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                    status, order_type, payment_status, staff_shift_id, plugin, sync_status,
                    created_at, updated_at)
                 VALUES ('ord-refunded', 'FR-2', '[]', 15.00, 1500, 'refunded', 'takeaway',
                         'refunded', ?1, 'pos', 'pending',
                         '2026-02-16T12:00:00Z', '2026-02-16T12:00:00Z')",
                params![shift_id],
            )
            .unwrap();
            // … and one genuinely missing payment.
            conn.execute(
                "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                    status, order_type, payment_status, staff_shift_id, plugin, sync_status,
                    created_at, updated_at)
                 VALUES ('ord-really-missing', 'RM-1', '[]', 9.40, 940, 'completed', 'takeaway',
                         'paid', ?1, 'pos', 'pending',
                         '2026-02-16T13:00:00Z', '2026-02-16T13:00:00Z')",
                params![shift_id],
            )
            .unwrap();
        }

        let payload = serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" });
        let result = generate_z_report_for_date(&db, &payload).expect("generate");
        let integrity = &result["report"]["reportJson"]["integrity"];

        assert_eq!(integrity["explainedDifference"], 15.0);
        // The refund is explained; the missing EUR 9,40 is NOT.
        assert_eq!(integrity["unexplainedDifference"], 9.40);
        assert_eq!(integrity["reconciled"], false);
        assert_eq!(integrity["blockingFindings"], 1);
        assert_eq!(integrity["findings"][0]["orderId"], "ord-really-missing");
    }

    #[test]
    fn test_z_report_names_a_paid_order_with_no_payment_and_refuses_to_close() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);
        {
            let conn = db.conn.lock().unwrap();
            // Covered order — the day is not empty.
            conn.execute(
                "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                    status, order_type, payment_status, staff_shift_id, plugin, sync_status,
                    created_at, updated_at)
                 VALUES ('ord-ok', 'OK-1', '[]', 20.0, 2000, 'completed', 'takeaway', 'paid', ?1,
                         'pos', 'pending', '2026-02-16T12:00:00Z', '2026-02-16T12:00:00Z')",
                params![shift_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                    staff_shift_id, sync_status, created_at, updated_at)
                 VALUES ('pay-ok', 'ord-ok', 'cash', 20.0, 2000, 'completed', ?1, 'pending',
                         '2026-02-16T12:05:00Z', '2026-02-16T12:05:00Z')",
                params![shift_id],
            )
            .unwrap();
            // The incident shape: paid on the order row, absent from the ledger.
            conn.execute(
                "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                    status, order_type, payment_status, staff_shift_id, plugin, sync_status,
                    created_at, updated_at)
                 VALUES ('ord-ghost-paid', 'GP-1', '[]', 10.43, 1043, 'completed', 'takeaway',
                         'paid', ?1, 'pos', 'pending', '2026-02-16T12:30:00Z', '2026-02-16T12:30:00Z')",
                params![shift_id],
            )
            .unwrap();
        }

        let payload = serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" });
        let result = generate_z_report_for_date(&db, &payload).expect("generate");
        let integrity = &result["report"]["reportJson"]["integrity"];

        assert_eq!(integrity["reconciled"], false);
        assert_eq!(integrity["blockingFindings"], 1);
        assert_eq!(integrity["uncoveredAmount"], 10.43);
        // Order side counts it, payment side does not — exactly the shape of
        // the EUR 531,13 gap, now stated on the report instead of hidden
        // inside it. (EUR 100.00 of that turnover is the shared fixture's own
        // fully covered orders.)
        assert_eq!(integrity["orderTurnover"], 130.43);
        assert_eq!(integrity["paymentCoverage"], 120.0);
        assert_eq!(integrity["difference"], 10.43);

        let findings = integrity["findings"].as_array().expect("findings");
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0]["orderId"], "ord-ghost-paid");
        assert_eq!(findings[0]["reasonCode"], "missing_local_payment_row");
        assert_eq!(findings[0]["severity"], "blocking");

        // And the day must not close over it.
        let blockers = unsettled_payment_blockers(&db, &payload).expect("closeout blockers");
        assert!(
            blockers.iter().any(|b| b.order_id == "ord-ghost-paid"),
            "the closeout gate must see the same order the report names"
        );
        assert!(
            unsettled_payment_blocker_message(&blockers).is_some(),
            "a real inconsistency must produce an operator-facing blocker"
        );
    }

    #[test]
    fn test_z_report_turnover_excludes_orders_an_earlier_z_already_closed() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);
        {
            let conn = db.conn.lock().unwrap();
            // Mark a Z as already run — this is what makes the rollover's
            // payment-row deletion legitimate history.
            crate::db::set_setting(
                &conn,
                "system",
                "last_z_report_timestamp",
                "2026-02-16T04:00:00Z",
            )
            .unwrap();
            // Today's real order.
            conn.execute(
                "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                    status, order_type, payment_status, staff_shift_id, plugin, sync_status,
                    created_at, updated_at)
                 VALUES ('ord-today', 'T-1', '[]', 20.0, 2000, 'completed', 'takeaway', 'paid', ?1,
                         'pos', 'pending', '2026-02-16T12:00:00Z', '2026-02-16T12:00:00Z')",
                params![shift_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                    staff_shift_id, sync_status, created_at, updated_at)
                 VALUES ('pay-today', 'ord-today', 'cash', 20.0, 2000, 'completed', ?1, 'pending',
                         '2026-02-16T12:05:00Z', '2026-02-16T12:05:00Z')",
                params![shift_id],
            )
            .unwrap();
            // A paid order from the CLOSED day whose payment rows the
            // rollover deleted, with `updated_at` dragged back into the open
            // window by a routine remote-snapshot refresh. This is the shape
            // that inflated turnover while staying exempt from the gate.
            conn.execute(
                "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                    status, order_type, payment_status, staff_shift_id, plugin, sync_status,
                    created_at, updated_at)
                 VALUES ('ord-yesterday', 'Y-1', '[]', 31.13, 3113, 'completed', 'takeaway', 'paid',
                         ?1, 'pos', 'pending', '2026-02-15T20:00:00Z', '2026-02-16T12:40:00Z')",
                params![shift_id],
            )
            .unwrap();
        }

        let payload = serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" });
        let result = generate_z_report_for_date(&db, &payload).expect("generate");
        let report = &result["report"]["reportJson"];
        let integrity = &report["integrity"];

        // Turnover and coverage now describe ONE population…
        // (EUR 100.00 of both is the shared fixture's own covered orders.)
        assert_eq!(integrity["orderTurnover"], 120.0);
        assert_eq!(integrity["paymentCoverage"], 120.0);
        assert_eq!(integrity["reconciled"], true);
        // …and the held-back order is reported rather than silently dropped.
        assert_eq!(integrity["carriedOverFromClosedDays"]["orders"], 1);
        assert_eq!(integrity["carriedOverFromClosedDays"]["amount"], 31.13);
        assert!(
            !report["dayOrders"]
                .as_array()
                .expect("dayOrders")
                .iter()
                .any(|order| order["id"] == "ord-yesterday"),
            "a closed day's order must not be listed in the open day"
        );
    }
    /// A 20.00 cash order paid once, plus a second 20.00 card taken on it
    /// after it was already paid and set aside (B1, fix review 30/09/2026).
    fn seed_order_with_set_aside_payment(db: &DbState, shift_id: &str) {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                status, order_type, payment_status, staff_shift_id, plugin, sync_status,
                created_at, updated_at)
             VALUES ('ord-dup', 'D-1', '[]', 20.0, 2000, 'completed', 'takeaway', 'paid', ?1,
                     'pos', 'pending', '2026-02-16T12:00:00Z', '2026-02-16T12:00:00Z')",
            params![shift_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                staff_shift_id, sync_status, created_at, updated_at)
             VALUES ('pay-dup-cash', 'ord-dup', 'cash', 20.0, 2000, 'completed', ?1, 'pending',
                     '2026-02-16T12:05:00Z', '2026-02-16T12:05:00Z')",
            params![shift_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                staff_shift_id, sync_status, created_at, updated_at)
             VALUES ('pay-dup-card', 'ord-dup', 'card', 20.0, 2000, 'completed', ?1, 'pending',
                     '2026-02-16T12:06:00Z', '2026-02-16T12:06:00Z')",
            params![shift_id],
        )
        .unwrap();
        crate::payment_review::set_aside_already_paid_payment(
            &conn,
            "pay-dup-card",
            Some("srv-cash"),
            "2026-02-16T12:07:00Z",
        )
        .unwrap();
    }

    #[test]
    fn the_z_lists_a_set_aside_payment_with_no_difference_and_counts_it_nowhere() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);
        seed_order_with_set_aside_payment(&db, &shift_id);

        let payload = serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" });
        let result = generate_z_report_for_date(&db, &payload).expect("generate");
        let report = &result["report"]["reportJson"];
        let integrity = &report["integrity"];

        // The shared fixture's 100.00 plus the 20.00 order, paid once.
        assert_eq!(integrity["orderTurnover"], 120.0);
        assert_eq!(
            integrity["paymentCoverage"], 120.0,
            "the set-aside card is not money"
        );
        assert_eq!(report["daySummary"]["total"], 120.0);
        assert_eq!(
            integrity["excessAmount"], 0.0,
            "and not an overpayment either"
        );
        assert_eq!(integrity["reconciled"], false, "the day needs a decision");
        let findings = integrity["findings"].as_array().expect("findings");
        let review: Vec<&serde_json::Value> = findings
            .iter()
            .filter(|finding| finding["reasonCode"] == "payments_need_review")
            .collect();
        assert_eq!(review.len(), 1);
        assert_eq!(review[0]["differenceCents"], 0);
        assert_eq!(review[0]["orderNumber"], "D-1");
        assert_eq!(review[0]["reviewPayment"]["paymentId"], "pay-dup-card");
        assert_eq!(review[0]["reviewPayment"]["method"], "card");
        assert_eq!(
            review[0]["reviewPayment"]["takenAt"],
            "2026-02-16T12:06:00Z"
        );
    }

    #[test]
    fn resolved_set_aside_payment_stays_out_of_tender_reconciliation() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);
        seed_order_with_set_aside_payment(&db, &shift_id);
        let conn = db.conn.lock().unwrap();
        let totals = || {
            load_tender_reconciliation(
                &conn,
                "op.order_id = 'ord-dup'",
                [],
                "pa.order_id = 'ord-dup'",
                [],
                (0.0, 0.0, 0.0, 0),
            )
            .unwrap()
        };
        let before = totals();
        assert_eq!(before.0["totals"]["receivedCents"], 2000);
        assert_eq!(before.0["totals"]["keptCents"], 2000);
        assert_eq!(before.1, ["pay-dup-cash"]);
        crate::payment_review::resolve_set_aside_payment_in_connection(
            &conn,
            "pay-dup-card",
            Some("staff-1"),
            "2026-02-16T22:00:00Z",
        )
        .unwrap();
        assert_eq!(totals(), before);

        // A genuine receipt voided later still belongs in the gross receipts.
        conn.execute(
            "UPDATE order_payments SET status = 'voided' WHERE id = 'pay-dup-cash'",
            [],
        )
        .unwrap();
        assert_eq!(totals(), before);
    }

    #[test]
    fn the_day_rollover_refuses_while_a_set_aside_payment_is_unresolved() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);
        seed_order_with_set_aside_payment(&db, &shift_id);

        let refused = apply_local_day_rollover(&db, "2026-02-16", "2026-02-16T23:59:59Z")
            .expect_err("the cleanup never deletes the only record of money to give back");
        assert!(refused.contains("payments_need_review"), "{refused}");
        {
            let conn = db.conn.lock().unwrap();
            let kept: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM order_payments WHERE id = 'pay-dup-card'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(kept, 1, "rolled back whole");
            assert!(
                crate::business_day::stored_period_start(&conn).is_none(),
                "the day did not close"
            );
            crate::payment_review::resolve_set_aside_payment_in_connection(
                &conn,
                "pay-dup-card",
                Some("staff-1"),
                "2026-02-16T22:00:00Z",
            )
            .unwrap();
        }

        let cleared = apply_local_day_rollover(&db, "2026-02-16", "2026-02-16T23:59:59Z")
            .expect("once resolved, the day closes");
        assert_eq!(cleared["order_payments"], 5);
    }

    /// A card charged on this till whose payment could not be saved holds the
    /// day close: the cleanup never deletes the order its record replays onto
    /// (fix review 30/09/2026, Android `finalizeEndOfDay`).
    #[test]
    fn the_day_rollover_refuses_while_a_charged_payment_is_not_saved() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);
        seed_order_with_set_aside_payment(&db, &shift_id);
        {
            let conn = db.conn.lock().unwrap();
            crate::payment_review::resolve_set_aside_payment_in_connection(
                &conn,
                "pay-dup-card",
                Some("staff-1"),
                "2026-02-16T22:00:00Z",
            )
            .unwrap();
            let entry = crate::unsaved_payments::UnsavedChargedPayment::for_payment(
                "ord-dup",
                &serde_json::json!({
                    "orderId": "ord-dup",
                    "method": "card",
                    "amount": 4.0,
                    "transactionRef": "txn-not-saved",
                    "terminalApproved": true,
                }),
                None,
                "2026-02-16T12:30:00Z",
            )
            .unwrap();
            crate::unsaved_payments::record(&conn, &entry).unwrap();
        }

        let refused = apply_local_day_rollover(&db, "2026-02-16", "2026-02-16T23:59:59Z")
            .expect_err("the record is the only trace of money the customer paid");
        assert!(refused.contains("payments_not_saved"), "{refused}");
        {
            let conn = db.conn.lock().unwrap();
            let orders: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM orders WHERE id = 'ord-dup'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(orders, 1, "rolled back whole");
            assert_eq!(
                crate::unsaved_payments::resolve_in_connection(
                    &conn,
                    "terminal-card:txn-not-saved",
                    Some("staff-1"),
                    "2026-02-16T22:30:00Z",
                )
                .unwrap()
                .as_str(),
                "resolved"
            );
        }

        apply_local_day_rollover(&db, "2026-02-16", "2026-02-16T23:59:59Z")
            .expect("once resolved, the day closes");
    }

    /// The card was set aside on another cashier's shift. It is money
    /// nowhere, so that shift's section neither lists the order nor counts
    /// its total: the order stays with the shift that sold it.
    #[test]
    fn a_set_aside_payment_never_puts_the_order_in_the_section_of_the_shift_that_took_it() {
        let db = test_db();
        let shift_id = seed_closed_shift(&db);
        seed_order_with_set_aside_payment(&db, &shift_id);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO staff_shifts (
                    id, staff_id, staff_name, branch_id, terminal_id, role_type,
                    opening_cash_amount, opening_cash_amount_cents,
                    check_in_time, check_out_time, status, calculation_version,
                    sync_status, created_at, updated_at
                 ) VALUES (
                    'shift-zr-2', 'staff-2', 'Second cashier', 'branch-1', 'term-1', 'cashier',
                    0.0, 0,
                    '2026-02-16T10:00:00Z', '2026-02-16T17:00:00Z', 'closed', 2,
                    'pending', '2026-02-16T17:00:00Z', '2026-02-16T17:00:00Z'
                 )",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE order_payments SET staff_shift_id = 'shift-zr-2' WHERE id = 'pay-dup-card'",
                [],
            )
            .unwrap();
        }

        let payload = serde_json::json!({ "branchId": "branch-1", "date": "2026-02-16" });
        let result = generate_z_report_for_date(&db, &payload).expect("generate");
        let staff_reports = result["report"]["reportJson"]["staffReports"]
            .as_array()
            .expect("staffReports");
        let section = |shift: &str| {
            staff_reports
                .iter()
                .find(|report| report["staffShiftId"] == shift)
                .unwrap_or_else(|| panic!("a section for {shift}: {staff_reports:?}"))
        };
        let second = section("shift-zr-2");
        assert_eq!(second["orders"]["count"], 0, "{second}");
        assert_eq!(second["orders"]["totalAmount"], 0.0);
        assert_eq!(second["ordersDetails"].as_array().map(Vec::len), Some(0));
        let first = section(&shift_id);
        assert_eq!(
            first["orders"]["count"], 4,
            "the order stays with the shift that sold it"
        );
    }
}

/// Field incident 29/09/2026 (Le Petit Paris): the Z was held by fiscal rows
/// of a store with no fiscal plugin, through a guard that checked today's
/// UTC date and answered in English. On the desktop that guard only ran in a
/// command the renderer never calls. These pin the window the guard checks,
/// the inactive bypass, the typed refusal and the support evidence.
#[cfg(test)]
mod fiscal_closeout_tests {
    use super::*;
    use crate::fiscal::active_cache;
    use rusqlite::Connection;

    fn test_db() -> DbState {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )
        .expect("set pragmas");
        db::run_migrations_for_test(&conn);
        DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        }
    }

    fn seed_fiscal(conn: &Connection, id: &str, branch_id: &str, created_at: &str, status: &str) {
        conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id, created_at,
                 attempts, status, error_message, module_type, conflict_strategy
             ) VALUES (?1, 'fiscal_submission', ?2, 'INSERT', ?3, 'org-1', ?4,
                 3, ?5, 'HTTP_400_CLIENT_ERROR: Invalid FiscalReceiptInput', 'fiscal', 'last-write-wins')",
            params![
                id,
                format!("order-{id}"),
                serde_json::json!({
                    "branchId": branch_id,
                    "orderId": format!("order-{id}"),
                    "receiptNumber": format!("R-{id}"),
                })
                .to_string(),
                created_at,
                status
            ],
        )
        .expect("seed fiscal row");
    }

    /// The previous Z closed the 28/09 business day at 29/09 05:00Z.
    fn close_previous_day(conn: &Connection) {
        db::set_setting(
            conn,
            "system",
            "last_z_report_timestamp",
            "2026-09-29T05:00:00+00:00",
        )
        .expect("store previous cutoff");
    }

    #[test]
    #[serial_test::serial]
    fn the_z_submission_is_held_by_its_own_windows_fiscal_receipts_only() {
        active_cache::reset_for_tests();
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            close_previous_day(&conn);
            // The day's own receipts (one after midnight UTC).
            seed_fiscal(
                &conn,
                "in-1",
                "branch-lpp",
                "2026-09-29T11:50:03.140276+00:00",
                "pending",
            );
            seed_fiscal(
                &conn,
                "in-2",
                "branch-lpp",
                "2026-09-30T01:15:00Z",
                "failed",
            );
            // Receipts of the day the previous Z already closed, and another
            // branch's receipt: neither belongs to this Z.
            seed_fiscal(
                &conn,
                "before",
                "branch-lpp",
                "2026-09-28T20:00:00Z",
                "pending",
            );
            seed_fiscal(
                &conn,
                "other",
                "branch-other",
                "2026-09-29T12:00:00Z",
                "pending",
            );
        }
        let payload = serde_json::json!({ "branchId": "branch-lpp" });

        let response = fiscal_close_blocked_response(&db, &payload)
            .expect("guard runs")
            .expect("the window's receipts hold the Z");
        assert_eq!(response["errorCode"], "FISCAL_CLOSE_BLOCKED");
        assert_eq!(response["count"], 2);
        assert_eq!(response["periodStartAt"], "2026-09-29T05:00:00+00:00");
        assert_eq!(response["activeVerdict"], "unknown", "unknown fails closed");
        assert_eq!(response["fiscalRows"].as_array().map(Vec::len), Some(2));
        assert!(
            response["businessDay"]
                .as_str()
                .is_some_and(|day| day.len() == 10),
            "the refusal names the report's business day: {response}"
        );

        // The preview shows the same blocker before the cashier confirms.
        let preview = fiscal_queue_blockers_for_closeout(&db, &payload).expect("preview blockers");
        assert!(preview.blocking);
        assert_eq!(preview.count, 2);

        // A branch the server reports as fiscally inactive closes; the rows
        // stay queued (nothing deleted client-side).
        active_cache::update("branch-lpp", false);
        assert_eq!(fiscal_close_blocked_response(&db, &payload).unwrap(), None);
        let preview = fiscal_queue_blockers_for_closeout(&db, &payload).expect("preview blockers");
        assert!(!preview.blocking);
        assert_eq!(preview.count, 2, "the evidence is still reported");
        let queued: i64 = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue WHERE module_type = 'fiscal'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(queued, 4);
        active_cache::reset_for_tests();
    }

    #[test]
    #[serial_test::serial]
    fn a_terminal_without_a_branch_is_not_held_by_rows_it_cannot_match() {
        active_cache::reset_for_tests();
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            seed_fiscal(
                &conn,
                "orphan",
                "branch-lpp",
                "2026-09-29T11:50:00Z",
                "pending",
            );
        }
        // No branch in the payload and no terminal credential in tests.
        let payload = serde_json::json!({ "branchId": "" });
        if resolve_closeout_branch_id(&payload).trim().is_empty() {
            assert_eq!(fiscal_close_blocked_response(&db, &payload).unwrap(), None);
        }
    }

    #[test]
    fn the_last_closeout_attempt_keeps_the_typed_code_and_bounded_text() {
        let at = "2026-09-29T16:38:14Z";
        let blocked = zreport_attempt(
            "fiscal_guard",
            Ok(serde_json::json!({
                "success": false,
                "errorCode": "FISCAL_CLOSE_BLOCKED",
                "message": "Cannot close day: 2 fiscal receipt(s) of 2026-09-29 have not been sent to the tax authority yet.",
            })),
            at,
        );
        assert_eq!(blocked.code, "FISCAL_CLOSE_BLOCKED");
        assert_eq!(blocked.stage, "fiscal_guard");
        assert!(blocked
            .message
            .as_deref()
            .is_some_and(|m| m.contains("2026-09-29")));

        let submitted = zreport_attempt(
            "submitted",
            Ok(serde_json::json!({ "success": true, "localDayClosed": true })),
            at,
        );
        assert_eq!(
            (submitted.code.as_str(), submitted.message),
            ("SUBMITTED", None)
        );

        let failed = zreport_attempt(
            "pre_z_sync",
            Err("Cannot close day: pre-Z-report sync failed: PARITY_SYNC_PARTIAL".to_string()),
            at,
        );
        assert_eq!(failed.code, "ERROR");
        assert_eq!(failed.stage, "pre_z_sync");

        let unlabelled = zreport_attempt(
            "sync_blocked",
            Ok(serde_json::json!({ "success": false })),
            at,
        );
        assert_eq!(unlabelled.code, "BLOCKED");
    }

    fn zreport_attempt(stage: &str, result: Result<Value, String>, at: &str) -> CloseoutAttempt {
        closeout_attempt_from_result(stage, &result, at)
    }

    #[test]
    #[serial_test::serial]
    fn closeout_readiness_carries_the_fiscal_evidence_and_the_last_attempt() {
        active_cache::reset_for_tests();
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            close_previous_day(&conn);
            seed_fiscal(
                &conn,
                "in-1",
                "branch-lpp",
                "2026-09-29T11:50:03Z",
                "pending",
            );
            seed_fiscal(&conn, "old", "branch-lpp", "2026-09-27T11:00:00Z", "failed");
        }
        let payload = serde_json::json!({ "branchId": "branch-lpp" });

        let before = get_closeout_readiness_snapshot(&db, &payload).expect("readiness");
        assert_eq!(before["lastCloseoutAttempt"]["status"], "not_collected");
        let fiscal = &before["fiscalQueueBlockers"];
        assert_eq!(fiscal["count"], 2, "every queued fiscal row of the branch");
        assert_eq!(fiscal["forReportDate"], 1, "the rows the guard counts");
        assert_eq!(fiscal["activeVerdict"], "unknown");
        assert_eq!(fiscal["wouldBlockClose"], true);
        assert_eq!(fiscal["rows"][0]["attempts"], 3);
        assert_eq!(
            fiscal["rows"][0]["maxRetries"],
            crate::sync_queue::MAX_RETRY_ATTEMPTS
        );
        assert!(fiscal["rows"][0].get("data").is_none(), "never the payload");

        {
            let conn = db.conn.lock().unwrap();
            record_last_closeout_attempt(
                &conn,
                &CloseoutAttempt {
                    at: "2026-09-29T16:38:14Z".to_string(),
                    stage: "fiscal_guard".to_string(),
                    code: "FISCAL_CLOSE_BLOCKED".to_string(),
                    message: Some("Cannot close day: 1 fiscal receipt(s)".to_string()),
                },
            )
            .expect("record attempt");
        }
        let after = get_closeout_readiness_snapshot(&db, &payload).expect("readiness");
        assert_eq!(after["lastCloseoutAttempt"]["code"], "FISCAL_CLOSE_BLOCKED");
        assert_eq!(after["lastCloseoutAttempt"]["stage"], "fiscal_guard");
        assert_eq!(after["lastCloseoutAttempt"]["at"], "2026-09-29T16:38:14Z");
        active_cache::reset_for_tests();
    }
}

/// Release 1.4.124 (06/10/2026): a Z never erases money that has not reached
/// the server, and the day close keeps recent print evidence.
#[cfg(test)]
mod money_closeout_tests {
    use super::*;
    use rusqlite::Connection;

    fn test_db() -> DbState {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )
        .expect("set pragmas");
        db::run_migrations_for_test(&conn);
        crate::sync_queue::create_tables(&conn).expect("parity queue");
        // The closeout gate resolves the branch through the credential
        // store; never the real keyring of this machine.
        db::set_setting(&conn, "terminal", "__ignore_keyring", "1").expect("hermetic keyring");
        DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        }
    }

    fn hours_ago(hours: i64) -> String {
        (Utc::now() - chrono::Duration::hours(hours)).to_rfc3339_opts(SecondsFormat::Millis, true)
    }

    /// The 06/10/2026 incident shape: a card payment, then a manual
    /// cancellation's refund of it whose sync is still queued.
    fn seed_cancelled_order_with_queued_refund(conn: &Connection) -> String {
        let at = hours_ago(2);
        conn.execute(
            "INSERT INTO orders (id, supabase_id, order_number, items, total_amount,
                                 total_amount_cents, status, payment_status, sync_status,
                                 created_at, updated_at)
             VALUES ('order-refunded', '33333333-3333-4333-8333-333333333333', 'A-17', '[]',
                     6.5, 650, 'cancelled', 'pending', 'synced', ?1, ?1)",
            params![at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, currency,
                                         status, sync_status, sync_state, remote_payment_id,
                                         created_at, updated_at)
             VALUES ('pay-refunded', 'order-refunded', 'card', 6.5, 650, 'EUR', 'refunded',
                     'synced', 'applied', '44444444-4444-4444-8444-444444444444', ?1, ?1)",
            params![at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount,
                                              reason, sync_state, refund_method,
                                              created_at, updated_at)
             VALUES ('adj-refund', 'pay-refunded', 'order-refunded', 'refund', 6.5,
                     'Customer cancelled', 'pending', 'card', ?1, ?1)",
            params![at],
        )
        .unwrap();
        crate::sync_queue::enqueue_payload_item(
            conn,
            "payment_adjustments",
            "adj-refund",
            "INSERT",
            &serde_json::json!({
                "adjustmentId": "adj-refund",
                "paymentId": "pay-refunded",
                "orderId": "33333333-3333-4333-8333-333333333333",
                "clientOrderId": "order-refunded",
                "adjustmentType": "refund",
                "amount": 6.5,
                "reason": "Customer cancelled",
                "refundMethod": "card"
            }),
            Some(1),
            Some("financial"),
            Some("manual"),
            Some(1),
        )
        .unwrap()
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    /// A refund queued at 01:36 and its payment were deleted by the 01:38 Z
    /// while the refund was unsent. The rollover now refuses, and every
    /// record stays.
    #[test]
    fn the_rollover_never_deletes_a_payment_or_refund_still_waiting_to_sync() {
        let db = test_db();
        let queue_id = {
            let conn = db.conn.lock().unwrap();
            seed_cancelled_order_with_queued_refund(&conn)
        };
        let now = Utc::now().to_rfc3339();
        let error = apply_local_day_rollover(&db, "2026-10-06", &now)
            .expect_err("the close refuses while the refund is unsent");
        assert!(error.contains(MONEY_NOT_SYNCED_REASON), "{error}");
        {
            let conn = db.conn.lock().unwrap();
            assert_eq!(
                count(
                    &conn,
                    "SELECT COUNT(*) FROM orders WHERE id = 'order-refunded'"
                ),
                1
            );
            assert_eq!(
                count(
                    &conn,
                    "SELECT COUNT(*) FROM order_payments WHERE id = 'pay-refunded'"
                ),
                1
            );
            assert_eq!(
                count(
                    &conn,
                    "SELECT COUNT(*) FROM payment_adjustments WHERE id = 'adj-refund'"
                ),
                1
            );
            // Once the refund reached the server, the day closes as before.
            conn.execute(
                "DELETE FROM parity_sync_queue WHERE id = ?1",
                params![queue_id],
            )
            .unwrap();
        }
        apply_local_day_rollover(&db, "2026-10-06", &Utc::now().to_rfc3339())
            .expect("the close proceeds once the money is synced");
        let conn = db.conn.lock().unwrap();
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM payment_adjustments"), 0);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM order_payments"), 0);
    }

    /// The pre-Z sync gate names unsent money of the window as a blocker
    /// before anything is generated, in the operator's terms.
    #[test]
    fn the_pre_z_gate_refuses_while_money_of_the_window_is_unsent() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            seed_cancelled_order_with_queued_refund(&conn);
        }
        let snapshot = crate::sync::capture_unsynced_sync_queue_snapshot(&db).unwrap();
        assert_eq!(snapshot.count, 1, "{snapshot:?}");
        assert_eq!(
            snapshot.blockers_summary,
            "money_not_synced:payment_adjustment:pending x1"
        );
        let detail = &snapshot.blocker_details[0];
        assert_eq!(detail.blocker_reason, MONEY_NOT_SYNCED_REASON);
        assert_eq!(detail.entity_type, "payment_adjustment");
        assert_eq!(detail.adjustment_id.as_deref(), Some("adj-refund"));
        assert_eq!(detail.order_number.as_deref(), Some("A-17"));
        let blocked =
            crate::sync::build_sync_closeout_blocked_response_for_stage(&db, "pre-Z-report sync")
                .unwrap()
                .expect("the close is refused");
        assert_eq!(blocked["errorCode"], "SYNC_CLOSEOUT_BLOCKED");
        assert_eq!(
            blocked["syncBlockerDetails"][0]["blockerReason"],
            "money_not_synced"
        );
    }

    /// Only money whose record this Z closes holds it: a record of the next
    /// period is outside the window, and a row whose record is already gone
    /// is the queue's own failure or conflict to show.
    #[test]
    fn the_gate_reads_only_the_money_of_the_closing_window() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let cutoff = hours_ago(1);
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status,
                                 payment_status, sync_status, created_at, updated_at)
             VALUES ('order-later', '[]', 5.0, 500, 'completed', 'paid', 'pending', ?1, ?1)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                                         sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-later', 'order-later', 'cash', 5.0, 500, 'completed', 'pending',
                     'pending', ?1, ?1)",
            params![now],
        )
        .unwrap();
        crate::sync_queue::enqueue_payload_item(
            &conn,
            "payments",
            "pay-later",
            "INSERT",
            &serde_json::json!({ "paymentId": "pay-later", "orderId": "order-later", "amount": 5.0 }),
            Some(1),
            Some("payment"),
            Some("manual"),
            Some(1),
        )
        .unwrap();
        crate::sync_queue::enqueue_payload_item(
            &conn,
            "payment_adjustments",
            "adj-record-gone",
            "INSERT",
            &serde_json::json!({ "paymentId": "pay-gone", "amount": 1.0 }),
            Some(1),
            Some("financial"),
            Some("manual"),
            Some(1),
        )
        .unwrap();
        assert_eq!(
            load_unsynced_money_for_cutoff(&conn, &cutoff).unwrap(),
            Vec::new(),
            "a payment after the cutoff and a row without its record do not hold this Z"
        );
        let later = load_unsynced_money_for_cutoff(&conn, &Utc::now().to_rfc3339()).unwrap();
        assert_eq!(later.len(), 1, "{later:?}");
        assert_eq!(later[0].record_id, "pay-later");
        assert_eq!(later[0].order_id.as_deref(), Some("order-later"));
    }

    fn seed_job(conn: &Connection, id: &str, status: &str, created_at: &str) {
        conn.execute(
            "INSERT INTO print_jobs (id, entity_type, entity_id, status, created_at, updated_at)
             VALUES (?1, 'order_receipt', ?1, ?2, ?3, ?3)",
            params![id, status, created_at],
        )
        .expect("insert print job");
    }

    fn seed_attempt(conn: &Connection, id: &str, job_id: &str, state: &str, at: &str) {
        conn.execute(
            "INSERT INTO print_job_attempts
             (id, print_job_id, attempt_number, transport, resolved_target, document_name,
              state, bytes_requested, bytes_written, started_at, last_seen_at)
             VALUES (?1, ?2, 1, 'raw_tcp', 'host:12:192.168.1.19:9100', 'receipt', ?3,
                     100, 100, ?4, ?4)",
            params![id, job_id, state, at],
        )
        .expect("insert print attempt");
    }

    /// Each Z deleted the closed day's finished print jobs and attempts, so a
    /// support export the next morning had no print evidence at all. The
    /// recent finished ones now stay with their attempts (7 days, at most
    /// 1,000, as Android); older ones and pending jobs still go.
    #[test]
    fn the_day_close_keeps_recent_print_evidence() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            let recent = hours_ago(3);
            let old = (Utc::now() - chrono::Duration::days(9)).to_rfc3339();
            seed_job(&conn, "pj-printed-today", "printed", &recent);
            seed_attempt(
                &conn,
                "pa-printed-today",
                "pj-printed-today",
                "sent",
                &recent,
            );
            seed_job(&conn, "pj-failed-today", "failed", &recent);
            seed_attempt(
                &conn,
                "pa-failed-today",
                "pj-failed-today",
                "transport_error",
                &recent,
            );
            seed_job(&conn, "pj-cancelled-today", "cancelled", &recent);
            seed_job(&conn, "pj-pending-today", "pending", &recent);
            seed_job(&conn, "pj-printed-old", "printed", &old);
            seed_attempt(&conn, "pa-printed-old", "pj-printed-old", "sent", &old);
        }

        let result = apply_local_day_rollover(&db, "2026-10-06", &Utc::now().to_rfc3339())
            .expect("rollover");

        let conn = db.conn.lock().unwrap();
        let ids = |sql: &str| -> Vec<String> {
            conn.prepare(sql)
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(
            ids("SELECT id FROM print_jobs ORDER BY id"),
            vec!["pj-cancelled-today", "pj-failed-today", "pj-printed-today"]
        );
        assert_eq!(
            ids("SELECT id FROM print_job_attempts ORDER BY id"),
            vec!["pa-failed-today", "pa-printed-today"]
        );
        assert_eq!(result["print_jobs_kept_evidence"], 3);
        assert_eq!(result["print_jobs_kept_live"], 0);
        assert_eq!(
            result["print_jobs"], 2,
            "the old finished job and the pending one"
        );
    }

    /// At most 1,000 finished jobs stay: the oldest beyond that goes.
    #[test]
    fn the_print_evidence_kept_at_day_close_is_bounded() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            for index in 0..(PRINT_EVIDENCE_MAX_JOBS + 2) {
                let at = (Utc::now() - chrono::Duration::minutes(index + 1))
                    .to_rfc3339_opts(SecondsFormat::Millis, true);
                seed_job(&conn, &format!("pj-{index:05}"), "printed", &at);
            }
        }
        let result = apply_local_day_rollover(&db, "2026-10-06", &Utc::now().to_rfc3339())
            .expect("rollover");
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            count(&conn, "SELECT COUNT(*) FROM print_jobs"),
            PRINT_EVIDENCE_MAX_JOBS
        );
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM print_jobs WHERE id IN ('pj-01000', 'pj-01001')"
            ),
            0,
            "the two oldest go"
        );
        assert_eq!(result["print_jobs_kept_evidence"], PRINT_EVIDENCE_MAX_JOBS);
    }
}

#[cfg(test)]
mod hotel_z_tests {
    use super::*;
    #[test]
    fn room_charges_explain_the_reconciliation_difference() {
        // Hotel simulation #59: 39,50 € of orders on guest folios, paid at checkout, read as a red
        // «difference». They are explained now; anything beyond them still is not.
        let integrity = build_z_integrity_block(
            272.90,
            233.40,
            0,
            &serde_json::json!({}),
            &[],
            (0, 0),
            (4, 3950, 0),
            &[],
        );
        assert_eq!(integrity["difference_cents"], 3950);
        assert_eq!(integrity["unexplainedDifference_cents"], 0);
        assert_eq!(integrity["chargedToRoom"]["orders"], 4);
        assert_eq!(integrity["chargedToRoom"]["amount_cents"], 3950);
        assert_eq!(integrity["reconciled"], true);
        let short = build_z_integrity_block(
            283.90,
            233.40,
            0,
            &serde_json::json!({}),
            &[],
            (0, 0),
            (4, 3950, 0),
            &[],
        );
        assert_eq!(
            short["unexplainedDifference_cents"], 1100,
            "a failed room charge still shows"
        );
        // 28/11, day 2: 22,00 € charged to rooms today, and Carter's checkout collected 9,00 € charged
        // to his room the day before: turnover 214,00, payments 201,00, nothing unexplained.
        let day2 = build_z_integrity_block(
            214.00,
            201.00,
            0,
            &serde_json::json!({}),
            &[],
            (0, 0),
            (3, 2200, 900),
            &[],
        );
        assert_eq!(day2["difference_cents"], 1300);
        assert_eq!(day2["unexplainedDifference_cents"], 0);
        assert_eq!(day2["roomChargesCollected"]["amount_cents"], 900);
    }

    #[test]
    fn open_drawer_projects_repair_cash_and_closed_drawer_keeps_it_once() {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::run_migrations_for_test(&conn);
        let start = "2026-12-03T08:00:00Z";
        conn.execute(
            "INSERT INTO staff_shifts(id, staff_id, branch_id, terminal_id, role_type,
                check_in_time, repair_cash_sales, created_at, updated_at)
             VALUES('repair-shift','staff','branch','terminal','cashier',?1,209.56,?1,?1)",
            [start],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cash_drawer_sessions(id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, total_cash_sales, opened_at, created_at, updated_at)
             VALUES('drawer','repair-shift','staff','branch','terminal',100,22.80,?1,?1,?1)",
            [start],
        ).unwrap();

        for closed in [false, true] {
            if closed {
                conn.execute(
                    "UPDATE cash_drawer_sessions SET total_cash_sales_cents=23236,
                       expected_amount_cents=33236, closed_at=?1, reconciled=1 WHERE id='drawer'",
                    [start],
                )
                .unwrap();
            }
            let rows = load_drawer_rows_for_period(
                &conn,
                "2026-12-03T07:00:00Z",
                None,
                LowerBoundMode::Inclusive,
                "branch",
            )
            .unwrap();
            assert_eq!(rows[0]["repairCash"], 209.56);
            assert_eq!(rows[0]["cashSales"], 232.36);
            assert_eq!(rows[0]["expected"], 332.36);
        }
    }

    #[test]
    fn hotel_z_separates_transfer_tax_and_room_receivable() {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::run_migrations_for_test(&conn);
        conn.execute("INSERT INTO orders(id,items,total_amount,total_amount_cents,order_context,created_at,updated_at) VALUES('settle',?1,155,15500,'folio_settlement','now','now')",
          [serde_json::json!([{"folio_line_kind":"revenue","total_price":100},{"folio_line_kind":"revenue","total_price":5,"customizations":{"folio":{"charge_type":"accommodation_tax"}}},{"folio_line_kind":"transfer","total_price":50}]).to_string()]).unwrap();
        conn.execute("INSERT INTO orders(id,items,total_amount,total_amount_cents,folio_charged,created_at,updated_at) VALUES('food','[]',50,5000,1,'now','now')",[]).unwrap();
        conn.execute(
            "UPDATE orders SET tax_amount_cents=1300, tax_breakdown=?1 WHERE id='settle'",
            [serde_json::json!([
                {"vatCategoryCode":"reduced", "vatRate":13, "grossAmount":100, "vatAmount":13},
                {"vatCategoryCode":"lodging_out_of_scope", "vatRate":0, "grossAmount":5, "vatAmount":0},
            ]).to_string()],
        )
        .unwrap();
        crate::db::set_setting(&conn, "tax", "default_tax_rate", "24").unwrap();
        let vat = order_vat_cents(
            &conn,
            &format!("{ORDER_VAT_COLUMNS} FROM orders o WHERE id='settle'"),
            [],
        )
        .unwrap();
        assert_eq!(
            vat.0, 1300,
            "Never apply the owner's default VAT to transfers or accommodation tax"
        );
        assert_eq!(vat.1["byRate"][0]["grossCents"], 10_000);
        assert_eq!(vat.1["byRate"][0]["netCents"], 8_700);
        assert_eq!(vat.1["byChannel"][0]["grossCents"], 10_500);
        let hotel = hotel_report_totals(&conn, "FROM orders o", []).unwrap();
        assert_eq!(hotel["roomChargesCollected_cents"], 5000);
        assert_eq!(hotel["accommodationTax_cents"], 500);
        assert_eq!(hotel["chargedToRoom_cents"], 5000);
        assert_eq!(hotel["chargedToRoomCount"], 1);
        let gross = 205.0 - hotel["roomChargesCollected"].as_f64().unwrap();
        assert_eq!(gross, 155.0);
    }
    #[test]
    fn hotel_z_transfer_refund_is_not_a_second_sales_return() {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::run_migrations_for_test(&conn);
        conn.execute("INSERT INTO orders(id,items,total_amount,total_amount_cents,order_context,created_at,updated_at) VALUES('settle-refund',?1,150,15000,'folio_settlement','now','now')",
          [serde_json::json!([{"folio_line_kind":"revenue","total_price":100},{"folio_line_kind":"transfer","total_price":50}]).to_string()]).unwrap();
        conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,currency,status,created_at,updated_at) VALUES('receipt-refund','settle-refund','cash',150,15000,'CHF','completed','now','now')",[]).unwrap();
        conn.execute("INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,amount_cents,reason,created_at,updated_at) VALUES('return','receipt-refund','settle-refund','refund',150,15000,'Guest return','now','now')",[]).unwrap();
        let hotel = hotel_report_totals(&conn, "FROM orders o", []).unwrap();
        assert_eq!(hotel["transferGross_cents"], 5000);
        assert_eq!(hotel["transferRefundsTotal_cents"], 5000);
        assert_eq!(hotel["roomChargesCollected_cents"], 0);
        let revenue_refunds = 150.0 - hotel["transferRefundsTotal"].as_f64().unwrap();
        assert_eq!(
            150.0 - hotel["transferGross"].as_f64().unwrap() - revenue_refunds,
            0.0
        );
    }
}

/// Offline week (founder 21/10/2026, Ω3 α + Ω4; design-o3-o4): a Z without a
/// connection closes the day on this till and deletes nothing; the server's
/// confirmation sweeps each window in order; a manager can set a refused row
/// aside. Each invariant of the design is pinned here.
#[cfg(test)]
mod offline_week_tests {
    use super::*;
    use rusqlite::Connection;

    const BRANCH: &str = "branch-1";
    /// The Z before the outage.
    const T0: &str = "2026-10-19T03:00:00Z";

    fn test_db() -> DbState {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )
        .expect("set pragmas");
        db::run_migrations_for_test(&conn);
        db::set_setting(&conn, "terminal", "terminal_id", "term-1").unwrap();
        db::set_setting(&conn, "system", "last_z_report_timestamp", T0).unwrap();
        DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        }
    }

    fn utc(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn payload() -> Value {
        serde_json::json!({ "branchId": BRANCH })
    }

    /// One closed shift with its drawer, and one paid order of it.
    struct Day<'a> {
        shift: &'a str,
        check_in: &'a str,
        check_out: &'a str,
        order: &'a str,
        client_request_id: Option<&'a str>,
        paid_at: &'a str,
    }

    fn seed_day(conn: &Connection, day: &Day<'_>) {
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                opening_cash_amount, opening_cash_amount_cents,
                closing_cash_amount, closing_cash_amount_cents,
                expected_cash_amount, expected_cash_amount_cents,
                cash_variance, cash_variance_cents,
                check_in_time, check_out_time, status, calculation_version,
                sync_status, created_at, updated_at
             ) VALUES (?1, ?1, 'Cashier', 'branch-1', 'term-1', 'cashier',
                       100.0, 10000, 112.5, 11250, 112.5, 11250, 0.0, 0,
                       ?2, ?3, 'closed', 2, 'synced', ?2, ?3)",
            params![day.shift, day.check_in, day.check_out],
        )
        .expect("insert shift");
        conn.execute(
            "INSERT INTO cash_drawer_sessions (
                id, staff_shift_id, cashier_id, branch_id, terminal_id,
                opening_amount, opening_amount_cents,
                closing_amount, closing_amount_cents,
                expected_amount, expected_amount_cents,
                variance_amount, variance_amount_cents,
                reconciled, opened_at, closed_at, created_at, updated_at
             ) VALUES (?1, ?2, ?2, 'branch-1', 'term-1',
                       100.0, 10000, 112.5, 11250, 112.5, 11250, 0.0, 0,
                       1, ?3, ?4, ?3, ?4)",
            params![
                format!("drawer-{}", day.shift),
                day.shift,
                day.check_in,
                day.check_out
            ],
        )
        .expect("insert drawer");
        conn.execute(
            "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents, status,
                                 order_type, payment_status, staff_shift_id, branch_id,
                                 sync_status, client_request_id, created_at, updated_at)
             VALUES (?1, ?1, '[]', 12.5, 1250, 'completed', 'pickup', 'paid', ?2, 'branch-1',
                     'synced', ?3, ?4, ?4)",
            params![day.order, day.shift, day.client_request_id, day.paid_at],
        )
        .expect("insert order");
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                                         staff_shift_id, currency, created_at, updated_at)
             VALUES (?1, ?2, 'cash', 12.5, 1250, 'completed', ?3, 'EUR', ?4, ?4)",
            params![
                format!("pay-{}", day.order),
                day.order,
                day.shift,
                day.paid_at
            ],
        )
        .expect("insert payment");
    }

    #[allow(clippy::too_many_arguments)]
    fn queue_row(
        conn: &Connection,
        id: &str,
        table: &str,
        record: &str,
        status: &str,
        error: Option<&str>,
        created_at: &str,
        data: Value,
    ) {
        conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id, created_at,
                 attempts, status, error_message, module_type, conflict_strategy
             ) VALUES (?1, ?2, ?3, 'INSERT', ?4, 'org-1', ?5, 1, ?6, ?7, 'financial', 'manual')",
            params![
                id,
                table,
                record,
                data.to_string(),
                created_at,
                status,
                error
            ],
        )
        .expect("seed queue row");
    }

    fn set_aside(conn: &Connection, queue_id: &str, table: &str, record: &str) {
        // The listing `sync_queue::set_aside_queue_row` (W1) writes, as the
        // v104 table defines it.
        conn.execute(
            "INSERT INTO parity_sync_set_aside (
                 queue_id, table_name, record_id, z_report_id, reason_code, server_message,
                 set_aside_by_staff_id, set_aside_at, organization_id
             ) VALUES (?1, ?2, ?3, NULL, 'HTTP_422_CLIENT_ERROR', 'Order total changed',
                       'manager-1', '2026-10-22T08:00:00Z', 'org-1')",
            params![queue_id, table, record],
        )
        .expect("set the row aside");
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    fn z_state(conn: &Connection, z_report_id: &str) -> (Option<String>, String) {
        conn.query_row(
            "SELECT close_state, sync_state FROM z_reports WHERE id = ?1",
            params![z_report_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    }

    fn day_one() -> Day<'static> {
        Day {
            shift: "shift-d1",
            check_in: "2026-10-19T14:00:00Z",
            check_out: "2026-10-20T02:00:00Z",
            order: "ord-d1",
            client_request_id: Some("client-d1"),
            paid_at: "2026-10-19T20:00:00Z",
        }
    }

    fn day_two() -> Day<'static> {
        Day {
            shift: "shift-d2",
            check_in: "2026-10-20T14:00:00Z",
            check_out: "2026-10-21T02:00:00Z",
            order: "ord-d2",
            client_request_id: None,
            paid_at: "2026-10-20T20:00:00Z",
        }
    }

    fn insert_next_day_shift(conn: &Connection) {
        conn.execute(
            "INSERT INTO staff_shifts (id, staff_id, staff_name, branch_id, terminal_id, role_type,
                                       opening_cash_amount, opening_cash_amount_cents,
                                       check_in_time, status, calculation_version, sync_status,
                                       created_at, updated_at)
             VALUES ('shift-next', 'cashier-next', 'Next', 'branch-1', 'term-1', 'cashier',
                     50.0, 5000, '2026-10-20T15:00:00Z', 'active', 2, 'pending',
                     '2026-10-20T15:00:00Z', '2026-10-20T15:00:00Z')",
            [],
        )
        .unwrap();
    }

    /// Prepare and close a Z on this till at `at`; answers it and its id.
    fn close_locally(db: &DbState, at: &str) -> (PreparedZReportSubmission, String) {
        let prepared =
            prepare_z_report_submission_at(db, &payload(), utc(at)).expect("prepare the Z");
        let result = close_prepared_z_report_locally(db, &prepared).expect("close locally");
        assert_eq!(result["success"], true);
        assert_eq!(result["localClose"], true);
        assert_eq!(result["localDayClosed"], true);
        let id = prepared.z_report_id.clone().expect("a stored Z");
        assert_eq!(result["zReportId"], id.as_str());
        (prepared, id)
    }

    fn stored_and_queued(conn: &Connection, z_report_id: &str) -> (Value, Value) {
        conn.query_row(
            "SELECT zr.report_json, q.data FROM z_reports zr
             JOIN parity_sync_queue q ON q.table_name = 'z_reports' AND q.record_id = zr.id
             WHERE zr.id = ?1",
            params![z_report_id],
            |row| {
                Ok((
                    serde_json::from_str(&row.get::<_, String>(0)?).unwrap(),
                    serde_json::from_str(&row.get::<_, String>(1)?).unwrap(),
                ))
            },
        )
        .unwrap()
    }

    /// An offline Z without a fiscal plugin closes the day on this till: the
    /// day cursor moves, the deletion floor does not, nothing is deleted, the
    /// queued submission stays, and the next check-in opens a new POS day
    /// dated by its own check-in.
    #[test]
    fn an_offline_z_closes_the_day_locally_and_deletes_nothing() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            seed_day(&conn, &day_one());
            // The day's payment never reached the server.
            queue_row(
                &conn,
                "q-pay-d1",
                "payments",
                "pay-ord-d1",
                "pending",
                None,
                "2026-10-19T20:00:00Z",
                serde_json::json!({ "paymentId": "pay-ord-d1", "amount": 12.5 }),
            );
        }
        let (prepared, z_id) = close_locally(&db, "2026-10-20T02:30:00Z");
        let cutoff = prepared.rollover_timestamp.clone();

        let conn = db.conn.lock().unwrap();
        assert_eq!(
            db::get_setting(&conn, "system", "last_z_report_timestamp").as_deref(),
            Some(cutoff.as_str()),
            "the day cursor moved"
        );
        assert_eq!(
            db::get_setting(&conn, "system", business_day::LAST_CONFIRMED_Z_CUTOFF_KEY).as_deref(),
            Some(T0),
            "the deletion floor stays at the last confirmed Z"
        );
        assert_eq!(
            db::get_setting(&conn, "sync", "orders_since").as_deref(),
            Some(cutoff.as_str())
        );
        assert_eq!(
            db::get_setting(&conn, "orders", "order_counter").as_deref(),
            Some("0")
        );
        assert!(db::get_setting(&conn, "system", PENDING_Z_REPORT_CONTEXT_KEY).is_none());

        for (table, expected) in [
            ("orders", 1),
            ("order_payments", 1),
            ("staff_shifts", 1),
            ("cash_drawer_sessions", 1),
        ] {
            assert_eq!(
                count(&conn, &format!("SELECT COUNT(*) FROM {table}")),
                expected,
                "{table}: nothing is deleted before the server confirms the Z"
            );
        }
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM parity_sync_queue WHERE id = 'q-pay-d1'"
            ),
            1
        );
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM parity_sync_queue WHERE table_name = 'z_reports'"
            ),
            1,
            "the Z's submission is queued"
        );
        let (close_state, sync_state) = z_state(&conn, &z_id);
        assert_eq!(
            close_state.as_deref(),
            Some(business_day::Z_CLOSE_STATE_LOCAL)
        );
        assert_eq!(sync_state, "pending");
        let (window_start, window_cutoff): (String, String) = conn
            .query_row(
                "SELECT window_period_start, window_cutoff FROM z_reports WHERE id = ?1",
                params![z_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(window_start, T0);
        assert!(report_window_timestamp_matches(
            Some(window_cutoff.as_str()),
            Some(cutoff.as_str())
        ));

        // The next POS day starts after the local Z and is dated by its own
        // check-in.
        assert_eq!(
            business_day::resolve_period_start(&conn, BRANCH, None),
            cutoff
        );
        insert_next_day_shift(&conn);
        assert_eq!(
            business_day::resolve_day_start_at(&conn, BRANCH, &cutoff, false, None).as_deref(),
            Some("2026-10-20T15:00:00Z")
        );

        // The day view no longer shows the closed window; deletion keeps it.
        assert_eq!(
            business_day::retention_cutoff_utc(&conn).as_deref(),
            Some("2026-10-20T02:30:00+00:00")
        );
        let floor = business_day::retention_deletion_cutoff_utc(&conn).expect("a floor");
        assert_eq!(floor, "2026-10-19T03:00:00+00:00");
        assert_eq!(
            crate::commands::sync::clear_old_orders_before(&conn, &floor).unwrap(),
            0,
            "Clear old orders stays below the unconfirmed window"
        );
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM orders"), 1);
    }

    /// The Z carries the client ids the server knows its orders by: the
    /// order sync sends `client_request_id` as `client_order_id`, else the
    /// local id (`sync::create_order`, `sync_queue::prepare_order_request`).
    /// They are stored with the Z and travel in its submission body.
    #[test]
    fn the_z_lists_the_server_client_ids_of_the_orders_its_window_counted() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            seed_day(&conn, &day_one());
            conn.execute(
                "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                                     status, order_type, payment_status, staff_shift_id,
                                     branch_id, sync_status, created_at, updated_at)
                 VALUES ('ord-d1-local', 'ord-d1-local', '[]', 12.5, 1250, 'completed', 'pickup',
                         'paid', 'shift-d1', 'branch-1', 'synced',
                         '2026-10-19T21:00:00Z', '2026-10-19T21:00:00Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, status,
                                             staff_shift_id, currency, created_at, updated_at)
                 VALUES ('pay-ord-d1-local', 'ord-d1-local', 'card', 12.5, 1250, 'completed',
                         'shift-d1', 'EUR', '2026-10-19T21:00:00Z', '2026-10-19T21:00:00Z')",
                [],
            )
            .unwrap();
            // An order of the day the previous Z closed is not this window's.
            conn.execute(
                "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                                     status, order_type, payment_status, branch_id, sync_status,
                                     client_request_id, created_at, updated_at)
                 VALUES ('ord-before', 'ord-before', '[]', 5.0, 500, 'cancelled', 'pickup',
                         'pending', 'branch-1', 'synced', 'client-before',
                         '2026-10-18T20:00:00Z', '2026-10-18T20:00:00Z')",
                [],
            )
            .unwrap();
        }
        let prepared = prepare_z_report_submission_at(&db, &payload(), utc("2026-10-20T02:30:00Z"))
            .expect("prepare the Z");
        let z_id = prepared.z_report_id.clone().expect("a stored Z");

        let conn = db.conn.lock().unwrap();
        let column: String = conn
            .query_row(
                "SELECT closed_order_client_ids FROM z_reports WHERE id = ?1",
                params![z_id],
                |row| row.get(0),
            )
            .unwrap();
        let (report_json, queued) = stored_and_queued(&conn, &z_id);
        let expected = serde_json::json!(["client-d1", "ord-d1-local"]);
        assert_eq!(report_json[CLOSED_ORDER_CLIENT_IDS_REPORT_KEY], expected);
        assert_eq!(serde_json::from_str::<Value>(&column).unwrap(), expected);
        assert_eq!(
            queued["report_data"][CLOSED_ORDER_CLIENT_IDS_REPORT_KEY], expected,
            "the submission body carries report_data.closedOrderClientIds"
        );
        assert_eq!(
            queued["report_data"], report_json,
            "the stored Z is what the server gets"
        );
    }

    /// Two local Zs, then the connection is back. Confirmations are applied
    /// in window order only: Z2 confirmed first sweeps nothing. Each sweep
    /// deletes only its window, and a day-2 refund of a day-1 order keeps the
    /// day-1 order (with its payment and the refund) until the refund syncs.
    #[test]
    fn two_local_zs_are_swept_in_window_order_and_a_late_refund_keeps_its_order() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            seed_day(&conn, &day_one());
        }
        let (prepared_one, z1) = close_locally(&db, "2026-10-20T02:30:00Z");
        {
            let conn = db.conn.lock().unwrap();
            seed_day(&conn, &day_two());
            // Day 2: a refund of the day-1 order, still on its way.
            conn.execute(
                "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type,
                                                  amount, amount_cents, reason, sync_state,
                                                  created_at, updated_at)
                 VALUES ('adj-d1', 'pay-ord-d1', 'ord-d1', 'refund', 5.0, 500, 'late refund',
                         'pending', '2026-10-20T21:00:00Z', '2026-10-20T21:00:00Z')",
                [],
            )
            .unwrap();
            queue_row(
                &conn,
                "q-adj-d1",
                "payment_adjustments",
                "adj-d1",
                "pending",
                None,
                "2026-10-20T21:00:00Z",
                serde_json::json!({ "adjustmentId": "adj-d1", "amount": 5.0 }),
            );
        }
        let (prepared_two, z2) = close_locally(&db, "2026-10-21T02:30:00Z");
        assert!(must_close_behind_local_zs(&db, None).unwrap());
        let next_window = movement_window("2026-10-21T02:30:00Z", "2026-10-22T02:30:00Z");
        let next = build_z_report_for_window(&db, &payload(), false, Some(&next_window)).unwrap();
        assert_eq!(
            next.refunds_total, 0.0,
            "the late refund belongs to Z2 only"
        );

        let conn = db.conn.lock().unwrap();
        let (report_one, _) = stored_and_queued(&conn, &z1);
        let (report_two, _) = stored_and_queued(&conn, &z2);
        assert_eq!(report_one["sales"]["refundsTotal_cents"], 0);
        assert_eq!(report_two["sales"]["refundsTotal_cents"], 500);
        assert_eq!(report_two["sales"]["grossSales_cents"], 1250);
        assert_eq!(report_two["sales"]["netSales_cents"], 750);
        assert_eq!(report_two["paymentsBreakdown"]["cash"]["total"], 12.5);
        let health = local_z_health(&conn).unwrap();
        assert_eq!(health["localZs"][0]["zReportId"], z1.as_str());
        assert_eq!(health["localZs"][1]["zReportId"], z2.as_str());
        assert_eq!(
            health["localZs"][1]["waitsFor"], "earlier_z",
            "Z2 waits for Z1"
        );
        assert_eq!(health["unconfirmedLocalZs"], 2);

        // Out of order: Z2 confirmed first sweeps nothing (invariant 3).
        on_z_report_confirmed(&conn, &z2).unwrap();
        assert_eq!(
            z_state(&conn, &z2),
            (
                Some(business_day::Z_CLOSE_STATE_LOCAL.to_string()),
                "applied".to_string()
            )
        );
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM staff_shifts"), 2);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM orders"), 2);

        // Z1 confirmed: its window is swept; Z2's sweep waits for the refund.
        on_z_report_confirmed(&conn, &z1).unwrap();
        assert_eq!(
            z_state(&conn, &z1).0.as_deref(),
            Some(Z_CLOSE_STATE_SWEPT),
            "Z1's window was swept"
        );
        assert_eq!(
            z_state(&conn, &z2).0.as_deref(),
            Some(business_day::Z_CLOSE_STATE_LOCAL),
            "Z2's sweep waits for the refund of its window"
        );
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM staff_shifts WHERE id = 'shift-d1'"
            ),
            0
        );
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM cash_drawer_sessions WHERE id = 'drawer-shift-d1'"
            ),
            0
        );
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM staff_shifts WHERE id = 'shift-d2'"
            ),
            1,
            "Z1's sweep never reaches day 2"
        );
        for (sql, what) in [
            (
                "SELECT COUNT(*) FROM orders WHERE id = 'ord-d1'",
                "the day-1 order",
            ),
            (
                "SELECT COUNT(*) FROM order_payments WHERE id = 'pay-ord-d1'",
                "its payment",
            ),
            (
                "SELECT COUNT(*) FROM payment_adjustments WHERE id = 'adj-d1'",
                "the refund",
            ),
            (
                "SELECT COUNT(*) FROM orders WHERE id = 'ord-d2'",
                "the day-2 order",
            ),
        ] {
            assert_eq!(count(&conn, sql), 1, "{what} is kept");
        }
        assert_eq!(
            count(&conn, "SELECT COUNT(*) FROM z_reports"),
            2,
            "a sweep never cascades into a Z row"
        );
        assert!(business_day::instant_at_or_after(
            &db::get_setting(&conn, "system", business_day::LAST_CONFIRMED_Z_CUTOFF_KEY).unwrap(),
            &prepared_one.rollover_timestamp
        ));
        assert_eq!(
            business_day::retention_deletion_cutoff_utc(&conn).as_deref(),
            Some("2026-10-20T02:30:00+00:00"),
            "the floor stays below Z2's window"
        );

        // The refund reached the server: Z2's window goes too.
        conn.execute("DELETE FROM parity_sync_queue WHERE id = 'q-adj-d1'", [])
            .unwrap();
        assert_eq!(sweep_confirmed_z_windows(&conn).unwrap(), 1);
        assert_eq!(z_state(&conn, &z2).0.as_deref(), Some(Z_CLOSE_STATE_SWEPT));
        for table in [
            "orders",
            "order_payments",
            "payment_adjustments",
            "staff_shifts",
            "cash_drawer_sessions",
        ] {
            assert_eq!(
                count(&conn, &format!("SELECT COUNT(*) FROM {table}")),
                0,
                "{table} after both windows were confirmed"
            );
        }
        assert_eq!(
            db::get_setting(&conn, "system", business_day::LAST_CONFIRMED_Z_CUTOFF_KEY).as_deref(),
            Some(prepared_two.rollover_timestamp.as_str())
        );
        assert_eq!(unconfirmed_local_z_count(&conn).unwrap(), 0);
    }

    fn movement_window(start: &str, end: &str) -> EffectiveZReportWindow {
        EffectiveZReportWindow {
            report_date: "2026-10-20".to_string(),
            period_start_at: start.to_string(),
            cutoff_at: Some(end.to_string()),
            day_start_at: None,
            pending: false,
            frozen: false,
            lower_bound_mode: LowerBoundMode::Exclusive,
        }
    }

    #[test]
    fn late_split_void_is_counted_once_without_reselling_the_order() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            seed_day(&conn, &day_one());
            conn.execute(
                "UPDATE order_payments SET amount=7.5,amount_cents=750 WHERE id='pay-ord-d1'",
                [],
            )
            .unwrap();
            conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,currency,created_at,updated_at)
                VALUES ('split-d1','ord-d1','card',5,500,'completed','EUR','2026-10-19T20:00:00Z','2026-10-19T20:00:00Z')", []).unwrap();
        }
        let (_, z1) = close_locally(&db, "2026-10-20T02:30:00Z");
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE order_payments SET status='voided' WHERE id='split-d1'",
                [],
            )
            .unwrap();
            conn.execute("INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,amount_cents,reason,sync_state,created_at,updated_at)
                VALUES ('late-void','split-d1','ord-d1','void',5,500,'late void','applied','2026-10-20T19:00:00Z','2026-10-20T19:00:00Z')", []).unwrap();
            let (stored, _) = stored_and_queued(&conn, &z1);
            assert_eq!(stored["sales"]["voidsTotal_cents"], 0);
        }
        let window = movement_window("2026-10-20T02:30:00Z", "2026-10-21T02:30:00Z");
        let second = build_z_report_for_window(&db, &payload(), false, Some(&window)).unwrap();
        assert_eq!(second.total_orders, 0);
        assert_eq!(second.gross_sales, 0.0);
        assert_eq!(second.voids_total, 5.0);
        assert_eq!(second.net_sales, -5.0);
        assert_eq!(second.cash_sales + second.card_sales, 0.0);
        let third_window = movement_window("2026-10-21T02:30:00Z", "2026-10-22T02:30:00Z");
        let third = build_z_report_for_window(&db, &payload(), false, Some(&third_window)).unwrap();
        assert_eq!(third.voids_total, 0.0);
        // The debit's original unit is evidence even without a current-day sale.
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            report_window_currency(
                &conn,
                BRANCH,
                &window.period_start_at,
                window.cutoff_at.as_deref(),
                window.lower_bound_mode,
                vec![]
            )
            .unwrap(),
            Some("EUR".into())
        );
        conn.execute(
            "UPDATE order_payments SET currency='' WHERE id='split-d1'",
            [],
        )
        .unwrap();
        assert_eq!(
            report_window_currency(
                &conn,
                BRANCH,
                &window.period_start_at,
                window.cutoff_at.as_deref(),
                window.lower_bound_mode,
                vec![Some("EUR".into())]
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn late_payments_and_clock_skew_keep_their_movement_and_order_scopes() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            seed_day(&conn, &day_one());
        }
        let (_, z1) = close_locally(&db, "2026-10-20T02:30:00Z");
        {
            let conn = db.conn.lock().unwrap();
            seed_day(&conn, &day_two());
            // A second receipt belongs to the in-window order even just beyond cutoff.
            conn.execute(
                "UPDATE order_payments SET amount=10,amount_cents=1000 WHERE id='pay-ord-d2'",
                [],
            )
            .unwrap();
            conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,currency,created_at,updated_at)
                VALUES ('skew-d2','ord-d2','card',2.5,250,'completed','EUR','2026-10-21T02:30:01Z','2026-10-21T02:30:01Z')", []).unwrap();
            conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,currency,created_at,updated_at)
                VALUES ('late-d1','ord-d1','card',3,300,'completed','CHF','2026-10-20T19:00:00Z','2026-10-20T19:00:00Z')", []).unwrap();
            conn.execute(
                "UPDATE orders SET total_amount=15.5,total_amount_cents=1550,plugin='efood' WHERE id='ord-d1'",
                [],
            )
            .unwrap();
            conn.execute("UPDATE orders SET currency='EUR'", [])
                .unwrap();
            conn.execute("UPDATE staff_shifts SET currency='EUR'", [])
                .unwrap();
            conn.execute("UPDATE cash_drawer_sessions SET currency='EUR'", [])
                .unwrap();
            let (stored, _) = stored_and_queued(&conn, &z1);
            assert_eq!(stored["paymentsBreakdown"]["card"]["total"], 0.0);
        }
        let window = movement_window("2026-10-20T02:30:00Z", "2026-10-21T02:30:00Z");
        let second = build_z_report_for_window(&db, &payload(), false, Some(&window)).unwrap();
        assert_eq!(second.total_orders, 1);
        assert_eq!(second.gross_sales, 12.5);
        assert_eq!(second.cash_sales, 10.0);
        assert_eq!(second.card_sales, 5.5);
        assert_eq!(second.payments_breakdown["card"]["count"], 2);
        assert_eq!(
            second.report_json["sales"]["byType"]["instore"]["card"]["total"],
            5.5
        );
        assert_eq!(
            second.report_json["sales"]["platforms"][0]["vendorCard_cents"],
            300
        );
        assert_eq!(
            second.report_json["sales"]["platforms"][0]["vendorOrders"],
            0
        );
        assert_eq!(second.report_json["integrity"]["reconciled"], true);
        assert_eq!(
            second.report_json["integrity"]["paymentCoverage_cents"],
            1550
        );
        assert_eq!(
            second.report_json["integrity"]["olderOrderPayments"]["amount_cents"],
            300
        );
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE order_payments SET amount=7,amount_cents=700 WHERE id='pay-ord-d2'",
                [],
            )
            .unwrap();
        }
        let missing_payment =
            build_z_report_for_window(&db, &payload(), false, Some(&window)).unwrap();
        assert_eq!(
            missing_payment.report_json["integrity"]["reconciled"],
            false
        );
        assert_eq!(
            missing_payment.report_json["integrity"]["uncoveredAmount_cents"], 300,
            "late receipts cannot cover a different order's gap"
        );
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "UPDATE order_payments SET amount=10,amount_cents=1000 WHERE id='pay-ord-d2'",
            [],
        )
        .unwrap();
        assert_eq!(
            report_window_currency(
                &conn,
                BRANCH,
                &window.period_start_at,
                window.cutoff_at.as_deref(),
                window.lower_bound_mode,
                vec![]
            )
            .unwrap(),
            None
        );
        conn.execute(
            "UPDATE order_payments SET currency='EUR' WHERE id='late-d1'",
            [],
        )
        .unwrap();
        assert_eq!(
            report_window_currency(
                &conn,
                BRANCH,
                &window.period_start_at,
                window.cutoff_at.as_deref(),
                window.lower_bound_mode,
                vec![]
            )
            .unwrap(),
            Some("EUR".into())
        );
        drop(conn);
        close_locally(&db, "2026-10-21T02:30:00Z");
        let third_window = movement_window("2026-10-21T02:30:00Z", "2026-10-22T02:30:00Z");
        let third = build_z_report_for_window(&db, &payload(), false, Some(&third_window)).unwrap();
        assert_eq!(
            third.cash_sales + third.card_sales,
            0.0,
            "clock skew must not count a listed receipt again"
        );
    }

    #[test]
    fn older_movements_respect_boundaries_branch_and_local_money_filters() {
        let db = test_db();
        let start = "2026-10-20T02:30:00Z";
        let end = "2026-10-21T02:30:00Z";
        {
            let conn = db.conn.lock().unwrap();
            for (id, branch, ghost, test, context, at, imported) in [
                ("end", Some(BRANCH), 0, 0, "", end, 0),
                ("null-branch", None, 0, 0, "", "2026-10-20T19:00:00Z", 0),
                ("start", Some(BRANCH), 0, 0, "", start, 0),
                ("after", Some(BRANCH), 0, 0, "", "2026-10-21T02:30:01Z", 0),
                ("other-branch", Some("branch-2"), 0, 0, "", end, 0),
                ("ghost", Some(BRANCH), 1, 0, "", end, 0),
                ("test", Some(BRANCH), 0, 1, "", end, 0),
                ("repair", Some(BRANCH), 0, 0, "repair_settlement", end, 0),
                ("imported", Some(BRANCH), 0, 0, "", end, 1),
            ] {
                conn.execute("INSERT INTO orders(id,order_number,items,total_amount,total_amount_cents,status,order_type,payment_status,branch_id,is_ghost,is_test,order_context,created_at,updated_at)
                    VALUES (?1,?1,'[]',2,200,'completed','pickup','paid',?2,?3,?4,?5,?6,?6)", params![id,branch,ghost,test,context,start]).unwrap();
                conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,currency,created_at,updated_at)
                    VALUES (?1,?1,'cash',1,100,'completed','EUR',?2,?2)", params![id,start]).unwrap();
                conn.execute("INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,currency,created_at,updated_at,payment_origin)
                    VALUES (?1,?2,'card',1,100,'completed','EUR',?3,?3,?4)", params![format!("late-{id}"),id,at,if imported==1 {"sync_reconstructed"} else {"manual"}]).unwrap();
                conn.execute("INSERT INTO payment_adjustments(id,payment_id,order_id,adjustment_type,amount,amount_cents,reason,sync_state,created_at,updated_at,imported_remote)
                    VALUES (?1,?1,?1,'refund',0.5,50,'late','applied',?2,?2,?3)", params![id,at,imported]).unwrap();
            }
        }
        let window = movement_window(start, end);
        let report = build_z_report_for_window(&db, &payload(), false, Some(&window)).unwrap();
        assert_eq!(report.total_orders, 0);
        assert_eq!(report.gross_sales, 0.0);
        assert_eq!(report.cash_sales, 0.0);
        assert_eq!(report.card_sales, 2.0);
        assert_eq!(report.refunds_total, 1.0);
    }

    /// The online rollover never deletes over a local window the server has
    /// not confirmed; once confirmed, it sweeps it with its own and the floor
    /// follows the day cursor. A confirmation inside a caller's transaction
    /// only marks the Z.
    #[test]
    fn the_online_rollover_waits_behind_an_unconfirmed_local_z() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            seed_day(&conn, &day_one());
        }
        let (_one, z1) = close_locally(&db, "2026-10-20T02:30:00Z");
        {
            let conn = db.conn.lock().unwrap();
            seed_day(&conn, &day_two());
        }
        let prepared_two =
            prepare_z_report_submission_at(&db, &payload(), utc("2026-10-21T02:30:00Z"))
                .expect("prepare Z2");
        assert!(must_close_behind_local_zs(&db, prepared_two.z_report_id.as_deref()).unwrap());
        let error = finalize_prepared_z_report_submission(&db, &prepared_two)
            .expect_err("Z1 is not confirmed");
        assert!(error.contains(Z_LOCAL_PENDING_REASON), "{error}");
        {
            let conn = db.conn.lock().unwrap();
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM orders"), 2);
        }

        // Z1 confirmed inside a caller's transaction: marked, sweep deferred.
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch("BEGIN").unwrap();
            on_z_report_confirmed(&conn, &z1).unwrap();
            conn.execute_batch("COMMIT").unwrap();
            assert_eq!(
                z_state(&conn, &z1),
                (
                    Some(business_day::Z_CLOSE_STATE_LOCAL.to_string()),
                    "applied".to_string()
                ),
                "a sweep never runs inside a caller's transaction"
            );
        }
        assert!(!must_close_behind_local_zs(&db, prepared_two.z_report_id.as_deref()).unwrap());
        let retry = prepare_z_report_submission_at(&db, &payload(), utc("2026-10-21T02:40:00Z"))
            .expect("retry Z2 (its frozen window)");
        assert_eq!(retry.z_report_id, prepared_two.z_report_id);
        finalize_prepared_z_report_submission(&db, &retry).expect("the online rollover");
        let conn = db.conn.lock().unwrap();
        assert_eq!(z_state(&conn, &z1).0.as_deref(), Some(Z_CLOSE_STATE_SWEPT));
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM orders"), 0);
        assert_eq!(
            db::get_setting(&conn, "system", business_day::LAST_CONFIRMED_Z_CUTOFF_KEY),
            db::get_setting(&conn, "system", "last_z_report_timestamp"),
            "the floor follows the day cursor on a confirmed Z"
        );
    }

    /// Invariant 2: a local close is one transaction. A crash inside it (here
    /// the counter reset aborts) leaves the issued Z as it was: no cursor
    /// move, no floor, no `closed_local`, the frozen window kept for a retry.
    #[test]
    fn a_local_close_that_fails_leaves_nothing_half_done() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            seed_day(&conn, &day_one());
        }
        let prepared = prepare_z_report_submission_at(&db, &payload(), utc("2026-10-20T02:30:00Z"))
            .expect("prepare the Z");
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch(
                "CREATE TRIGGER crash_on_counter_insert BEFORE INSERT ON local_settings
                 WHEN NEW.setting_key = 'order_counter'
                 BEGIN SELECT RAISE(ABORT, 'simulated crash'); END;
                 CREATE TRIGGER crash_on_counter_update BEFORE UPDATE ON local_settings
                 WHEN NEW.setting_key = 'order_counter'
                 BEGIN SELECT RAISE(ABORT, 'simulated crash'); END;",
            )
            .unwrap();
        }
        let error = close_prepared_z_report_locally(&db, &prepared).expect_err("the close aborts");
        assert!(error.contains("simulated crash"), "{error}");

        let conn = db.conn.lock().unwrap();
        assert_eq!(
            db::get_setting(&conn, "system", "last_z_report_timestamp").as_deref(),
            Some(T0)
        );
        assert!(
            db::get_setting(&conn, "system", business_day::LAST_CONFIRMED_Z_CUTOFF_KEY).is_none()
        );
        let z_id = prepared.z_report_id.clone().unwrap();
        assert_eq!(z_state(&conn, &z_id).0, None);
        let context = load_pending_z_report_context(&conn, BRANCH).expect("the issued Z");
        assert!(context.frozen);
        assert_eq!(context.cutoff_at, prepared.rollover_timestamp);
    }

    /// Ω4: a payment the server refused for good holds the Z until a manager
    /// sets it aside. Then it holds no gate, every Z of its day lists it as
    /// "not on the server", and no rollover or prune deletes it or its order.
    #[test]
    fn a_set_aside_payment_no_longer_blocks_the_z_is_listed_and_is_never_deleted() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            seed_day(&conn, &day_one());
            queue_row(
                &conn,
                "q-refused",
                "payments",
                "pay-ord-d1",
                "failed",
                Some("HTTP_422_CLIENT_ERROR: Order total changed"),
                "2026-10-19T20:00:00Z",
                serde_json::json!({
                    "paymentId": "pay-ord-d1",
                    "orderId": "ord-d1",
                    "amount": 12.5,
                }),
            );
            let held = load_unsynced_money_for_cutoff(&conn, "2026-10-20T02:30:00Z").unwrap();
            assert_eq!(held.len(), 1, "the refused payment holds the Z");
            assert_eq!(
                set_aside_candidate(&conn, "q-refused", false).unwrap(),
                ("payments".to_string(), "HTTP_422_CLIENT_ERROR".to_string())
            );
            let health = local_z_health(&conn).unwrap();
            assert_eq!(health["refused"][0]["queueId"], "q-refused");
            assert_eq!(health["refused"][0]["serverMessage"], "Order total changed");
            assert_eq!(health["refused"][0]["amountCents"], 1250);
            assert_eq!(health["refused"][0]["setAside"], false);

            set_aside(&conn, "q-refused", "payments", "pay-ord-d1");
            assert!(
                load_unsynced_money_for_cutoff(&conn, "2026-10-20T02:30:00Z")
                    .unwrap()
                    .is_empty()
            );
            assert!(unsynced_money_in_closing_window(&conn, BRANCH)
                .unwrap()
                .is_empty());
            assert!(set_aside_candidate(&conn, "q-refused", false)
                .unwrap_err()
                .starts_with("SET_ASIDE_ALREADY"));
            assert!(set_aside_candidate(&conn, "q-refused", true).is_ok());
            assert_eq!(
                local_z_health(&conn).unwrap()["refused"][0]["setAside"],
                true
            );
        }

        let prepared = prepare_z_report_submission_at(&db, &payload(), utc("2026-10-20T02:30:00Z"))
            .expect("prepare the Z");
        let z_id = prepared.z_report_id.clone().unwrap();
        {
            let conn = db.conn.lock().unwrap();
            let (report_json, queued) = stored_and_queued(&conn, &z_id);
            let listed = &report_json[NOT_ON_SERVER_REPORT_KEY];
            assert_eq!(
                listed,
                &serde_json::json!([{
                    "table": "payments",
                    "recordId": "pay-ord-d1",
                    "reason": "HTTP_422_CLIENT_ERROR",
                    "amountCents": 1250,
                }])
            );
            assert_eq!(&queued["report_data"][NOT_ON_SERVER_REPORT_KEY], listed);
            let attributed: Option<String> = conn
                .query_row(
                    "SELECT z_report_id FROM parity_sync_set_aside WHERE queue_id = 'q-refused'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(attributed.as_deref(), Some(z_id.as_str()));
        }

        // The rollover runs (the set-aside row holds no gate) and keeps it.
        finalize_prepared_z_report_submission(&db, &prepared).expect("the day closes");
        let conn = db.conn.lock().unwrap();
        for (sql, what) in [
            (
                "SELECT COUNT(*) FROM order_payments WHERE id = 'pay-ord-d1'",
                "the payment",
            ),
            (
                "SELECT COUNT(*) FROM orders WHERE id = 'ord-d1'",
                "its order",
            ),
            (
                "SELECT COUNT(*) FROM parity_sync_queue WHERE id = 'q-refused'",
                "its queue row",
            ),
            (
                "SELECT COUNT(*) FROM parity_sync_set_aside WHERE queue_id = 'q-refused'",
                "its listing",
            ),
        ] {
            assert_eq!(count(&conn, sql), 1, "{what} is never deleted");
        }
        assert_eq!(
            count(&conn, "SELECT COUNT(*) FROM staff_shifts"),
            0,
            "the rest of the day closed as usual"
        );
        assert_eq!(
            crate::commands::sync::clear_old_orders_before(&conn, "2026-10-25T00:00:00+00:00")
                .unwrap(),
            0,
            "Clear old orders keeps the order a queue row still needs"
        );
    }

    /// A set-aside after a local close updates the stored Z of its window
    /// and its queued body; an undo takes it off again.
    #[test]
    fn a_set_aside_after_the_local_close_reaches_the_waiting_z() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            seed_day(&conn, &day_one());
            queue_row(
                &conn,
                "q-late",
                "payments",
                "pay-ord-d1",
                "failed",
                Some("HTTP_422_CLIENT_ERROR"),
                "2026-10-19T20:00:00Z",
                serde_json::json!({ "paymentId": "pay-ord-d1", "amount_cents": 1250 }),
            );
        }
        let (_prepared, z_id) = close_locally(&db, "2026-10-20T02:30:00Z");
        let conn = db.conn.lock().unwrap();
        assert!(stored_and_queued(&conn, &z_id)
            .0
            .get(NOT_ON_SERVER_REPORT_KEY)
            .is_none());

        set_aside(&conn, "q-late", "payments", "pay-ord-d1");
        assert_eq!(refresh_not_on_server_for_unconfirmed_zs(&conn).unwrap(), 1);
        let (report, queued) = stored_and_queued(&conn, &z_id);
        assert_eq!(
            report[NOT_ON_SERVER_REPORT_KEY][0]["recordId"],
            "pay-ord-d1"
        );
        assert_eq!(report[NOT_ON_SERVER_REPORT_KEY][0]["amountCents"], 1250);
        assert_eq!(queued["report_data"], report);
        assert_eq!(
            refresh_not_on_server_for_unconfirmed_zs(&conn).unwrap(),
            0,
            "idempotent"
        );

        conn.execute(
            "DELETE FROM parity_sync_set_aside WHERE queue_id = 'q-late'",
            [],
        )
        .unwrap();
        assert_eq!(refresh_not_on_server_for_unconfirmed_zs(&conn).unwrap(), 1);
        let (report, queued) = stored_and_queued(&conn, &z_id);
        assert!(report.get(NOT_ON_SERVER_REPORT_KEY).is_none());
        assert_eq!(queued["report_data"], report);
    }

    /// Plan §3 #9: a queued shift row of a shift the Z closes holds the Z, as
    /// on Android; one of the next day's shift does not. Set aside, it holds
    /// nothing and its shift is kept.
    #[test]
    fn queued_shift_rows_of_the_window_hold_the_z() {
        let db = test_db();
        {
            let conn = db.conn.lock().unwrap();
            seed_day(&conn, &day_one());
            queue_row(
                &conn,
                "q-shift-close",
                "staff_shifts",
                "shift-d1",
                "pending",
                None,
                "2026-10-20T02:00:00Z",
                serde_json::json!({ "event": "shift_close" }),
            );
            insert_next_day_shift(&conn);
            queue_row(
                &conn,
                "q-shift-open-next",
                "staff_shifts",
                "shift-next",
                "pending",
                None,
                "2026-10-20T15:00:00Z",
                serde_json::json!({ "event": "shift_open" }),
            );

            let held = load_unsynced_money_for_cutoff(&conn, "2026-10-20T02:30:00Z").unwrap();
            assert_eq!(held.len(), 1, "{held:?}");
            assert_eq!(held[0].queue_id, "q-shift-close");
            assert_eq!(held[0].table_name, "staff_shifts");
        }
        let error = apply_local_day_rollover(&db, "2026-10-19", "2026-10-20T02:30:00Z")
            .expect_err("the queued shift close holds the Z");
        assert!(error.contains(MONEY_NOT_SYNCED_REASON), "{error}");
        {
            let conn = db.conn.lock().unwrap();
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM staff_shifts"), 2);
            set_aside(&conn, "q-shift-close", "staff_shifts", "shift-d1");
            assert!(
                load_unsynced_money_for_cutoff(&conn, "2026-10-20T02:30:00Z")
                    .unwrap()
                    .is_empty()
            );
        }
        apply_local_day_rollover(&db, "2026-10-19", "2026-10-20T02:30:00Z")
            .expect("a set-aside shift row holds nothing");
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM staff_shifts WHERE id = 'shift-d1'"
            ),
            1,
            "the set-aside shift is kept"
        );
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM staff_shifts WHERE id = 'shift-next'"
            ),
            1
        );
    }

    /// Only a store whose fiscal plugin the server last confirmed inactive
    /// closes a Z without the server; an active or never-confirmed plugin and
    /// a waiter phone keep today's refusal.
    #[test]
    #[serial_test::serial]
    fn only_a_store_without_an_active_fiscal_plugin_closes_locally() {
        crate::fiscal::active_cache::reset_for_tests();
        let db = test_db();
        assert_eq!(
            local_close_refusal(&db, &payload()).unwrap(),
            Some("fiscal_status_unknown")
        );
        crate::fiscal::active_cache::update(BRANCH, true);
        assert_eq!(
            local_close_refusal(&db, &payload()).unwrap(),
            Some("fiscal_plugin_active")
        );
        crate::fiscal::active_cache::update(BRANCH, false);
        assert_eq!(local_close_refusal(&db, &payload()).unwrap(), None);
        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(&conn, "terminal", "terminal_type", "mobile_waiter").unwrap();
        }
        assert_eq!(
            local_close_refusal(&db, &payload()).unwrap(),
            Some("waiter_terminal")
        );
        crate::fiscal::active_cache::reset_for_tests();
    }

    #[test]
    fn only_a_refusal_for_good_may_be_set_aside() {
        for (status, error) in [
            ("conflict", Some("UNKNOWN_CONFLICT_REVIEW")),
            ("failed", Some("HTTP_422_CLIENT_ERROR")),
            (
                "failed",
                Some("HTTP_403_CLIENT_ERROR: TERMINAL_FEATURE_DISABLED"),
            ),
            ("failed", Some("PARITY_ITEM_REJECTED: shift not found")),
            (
                "failed",
                Some("SHIFT_SYNC: OFFLINE_CHECK_IN_CONFLICT unresolved_shift"),
            ),
            (
                "failed",
                Some("HTTP_409_CLIENT_ERROR: POS_ORDER_EDIT_CONFLICT"),
            ),
            ("pending", Some("SHIFT_WAITING_ON_SERVER: shift-1")),
        ] {
            assert!(
                queue_row_refused_for_good(status, error),
                "{status} {error:?}"
            );
        }
        for (status, error) in [
            ("pending", Some("HTTP_422_CLIENT_ERROR")),
            ("processing", None),
            ("failed", Some("NETWORK_ERROR")),
            ("failed", Some("HTTP_429_CLIENT_ERROR")),
            ("failed", Some("HTTP_408_CLIENT_ERROR")),
            ("failed", Some("HTTP_425_CLIENT_ERROR")),
            ("failed", Some("HTTP_500_SERVER_ERROR")),
            (
                "failed",
                Some("Parity sync request is missing terminal_id context"),
            ),
            ("failed", None),
            ("failed", Some("HTTP_503_SERVER_ERROR")),
            (
                "failed",
                Some("PARITY_ITEM_RETRYABLE:SHIFT_PREDECESSOR_PENDING"),
            ),
            ("conflict", Some("NETWORK_ERROR")),
        ] {
            assert!(
                !queue_row_refused_for_good(status, error),
                "{status} {error:?}"
            );
        }
    }
}
