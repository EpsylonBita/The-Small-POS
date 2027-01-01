use chrono::{Local, Utc};
use rusqlite::params;
use serde::Deserialize;
use serde_json::Value;
use std::cmp::Ordering;
use tauri::Manager;
use tracing::{info, warn};

use crate::database_lock::run_blocking_command;
use crate::{db, order_ownership, payment_integrity, payments, print, value_str, zreport};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriverShiftPayload {
    #[serde(
        alias = "shift_id",
        alias = "staffShiftId",
        alias = "staff_shift_id",
        alias = "id"
    )]
    shift_id: String,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct DriverBranchPayload {
    #[serde(default, alias = "branch_id")]
    branch_id: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct DeliveryZoneAnalyticsPayload {
    #[serde(default, alias = "zone_id")]
    zone_id: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ReportTodayStatisticsPayload {
    #[serde(default, alias = "branch_id")]
    branch_id: Option<String>,
    #[serde(default)]
    date: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ReportSalesTrendPayload {
    #[serde(default, alias = "branch_id")]
    branch_id: Option<String>,
    #[serde(default)]
    days: Option<i64>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ReportTopItemsPayload {
    #[serde(default, alias = "branch_id")]
    branch_id: Option<String>,
    #[serde(default)]
    date: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ReportWeeklyTopItemsPayload {
    #[serde(default, alias = "branch_id")]
    branch_id: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ReportDailyStaffPerformancePayload {
    #[serde(default, alias = "branch_id")]
    branch_id: Option<String>,
    #[serde(default)]
    date: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolvePaymentBlockerPayload {
    #[serde(alias = "order_id")]
    order_id: String,
    method: String,
    #[serde(
        default,
        alias = "staffShiftId",
        alias = "staff_shift_id",
        alias = "shiftId",
        alias = "shift_id"
    )]
    staff_shift_id: Option<String>,
    #[serde(default, alias = "staffId", alias = "staff_id")]
    staff_id: Option<String>,
    /// The outstanding amount the operator saw and confirmed, in cents: the
    /// record is refused when the balance changed since, and it keys the
    /// payment (`z-record:<order>:<cents>`).
    #[serde(default, alias = "amountCents", alias = "amount_cents")]
    amount_cents: Option<i64>,
}

fn normalize_payload_with_branch(arg0: Option<serde_json::Value>) -> serde_json::Value {
    match arg0 {
        Some(serde_json::Value::String(branch_id)) => serde_json::json!({
            "branchId": branch_id
        }),
        Some(v) => v,
        None => serde_json::json!({}),
    }
}

fn parse_driver_shift_payload(arg0: Option<serde_json::Value>) -> Result<String, String> {
    let payload = match arg0 {
        Some(serde_json::Value::String(shift_id)) => serde_json::json!({
            "shiftId": shift_id
        }),
        Some(serde_json::Value::Object(obj)) => serde_json::Value::Object(obj),
        Some(v) => v,
        None => serde_json::json!({}),
    };
    let mut parsed: DriverShiftPayload =
        serde_json::from_value(payload).map_err(|e| format!("Invalid shift payload: {e}"))?;
    parsed.shift_id = parsed.shift_id.trim().to_string();
    if parsed.shift_id.is_empty() {
        return Err("Missing shiftId".into());
    }
    Ok(parsed.shift_id)
}

fn parse_driver_branch_payload(arg0: Option<serde_json::Value>) -> String {
    let payload = normalize_payload_with_branch(arg0);
    let parsed: DriverBranchPayload = serde_json::from_value(payload).unwrap_or_default();
    parsed
        .branch_id
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_default()
}

fn parse_resolve_payment_blocker_payload(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let payload = arg0.unwrap_or_else(|| serde_json::json!({}));
    let mut parsed: ResolvePaymentBlockerPayload = serde_json::from_value(payload.clone())
        .map_err(|e| format!("Invalid payment blocker repair payload: {e}"))?;
    parsed.order_id = parsed.order_id.trim().to_string();
    parsed.method = parsed.method.trim().to_ascii_lowercase();
    parsed.staff_shift_id = parsed
        .staff_shift_id
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    parsed.staff_id = parsed
        .staff_id
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    if parsed.order_id.is_empty() {
        return Err("Missing orderId".into());
    }
    if parsed.method != "cash" && parsed.method != "card" {
        return Err("Method must be cash or card".into());
    }
    if parsed.amount_cents.is_some_and(|cents| cents <= 0) {
        return Err("The amount to record must be positive".into());
    }
    Ok(serde_json::json!({
        "orderId": parsed.order_id,
        "method": parsed.method,
        "staffShiftId": parsed.staff_shift_id,
        "staffId": parsed.staff_id,
        "amountCents": parsed.amount_cents,
    }))
}

fn parse_delivery_zone_analytics_payload(arg0: Option<serde_json::Value>) -> Option<String> {
    let payload = match arg0 {
        Some(serde_json::Value::String(zone_id)) => serde_json::json!({
            "zoneId": zone_id
        }),
        Some(v) => v,
        None => serde_json::json!({}),
    };
    let parsed: DeliveryZoneAnalyticsPayload = serde_json::from_value(payload).unwrap_or_default();
    parsed
        .zone_id
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn parse_report_today_statistics_payload(
    arg0: Option<serde_json::Value>,
) -> ReportTodayStatisticsPayload {
    let payload = normalize_payload_with_branch(arg0);
    serde_json::from_value(payload).unwrap_or_default()
}

fn parse_report_sales_trend_payload(arg0: Option<serde_json::Value>) -> ReportSalesTrendPayload {
    let payload = normalize_payload_with_branch(arg0);
    serde_json::from_value(payload).unwrap_or_default()
}

fn parse_report_top_items_payload(arg0: Option<serde_json::Value>) -> ReportTopItemsPayload {
    let payload = normalize_payload_with_branch(arg0);
    serde_json::from_value(payload).unwrap_or_default()
}

fn parse_report_weekly_top_items_payload(
    arg0: Option<serde_json::Value>,
) -> ReportWeeklyTopItemsPayload {
    let payload = normalize_payload_with_branch(arg0);
    serde_json::from_value(payload).unwrap_or_default()
}

fn parse_report_daily_staff_performance_payload(
    arg0: Option<serde_json::Value>,
) -> ReportDailyStaffPerformancePayload {
    let payload = normalize_payload_with_branch(arg0);
    serde_json::from_value(payload).unwrap_or_default()
}

fn is_cancelled_status(status: &str) -> bool {
    matches!(
        status.to_ascii_lowercase().as_str(),
        "cancelled" | "canceled"
    )
}

#[derive(Debug, Clone)]
struct AggregatedTopItem {
    menu_item_id: String,
    name: String,
    quantity: f64,
    revenue: f64,
    category_id: Option<String>,
}

fn truthy_from_keys(value: &Value, keys: &[&str]) -> bool {
    keys.iter().any(|key| {
        value.get(*key).is_some_and(|raw| match raw {
            Value::Bool(flag) => *flag,
            Value::Number(num) => num.as_i64().map(|v| v != 0).unwrap_or(false),
            Value::String(text) => matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            ),
            _ => false,
        })
    })
}

fn parse_top_item_quantity(item: &Value) -> f64 {
    let quantity = crate::value_f64(item, &["quantity"]).unwrap_or(1.0);
    if quantity > 0.0 {
        quantity
    } else {
        1.0
    }
}

fn parse_top_item_revenue(item: &Value, quantity: f64) -> f64 {
    crate::value_f64(item, &["total_price", "totalPrice"])
        .unwrap_or_else(|| {
            crate::value_f64(item, &["unit_price", "unitPrice", "price"]).unwrap_or(0.0) * quantity
        })
        .max(0.0)
}

fn normalize_top_item_menu_item_id(item: &Value) -> Option<String> {
    value_str(item, &["menu_item_id", "menuItemId"])
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("manual"))
}

fn aggregate_top_items_from_order_rows(
    orders: impl IntoIterator<Item = (String, String)>,
) -> Vec<AggregatedTopItem> {
    let mut by_menu_item_id: std::collections::HashMap<String, AggregatedTopItem> =
        std::collections::HashMap::new();

    for (status, items_json) in orders {
        if is_cancelled_status(&status) {
            continue;
        }

        let parsed =
            serde_json::from_str::<Value>(&items_json).unwrap_or_else(|_| serde_json::json!([]));
        let Some(items) = parsed.as_array() else {
            continue;
        };

        for item in items {
            if truthy_from_keys(item, &["is_manual", "isManual"])
                || truthy_from_keys(item, &["is_combo", "isCombo"])
                || value_str(item, &["combo_id", "comboId"]).is_some()
            {
                continue;
            }

            let Some(menu_item_id) = normalize_top_item_menu_item_id(item) else {
                continue;
            };

            let quantity = parse_top_item_quantity(item);
            let revenue = parse_top_item_revenue(item, quantity);
            let item_name = value_str(item, &["name", "item_name", "title"])
                .unwrap_or_else(|| "Item".to_string());
            let category_id = value_str(item, &["category_id", "categoryId"]).and_then(|value| {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            });

            let entry = by_menu_item_id
                .entry(menu_item_id.clone())
                .or_insert_with(|| AggregatedTopItem {
                    menu_item_id: menu_item_id.clone(),
                    name: item_name.clone(),
                    quantity: 0.0,
                    revenue: 0.0,
                    category_id: category_id.clone(),
                });

            if (entry.name.trim().is_empty() || entry.name == "Item")
                && !item_name.trim().is_empty()
            {
                entry.name = item_name;
            }
            if entry.category_id.is_none() && category_id.is_some() {
                entry.category_id = category_id;
            }

            entry.quantity += quantity;
            entry.revenue += revenue;
        }
    }

    let mut items: Vec<AggregatedTopItem> = by_menu_item_id.into_values().collect();
    items.sort_by(|left, right| {
        right
            .quantity
            .partial_cmp(&left.quantity)
            .unwrap_or(Ordering::Equal)
            .then_with(|| {
                right
                    .revenue
                    .partial_cmp(&left.revenue)
                    .unwrap_or(Ordering::Equal)
            })
            .then_with(|| left.name.cmp(&right.name))
    });
    items
}

fn top_items_to_json(items: Vec<AggregatedTopItem>, limit: usize) -> Vec<serde_json::Value> {
    items
        .into_iter()
        .take(limit)
        .map(|item| {
            serde_json::json!({
                "menuItemId": item.menu_item_id,
                "name": item.name,
                "quantity": item.quantity,
                "revenue": item.revenue,
                "categoryId": item.category_id,
            })
        })
        .collect()
}

// =====================================================================
// Persistent rolling top-sellers leaderboard
// =====================================================================
//
// The "Επιλεγμένα" (Featured) menu tab needs to stay populated across
// Z-report rollovers, but `apply_local_day_rollover` deletes the
// closed-out orders that the existing top-items report queries against.
//
// To preserve the leaderboard, the Z-report flow now folds the
// about-to-be-deleted orders into persistent all-time and daily archive
// tables just before deletion (see `top_sellers_aggregate_into_rolling`
// below). Featured rankings read the daily archive so their date windows
// remain accurate; the all-time table is retained for compatibility.

/// Reads order rows whose ids are in `temp_z_report_order_ids`,
/// aggregates their items using the same logic as the live top-items
/// reports, and UPSERTs both per-(branch, menu_item) lifetime totals and
/// per-(branch, sale_date, menu_item) daily totals. Called from the Z-report
/// flow immediately before the `DELETE FROM orders WHERE id IN
/// (SELECT id FROM temp_z_report_order_ids)` statement so the totals
/// don't get lost when the source rows are removed.
///
/// Idempotent in the sense that calling it twice with the same id-set
/// would double-count — but the Z-report flow only calls it once per
/// rollover, and the temp table is dropped at the end of the same
/// rollover, so there's no risk of repeat invocation in practice.
pub(crate) fn top_sellers_aggregate_into_rolling(
    conn: &rusqlite::Connection,
) -> Result<usize, String> {
    let terminal_branch_id = db::get_setting(conn, "terminal", "branch_id")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_default();
    let mut stmt = conn
        .prepare(
            "SELECT o.id, o.status, o.branch_id, o.created_at, o.items
             FROM orders o
             WHERE o.id IN (SELECT id FROM temp_z_report_order_ids)
               AND COALESCE(o.is_test, 0) = 0",
        )
        .map_err(|e| format!("top_sellers_rolling: prepare select: {e}"))?;

    // (branch_id, menu_item_id) -> aggregated row
    let mut by_branch_item: std::collections::HashMap<
        (String, String),
        (AggregatedTopItem, String),
    > = std::collections::HashMap::new();
    let mut by_branch_date_item: std::collections::HashMap<
        (String, String, String),
        AggregatedTopItem,
    > = std::collections::HashMap::new();

    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,         // id (unused but kept for clarity)
                row.get::<_, String>(1)?,         // status
                row.get::<_, Option<String>>(2)?, // branch_id
                row.get::<_, Option<String>>(3)?, // created_at
                row.get::<_, String>(4)?,         // items JSON
            ))
        })
        .map_err(|e| format!("top_sellers_rolling: query: {e}"))?;

    for row in rows {
        let (_id, status, branch_id_opt, created_at_opt, items_json) =
            row.map_err(|e| format!("top_sellers_rolling: row: {e}"))?;
        if is_cancelled_status(&status) {
            continue;
        }
        let branch_id = branch_id_opt
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| terminal_branch_id.clone());
        let created_at = created_at_opt.unwrap_or_default();

        let parsed: Value =
            serde_json::from_str(&items_json).unwrap_or_else(|_| serde_json::json!([]));
        let Some(items) = parsed.as_array() else {
            continue;
        };

        for item in items {
            // Mirror the existing aggregate logic — skip manual line
            // items, combos, and combo children (they don't represent
            // a single discrete menu item that "Featured" should
            // surface).
            if truthy_from_keys(item, &["is_manual", "isManual"])
                || truthy_from_keys(item, &["is_combo", "isCombo"])
                || value_str(item, &["combo_id", "comboId"]).is_some()
            {
                continue;
            }
            let Some(menu_item_id) = normalize_top_item_menu_item_id(item) else {
                continue;
            };
            let quantity = parse_top_item_quantity(item);
            let revenue = parse_top_item_revenue(item, quantity);
            let item_name = value_str(item, &["name", "item_name", "title"])
                .unwrap_or_else(|| "Item".to_string());
            let category_id = value_str(item, &["category_id", "categoryId"]);

            let key = (branch_id.clone(), menu_item_id.clone());
            let entry = by_branch_item.entry(key).or_insert_with(|| {
                (
                    AggregatedTopItem {
                        menu_item_id: menu_item_id.clone(),
                        name: item_name.clone(),
                        quantity: 0.0,
                        revenue: 0.0,
                        category_id: category_id.clone(),
                    },
                    created_at.clone(),
                )
            });
            entry.0.quantity += quantity;
            entry.0.revenue += revenue;
            // Track the most-recent created_at for last_sold_at.
            if created_at > entry.1 {
                entry.1 = created_at.clone();
            }
            if (entry.0.name.trim().is_empty() || entry.0.name == "Item")
                && !item_name.trim().is_empty()
            {
                entry.0.name = item_name.clone();
            }
            if entry.0.category_id.is_none() && category_id.is_some() {
                entry.0.category_id = category_id.clone();
            }

            if let Some(sale_date) = created_at
                .get(0..10)
                .filter(|value| !value.trim().is_empty())
            {
                let daily_key = (
                    branch_id.clone(),
                    sale_date.to_string(),
                    menu_item_id.clone(),
                );
                let daily_entry =
                    by_branch_date_item
                        .entry(daily_key)
                        .or_insert_with(|| AggregatedTopItem {
                            menu_item_id: menu_item_id.clone(),
                            name: item_name.clone(),
                            quantity: 0.0,
                            revenue: 0.0,
                            category_id: category_id.clone(),
                        });
                daily_entry.quantity += quantity;
                daily_entry.revenue += revenue;
                if (daily_entry.name.trim().is_empty() || daily_entry.name == "Item")
                    && !item_name.trim().is_empty()
                {
                    daily_entry.name = item_name;
                }
                if daily_entry.category_id.is_none() && category_id.is_some() {
                    daily_entry.category_id = category_id;
                }
            }
        }
    }
    drop(stmt); // release the prepared statement before reusing the conn for upserts

    let mut upserts = 0usize;
    for ((branch_id, menu_item_id), (item, last_sold_at)) in by_branch_item {
        // UPSERT: increment counters when the (branch, menu_item) row
        // already exists. The COALESCE on name/category_id keeps any
        // previously-stored value if the new aggregate happens to have
        // a placeholder.
        conn.execute(
            "INSERT INTO top_sellers_rolling
                (branch_id, menu_item_id, name, category_id,
                 total_quantity, total_revenue, last_sold_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, datetime('now'))
             ON CONFLICT (branch_id, menu_item_id) DO UPDATE SET
                total_quantity = top_sellers_rolling.total_quantity + excluded.total_quantity,
                total_revenue  = top_sellers_rolling.total_revenue  + excluded.total_revenue,
                name           = CASE WHEN top_sellers_rolling.name = 'Item' OR top_sellers_rolling.name = ''
                                      THEN excluded.name ELSE top_sellers_rolling.name END,
                category_id    = COALESCE(top_sellers_rolling.category_id, excluded.category_id),
                last_sold_at   = CASE WHEN excluded.last_sold_at > COALESCE(top_sellers_rolling.last_sold_at, '')
                                      THEN excluded.last_sold_at ELSE top_sellers_rolling.last_sold_at END,
                updated_at     = datetime('now')",
            rusqlite::params![
                branch_id,
                menu_item_id,
                item.name,
                item.category_id,
                item.quantity,
                item.revenue,
                last_sold_at,
            ],
        )
        .map_err(|e| format!("top_sellers_rolling upsert {menu_item_id}: {e}"))?;
        upserts += 1;
    }

    for ((branch_id, sale_date, menu_item_id), item) in by_branch_date_item {
        conn.execute(
            "INSERT INTO top_sellers_daily
                (branch_id, sale_date, menu_item_id, name, category_id,
                 total_quantity, total_revenue, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, datetime('now'))
             ON CONFLICT (branch_id, sale_date, menu_item_id) DO UPDATE SET
                total_quantity = top_sellers_daily.total_quantity + excluded.total_quantity,
                total_revenue  = top_sellers_daily.total_revenue  + excluded.total_revenue,
                name           = CASE WHEN top_sellers_daily.name = 'Item' OR top_sellers_daily.name = ''
                                      THEN excluded.name ELSE top_sellers_daily.name END,
                category_id    = COALESCE(top_sellers_daily.category_id, excluded.category_id),
                updated_at     = datetime('now')",
            rusqlite::params![
                branch_id,
                sale_date,
                menu_item_id,
                item.name,
                item.category_id,
                item.quantity,
                item.revenue,
            ],
        )
        .map_err(|e| format!("top_sellers_daily upsert {menu_item_id}: {e}"))?;
    }

    // Featured only needs a seven-day window. Keep a wider bounded archive
    // for diagnostics without allowing this local cache to grow forever.
    conn.execute(
        "DELETE FROM top_sellers_daily
         WHERE sale_date < date(
             (SELECT MAX(sale_date) FROM top_sellers_daily),
             '-35 days'
         )",
        [],
    )
    .map_err(|e| format!("top_sellers_daily prune: {e}"))?;

    Ok(upserts)
}

/// Loads archived sales for an exact date range. Keeping daily buckets is
/// what lets the Featured tab rank the last seven days rather than lifetime
/// totals after Z-report cleanup removes the original order rows.
fn load_daily_top_items(
    conn: &rusqlite::Connection,
    branch_id: &str,
    date_from: &str,
    date_to: &str,
) -> Result<Vec<AggregatedTopItem>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT menu_item_id,
                    MAX(name),
                    MAX(category_id),
                    SUM(total_quantity),
                    SUM(total_revenue)
             FROM top_sellers_daily
             WHERE (
                    ?1 = ''
                    OR branch_id = ?1
                    OR TRIM(COALESCE(branch_id, '')) = ''
                   )
               AND sale_date >= ?2
               AND sale_date <= ?3
             GROUP BY menu_item_id",
        )
        .map_err(|e| format!("load_daily_top_items prepare: {e}"))?;

    let rows = stmt
        .query_map(rusqlite::params![branch_id, date_from, date_to], |row| {
            Ok(AggregatedTopItem {
                menu_item_id: row.get::<_, String>(0)?,
                name: row.get::<_, String>(1)?,
                category_id: row.get::<_, Option<String>>(2)?,
                quantity: row.get::<_, f64>(3)?,
                revenue: row.get::<_, f64>(4)?,
            })
        })
        .map_err(|e| format!("load_daily_top_items query: {e}"))?;

    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| format!("load_daily_top_items row: {e}"))?);
    }
    Ok(out)
}

/// Merges two AggregatedTopItem lists (live + archived), summing
/// per-menu-item counters. Used by `report_get_top_items` and
/// `report_get_weekly_top_items` so the Featured tab reflects both
/// historical and current activity.
fn merge_aggregated_top_items(
    primary: Vec<AggregatedTopItem>,
    secondary: Vec<AggregatedTopItem>,
) -> Vec<AggregatedTopItem> {
    let mut by_id: std::collections::HashMap<String, AggregatedTopItem> =
        std::collections::HashMap::new();
    for item in primary.into_iter().chain(secondary.into_iter()) {
        let key = item.menu_item_id.clone();
        let entry = by_id.entry(key).or_insert_with(|| AggregatedTopItem {
            menu_item_id: item.menu_item_id.clone(),
            name: item.name.clone(),
            quantity: 0.0,
            revenue: 0.0,
            category_id: item.category_id.clone(),
        });
        entry.quantity += item.quantity;
        entry.revenue += item.revenue;
        if (entry.name.trim().is_empty() || entry.name == "Item") && !item.name.trim().is_empty() {
            entry.name = item.name;
        }
        if entry.category_id.is_none() {
            entry.category_id = item.category_id;
        }
    }
    let mut items: Vec<AggregatedTopItem> = by_id.into_values().collect();
    items.sort_by(|left, right| {
        right
            .quantity
            .partial_cmp(&left.quantity)
            .unwrap_or(Ordering::Equal)
            .then_with(|| {
                right
                    .revenue
                    .partial_cmp(&left.revenue)
                    .unwrap_or(Ordering::Equal)
            })
            .then_with(|| left.name.cmp(&right.name))
    });
    items
}

fn report_midnight_utc<Z: chrono::TimeZone>(
    date: chrono::NaiveDate,
    zone: Z,
) -> Result<String, String> {
    let midnight = date.and_hms_opt(0, 0, 0).ok_or("Invalid report date")?;
    // Some zones skip midnight when daylight saving begins.
    for minute in 0..1440 {
        let local = midnight + chrono::Duration::minutes(minute);
        if let Some(instant) = zone.from_local_datetime(&local).earliest() {
            return Ok(instant.with_timezone(&Utc).to_rfc3339());
        }
    }
    Err("Report date does not exist in the store time zone".to_string())
}

fn report_instant_range(
    conn: &rusqlite::Connection,
    date: Option<&str>,
    now: chrono::DateTime<Utc>,
) -> Result<crate::data_helpers::ReportInstantRange, String> {
    let date = date.map(str::trim).filter(|date| !date.is_empty());
    if let Some(date) = date {
        let day = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
            .map_err(|e| format!("Invalid report date: {e}"))?;
        let next = day.succ_opt().ok_or("Report date out of range")?;
        let zone = crate::store_time::resolve_store_time_zone(conn);
        let midnight = |date| match zone {
            Some(zone) => report_midnight_utc(date, zone),
            None => report_midnight_utc(date, Local),
        };
        return Ok(crate::data_helpers::ReportInstantRange {
            start: Some(midnight(day)?),
            end: midnight(next)?,
            calendar_day: true,
        });
    }
    let start = crate::business_day::stored_period_start(conn)
        .filter(|value| !crate::business_day::is_epoch_timestamp(value))
        .and_then(|value| crate::store_time::parse_stored_instant(&value))
        .map(|instant| instant.to_rfc3339());
    Ok(crate::data_helpers::ReportInstantRange {
        start,
        end: now.to_rfc3339(),
        calendar_day: false,
    })
}

fn load_report_rows_for_day(
    conn: &rusqlite::Connection,
    branch_id: &str,
    date: Option<&str>,
) -> Result<Vec<crate::data_helpers::ReportOrderRow>, String> {
    let range = report_instant_range(conn, date, Utc::now())?;
    crate::data_helpers::load_orders_for_instant_range(conn, branch_id, &range, false)
}

fn report_statistics(rows: &[crate::data_helpers::ReportOrderRow]) -> serde_json::Value {
    let mut total_sales = 0.0;
    let mut finished = 0;
    let mut completed = 0;
    let mut cancelled = 0;
    for (status, _, _, _, total, _) in rows {
        let status = status.to_lowercase();
        if matches!(status.as_str(), "completed" | "delivered") {
            total_sales += total;
            finished += 1;
        }
        if matches!(
            status.as_str(),
            "completed" | "delivered" | "approved" | "ready"
        ) {
            completed += 1;
        }
        if matches!(status.as_str(), "cancelled" | "canceled" | "declined") {
            cancelled += 1;
        }
    }
    let average = if finished > 0 {
        total_sales / finished as f64
    } else {
        0.0
    };
    serde_json::json!({
        "success": true,
        "totalOrders": rows.len(),
        "completedOrders": completed,
        "cancelledOrders": cancelled,
        "totalSales": total_sales,
        "averageOrderValue": average,
        "avgOrderValue": average,
    })
}

fn report_sales_trend(
    conn: &rusqlite::Connection,
    branch_id: &str,
    days: i64,
    now: chrono::DateTime<Utc>,
) -> Result<Vec<serde_json::Value>, String> {
    let mut points: Vec<serde_json::Value> = Vec::new();
    let today = crate::business_day::local_report_date_from_timestamp(
        &now.to_rfc3339(),
        crate::store_time::resolve_store_time_zone(conn),
    );
    let today = chrono::NaiveDate::parse_from_str(&today, "%Y-%m-%d").map_err(|e| e.to_string())?;
    for i in (0..days).rev() {
        let date = (today - chrono::Duration::days(i))
            .format("%Y-%m-%d")
            .to_string();
        let range = report_instant_range(conn, Some(&date), now)?;
        let orders =
            crate::data_helpers::load_orders_for_instant_range(conn, &branch_id, &range, true)?;
        let statistics = report_statistics(&orders);
        points.push(serde_json::json!({
            "date": date,
            "sales": statistics["totalSales"],
            "revenue": statistics["totalSales"],
            "avgOrderValue": statistics["averageOrderValue"],
            "orders": orders.len()
        }));
    }
    Ok(points)
}

fn report_hourly_sales(
    rows: Vec<crate::data_helpers::ReportOrderRow>,
    zone: Option<chrono_tz::Tz>,
) -> Vec<serde_json::Value> {
    use chrono::Timelike;
    let mut orders = [0i64; 24];
    let mut revenue = [0.0; 24];
    for (status, created_at, _, _, total, items) in rows {
        if is_cancelled_status(&status) {
            continue;
        }
        let Some(instant) = crate::store_time::parse_stored_instant(&created_at) else {
            continue;
        };
        let hour = match zone {
            Some(zone) => instant.with_timezone(&zone).hour(),
            None => instant.with_timezone(&Local).hour(),
        } as usize;
        orders[hour] += 1;
        revenue[hour] += if total > 0.0 {
            total
        } else {
            crate::parse_item_totals(&items).0
        };
    }
    (0..24)
        .map(|hour| {
            serde_json::json!({
                "hour": hour, "orders": orders[hour], "revenue": revenue[hour],
            })
        })
        .collect()
}

fn extract_z_report_id_from_payload(payload: &serde_json::Value) -> Option<String> {
    crate::value_str(payload, &["zReportId", "z_report_id", "id"])
        .or_else(|| {
            payload.get("snapshot").and_then(|snapshot| {
                crate::value_str(snapshot, &["id", "zReportId", "z_report_id"])
            })
        })
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
}

#[allow(dead_code)]
fn number_from_value(value: &serde_json::Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_i64().map(|v| v as f64))
        .or_else(|| value.as_u64().map(|v| v as f64))
}

#[allow(dead_code)]
fn number_from_pointers(value: &serde_json::Value, pointers: &[&str]) -> Option<f64> {
    for pointer in pointers {
        if let Some(v) = value.pointer(pointer).and_then(number_from_value) {
            return Some(v);
        }
    }
    None
}

fn string_from_pointers(value: &serde_json::Value, pointers: &[&str]) -> Option<String> {
    for pointer in pointers {
        if let Some(v) = value
            .pointer(pointer)
            .and_then(|raw| raw.as_str())
            .map(|raw| raw.trim().to_string())
            .filter(|raw| !raw.is_empty())
        {
            return Some(v);
        }
    }
    None
}

fn snapshot_or_payload(payload: &serde_json::Value) -> Option<serde_json::Value> {
    payload.get("snapshot").cloned().or_else(|| {
        if payload.get("sales").is_some()
            || payload.get("cashDrawer").is_some()
            || payload.get("driverEarnings").is_some()
            || payload.get("date").is_some()
        {
            Some(payload.clone())
        } else {
            None
        }
    })
}

fn flatten_generated_z_report_data(generated: &serde_json::Value) -> serde_json::Value {
    let mut report_data = match generated
        .get("report")
        .and_then(|report| report.get("reportJson"))
    {
        Some(serde_json::Value::String(raw)) => {
            serde_json::from_str::<serde_json::Value>(raw).unwrap_or_else(|_| generated.clone())
        }
        Some(value) => value.clone(),
        None => generated.clone(),
    };
    let Some(report) = generated.get("report") else {
        return report_data;
    };
    let Some(obj) = report_data.as_object_mut() else {
        return report_data;
    };

    // This command previews new reports; the single-shift path also discards its
    // temporary generated row. Only an existing stored response owns a print ID.
    obj.remove("zReportId");
    obj.remove("z_report_id");
    if generated
        .get("existing")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        if let Some(id) = extract_z_report_id_from_payload(generated)
            .or_else(|| extract_z_report_id_from_payload(report))
        {
            obj.insert("zReportId".to_string(), serde_json::Value::String(id));
        }
    }
    if let Some(readiness) = generated.get("giftCloseReadiness") {
        obj.insert("giftCloseReadiness".to_string(), readiness.clone());
    }

    for (key, value) in [
        ("shiftId", value_str(report, &["shiftId", "shift_id"])),
        (
            "terminalId",
            value_str(report, &["terminalId", "terminal_id"]),
        ),
        (
            "terminalName",
            value_str(report, &["terminalName", "terminal_name"]),
        ),
    ] {
        if !obj.contains_key(key) {
            if let Some(value) = value {
                obj.insert(key.to_string(), serde_json::Value::String(value));
            }
        }
    }

    if !obj.contains_key("shiftCount") {
        if let Some(count) = number_from_pointers(
            report,
            &[
                "/shiftCount",
                "/shift_count",
                "/reportJson/shifts/total",
                "/shifts/total",
            ],
        ) {
            obj.insert(
                "shiftCount".to_string(),
                serde_json::json!(count.round() as i64),
            );
        }
    }

    let period_start = obj
        .get("periodStart")
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| {
            obj.get("period")
                .and_then(|period| period.get("start"))
                .and_then(serde_json::Value::as_str)
                .map(ToOwned::to_owned)
        });
    let period_end = obj
        .get("periodEnd")
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| {
            obj.get("period")
                .and_then(|period| period.get("end"))
                .and_then(serde_json::Value::as_str)
                .map(ToOwned::to_owned)
        });

    if !obj.contains_key("period") && (period_start.is_some() || period_end.is_some()) {
        obj.insert(
            "period".to_string(),
            serde_json::json!({
                "start": period_start.clone(),
                "end": period_end.clone(),
            }),
        );
    }

    if !obj.contains_key("periodStart") {
        if let Some(period_start) = period_start {
            obj.insert(
                "periodStart".to_string(),
                serde_json::Value::String(period_start),
            );
        }
    }

    if !obj.contains_key("periodEnd") {
        if let Some(period_end) = period_end {
            obj.insert(
                "periodEnd".to_string(),
                serde_json::Value::String(period_end),
            );
        }
    }

    report_data
}

fn normalize_report_generate_payload(arg0: Option<serde_json::Value>) -> serde_json::Value {
    match arg0 {
        Some(serde_json::Value::String(shift_id)) => serde_json::json!({
            "shiftId": shift_id
        }),
        Some(v) => v,
        None => serde_json::json!({}),
    }
}

fn driver_record_earning_inner(
    conn: &mut rusqlite::Connection,
    driver_id: &str,
    shift_id: Option<&str>,
    order_id: &str,
    now: &str,
) -> Result<(String, order_ownership::DriverOwnershipAssignment), String> {
    let tx = crate::db::immediate_transaction(&conn)
        .map_err(|e| format!("begin driver earning transaction: {e}"))?;
    let resolved_shift_id = order_ownership::resolve_driver_shift_id(&tx, driver_id, shift_id)?
        .ok_or("No active driver shift found")?;
    let assignment = order_ownership::assign_order_to_driver_shift(
        &tx,
        order_id,
        driver_id,
        None,
        &resolved_shift_id,
        now,
    )?;
    let earning_id =
        order_ownership::upsert_driver_earning(&tx, order_id, driver_id, &assignment, now)?;
    let sync_payload = order_ownership::build_driver_earning_sync_payload(&tx, &earning_id)?;
    order_ownership::enqueue_or_refresh_driver_earning_sync_row(&tx, &earning_id, &sync_payload)?;
    tx.commit()
        .map_err(|e| format!("commit driver earning transaction: {e}"))?;

    Ok((earning_id, assignment))
}

#[tauri::command]
pub async fn driver_record_earning(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("driver_record_earning", move || {
        let db = app.state::<db::DbState>();
        let payload = arg0.unwrap_or(serde_json::json!({}));
        let driver_id =
            crate::value_str(&payload, &["driverId", "driver_id"]).ok_or("Missing driverId")?;
        let shift_id = crate::value_str(
            &payload,
            &["shiftId", "shift_id", "staffShiftId", "staff_shift_id"],
        );
        let order_id =
            crate::value_str(&payload, &["orderId", "order_id"]).ok_or("Missing orderId")?;
        let now = Utc::now().to_rfc3339();

        let mut conn = db.conn.lock().map_err(|e| e.to_string())?;
        // Founder rule 06/12/2026: a platform rider's order earns no store driver anything.
        crate::commands::orders::refuse_platform_fleet_store_driver_earning(&conn, &order_id)?;
        let (earning_id, assignment) = driver_record_earning_inner(
            &mut conn,
            &driver_id,
            shift_id.as_deref(),
            &order_id,
            &now,
        )?;
        let resolved_shift_id = assignment.driver_shift_id.clone();

        info!("Recorded driver earning {earning_id} for order {order_id}");

        Ok(serde_json::json!({
            "success": true,
            "data": {
                "id": earning_id,
                "driverId": driver_id,
                "shiftId": resolved_shift_id,
                "orderId": order_id,
                "branchId": assignment.branch_id,
                "deliveryFee": assignment.delivery_fee,
                "tipAmount": assignment.tip_amount,
                "totalEarning": assignment.delivery_fee + assignment.tip_amount,
                "paymentMethod": assignment.payment_method,
                "cashCollected": assignment.cash_collected,
                "cardAmount": assignment.card_amount,
                "cashToReturn": assignment.cash_collected,
                "settled": false,
                "createdAt": now,
                "updatedAt": now
            }
        }))
    })
    .await
}

#[tauri::command]
pub async fn driver_get_earnings(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("driver_get_earnings", move || {
        let db = app.state::<db::DbState>();
        let shift_id = parse_driver_shift_payload(arg0)?;
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT id, driver_id, staff_shift_id, order_id, branch_id,
                    delivery_fee, tip_amount, total_earning,
                    payment_method, cash_collected, card_amount, cash_to_return,
                    order_details, settled, settled_at, settlement_batch_id,
                    is_transferred, supabase_id, created_at, updated_at
             FROM driver_earnings
             WHERE staff_shift_id = ?1
             ORDER BY created_at DESC",
            )
            .map_err(|e| format!("driver_get_earnings prepare: {e}"))?;

        let rows = stmt
            .query_map(params![shift_id], |row| {
                Ok(serde_json::json!({
                    "id": row.get::<_, String>(0)?,
                    "driver_id": row.get::<_, String>(1)?,
                    "staff_shift_id": row.get::<_, Option<String>>(2)?,
                    "order_id": row.get::<_, String>(3)?,
                    "branch_id": row.get::<_, String>(4)?,
                    "delivery_fee": row.get::<_, f64>(5)?,
                    "tip_amount": row.get::<_, f64>(6)?,
                    "total_earning": row.get::<_, f64>(7)?,
                    "payment_method": row.get::<_, String>(8)?,
                    "cash_collected": row.get::<_, f64>(9)?,
                    "card_amount": row.get::<_, f64>(10)?,
                    "cash_to_return": row.get::<_, f64>(11)?,
                    "order_details": row.get::<_, Option<String>>(12)?,
                    "settled": row.get::<_, i32>(13)? != 0,
                    "settled_at": row.get::<_, Option<String>>(14)?,
                    "settlement_batch_id": row.get::<_, Option<String>>(15)?,
                    "is_transferred": row.get::<_, i32>(16)? != 0,
                    "supabase_id": row.get::<_, Option<String>>(17)?,
                    "created_at": row.get::<_, String>(18)?,
                    "updated_at": row.get::<_, String>(19)?,
                }))
            })
            .map_err(|e| format!("driver_get_earnings query: {e}"))?;

        let mut result = Vec::new();
        for row in rows {
            match row {
                Ok(v) => result.push(v),
                Err(e) => warn!("driver_get_earnings row error: {e}"),
            }
        }
        Ok(serde_json::json!(result))
    })
    .await
}

#[tauri::command]
pub async fn driver_get_shift_summary(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("driver_get_shift_summary", move || {
        let db = app.state::<db::DbState>();
        let shift_id = parse_driver_shift_payload(arg0)?;
        let conn = db.conn.lock().map_err(|e| e.to_string())?;

        let (
            count,
            total_fees,
            total_tips,
            total_earnings,
            cash_collected,
            card_amount,
            cash_to_return,
        ): (i64, f64, f64, f64, f64, f64, f64) = conn
            .query_row(
                "SELECT
                COUNT(*),
                COALESCE(SUM(delivery_fee), 0),
                COALESCE(SUM(tip_amount), 0),
                COALESCE(SUM(total_earning), 0),
                COALESCE(SUM(cash_collected), 0),
                COALESCE(SUM(card_amount), 0),
                COALESCE(SUM(cash_to_return), 0)
             FROM driver_earnings
             WHERE staff_shift_id = ?1",
                params![shift_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .map_err(|e| format!("driver_get_shift_summary query: {e}"))?;

        Ok(serde_json::json!({
            "success": true,
            "data": {
                "shiftId": shift_id,
                "entries": count,
                "totalDeliveries": count,
                "totalDeliveryFees": total_fees,
                "totalTips": total_tips,
                "totalEarnings": total_earnings,
                "cashCollected": cash_collected,
                "totalCashCollected": cash_collected,
                "cardAmount": card_amount,
                "totalCardAmount": card_amount,
                "totalCashToReturn": cash_to_return
            }
        }))
    })
    .await
}

#[tauri::command]
pub async fn driver_get_active(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("driver_get_active", move || {
        let db = app.state::<db::DbState>();
        let branch_id = parse_driver_branch_payload(arg0);
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT ss.id, ss.staff_id,
                    COALESCE(
                        NULLIF(TRIM(ss.staff_name), ''),
                        (SELECT s2.staff_name FROM staff_shifts s2
                         WHERE s2.staff_id = ss.staff_id
                           AND TRIM(COALESCE(s2.staff_name, '')) <> ''
                         ORDER BY s2.check_in_time DESC LIMIT 1)
                    ) AS resolved_name,
                    ss.branch_id, ss.check_in_time,
                    COALESCE(oc.active_count, 0) AS active_order_count
             FROM staff_shifts ss
             LEFT JOIN (
                 SELECT driver_id, COUNT(*) AS active_count
                 FROM orders
                 WHERE LOWER(COALESCE(order_type, '')) = 'delivery'
                   AND LOWER(COALESCE(status, '')) NOT IN ('completed', 'cancelled', 'voided', 'delivered')
                   AND driver_id IS NOT NULL
                 GROUP BY driver_id
             ) oc ON oc.driver_id = ss.staff_id
             WHERE ss.role_type = 'driver' AND ss.status = 'active'
               AND (?1 = '' OR ss.branch_id = ?1)
             ORDER BY ss.check_in_time ASC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(rusqlite::params![branch_id], |row| {
                let staff_id: String = row.get(1)?;
                let staff_name: Option<String> = row.get(2)?;
                let active_count: i64 = row.get(5)?;
                let status = if active_count > 0 {
                    "busy"
                } else {
                    "available"
                };
                Ok(serde_json::json!({
                    // Fields matching the frontend Driver interface
                    "id": &staff_id,
                    "name": staff_name.as_deref().unwrap_or(""),
                    "phone": "",
                    "status": status,
                    "current_orders": active_count,
                    "assignable": true,
                    "availabilityReason": "active",
                    // Backward-compatible fields
                    "shiftId": row.get::<_, String>(0)?,
                    "staffId": &staff_id,
                    "staffName": &staff_name,
                    "branchId": row.get::<_, Option<String>>(3)?,
                    "checkInTime": row.get::<_, String>(4)?,
                }))
            })
            .map_err(|e| e.to_string())?;
        let data: Vec<serde_json::Value> = rows.filter_map(|r| r.ok()).collect();
        Ok(serde_json::json!({ "success": true, "data": data }))
    })
    .await
}

#[tauri::command]
pub async fn delivery_zone_track_validation(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("delivery_zone_track_validation", move || {
        let db = app.state::<db::DbState>();
        let mut payload = arg0.unwrap_or(serde_json::json!({}));
        let id = crate::value_str(&payload, &["id"])
            .unwrap_or_else(|| format!("dzv-{}", uuid::Uuid::new_v4()));
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("id".to_string(), serde_json::json!(id));
            obj.entry("timestamp".to_string())
                .or_insert(serde_json::json!(Utc::now().to_rfc3339()));
        }
        let mut logs = crate::read_local_json_array(&db, "delivery_validation_logs_v1")?;
        logs.push(payload.clone());
        crate::write_local_json(
            &db,
            "delivery_validation_logs_v1",
            &serde_json::Value::Array(logs),
        )?;
        Ok(serde_json::json!({ "success": true, "data": payload, "aggregated": false }))
    })
    .await
}

#[tauri::command]
pub async fn delivery_zone_get_analytics(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("delivery_zone_get_analytics", move || {
        let db = app.state::<db::DbState>();
        let zone_filter = parse_delivery_zone_analytics_payload(arg0);
        let logs = crate::read_local_json_array(&db, "delivery_validation_logs_v1")?;
        let mut total = 0i64;
        let mut valid = 0i64;
        let mut overrides = 0i64;
        for row in logs {
            if let Some(zone) = zone_filter.as_ref() {
                let zid = crate::value_str(&row, &["zoneId", "zone_id"]).unwrap_or_default();
                if &zid != zone {
                    continue;
                }
            }
            total += 1;
            let result = crate::value_str(&row, &["result"])
                .unwrap_or_default()
                .to_lowercase();
            if matches!(result.as_str(), "valid" | "ok" | "success" | "inside_zone") {
                valid += 1;
            }
            if row
                .get("overrideApplied")
                .or_else(|| row.get("override_applied"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                overrides += 1;
            }
        }
        Ok(serde_json::json!({
            "success": true,
            "data": [{
                "zoneId": zone_filter,
                "totalValidations": total,
                "validCount": valid,
                "invalidCount": total - valid,
                "overrideCount": overrides,
                "validRate": if total > 0 { (valid as f64) / (total as f64) } else { 0.0 }
            }]
        }))
    })
    .await
}

#[tauri::command]
pub async fn delivery_zone_request_override(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let payload = arg0.unwrap_or(serde_json::json!({}));
    Ok(serde_json::json!({
        "success": true,
        "data": {
            "approved": true,
            "requestedAt": Utc::now().to_rfc3339(),
            "request": payload
        }
    }))
}

#[tauri::command]
pub async fn report_get_today_statistics(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("report_get_today_statistics", move || {
        let db = app.state::<db::DbState>();
        let payload = parse_report_today_statistics_payload(arg0);
        let branch_id = payload
            .branch_id
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_default();
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let range = report_instant_range(&conn, payload.date.as_deref(), Utc::now())?;
        let orders =
            crate::data_helpers::load_orders_for_instant_range(&conn, &branch_id, &range, true)?;
        Ok(report_statistics(&orders))
    })
    .await
}

#[tauri::command]
pub async fn report_get_sales_trend(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("report_get_sales_trend", move || {
        let db = app.state::<db::DbState>();
        let payload = parse_report_sales_trend_payload(arg0);
        let branch_id = payload
            .branch_id
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_default();
        let days = payload.days.unwrap_or(7).clamp(1, 60);
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let points = report_sales_trend(&conn, &branch_id, days, Utc::now())?;
        Ok(serde_json::json!({ "success": true, "data": points }))
    })
    .await
}

#[tauri::command]
pub async fn report_get_top_items(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("report_get_top_items", move || {
        let db = app.state::<db::DbState>();
        let payload = parse_report_top_items_payload(arg0);
        let branch_id = payload
            .branch_id
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_default();
        let limit = payload.limit.unwrap_or(10).clamp(1, 50) as usize;
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let date = payload
            .date
            .as_deref()
            .map(str::trim)
            .filter(|date| !date.is_empty());
        let range = report_instant_range(&conn, date, Utc::now())?;
        let orders =
            crate::data_helpers::load_orders_for_instant_range(&conn, &branch_id, &range, true)?;
        let live = aggregate_top_items_from_order_rows(
            orders
                .into_iter()
                .map(|(status, _, _, _, _, items)| (status, items)),
        );
        // The open day must not pick up items archived by an earlier Z today.
        let archived = date
            .map(|date| load_daily_top_items(&conn, &branch_id, date, date).unwrap_or_default())
            .unwrap_or_default();
        let merged = merge_aggregated_top_items(live, archived);
        let top = top_items_to_json(merged, limit);
        Ok(serde_json::json!({ "success": true, "data": top }))
    })
    .await
}

#[tauri::command]
pub async fn report_get_weekly_top_items(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("report_get_weekly_top_items", move || {
        let db = app.state::<db::DbState>();
        let payload = parse_report_weekly_top_items_payload(arg0);
        let branch_id = payload
            .branch_id
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_default();
        let limit = payload.limit.unwrap_or(10).clamp(1, 50) as usize;
        let today = Local::now().format("%Y-%m-%d").to_string();
        let from = (Local::now() - chrono::Duration::days(6))
            .format("%Y-%m-%d")
            .to_string();
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let orders = crate::load_orders_for_period(&conn, &branch_id, &from, &today)?;
        let live = aggregate_top_items_from_order_rows(
            orders
                .into_iter()
                .map(|(_id, status, _created, items, _staff, _payment_method)| (status, items)),
        );
        // Merge only the archived daily buckets inside this exact seven-day
        // window. The former lifetime aggregate made old favorites outrank
        // what customers actually bought this week.
        let archived = load_daily_top_items(&conn, &branch_id, &from, &today).unwrap_or_default();
        let merged = merge_aggregated_top_items(live, archived);
        let top = top_items_to_json(merged, limit);
        Ok(serde_json::json!({ "success": true, "data": top }))
    })
    .await
}

#[tauri::command]
pub async fn report_get_daily_staff_performance(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("report_get_daily_staff_performance", move || {
        let db = app.state::<db::DbState>();
        let payload = parse_report_daily_staff_performance_payload(arg0);
        let branch_id = payload
            .branch_id
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_default();
        let date = payload
            .date
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| Local::now().format("%Y-%m-%d").to_string());
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let orders = crate::load_orders_for_period(&conn, &branch_id, &date, &date)?;
        let mut perf: std::collections::HashMap<String, (i64, f64)> =
            std::collections::HashMap::new();
        for (_id, _status, _created, items, staff, _payment_method) in orders {
            let staff_id = staff.unwrap_or_else(|| "unknown".to_string());
            let (total, _) = crate::parse_item_totals(&items);
            let entry = perf.entry(staff_id).or_insert((0, 0.0));
            entry.0 += 1;
            entry.1 += total;
        }
        let data: Vec<serde_json::Value> = perf
            .into_iter()
            .map(|(staff_id, (orders_count, sales_total))| {
                serde_json::json!({
                    "staffId": staff_id,
                    "orders": orders_count,
                    "sales": sales_total
                })
            })
            .collect();
        Ok(serde_json::json!({ "success": true, "data": data }))
    })
    .await
}

#[tauri::command]
pub async fn report_get_hourly_sales(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("report_get_hourly_sales", move || {
        let db = app.state::<db::DbState>();
        let payload = parse_report_today_statistics_payload(arg0);
        let branch_id = payload
            .branch_id
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_default();
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let rows = load_report_rows_for_day(&conn, &branch_id, payload.date.as_deref())?;
        let data = report_hourly_sales(rows, crate::store_time::resolve_store_time_zone(&conn));

        Ok(serde_json::json!({ "success": true, "data": data }))
    })
    .await
}

pub(crate) fn load_payment_method_breakdown_for_day(
    conn: &rusqlite::Connection,
    branch_id: &str,
    date: &str,
) -> Result<serde_json::Value, String> {
    let range = report_instant_range(conn, Some(date), Utc::now())?;
    load_payment_method_breakdown_for_range(conn, branch_id, &range)
}

fn load_payment_method_breakdown_for_range(
    conn: &rusqlite::Connection,
    branch_id: &str,
    range: &crate::data_helpers::ReportInstantRange,
) -> Result<serde_json::Value, String> {
    let (lower, upper) = if range.calendar_day {
        (">=", "<")
    } else {
        (">", "<=")
    };
    let mut result = serde_json::json!({
        "cash": {"count":0,"total":0.0}, "card": {"count":0,"total":0.0},
        "twint": {"count":0,"total":0.0}, "other": {"count":0,"total":0.0},
    });
    let mut stmt = conn.prepare(&format!(
        "SELECT op.method, COUNT(*), COALESCE(SUM(COALESCE(op.amount_cents, CAST(ROUND(op.amount * 100) AS INTEGER))),0)
         FROM order_payments op JOIN orders o ON o.id = op.order_id
         WHERE (?1 = '' OR o.branch_id = ?1) AND (?2 IS NULL OR julianday(op.created_at) {lower} julianday(?2))
           AND julianday(op.created_at) {upper} julianday(?3)
           AND op.status = 'completed'
           AND (op.method <> 'twint' OR op.currency = 'CHF')
           AND NOT (COALESCE(op.payment_origin,'') = 'sync_reconstructed' AND TRIM(COALESCE(op.remote_payment_id,'')) = '')
           AND COALESCE(o.is_ghost,0) = 0 AND COALESCE(o.is_test,0) = 0
           AND COALESCE(o.order_context,'') <> 'repair_settlement'
           AND (op.method = 'twint' OR o.status NOT IN ('cancelled','canceled','refunded'))
         GROUP BY op.method"
    )).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![branch_id, range.start, range.end], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    for row in rows {
        let (method, count, cents) = row.map_err(|e| e.to_string())?;
        let key = match method.as_str() {
            "cash" => "cash",
            "card" => "card",
            "twint" => "twint",
            _ => "other",
        };
        let bucket = &mut result[key];
        bucket["count"] = serde_json::json!(bucket["count"].as_i64().unwrap_or_default() + count);
        bucket["total"] = serde_json::json!(
            bucket["total"].as_f64().unwrap_or_default()
                + crate::money::Cents::new(cents).to_f64_dp2()
        );
    }
    Ok(result)
}

#[tauri::command]
pub async fn report_get_payment_method_breakdown(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("report_get_payment_method_breakdown", move || {
        let db = app.state::<db::DbState>();
        let payload = parse_report_today_statistics_payload(arg0);
        let branch_id = payload
            .branch_id
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_default();
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let range = report_instant_range(&conn, payload.date.as_deref(), Utc::now())?;
        let data = load_payment_method_breakdown_for_range(&conn, &branch_id, &range)?;
        Ok(serde_json::json!({"success": true, "data": data}))
    })
    .await
}

#[tauri::command]
pub async fn report_get_order_type_breakdown(
    arg0: Option<serde_json::Value>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    run_blocking_command("report_get_order_type_breakdown", move || {
        let db = app.state::<db::DbState>();
        let payload = parse_report_today_statistics_payload(arg0);
        let branch_id = payload
            .branch_id
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_default();
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        let rows = load_report_rows_for_day(&conn, &branch_id, payload.date.as_deref())?;

        let mut delivery_count = 0i64;
        let mut delivery_total = 0.0f64;
        let mut instore_count = 0i64;
        let mut instore_total = 0.0f64;

        for (status, _created_at, _payment_method, order_type, total_amount, items) in rows {
            if is_cancelled_status(&status) {
                continue;
            }
            let order_type = order_type.unwrap_or_default().to_ascii_lowercase();
            let revenue = if total_amount > 0.0 {
                total_amount
            } else {
                crate::parse_item_totals(&items).0
            };

            if order_type == "delivery" {
                delivery_count += 1;
                delivery_total += revenue;
            } else if matches!(
                order_type.as_str(),
                // «Υπηρεσίες» (`service`) is in-store money, like a pickup.
                "dine-in" | "dinein" | "takeaway" | "pickup" | "service" | "instore" | "in-store"
            ) {
                instore_count += 1;
                instore_total += revenue;
            }
        }

        Ok(serde_json::json!({
            "success": true,
            "data": {
                "delivery": {
                    "count": delivery_count,
                    "total": delivery_total,
                },
                "instore": {
                    "count": instore_count,
                    "total": instore_total,
                }
            }
        }))
    })
    .await
}

#[tauri::command]
pub async fn report_print_z_report(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("report_print_z_report", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let payload = arg0.unwrap_or(serde_json::json!({}));
        if let Some(z_report_id) = extract_z_report_id_from_payload(&payload) {
            return zreport::print_z_report(
                &db,
                &serde_json::json!({ "zReportId": z_report_id }),
                crate::main_thread::shared(),
            );
        }

        let Some(mut snapshot) = snapshot_or_payload(&payload) else {
            return Ok(serde_json::json!({
                "success": false,
                "error": "Missing snapshot payload for queued z-report print",
            }));
        };

        if snapshot.get("terminalName").is_none() {
            if let Some(terminal_name) = value_str(&payload, &["terminalName", "terminal_name"]) {
                if let Some(obj) = snapshot.as_object_mut() {
                    obj.insert(
                        "terminalName".to_string(),
                        serde_json::Value::String(terminal_name),
                    );
                }
            }
        }

        let report_date = value_str(&snapshot, &["date", "reportDate", "report_date"])
            .or_else(|| string_from_pointers(&snapshot, &["/date", "/reportDate", "/report_date"]))
            .unwrap_or_else(|| Local::now().format("%Y-%m-%d").to_string());
        let synthetic_id = format!(
            "snapshot-{}-{}",
            report_date.replace(|ch: char| !ch.is_ascii_alphanumeric(), ""),
            Utc::now().timestamp_millis()
        );

        if !crate::print::is_print_action_enabled(&db, "z_report") {
            return Ok(serde_json::json!({ "success": true, "skipped": true }));
        }
        print::enqueue_print_job_with_payload(
            &db,
            "z_report",
            &synthetic_id,
            None,
            Some(&snapshot),
            crate::main_thread::shared(),
        )
    })
    .await
}

#[tauri::command]
pub async fn report_generate_z_report(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
) -> Result<serde_json::Value, String> {
    let payload = normalize_report_generate_payload(arg0);

    // If payload has shiftId (and no branchId/date), use single-shift path
    let has_shift_id = payload.get("shiftId").and_then(|v| v.as_str()).is_some()
        || payload.get("shift_id").and_then(|v| v.as_str()).is_some();
    let has_branch_or_date = payload.get("branchId").and_then(|v| v.as_str()).is_some()
        || payload.get("date").and_then(|v| v.as_str()).is_some();

    let generated = if has_shift_id && !has_branch_or_date {
        let generated = zreport::generate_z_report(&db, &payload)?;
        if !generated
            .get("existing")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            if let Some(z_report_id) = extract_z_report_id_from_payload(&generated) {
                zreport::discard_generated_z_report_by_id(&db, &z_report_id)?;
            }
        }
        generated
    } else {
        zreport::preview_z_report_for_date(&db, &payload)?
    };

    // Frontend expects report_json fields (sales, cashDrawer, etc.) directly
    // under "data". Extract reportJson from the nested response.
    let mut report_data = flatten_generated_z_report_data(&generated);
    if has_branch_or_date && generated["existing"] != true {
        let (checks, replaying) = run_blocking_command("report_generate_z_report", || {
            let db = crate::main_thread::state::<db::DbState>();
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            crate::repairs::money_review(&conn)
        })
        .await?;
        if !checks.is_empty() {
            report_data["repairHandChecks"] = serde_json::Value::Array(checks);
        }
        if replaying {
            report_data["repairReplayPending"] = serde_json::json!(true);
        }
    }

    // The fiscal receipts still queued for the window the next Z closes, so
    // the cashier sees the blocker before confirming (Android shows the same
    // `fiscal_queue_not_empty` blocker in its readiness). The verdict is
    // refreshed behind the background throttle; the submit refreshes it again.
    let _ = crate::fiscal::status::refresh_if_due_from_stored_credentials().await;
    let fiscal_queue = match zreport::fiscal_queue_blockers_for_closeout(&db, &payload) {
        Ok(blockers) => blockers.to_json(),
        Err(error) => {
            warn!(error = %error, "Failed to read the fiscal queue for the Z preview");
            serde_json::json!({ "status": "unavailable" })
        }
    };
    if let Some(data) = report_data.as_object_mut() {
        data.insert("fiscalQueue".to_string(), fiscal_queue);
    }

    Ok(serde_json::json!({ "success": true, "data": report_data }))
}

#[tauri::command]
pub async fn report_get_end_of_day_status(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    run_blocking_command("report_get_end_of_day_status", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let payload = normalize_report_generate_payload(arg0);
        zreport::get_end_of_day_status(&db, &payload)
    })
    .await
}

#[tauri::command]
pub async fn report_submit_z_report(
    arg0: Option<serde_json::Value>,
    db: tauri::State<'_, db::DbState>,
    sync_state: tauri::State<'_, std::sync::Arc<crate::sync::SyncState>>,
) -> Result<serde_json::Value, String> {
    let _support_critical = crate::support::critical_op::begin_critical(
        crate::support::critical_op::CriticalKind::ZClose,
    );
    let payload = arg0.unwrap_or(serde_json::json!({}));
    let mut stage = "pre_z_sync";
    let result = submit_z_report_through_stages(&payload, &db, &sync_state, &mut stage).await;

    // How this attempt ended, for support (`closeout_readiness.json` →
    // `lastCloseoutAttempt`). Recording never changes the answer.
    let attempt = zreport::closeout_attempt_from_result(stage, &result, &Utc::now().to_rfc3339());
    match db.conn.lock() {
        Ok(conn) => {
            if let Err(error) = zreport::record_last_closeout_attempt(&conn, &attempt) {
                warn!(error = %error, "Failed to record the last closeout attempt");
            }
        }
        Err(error) => warn!(error = %error, "Failed to record the last closeout attempt"),
    }
    result
}

/// The Z the till cannot close because it cannot reach the server (offline
/// audit 07/10/2026). Typed, so the renderer says it in the store's language
/// with what to do, instead of the native "pre-Z-report sync failed: reconcile
/// remote orders: Cannot reach admin dashboard at …" a Greek cashier used to
/// read. Nothing is generated, deleted or advanced; the day stays open.
///
/// Since the offline week (founder 21/10/2026) only a till that may not close
/// the day locally answers it (`close_z_report_without_server`): a waiter
/// phone, or a store whose fiscal plugin is active or never confirmed
/// inactive. `localCloseRefused` names which.
pub(crate) const Z_REPORT_OFFLINE_CODE: &str = "Z_REPORT_OFFLINE";

fn z_report_offline_response(stage: &str) -> serde_json::Value {
    serde_json::json!({
        "success": false,
        "errorCode": Z_REPORT_OFFLINE_CODE,
        "stage": stage,
        "error": "No connection to the server: the day cannot be closed now. Keep selling; close the day once the connection is back.",
    })
}

/// A closeout drain error that says the server could not be reached: the
/// transport texts `api::friendly_error` and reqwest produce.
fn is_server_unreachable_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    [
        "cannot reach admin dashboard",
        "timed out",
        "network error communicating with",
        "error sending request",
        "dns error",
        "connection refused",
        "network is unreachable",
        "no route to host",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// Public health can be green while this till cannot send its Z.
async fn closeout_drain_failed_offline(error: &str) -> bool {
    if error == "REMOTE_AUTH_PAUSED"
        || crate::is_terminal_auth_failure(error)
        || is_server_unreachable_error(error)
    {
        return true;
    }
    let status = crate::sync::check_closeout_readiness().await;
    status["isOnline"] != true || status["ready"] == false
}

/// The phone-shift check of a Z submission (founder rule 13/10/2026).
/// `Ok(Ok(closed))` proceeds with the unit's closed phone shifts (`None` when
/// the check does not apply: a server without the endpoint, or a till that is
/// not a Main); `Ok(Err(refusal))` is the typed refusal the renderer names.
async fn check_unit_phone_shifts(
    db: &db::DbState,
    payload: &serde_json::Value,
) -> Result<Result<Option<Vec<serde_json::Value>>, serde_json::Value>, String> {
    let window = zreport::unit_shift_check_window(db, payload)?;
    let outcome =
        crate::unit_shift_readiness::fetch_unit_readiness(db, window.since.as_deref()).await;
    Ok(unit_phone_shift_gate(
        outcome,
        window.frozen_cutoff.as_deref(),
    ))
}

/// Open phone shifts (of this Z's window) stop the Z, named; a check that
/// cannot be made stops it too, because the local day must not close without
/// it. Only a 404 or a till that is not a Main proceed unchecked.
fn unit_phone_shift_gate(
    outcome: crate::unit_shift_readiness::UnitReadinessOutcome,
    frozen_cutoff: Option<&str>,
) -> Result<Option<Vec<serde_json::Value>>, serde_json::Value> {
    use crate::unit_shift_readiness::{
        open_shifts_holding_z, z_unit_shifts_open_response, z_unit_shifts_unavailable_response,
        UnitReadinessOutcome,
    };
    match outcome {
        UnitReadinessOutcome::Ready(readiness) => {
            let holding = open_shifts_holding_z(&readiness.open_shifts, frozen_cutoff);
            if holding.is_empty() {
                Ok(Some(readiness.closed_shifts))
            } else {
                warn!(
                    open_phone_shifts = holding.len(),
                    "Z refused: phone shifts of this register are still open"
                );
                Err(z_unit_shifts_open_response(&holding))
            }
        }
        UnitReadinessOutcome::Skipped(reason) => {
            info!(
                reason,
                "Phone-shift check skipped: the server has no readiness for this terminal"
            );
            Ok(None)
        }
        UnitReadinessOutcome::Unavailable(detail) => {
            Err(z_unit_shifts_unavailable_response(&detail))
        }
    }
}

/// The server held the queued Z (`409 Z_REPORT_UNIT_SHIFTS_OPEN`): a phone
/// checked in between the check above and the cutoff. The prepared Z stays
/// queued and the day open; the refusal names the shifts from a fresh read
/// (the server's own sentence when that read fails).
async fn queued_z_held_for_phone_shifts(
    db: &db::DbState,
    payload: &serde_json::Value,
) -> Result<Option<serde_json::Value>, String> {
    use crate::unit_shift_readiness::{
        fetch_unit_readiness, open_shifts_holding_z, z_unit_shifts_open_response,
        UnitReadinessOutcome, Z_REPORT_UNIT_SHIFTS_OPEN,
    };
    let held = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        crate::sync_queue::z_reports_waiting_for_unit_shifts(&conn)?
    };
    let Some(server_reason) = held.first() else {
        return Ok(None);
    };
    let window = zreport::unit_shift_check_window(db, payload)?;
    let open_shifts = match fetch_unit_readiness(db, window.since.as_deref()).await {
        UnitReadinessOutcome::Ready(readiness) => {
            open_shifts_holding_z(&readiness.open_shifts, window.frozen_cutoff.as_deref())
        }
        _ => Vec::new(),
    };
    let mut refusal = z_unit_shifts_open_response(&open_shifts);
    if open_shifts.is_empty() {
        // The queue keeps the code and the names the server's refusal gave.
        let sentence = server_reason
            .strip_prefix(Z_REPORT_UNIT_SHIFTS_OPEN)
            .map(|rest| rest.trim_start_matches(':').trim())
            .filter(|names| !names.is_empty())
            .map_or_else(
                || "Close the phone shifts before the Z.".to_string(),
                |names| format!("Close the phone shifts before the Z: {names}"),
            );
        refusal["error"] = serde_json::Value::String(sentence);
    }
    Ok(Some(refusal))
}

/// The Z submission itself. `stage` names the step reached, for the attempt
/// record.
async fn submit_z_report_through_stages(
    payload: &serde_json::Value,
    db: &db::DbState,
    sync_state: &crate::sync::SyncState,
    stage: &mut &'static str,
) -> Result<serde_json::Value, String> {
    // Is fiscalization active for this branch? Asked before the drain and
    // the checks (bounded), so a store without a fiscal plugin is neither
    // held by the fiscal guard nor by its fiscal rows in the drain, while an
    // unreachable server keeps the fail-closed behaviour (29/09/2026).
    let _ = crate::fiscal::status::refresh_for_closeout().await;
    // Local Zs the server confirmed meanwhile: their windows are cleaned
    // first, in order (offline week, founder 21/10/2026).
    zreport::sweep_confirmed_z_windows_now(db);

    *stage = "pre_z_sync";
    let pre_closeout_drain = match crate::sync::force_sync_until_closeout_stable(
        db,
        sync_state,
        crate::main_thread::shared(),
    )
    .await
    {
        Ok(state) => state,
        // Offline week (Ω3 α): the day closes on this till and its Z is
        // sent once the server is reachable, unless the till may not.
        Err(error) if closeout_drain_failed_offline(&error).await => {
            warn!(error = %error, "Z without the server: closing the day on this till");
            return close_z_report_without_server(payload, db, stage, None);
        }
        Err(error) => {
            return Err(format!(
                "Cannot close day: pre-Z-report sync failed: {error}"
            ))
        }
    };
    info!(
        passes_executed = pre_closeout_drain.passes_executed,
        any_progress = pre_closeout_drain.any_progress,
        remaining_unsynced_count = pre_closeout_drain.remaining_unsynced_count,
        remaining_blockers_summary = if pre_closeout_drain.remaining_blockers_summary.is_empty() {
            "none"
        } else {
            pre_closeout_drain.remaining_blockers_summary.as_str()
        },
        "Pre-closeout sync drain finished"
    );

    // Founder rule 13/10/2026: phones hand over to the Main, and no Z runs
    // while a phone shift of the unit is open. Those shifts live only on the
    // server, so this asks it, after the drain (the Z needs the server anyway)
    // and before anything is prepared, so a refusal leaves the day open.
    *stage = crate::unit_shift_readiness::UNIT_SHIFTS_STAGE;
    let closed_phone_shifts = match check_unit_phone_shifts(db, payload).await? {
        Ok(closed_phone_shifts) => closed_phone_shifts,
        Err(refusal) => return Ok(refusal),
    };
    // A queued Z the server held for phone shifts goes out now, not at its
    // next recheck: none is open any more.
    let woken = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        crate::sync_queue::wake_z_reports_waiting_for_unit_shifts(&conn)?
    };
    if woken > 0 {
        match crate::sync::force_sync_until_closeout_stable(
            db,
            sync_state,
            crate::main_thread::shared(),
        )
        .await
        {
            Ok(_) => {}
            Err(error) if closeout_drain_failed_offline(&error).await => {
                warn!(error = %error, "Z without the server: closing the day on this till");
                return close_z_report_without_server(payload, db, stage, None);
            }
            Err(error) => {
                return Err(format!(
                    "Cannot close day: pre-Z-report sync failed: {error}"
                ))
            }
        }
    }

    // Earlier Zs closed on this till are still waiting for the server after
    // this drain: this Z queues behind them, so it closes locally too and the
    // window order holds (design-o3-o4, "a new Z while local Zs are pending").
    // A till that may not close locally falls through to today's sync gate,
    // which names the queued Zs.
    if zreport::must_close_behind_local_zs(db, None)?
        && zreport::local_close_refusal(db, payload)?.is_none()
    {
        info!("Earlier local Zs still wait for the server: this Z closes on this till too");
        return close_z_report_without_server(payload, db, stage, None);
    }

    *stage = "sync_blocked";
    if let Some(response) =
        crate::sync::build_sync_closeout_blocked_response_for_stage(db, "pre-Z-report sync")?
    {
        return Ok(response);
    }

    *stage = "payment_blockers";
    let initial_blockers = zreport::unsettled_payment_blockers(db, payload)?;
    let blockers = if initial_blockers
        .iter()
        .any(|blocker| blocker.missing_local_payment_row())
    {
        let blocking_order_ids: Vec<String> = initial_blockers
            .iter()
            .filter(|blocker| blocker.missing_local_payment_row())
            .map(|blocker| blocker.order_id.clone())
            .collect();
        crate::sync::repair_local_payment_mirrors_for_orders(db, &blocking_order_ids)
            .await
            .map_err(|repair_error| {
                format!(
                    "Cannot close day: failed to refresh payment mirrors for blocking orders: {repair_error}"
                )
            })?;
        zreport::unsettled_payment_blockers(db, payload)?
    } else {
        initial_blockers
    };

    if !blockers.is_empty() {
        return Ok(payment_integrity::build_unsettled_payment_blocker_response(
            "Cannot generate Z-report",
            &blockers,
        ));
    }

    // The window's fiscal receipts must have reached the tax authority under
    // an active (or unknown) plugin — the close-day guard used to live only in
    // the legacy `zreport_generate` command, which the renderer never calls,
    // and checked today's UTC date. The refusal is typed; the renderer
    // localizes it (29/09/2026).
    *stage = "fiscal_guard";
    if let Some(response) = zreport::fiscal_close_blocked_response(db, payload)? {
        return Ok(response);
    }

    *stage = "prepare";
    let prepared = match zreport::prepare_z_report_submission_with_phone_shifts(
        db,
        payload,
        closed_phone_shifts.as_deref(),
    ) {
        Ok(prepared) => prepared,
        Err(error) => {
            let blockers = zreport::unsettled_payment_blockers(db, payload)?;
            if blockers.is_empty() {
                return Err(error);
            }
            return Ok(payment_integrity::build_unsettled_payment_blocker_response(
                "Cannot generate Z-report",
                &blockers,
            ));
        }
    };

    *stage = "post_submission_sync";
    let post_submission_drain = match crate::sync::force_sync_until_closeout_stable(
        db,
        sync_state,
        crate::main_thread::shared(),
    )
    .await
    {
        Ok(state) => state,
        // The connection dropped after the prepare: the prepared Z closes
        // on this till and is sent once the server is reachable. A till
        // that may not close locally keeps it queued with the day open,
        // as before: the next attempt sends it first.
        Err(error) if closeout_drain_failed_offline(&error).await => {
            warn!(error = %error, "Z after prepare without the server: closing the day on this till");
            return close_z_report_without_server(payload, db, stage, Some(prepared));
        }
        Err(error) => return Err(format!("Cannot close day: Z-report sync failed: {error}")),
    };
    info!(
        passes_executed = post_submission_drain.passes_executed,
        any_progress = post_submission_drain.any_progress,
        remaining_unsynced_count = post_submission_drain.remaining_unsynced_count,
        remaining_blockers_summary = if post_submission_drain.remaining_blockers_summary.is_empty()
        {
            "none"
        } else {
            post_submission_drain.remaining_blockers_summary.as_str()
        },
        "Post-submission sync drain finished"
    );
    if let Some(response) = queued_z_held_for_phone_shifts(db, payload).await? {
        *stage = crate::unit_shift_readiness::UNIT_SHIFTS_STAGE;
        return Ok(response);
    }
    // This Z waits behind earlier local Zs the drain could not confirm: it
    // closes on this till as they did (window order). Without earlier local
    // Zs nothing changes here.
    if zreport::must_close_behind_local_zs(db, prepared.z_report_id.as_deref())?
        && zreport::local_close_refusal(db, payload)?.is_none()
    {
        info!("Earlier local Zs still wait for the server: this Z closes on this till too");
        return close_z_report_without_server(payload, db, stage, Some(prepared));
    }
    if let Some(response) =
        crate::sync::build_sync_closeout_blocked_response_for_stage(db, "Z-report submission")?
    {
        return Ok(response);
    }

    *stage = "finalize";
    let mut result = zreport::finalize_prepared_z_report_submission(db, &prepared)?;
    if result["localCloseRefused"] == "no_report" {
        return Ok(result);
    }

    let z_report_id = extract_z_report_id_from_payload(&result)
        .or_else(|| {
            result
                .get("data")
                .and_then(extract_z_report_id_from_payload)
        })
        .or_else(|| {
            result
                .get("data")
                .and_then(|value| value.get("data"))
                .and_then(extract_z_report_id_from_payload)
        })
        .or_else(|| extract_z_report_id_from_payload(payload));

    if let Some(z_report_id) = z_report_id {
        enqueue_automatic_z_report_print(db, &z_report_id, &mut result);
    }

    let _ = crate::main_thread::emit("sync_complete", serde_json::json!({ "entity": "z_report" }));
    *stage = "submitted";
    Ok(result)
}

/// The printed Z of a closed day, when the store prints Zs.
fn enqueue_automatic_z_report_print(
    db: &db::DbState,
    z_report_id: &str,
    result: &mut serde_json::Value,
) {
    if !crate::print::is_print_action_enabled(db, "z_report") {
        return;
    }
    match print::enqueue_print_job(
        db,
        "z_report",
        z_report_id,
        None,
        crate::main_thread::shared(),
    ) {
        Ok(job) => {
            if let Some(obj) = result.as_object_mut() {
                obj.insert("autoPrintJob".to_string(), job);
            }
        }
        Err(error) => {
            warn!(
                z_report_id = %z_report_id,
                error = %error,
                "Failed to enqueue automatic z-report print job"
            );
        }
    }
}

/// The refusal of a Z the till cannot close without the server, naming why
/// it may not close locally (waiter phone, active or unconfirmed fiscal
/// plugin, nothing stored to send): today's `Z_REPORT_OFFLINE`.
pub(crate) fn z_report_offline_refusal(stage: &str, reason: &str) -> serde_json::Value {
    let mut response = z_report_offline_response(stage);
    response["localCloseRefused"] = serde_json::Value::String(reason.to_string());
    response
}

/// The Z without the server (offline week Ω3 α, founder 21/10/2026;
/// design-o3-o4 §Desktop): the local stages
/// ([`close_z_report_locally_core`]), then, once the day closed on this till,
/// the printed Z and the `sync_complete` event.
fn close_z_report_without_server(
    payload: &serde_json::Value,
    db: &db::DbState,
    stage: &mut &'static str,
    prepared: Option<zreport::PreparedZReportSubmission>,
) -> Result<serde_json::Value, String> {
    let mut result = close_z_report_locally_core(payload, db, stage, prepared)?;
    if result
        .get("localClose")
        .and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        return Ok(result);
    }
    let z_report_id = result
        .get("zReportId")
        .and_then(serde_json::Value::as_str)
        .map(ToString::to_string);
    if let Some(z_report_id) = z_report_id {
        enqueue_automatic_z_report_print(db, &z_report_id, &mut result);
    }
    let _ = crate::main_thread::emit("sync_complete", serde_json::json!({ "entity": "z_report" }));
    Ok(result)
}

/// The local stages of a Z without the server, with no `AppHandle` (the
/// offline-week tests drive this). They run in the online order minus the
/// server: no phone-shift check (phones cannot work offline), no sync gate
/// (unsent rows are expected), and today's payment blockers (without the
/// mirror repair, which needs the server), active-shift rule R3, gift close
/// and fiscal guard. Then the prepared Z closes on this till in one
/// transaction (`zreport::close_prepared_z_report_locally`) instead of the
/// post-submission drain and the rollover: nothing is deleted until the
/// server confirms it. `prepared`: a Z already prepared in this attempt (the
/// connection dropped after the prepare). Answers the local close, or the
/// refusal or blocker that stopped it; `stage` ends at `closed_local`.
pub(crate) fn close_z_report_locally_core(
    payload: &serde_json::Value,
    db: &db::DbState,
    stage: &mut &'static str,
    prepared: Option<zreport::PreparedZReportSubmission>,
) -> Result<serde_json::Value, String> {
    let reached = *stage;
    if let Some(reason) = zreport::local_close_refusal(db, payload)? {
        warn!(
            reason,
            "Z refused: this till may not close the day without the server"
        );
        return Ok(z_report_offline_refusal(reached, reason));
    }

    let prepared = match prepared {
        Some(prepared) => prepared,
        None => {
            *stage = "payment_blockers";
            let blockers = zreport::unsettled_payment_blockers(db, payload)?;
            if !blockers.is_empty() {
                return Ok(payment_integrity::build_unsettled_payment_blocker_response(
                    "Cannot generate Z-report",
                    &blockers,
                ));
            }

            *stage = "fiscal_guard";
            if let Some(response) = zreport::fiscal_close_blocked_response(db, payload)? {
                return Ok(response);
            }

            *stage = "prepare";
            match zreport::prepare_z_report_submission_with_phone_shifts(db, payload, None) {
                Ok(prepared) => prepared,
                Err(error) => {
                    let blockers = zreport::unsettled_payment_blockers(db, payload)?;
                    if blockers.is_empty() {
                        return Err(error);
                    }
                    return Ok(payment_integrity::build_unsettled_payment_blocker_response(
                        "Cannot generate Z-report",
                        &blockers,
                    ));
                }
            }
        }
    };
    if prepared.z_report_id.is_none() {
        // Nothing stored to send later (no closed shift in the window): the
        // day closes once the server is reachable, as before.
        return Ok(z_report_offline_refusal(reached, "no_report"));
    }

    *stage = "local_close";
    let result = zreport::close_prepared_z_report_locally(db, &prepared)?;
    *stage = "closed_local";
    Ok(result)
}

/// "Record cash" / "Record card" on a payment blocker (the Z and the shift
/// checkout): money the customer already paid, recorded without charging
/// anything.
///
/// Item F (fix review 30/09/2026; parity with Android's "Record the payment"):
/// recording money no one collected is a sensitive action. The renderer
/// always asks first; this then needs the desktop's approval for money
/// actions, an active cashier or manager shift on this terminal and a fresh
/// PIN confirmation (`CashDrawerControl`; the desktop has no per-staff void
/// permission), the same approval as "Money given back". The payment is keyed
/// `z-record:<order>:<cents>` and the audit entry names who, when, the
/// blocker, the tender and `charged: false`.
pub(crate) fn record_payment_blocker_guarded(
    db: &db::DbState,
    auth_state: &crate::auth::AuthState,
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
    let mut payload = parse_resolve_payment_blocker_payload(arg0)?;
    // With nobody on shift at this terminal (the Z needs everyone checked
    // out), a manager approves with their own PIN (fix review 30/09/2026).
    let approver = crate::auth::authorize_money_operation(
        crate::auth::MoneyOperation::RecordMissingPayment,
        db,
        auth_state,
    )?;
    let session = crate::auth::get_session_json(auth_state, db);
    let recorded_by = approver.manager_staff_id.clone().or_else(|| {
        ["databaseStaffId", "staffId"].iter().find_map(|key| {
            session
                .get(*key)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string)
        })
    });
    if let Some(object) = payload.as_object_mut() {
        object.insert(
            "recordedBy".to_string(),
            recorded_by.map_or(serde_json::Value::Null, serde_json::Value::String),
        );
        object.insert(
            "approvalVia".to_string(),
            serde_json::Value::String(approver.via.to_string()),
        );
    }
    Ok(payments::resolve_unsettled_payment_blocker_payment(
        db, &payload,
    )?)
}

#[tauri::command]
pub async fn report_resolve_payment_blocker(
    arg0: Option<serde_json::Value>,
) -> Result<serde_json::Value, crate::auth::GuardedCommandError> {
    run_blocking_command("report_resolve_payment_blocker", move || {
        let db = crate::main_thread::state::<db::DbState>();
        let auth_state = crate::main_thread::state::<crate::auth::AuthState>();
        record_payment_blocker_guarded(&db, &auth_state, arg0)
    })
    .await
}

#[tauri::command]
pub async fn inventory_get_stock_metrics() -> Result<serde_json::Value, String> {
    Ok(serde_json::json!({
        "success": false,
        "notImplemented": true,
        "message": "Inventory service not yet implemented",
        "inStock": 0,
        "lowStock": 0,
        "outOfStock": 0,
    }))
}

#[tauri::command]
pub async fn products_get_catalog_count() -> Result<serde_json::Value, String> {
    Ok(serde_json::json!({
        "success": false,
        "notImplemented": true,
        "message": "Product catalog service not yet implemented",
        "total": 0,
    }))
}

#[cfg(test)]
mod dto_tests {
    use super::*;

    fn source_slice<'a>(source: &'a str, signature: &str) -> &'a str {
        let start = source
            .find(signature)
            .unwrap_or_else(|| panic!("missing {signature}"));
        let remainder = &source[start..];
        let end = remainder[1..]
            .find("\n#[tauri::command]")
            .map(|index| index + 1)
            .unwrap_or(remainder.len());
        &remainder[..end]
    }

    /// 29/09/2026: the desktop's fiscal close-day guard lived only in the
    /// legacy `zreport_generate` command, which the renderer never calls; the
    /// real close had no fiscal check. Pin the order: the verdict is asked
    /// first, the drain runs with it, the guard holds the close before the
    /// report is prepared, and every attempt is recorded for support.
    #[test]
    fn the_z_submission_asks_the_fiscal_verdict_and_runs_the_guard_before_preparing() {
        let source = include_str!("analytics.rs");
        let stages = source_slice(source, "async fn submit_z_report_through_stages(");
        let position = |marker: &str| {
            stages
                .find(marker)
                .unwrap_or_else(|| panic!("missing {marker} in the Z submission"))
        };
        let refresh = position("crate::fiscal::status::refresh_for_closeout()");
        let drain = position("crate::sync::force_sync_until_closeout_stable(");
        let guard = position("zreport::fiscal_close_blocked_response(db, payload)");
        let prepare = position("zreport::prepare_z_report_submission_with_phone_shifts(");
        assert!(refresh < drain, "the verdict is refreshed before the drain");
        assert!(
            drain < guard,
            "the drain gets a chance to send the receipts"
        );
        assert!(
            guard < prepare,
            "the guard holds the close before preparing it"
        );

        let command = source_slice(source, "pub async fn report_submit_z_report(");
        assert!(command.contains("zreport::record_last_closeout_attempt"));
        assert!(command.contains("submit_z_report_through_stages("));

        let preview = source_slice(source, "pub async fn report_generate_z_report(");
        assert!(preview.contains("zreport::fiscal_queue_blockers_for_closeout(&db, &payload)"));
        assert!(preview.contains("\"fiscalQueue\""));
    }

    /// Founder rule 13/10/2026: the phone-shift check runs after the pre-Z
    /// drain (the Z needs the server anyway) and before anything is prepared,
    /// so a refusal leaves the day open; the prepared Z carries the closed
    /// phone shifts; a Z the server then holds for phone shifts is named
    /// before the generic sync gate and before the day is finalized.
    #[test]
    fn the_z_checks_the_phone_shifts_after_the_drain_and_before_preparing() {
        let source = include_str!("analytics.rs");
        let stages = source_slice(source, "async fn submit_z_report_through_stages(");
        let position = |marker: &str| {
            stages
                .find(marker)
                .unwrap_or_else(|| panic!("missing {marker} in the Z submission"))
        };
        let drain = position("crate::sync::force_sync_until_closeout_stable(");
        let check = position("check_unit_phone_shifts(db, payload)");
        let wake = position("wake_z_reports_waiting_for_unit_shifts(");
        let sync_gate =
            position("build_sync_closeout_blocked_response_for_stage(db, \"pre-Z-report sync\")");
        let prepare = position("zreport::prepare_z_report_submission_with_phone_shifts(");
        let held = position("queued_z_held_for_phone_shifts(db, payload)");
        let submission_gate =
            position("build_sync_closeout_blocked_response_for_stage(db, \"Z-report submission\")");
        let finalize = position("zreport::finalize_prepared_z_report_submission(");
        assert!(drain < check, "the drain runs first");
        assert!(
            check < wake && wake < sync_gate,
            "a held Z is woken before the sync gate"
        );
        assert!(sync_gate < prepare);
        assert!(prepare < held && held < submission_gate && submission_gate < finalize);
        assert!(stages.contains("closed_phone_shifts.as_deref()"));
    }

    fn open_phone_shift(id: &str, check_in: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "staff_name": "Maria",
            "role_type": "waiter",
            "terminal_id": "phone-1",
            "terminal_name": "Phone 1",
            "check_in_time": check_in,
        })
    }

    #[test]
    fn open_phone_shifts_stop_the_z_named_and_an_unchecked_day_never_closes() {
        use crate::unit_shift_readiness::{UnitReadiness, UnitReadinessOutcome};
        let closed = vec![serde_json::json!({ "id": "closed-1", "terminal_id": "phone-2" })];

        let refusal = unit_phone_shift_gate(
            UnitReadinessOutcome::Ready(UnitReadiness {
                pending_returns: None,
                open_shifts: vec![open_phone_shift("open-1", "2026-10-14T08:00:00Z")],
                closed_shifts: closed.clone(),
            }),
            None,
        )
        .expect_err("an open phone shift stops the Z");
        assert_eq!(refusal["errorCode"], "Z_REPORT_UNIT_SHIFTS_OPEN");
        assert_eq!(refusal["stage"], "unit_shifts");
        assert_eq!(refusal["openShifts"][0]["id"], "open-1");
        let attempt = zreport::closeout_attempt_from_result(
            "unit_shifts",
            &Ok(refusal.clone()),
            "2026-10-14T20:00:00Z",
        );
        assert_eq!(
            attempt.code, "Z_REPORT_UNIT_SHIFTS_OPEN",
            "the attempt record names it"
        );

        // An issued Z (frozen at 23:00) is not held by the next day's phone shift.
        let proceed = unit_phone_shift_gate(
            UnitReadinessOutcome::Ready(UnitReadiness {
                pending_returns: None,
                open_shifts: vec![open_phone_shift("next-day", "2026-10-15T07:00:00Z")],
                closed_shifts: closed.clone(),
            }),
            Some("2026-10-14T23:00:00Z"),
        )
        .expect("the next day's shift does not hold an issued Z");
        assert_eq!(proceed, Some(closed));

        let unavailable = unit_phone_shift_gate(
            UnitReadinessOutcome::Unavailable("Cannot reach admin dashboard".to_string()),
            None,
        )
        .expect_err("a check that cannot be made stops the Z");
        assert_eq!(unavailable["errorCode"], "Z_REPORT_UNIT_SHIFTS_UNAVAILABLE");

        assert_eq!(
            unit_phone_shift_gate(UnitReadinessOutcome::Skipped("not_found"), None)
                .expect("a server without readiness proceeds"),
            None
        );
    }

    fn report_test_conn() -> rusqlite::Connection {
        let conn = driver_earning_test_conn();
        for (key, value) in [
            ("branch_id", "branch-A"),
            ("hotel_timezone", "Europe/Athens"),
            ("hotel_timezone_branch_id", "branch-A"),
        ] {
            crate::db::set_setting(&conn, "terminal", key, value).unwrap();
        }
        conn
    }

    fn seed_report_order(
        conn: &rusqlite::Connection,
        id: &str,
        at: &str,
        status: &str,
        cents: i64,
    ) {
        conn.execute(
            "INSERT INTO orders (id, order_number, branch_id, status, created_at, updated_at,
                                 items, total_amount, total_amount_cents, order_type)
             VALUES (?1, ?1, 'branch-A', ?2, ?3, ?3,
                     '[{\"menu_item_id\":\"item-1\",\"name\":\"Meal\",\"quantity\":1,\"price\":99}]',
                     99, ?4, 'takeaway')",
            params![id, status, at, cents],
        ).unwrap();
    }

    #[test]
    fn today_reports_keep_both_sides_of_athens_midnight_since_last_z() {
        let conn = report_test_conn();
        crate::db::set_setting(
            &conn,
            "system",
            "last_z_report_timestamp",
            "2026-11-09T06:00:00+02:00",
        )
        .unwrap();
        for (id, at) in [
            ("at-close", "2026-11-09T04:00:00Z"),
            ("evening", "2026-11-09T19:00:00+00:00"),
            ("after-midnight", "2026-11-09T22:30:00Z"),
            ("future", "2026-11-10T12:00:00Z"),
        ] {
            seed_report_order(&conn, id, at, "completed", 1000);
        }
        let now = crate::store_time::parse_stored_instant("2026-11-09T22:45:00Z").unwrap();
        let range = report_instant_range(&conn, None, now).unwrap();
        let rows =
            crate::data_helpers::load_orders_for_instant_range(&conn, "branch-A", &range, true)
                .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(report_statistics(&rows)["totalSales"], 20.0);
        let top = aggregate_top_items_from_order_rows(rows.into_iter().map(|row| (row.0, row.5)));
        assert_eq!(top[0].quantity, 2.0);
    }

    #[test]
    fn report_sales_use_finished_order_totals_and_preserve_completion_counts() {
        let conn = report_test_conn();
        for (status, cents) in [
            ("completed", 800),
            ("delivered", 1200),
            ("cancelled", 5000),
            ("canceled", 5000),
            ("declined", 5000),
            ("ready", 5000),
            ("approved", 5000),
        ] {
            seed_report_order(&conn, status, "2026-11-09T19:00:00Z", status, cents);
        }
        let rows = load_report_rows_for_day(&conn, "branch-A", Some("2026-11-09")).unwrap();
        assert_eq!(
            report_statistics(&rows),
            serde_json::json!({
                "success": true, "totalOrders": 7, "completedOrders": 4, "cancelledOrders": 3,
                "totalSales": 20.0, "averageOrderValue": 10.0, "avgOrderValue": 10.0,
            })
        );
    }

    #[test]
    fn trend_dates_and_finished_sales_follow_the_store_day() {
        let conn = report_test_conn();
        seed_report_order(&conn, "evening", "2026-11-09T19:00:00Z", "completed", 800);
        seed_report_order(&conn, "night", "2026-11-09T22:30:00Z", "delivered", 1200);
        seed_report_order(
            &conn,
            "cancelled",
            "2026-11-09T22:35:00Z",
            "cancelled",
            5000,
        );
        let now = crate::store_time::parse_stored_instant("2026-11-09T22:45:00Z").unwrap();
        let points = report_sales_trend(&conn, "branch-A", 2, now).unwrap();
        assert_eq!(points, serde_json::json!([
            {"date": "2026-11-09", "sales": 8.0, "revenue": 8.0, "orders": 1, "avgOrderValue": 8.0},
            {"date": "2026-11-10", "sales": 12.0, "revenue": 12.0, "orders": 2, "avgOrderValue": 12.0},
        ]).as_array().unwrap().to_vec());
    }

    #[test]
    fn reports_exclude_test_ghost_and_other_branch_orders() {
        let conn = report_test_conn();
        for id in ["real", "test", "ghost", "other"] {
            seed_report_order(&conn, id, "2026-11-09T19:00:00Z", "completed", 500);
        }
        conn.execute("UPDATE orders SET is_test = 1 WHERE id = 'test'", [])
            .unwrap();
        conn.execute("UPDATE orders SET is_ghost = 1 WHERE id = 'ghost'", [])
            .unwrap();
        conn.execute(
            "UPDATE orders SET branch_id = 'branch-B' WHERE id = 'other'",
            [],
        )
        .unwrap();
        let rows = load_report_rows_for_day(&conn, "branch-A", Some("2026-11-09")).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(report_statistics(&rows)["totalSales"], 5.0);
    }

    #[test]
    fn report_hours_use_the_store_clock_for_utc_and_offset_timestamps() {
        let conn = report_test_conn();
        for (id, at) in [
            ("utc", "2026-11-09T21:30:00Z"),
            ("offset", "2026-11-09T23:30:00+02:00"),
        ] {
            seed_report_order(&conn, id, at, "completed", 500);
        }
        let rows = load_report_rows_for_day(&conn, "branch-A", Some("2026-11-09")).unwrap();
        let hours = report_hourly_sales(rows, crate::store_time::resolve_store_time_zone(&conn));
        assert_eq!(hours[23]["orders"], 2);
        assert_eq!(hours[23]["revenue"], 10.0);
        assert_eq!(hours[21]["orders"], 0);
    }

    #[test]
    fn dated_reports_use_store_midnights_including_dst() {
        let conn = report_test_conn();
        for (id, at) in [
            ("before", "2026-10-24T20:59:59Z"),
            ("start", "2026-10-24T21:00:00+00:00"),
            ("late", "2026-10-25T21:59:59Z"),
            ("next", "2026-10-25T22:00:00Z"),
        ] {
            seed_report_order(&conn, id, at, "completed", 500);
        }
        let rows = load_report_rows_for_day(&conn, "branch-A", Some("2026-10-25")).unwrap();
        assert_eq!(rows.len(), 2);
        let range = report_instant_range(&conn, Some("2026-10-25"), Utc::now()).unwrap();
        let start =
            crate::store_time::parse_stored_instant(range.start.as_deref().unwrap()).unwrap();
        let end = crate::store_time::parse_stored_instant(&range.end).unwrap();
        assert_eq!((end - start).num_hours(), 25);
        assert!(report_instant_range(&conn, Some("bad-date"), Utc::now()).is_err());
    }

    #[test]
    fn today_without_a_z_keeps_all_local_history_up_to_now() {
        let conn = report_test_conn();
        seed_report_order(&conn, "old", "2025-01-01T12:00:00Z", "completed", 500);
        let range = report_instant_range(&conn, None, Utc::now()).unwrap();
        assert!(range.start.is_none());
        assert_eq!(
            crate::data_helpers::load_orders_for_instant_range(&conn, "branch-A", &range, false)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn report_tenders_use_the_same_open_day_instants() {
        let conn = report_test_conn();
        crate::db::set_setting(
            &conn,
            "system",
            "last_z_report_timestamp",
            "2026-11-09T06:00:00+02:00",
        )
        .unwrap();
        for (id, at) in [
            ("closed", "2026-11-09T04:00:00Z"),
            ("evening", "2026-11-09T19:00:00Z"),
            ("night", "2026-11-09T22:30:00+00:00"),
        ] {
            seed_report_order(&conn, id, at, "completed", 500);
            conn.execute(
                "INSERT INTO order_payments (id, order_id, method, amount, amount_cents,
                          status, created_at, updated_at)
                          VALUES (?1, ?1, 'cash', 5, 500, 'completed', ?2, ?2)",
                params![id, at],
            )
            .unwrap();
        }
        let now = crate::store_time::parse_stored_instant("2026-11-09T22:45:00Z").unwrap();
        let range = report_instant_range(&conn, None, now).unwrap();
        let totals = load_payment_method_breakdown_for_range(&conn, "branch-A", &range).unwrap();
        assert_eq!(
            totals["cash"],
            serde_json::json!({"count": 2, "total": 10.0})
        );
    }

    fn driver_earning_test_conn() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory database");
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )
        .expect("configure driver earning test database");
        crate::db::run_migrations_for_test(&conn);
        for (category, key, value) in [
            ("terminal", "branch_id", "branch-analytics"),
            ("restaurant", "store_currency_branch_id", "branch-analytics"),
            ("restaurant", "store_currency_available", "true"),
            ("restaurant", "store_currency_source", "branch_country"),
            ("restaurant", "currency", "EUR"),
        ] {
            crate::db::set_setting(&conn, category, key, value).unwrap();
        }
        conn
    }

    #[test]
    fn registered_driver_record_earning_producer_enqueues_canonical_financial_outbox_atomically() {
        let mut conn = driver_earning_test_conn();
        let now = "2026-08-12T10:00:00Z";
        conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, branch_id, terminal_id, role_type, check_in_time,
                 status, sync_status, created_at, updated_at, currency
             ) VALUES (
                 'shift-analytics-driver', 'driver-analytics', 'branch-analytics',
                 'terminal-analytics', 'driver', ?1, 'active', 'pending', ?1, ?1, 'EUR'
             )",
            rusqlite::params![now],
        )
        .expect("seed active analytics driver shift");
        conn.execute(
            "INSERT INTO orders (
                 id, items, total_amount, total_amount_cents, status, order_type,
                 branch_id, terminal_id, payment_status, sync_status,
                 delivery_fee, delivery_fee_cents, tip_amount, tip_amount_cents,
                 created_at, updated_at, currency
             ) VALUES (
                 'order-analytics-driver', '[]', 24.0, 2400, 'ready', 'delivery',
                 'branch-analytics', 'terminal-analytics', 'paid', 'synced',
                 2.0, 200, 1.0, 100, ?1, ?1, 'EUR'
             )",
            rusqlite::params![now],
        )
        .expect("seed analytics delivery order");
        conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, currency, status,
                 payment_origin, sync_status, sync_state, created_at, updated_at
             ) VALUES (
                 'payment-analytics-driver', 'order-analytics-driver', 'cash',
                 24.0, 2400, 'EUR', 'completed', 'manual', 'synced', 'applied', ?1, ?1
             )",
            rusqlite::params![now],
        )
        .expect("seed analytics delivery payment");

        let (earning_id, assignment) = driver_record_earning_inner(
            &mut conn,
            "driver-analytics",
            Some("shift-analytics-driver"),
            "order-analytics-driver",
            now,
        )
        .expect("registered analytics producer records courier earning");
        assert_eq!(assignment.driver_shift_id, "shift-analytics-driver");

        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue
                 WHERE table_name = 'driver_earnings' AND record_id = ?1",
                rusqlite::params![earning_id],
                |row| row.get(0),
            )
            .expect("count analytics courier earning outbox");
        assert_eq!(
            count, 1,
            "producer must emit exactly one canonical outbox row"
        );
        let (operation, status, data): (String, String, String) = conn
            .query_row(
                "SELECT operation, status, data FROM parity_sync_queue
                 WHERE table_name = 'driver_earnings' AND record_id = ?1",
                rusqlite::params![earning_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("load analytics courier earning outbox");
        assert_eq!(operation, "INSERT");
        assert_eq!(status, "pending");
        let payload: serde_json::Value =
            serde_json::from_str(&data).expect("parse canonical courier earning payload");
        assert_eq!(payload["id"], earning_id);
        assert_eq!(payload["driver_id"], "driver-analytics");
        assert_eq!(payload["currency"], "EUR");
        assert_eq!(payload["staff_shift_id"], "shift-analytics-driver");
        assert_eq!(payload["cash_collected_cents"], 2400);
        assert_eq!(payload["card_amount_cents"], 0);
        assert_eq!(payload["cash_to_return_cents"], 2400);
        assert_eq!(payload["createdAt"], now);
        assert_eq!(payload["updatedAt"], now);
    }

    #[test]
    fn registered_driver_record_earning_producer_rolls_back_assignment_and_earning_on_enqueue_error(
    ) {
        let mut conn = driver_earning_test_conn();
        let now = "2026-08-12T10:30:00Z";
        conn.execute(
            "INSERT INTO staff_shifts (
                 id, staff_id, branch_id, terminal_id, role_type, check_in_time,
                 status, sync_status, created_at, updated_at, currency
             ) VALUES (
                 'shift-analytics-rollback', 'driver-analytics-rollback', 'branch-analytics',
                 'terminal-analytics', 'driver', ?1, 'active', 'pending', ?1, ?1, 'EUR'
             )",
            rusqlite::params![now],
        )
        .expect("seed rollback driver shift");
        conn.execute(
            "INSERT INTO orders (
                 id, items, total_amount, total_amount_cents, status, order_type,
                 branch_id, terminal_id, payment_status, sync_status,
                 created_at, updated_at, currency
             ) VALUES (
                 'order-analytics-rollback', '[]', 12.0, 1200, 'ready', 'delivery',
                 'branch-analytics', 'terminal-analytics', 'paid', 'synced', ?1, ?1, 'EUR'
             )",
            rusqlite::params![now],
        )
        .expect("seed rollback delivery order");
        conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, amount_cents, currency, status,
                 created_at, updated_at
             ) VALUES (
                 'payment-analytics-rollback', 'order-analytics-rollback', 'cash',
                 12.0, 1200, 'EUR', 'completed', ?1, ?1
             )",
            rusqlite::params![now],
        )
        .expect("seed rollback payment");
        conn.execute_batch(
            "CREATE TRIGGER abort_analytics_driver_earning_outbox
             BEFORE INSERT ON parity_sync_queue
             WHEN NEW.table_name = 'driver_earnings'
             BEGIN
                SELECT RAISE(ABORT, 'forced analytics earning enqueue failure');
             END;",
        )
        .expect("install analytics enqueue failure trigger");

        let result = driver_record_earning_inner(
            &mut conn,
            "driver-analytics-rollback",
            Some("shift-analytics-rollback"),
            "order-analytics-rollback",
            now,
        );
        let error = match result {
            Ok(_) => panic!("outbox failure must roll back assignment and earning"),
            Err(error) => error,
        };
        assert!(error.contains("forced analytics earning enqueue failure"));
        let (status, driver_id, shift_id, sync_status, earning_count, queue_count): (
            String,
            Option<String>,
            Option<String>,
            String,
            i64,
            i64,
        ) = conn
            .query_row(
                "SELECT status, driver_id, staff_shift_id, sync_status,
                        (SELECT COUNT(*) FROM driver_earnings
                         WHERE order_id = 'order-analytics-rollback'),
                        (SELECT COUNT(*) FROM parity_sync_queue
                         WHERE table_name = 'driver_earnings')
                 FROM orders WHERE id = 'order-analytics-rollback'",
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
            .expect("read rolled-back analytics producer state");
        assert_eq!(status, "ready");
        assert_eq!(driver_id, None);
        assert_eq!(shift_id, None);
        assert_eq!(sync_status, "synced");
        assert_eq!(earning_count, 0);
        assert_eq!(queue_count, 0);
    }

    #[test]
    fn parse_driver_shift_payload_supports_string_and_object() {
        let from_string = parse_driver_shift_payload(Some(serde_json::json!("shift-1")))
            .expect("string shift payload should parse");
        let from_object = parse_driver_shift_payload(Some(serde_json::json!({
            "shiftId": "shift-2"
        })))
        .expect("object shift payload should parse");
        assert_eq!(from_string, "shift-1");
        assert_eq!(from_object, "shift-2");
    }

    #[test]
    fn parse_driver_branch_payload_supports_optional_forms() {
        let from_string = parse_driver_branch_payload(Some(serde_json::json!("branch-1")));
        let from_object = parse_driver_branch_payload(Some(serde_json::json!({
            "branch_id": "branch-2"
        })));
        let from_none = parse_driver_branch_payload(None);
        assert_eq!(from_string, "branch-1");
        assert_eq!(from_object, "branch-2");
        assert_eq!(from_none, "");
    }

    #[test]
    fn parse_delivery_zone_analytics_payload_supports_string_and_alias() {
        let from_string = parse_delivery_zone_analytics_payload(Some(serde_json::json!("zone-a")));
        let from_object = parse_delivery_zone_analytics_payload(Some(serde_json::json!({
            "zone_id": "zone-b"
        })));
        assert_eq!(from_string.as_deref(), Some("zone-a"));
        assert_eq!(from_object.as_deref(), Some("zone-b"));
    }

    #[test]
    fn parse_report_top_items_payload_supports_legacy_branch_string() {
        let parsed = parse_report_top_items_payload(Some(serde_json::json!("branch-3")));
        assert_eq!(parsed.branch_id.as_deref(), Some("branch-3"));
        assert_eq!(parsed.limit, None);
    }

    #[test]
    fn aggregate_top_items_uses_menu_item_ids_and_skips_invalid_rows() {
        let rows = vec![
            (
                "pending".to_string(),
                serde_json::json!([
                    {
                        "menu_item_id": "item-1",
                        "name": "Burger",
                        "category_id": "cat-1",
                        "quantity": 2.0,
                        "total_price": 12.4
                    },
                    {
                        "menu_item_id": "manual",
                        "name": "Manual item",
                        "quantity": 1.0,
                        "total_price": 8.0
                    },
                    {
                        "menu_item_id": "combo-1",
                        "name": "Lunch Combo",
                        "quantity": 1.0,
                        "total_price": 9.0,
                        "is_combo": true
                    }
                ])
                .to_string(),
            ),
            (
                "completed".to_string(),
                serde_json::json!([
                    {
                        "menuItemId": "item-1",
                        "name": "Burger Deluxe",
                        "quantity": 1.0,
                        "unitPrice": 6.2
                    },
                    {
                        "menu_item_id": "item-2",
                        "name": "Fries",
                        "quantity": 3.0,
                        "total_price": 9.0,
                        "is_manual": true
                    },
                    {
                        "menu_item_id": "item-3",
                        "name": "Wrap",
                        "quantity": 1.0,
                        "total_price": 7.0,
                        "combo_id": "combo-wrap"
                    }
                ])
                .to_string(),
            ),
            (
                "cancelled".to_string(),
                serde_json::json!([
                    {
                        "menu_item_id": "item-2",
                        "name": "Fries",
                        "quantity": 5.0,
                        "total_price": 15.0
                    }
                ])
                .to_string(),
            ),
        ];

        let aggregated = aggregate_top_items_from_order_rows(rows);
        assert_eq!(aggregated.len(), 1);

        let burger = &aggregated[0];
        assert_eq!(burger.menu_item_id, "item-1");
        assert_eq!(burger.name, "Burger");
        assert_eq!(burger.category_id.as_deref(), Some("cat-1"));
        assert!((burger.quantity - 3.0).abs() < f64::EPSILON);
        assert!((burger.revenue - 18.6).abs() < f64::EPSILON);
    }

    #[test]
    fn top_items_json_preserves_legacy_fields_and_adds_menu_item_id() {
        let rows = vec![(
            "pending".to_string(),
            serde_json::json!([
                {
                    "menu_item_id": "item-9",
                    "name": "Crepe",
                    "categoryId": "cat-9",
                    "quantity": 2.0,
                    "totalPrice": 11.0
                }
            ])
            .to_string(),
        )];

        let json_rows = top_items_to_json(aggregate_top_items_from_order_rows(rows), 10);
        assert_eq!(json_rows.len(), 1);
        assert_eq!(
            json_rows[0].get("menuItemId").and_then(|v| v.as_str()),
            Some("item-9")
        );
        assert_eq!(
            json_rows[0].get("name").and_then(|v| v.as_str()),
            Some("Crepe")
        );
        assert_eq!(
            json_rows[0].get("categoryId").and_then(|v| v.as_str()),
            Some("cat-9")
        );
        assert_eq!(
            json_rows[0].get("quantity").and_then(|v| v.as_f64()),
            Some(2.0)
        );
        assert_eq!(
            json_rows[0].get("revenue").and_then(|v| v.as_f64()),
            Some(11.0)
        );
    }

    #[test]
    fn normalize_report_generate_payload_supports_shift_string() {
        let payload = normalize_report_generate_payload(Some(serde_json::json!("shift-9")));
        assert_eq!(
            payload.get("shiftId").and_then(|v| v.as_str()),
            Some("shift-9")
        );
    }

    #[test]
    fn extract_z_report_id_from_payload_supports_nested_snapshot() {
        let payload = serde_json::json!({
            "snapshot": {
                "id": "zr-42"
            }
        });
        assert_eq!(
            extract_z_report_id_from_payload(&payload).as_deref(),
            Some("zr-42")
        );
    }

    #[test]
    fn number_from_pointers_supports_mixed_numeric_types() {
        let payload = serde_json::json!({
            "sales": {
                "totalSales": 123.45
            },
            "counts": {
                "orders": 7
            }
        });
        assert_eq!(
            number_from_pointers(&payload, &["/sales/totalSales"]),
            Some(123.45)
        );
        assert_eq!(
            number_from_pointers(&payload, &["/counts/orders"]),
            Some(7.0)
        );
    }

    #[test]
    fn snapshot_or_payload_supports_nested_and_flat_forms() {
        let nested = serde_json::json!({
            "snapshot": { "sales": { "totalSales": 1 } }
        });
        let flat = serde_json::json!({
            "sales": { "totalSales": 2 }
        });
        let missing = serde_json::json!({
            "terminalName": "Main POS"
        });

        assert!(snapshot_or_payload(&nested).is_some());
        assert!(snapshot_or_payload(&flat).is_some());
        assert!(snapshot_or_payload(&missing).is_none());
    }

    #[test]
    fn flatten_generated_z_report_data_keeps_print_metadata() {
        let generated = serde_json::json!({
            "report": {
                "shiftId": "shift-aggregate-1",
                "terminalId": "terminal-9bf9dfce",
                "terminalName": "Front Counter",
                "reportJson": {
                    "date": "2026-03-15",
                    "sales": { "totalSales": 245.0, "totalOrders": 11 },
                    "shifts": { "total": 3 }
                }
            }
        });

        let flattened = flatten_generated_z_report_data(&generated);
        assert_eq!(flattened["shiftId"], "shift-aggregate-1");
        assert_eq!(flattened["terminalId"], "terminal-9bf9dfce");
        assert_eq!(flattened["terminalName"], "Front Counter");
        assert_eq!(flattened["shiftCount"], 3);
        assert_eq!(flattened["sales"]["totalSales"], 245.0);
    }

    #[test]
    fn flatten_generated_z_report_data_synthesizes_compatible_period_fields() {
        let generated = serde_json::json!({
            "report": {
                "reportJson": {
                    "date": "2026-03-15",
                    "periodStart": "2026-03-15T08:00:00Z",
                    "periodEnd": "2026-03-15T18:00:00Z"
                }
            }
        });

        let flattened = flatten_generated_z_report_data(&generated);
        assert_eq!(flattened["periodStart"], "2026-03-15T08:00:00Z");
        assert_eq!(flattened["periodEnd"], "2026-03-15T18:00:00Z");
        assert_eq!(flattened["period"]["start"], "2026-03-15T08:00:00Z");
        assert_eq!(flattened["period"]["end"], "2026-03-15T18:00:00Z");
    }

    #[test]
    fn flatten_generated_z_report_data_preserves_stored_gift_close_identity() {
        let projection = serde_json::json!({"contract":"gift_close_report_v1","ready":true});
        let generated = serde_json::json!({
            "existing": true,
            "report": {"id":"stored-z-1", "reportJson": {"date":"2026-09-30", "giftFinancialClose":projection}}
        });
        let flat = flatten_generated_z_report_data(&generated);
        assert_eq!(flat["zReportId"], "stored-z-1");
        assert_eq!(flat["giftFinancialClose"], projection);
    }

    #[test]
    fn flatten_generated_z_report_data_keeps_pending_readiness_without_a_print_id() {
        let readiness = serde_json::json!({"ready":false,"count":1,"confirmedCount":0,
            "details":[{"code":"GIFT_CLOSE_PROOF_PENDING","shiftId":"shift-1"}]});
        let generated = serde_json::json!({
            "existing": false, "preview": true, "giftCloseReadiness":readiness,
            "report": {"reportJson": {"date":"2026-09-30"}}
        });
        let flat = flatten_generated_z_report_data(&generated);
        assert_eq!(flat["giftCloseReadiness"], readiness);
        assert!(flat.get("zReportId").is_none());
    }

    #[test]
    fn flatten_generated_z_report_data_does_not_expose_discarded_preview_ids() {
        let generated = serde_json::json!({
            "existing": false, "zReportId": "discarded-single-shift-row",
            "report": {"reportJson": {"date":"2026-09-30",
                "zReportId":"old-embedded-id", "z_report_id":"old-alias"}}
        });
        let flat = flatten_generated_z_report_data(&generated);
        assert!(flat.get("zReportId").is_none());
        assert!(flat.get("z_report_id").is_none());
    }

    // ===================================================================
    // top_sellers_rolling: aggregator + merge coverage
    // ===================================================================

    fn setup_top_sellers_test_db() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "CREATE TABLE orders (
                id TEXT PRIMARY KEY,
                status TEXT,
                branch_id TEXT,
                created_at TEXT,
                items TEXT,
                is_ghost INTEGER DEFAULT 0,
                is_test INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE top_sellers_rolling (
                branch_id TEXT NOT NULL,
                menu_item_id TEXT NOT NULL,
                name TEXT NOT NULL DEFAULT 'Item',
                category_id TEXT,
                total_quantity REAL NOT NULL DEFAULT 0,
                total_revenue REAL NOT NULL DEFAULT 0,
                last_sold_at TEXT,
                updated_at TEXT NOT NULL DEFAULT (datetime('now')),
                PRIMARY KEY (branch_id, menu_item_id)
            );
            CREATE TABLE top_sellers_daily (
                branch_id TEXT NOT NULL,
                sale_date TEXT NOT NULL,
                menu_item_id TEXT NOT NULL,
                name TEXT NOT NULL DEFAULT 'Item',
                category_id TEXT,
                total_quantity REAL NOT NULL DEFAULT 0,
                total_revenue REAL NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL DEFAULT (datetime('now')),
                PRIMARY KEY (branch_id, sale_date, menu_item_id)
            );
            CREATE TEMP TABLE temp_z_report_order_ids (id TEXT PRIMARY KEY);",
        )
        .expect("setup tables");
        conn
    }

    #[test]
    fn top_sellers_assigns_legacy_blank_branch_orders_to_the_terminal_branch() {
        let conn = setup_top_sellers_test_db();
        conn.execute_batch(
            "CREATE TABLE local_settings (
                setting_category TEXT NOT NULL,
                setting_key TEXT NOT NULL,
                setting_value TEXT,
                updated_at TEXT,
                PRIMARY KEY (setting_category, setting_key)
            );
            INSERT INTO local_settings (setting_category, setting_key, setting_value)
            VALUES ('terminal', 'branch_id', 'branch-A');",
        )
        .expect("configure terminal branch");
        insert_order_at(
            &conn,
            "legacy-order",
            "",
            "completed",
            "2026-07-29T20:00:00Z",
            r#"[{"menu_item_id":"m1","name":"Κρέπα Αλμυρή","category_id":"savory","quantity":2,"unit_price":6}]"#,
        );

        top_sellers_aggregate_into_rolling(&conn).expect("archive legacy order");
        let archived = load_daily_top_items(&conn, "branch-A", "2026-07-29", "2026-07-29")
            .expect("load branch ranking");

        assert_eq!(archived.len(), 1);
        assert_eq!(archived[0].menu_item_id, "m1");
        assert_eq!(archived[0].quantity, 2.0);
    }

    fn insert_order(
        conn: &rusqlite::Connection,
        id: &str,
        branch: &str,
        status: &str,
        items: &str,
    ) {
        insert_order_at(conn, id, branch, status, "2026-05-03T12:00:00Z", items);
    }

    fn insert_order_at(
        conn: &rusqlite::Connection,
        id: &str,
        branch: &str,
        status: &str,
        created_at: &str,
        items: &str,
    ) {
        conn.execute(
            "INSERT INTO orders (id, status, branch_id, created_at, items)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![id, status, branch, created_at, items],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO temp_z_report_order_ids (id) VALUES (?1)",
            rusqlite::params![id],
        )
        .unwrap();
    }

    #[test]
    fn top_sellers_aggregate_rolls_quantity_and_revenue_per_menu_item() {
        let conn = setup_top_sellers_test_db();
        insert_order(
            &conn,
            "ord-1",
            "branch-A",
            "completed",
            r#"[
                {"menu_item_id": "m1", "name": "Burger", "quantity": 2, "unit_price": 5.0, "category_id": "cat-food"},
                {"menu_item_id": "m2", "name": "Fries", "quantity": 1, "total_price": 3.5}
            ]"#,
        );
        insert_order(
            &conn,
            "ord-2",
            "branch-A",
            "completed",
            r#"[
                {"menu_item_id": "m1", "name": "Burger", "quantity": 3, "unit_price": 5.0}
            ]"#,
        );

        let upserts = top_sellers_aggregate_into_rolling(&conn).expect("aggregator should succeed");
        assert_eq!(upserts, 2, "two distinct menu items");

        let burger: (f64, f64, String, Option<String>) = conn
            .query_row(
                "SELECT total_quantity, total_revenue, name, category_id
                 FROM top_sellers_rolling WHERE menu_item_id = 'm1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(burger.0, 5.0, "2+3 burgers");
        assert_eq!(burger.1, 25.0, "5 burgers @ €5");
        assert_eq!(burger.2, "Burger");
        assert_eq!(burger.3.as_deref(), Some("cat-food"));
    }

    #[test]
    fn top_sellers_archive_keeps_daily_buckets_for_true_weekly_ranking() {
        let conn = setup_top_sellers_test_db();
        insert_order_at(
            &conn,
            "ord-old",
            "branch-A",
            "completed",
            "2026-07-10T12:00:00Z",
            r#"[{"menu_item_id": "m1", "name": "Old favorite", "quantity": 50, "unit_price": 5}]"#,
        );
        insert_order_at(
            &conn,
            "ord-week",
            "branch-A",
            "completed",
            "2026-07-22T12:00:00Z",
            r#"[{"menu_item_id": "m2", "name": "Weekly favorite", "quantity": 8, "unit_price": 4}]"#,
        );

        top_sellers_aggregate_into_rolling(&conn).expect("aggregator should succeed");

        let archived = load_daily_top_items(&conn, "branch-A", "2026-07-17", "2026-07-23")
            .expect("weekly archive should load");
        assert_eq!(archived.len(), 1);
        assert_eq!(archived[0].menu_item_id, "m2");
        assert_eq!(archived[0].quantity, 8.0);
    }

    #[test]
    fn top_sellers_aggregate_skips_cancelled_orders() {
        let conn = setup_top_sellers_test_db();
        insert_order(
            &conn,
            "ord-cancelled",
            "branch-A",
            "cancelled",
            r#"[{"menu_item_id": "m1", "name": "Burger", "quantity": 99}]"#,
        );

        top_sellers_aggregate_into_rolling(&conn).unwrap();

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM top_sellers_rolling", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0, "cancelled orders must not contribute");
    }

    #[test]
    fn top_sellers_aggregate_skips_sandbox_test_orders() {
        let conn = setup_top_sellers_test_db();
        // A sandbox certification order (ΔΟΚΙΜΗ TEST) rolled through Z must
        // never enter the popularity archive that feeds the Featured tab.
        conn.execute(
            "INSERT INTO orders (id, status, branch_id, created_at, items, is_test)
             VALUES ('ord-sandbox', 'completed', 'branch-A', '2026-05-03T12:00:00Z',
                     '[{\"menu_item_id\": \"m1\", \"name\": \"Burger\", \"quantity\": 40}]', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO temp_z_report_order_ids (id) VALUES ('ord-sandbox')",
            [],
        )
        .unwrap();
        insert_order(
            &conn,
            "ord-real",
            "branch-A",
            "completed",
            r#"[{"menu_item_id": "m2", "name": "Fries", "quantity": 1}]"#,
        );

        top_sellers_aggregate_into_rolling(&conn).unwrap();

        let ids: Vec<String> = conn
            .prepare("SELECT menu_item_id FROM top_sellers_rolling ORDER BY menu_item_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert_eq!(
            ids,
            vec!["m2".to_string()],
            "test orders must not contribute to popularity"
        );
    }

    #[test]
    fn top_sellers_aggregate_skips_manual_and_combo_lines() {
        let conn = setup_top_sellers_test_db();
        insert_order(
            &conn,
            "ord-1",
            "branch-A",
            "completed",
            r#"[
                {"menu_item_id": "m1", "name": "Real Item", "quantity": 1, "unit_price": 5},
                {"menu_item_id": "m2", "name": "Manual", "quantity": 1, "is_manual": true, "unit_price": 99},
                {"menu_item_id": "m3", "name": "Combo", "quantity": 1, "is_combo": true, "unit_price": 50},
                {"menu_item_id": "m4", "name": "Combo child", "quantity": 1, "combo_id": "c-1", "unit_price": 10}
            ]"#,
        );

        top_sellers_aggregate_into_rolling(&conn).unwrap();

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM top_sellers_rolling", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1, "only the real menu item should be aggregated");
    }

    #[test]
    fn top_sellers_aggregate_upserts_increment_existing_rows() {
        let conn = setup_top_sellers_test_db();

        // Pre-existing row from an earlier rollover.
        conn.execute(
            "INSERT INTO top_sellers_rolling
                (branch_id, menu_item_id, name, total_quantity, total_revenue, updated_at)
             VALUES ('branch-A', 'm1', 'Burger', 10, 50, datetime('now'))",
            [],
        )
        .unwrap();

        // New rollover adds 2 more.
        insert_order(
            &conn,
            "ord-1",
            "branch-A",
            "completed",
            r#"[{"menu_item_id": "m1", "name": "Burger", "quantity": 2, "unit_price": 5}]"#,
        );

        top_sellers_aggregate_into_rolling(&conn).unwrap();

        let (qty, rev): (f64, f64) = conn
            .query_row(
                "SELECT total_quantity, total_revenue FROM top_sellers_rolling WHERE menu_item_id = 'm1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(qty, 12.0, "10 (existing) + 2 (new)");
        assert_eq!(rev, 60.0, "50 (existing) + 10 (new)");
    }

    #[test]
    fn merge_aggregated_top_items_sums_per_menu_item() {
        let live = vec![
            AggregatedTopItem {
                menu_item_id: "m1".into(),
                name: "Burger".into(),
                quantity: 2.0,
                revenue: 10.0,
                category_id: Some("food".into()),
            },
            AggregatedTopItem {
                menu_item_id: "m2".into(),
                name: "Fries".into(),
                quantity: 1.0,
                revenue: 3.5,
                category_id: Some("food".into()),
            },
        ];
        let rolling = vec![
            AggregatedTopItem {
                menu_item_id: "m1".into(),
                name: "Burger".into(),
                quantity: 8.0,
                revenue: 40.0,
                category_id: Some("food".into()),
            },
            AggregatedTopItem {
                menu_item_id: "m3".into(),
                name: "Pizza".into(),
                quantity: 5.0,
                revenue: 50.0,
                category_id: Some("food".into()),
            },
        ];

        let merged = merge_aggregated_top_items(live, rolling);
        assert_eq!(merged.len(), 3, "three distinct menu items");

        // Sorted by quantity desc — burger sums to 10, beats Pizza (5) and Fries (1)
        assert_eq!(merged[0].menu_item_id, "m1");
        assert_eq!(merged[0].quantity, 10.0);
        assert_eq!(merged[0].revenue, 50.0);
    }
    // The day-report loader (hourly sales / payment-method / order-type
    // breakdowns) selected the stored `orders.payment_method` that v55
    // dropped, so on every till at schema >= v55 it failed with
    // "no such column". Pin the derived form on the REAL schema.
    #[test]
    fn day_report_rows_derive_payment_method_from_completed_payments_after_v55() {
        let conn = driver_earning_test_conn();
        assert!(
            !crate::db::column_exists(&conn, "orders", "payment_method").unwrap(),
            "v55 must have dropped orders.payment_method — otherwise this test proves nothing"
        );
        let seed_order = |id: &str, created_at: &str| {
            conn.execute(
                "INSERT INTO orders (
                    id, order_number, branch_id, items, total_amount, total_amount_cents,
                    status, payment_status, order_type, created_at, updated_at
                 ) VALUES (?1, ?1, 'branch-A', '[]', 5.0, 500, 'completed', 'paid', 'takeaway', ?2, ?2)",
                rusqlite::params![id, created_at],
            )
            .expect("seed order");
        };
        seed_order("card-order", "2026-09-05T18:00:00Z");
        seed_order("unpaid-order", "2026-09-05T19:00:00Z");
        conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, status, sync_status, created_at, updated_at
             ) VALUES ('p1', 'card-order', 'card', 5.0, 500, 'completed', 'synced', datetime('now'), datetime('now'))",
            [],
        )
        .expect("seed payment");

        let rows = load_report_rows_for_day(&conn, "branch-A", Some("2026-09-05"))
            .expect("day-report loader must not read the dropped column");
        let method_by_status: std::collections::HashMap<String, Option<String>> = rows
            .into_iter()
            .map(
                |(status, created_at, method, _order_type, _total, _items)| {
                    (format!("{status}@{created_at}"), method)
                },
            )
            .collect();
        assert_eq!(
            method_by_status["completed@2026-09-05T18:00:00Z"].as_deref(),
            Some("card"),
            "method is derived from the completed payment row (the real schema CHECKs it to cash/card/other)"
        );
        assert_eq!(
            method_by_status["completed@2026-09-05T19:00:00Z"].as_deref(),
            Some("pending")
        );
    }

    // Offline audit 07/10/2026: with no internet the Z showed the cashier the
    // native English "pre-Z-report sync failed: reconcile remote orders:
    // Cannot reach admin dashboard at …". The refusal is now typed.
    #[test]
    fn an_unreachable_server_is_recognized_from_the_drain_error() {
        for error in [
            "reconcile remote orders: Cannot reach admin dashboard at https://admin.the-small.ai",
            "reconcile remote orders: Connection to https://admin.the-small.ai timed out",
            "Network error communicating with https://admin.the-small.ai: error sending request",
            "dns error: failed to lookup address information",
        ] {
            assert!(is_server_unreachable_error(error), "{error}");
        }
        for error in [
            "HTTP 500: Internal Server Error",
            "lock poisoned",
            "reconcile remote orders: HTTP 401 invalid_terminal_api_key",
        ] {
            assert!(!is_server_unreachable_error(error), "{error}");
        }
    }

    #[tokio::test]
    async fn failed_drain_checks_database_readiness_instead_of_liveness_once() {
        for ready in [false, true] {
            let server = crate::tests::fake_http::MockServer::new(
                serde_json::json!({ "ready": ready }).to_string(),
            );
            let _keys = crate::tests::fake_keyring::install_seeded([
                ("admin_dashboard_url", server.url.as_str()),
                ("pos_api_key", "test-only"),
            ]);
            assert_eq!(
                closeout_drain_failed_offline("REMOTE_PULL_FAILED").await,
                !ready
            );
            let requests = server.recorded();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].path, "/api/health/ready");
            assert!(requests[0].header("x-pos-api-key").is_none());
        }
    }

    #[tokio::test]
    async fn refused_terminal_drains_select_local_close_without_a_health_probe() {
        let _keys = crate::tests::fake_keyring::install_empty();
        crate::tests::fake_keyring::before_each_read(|_| {
            panic!("A refused terminal must not start a public health probe")
        });
        for error in [
            "REMOTE_AUTH_PAUSED",
            r#"reconcile remote orders: Denied (HTTP 401): {"code":"invalid_terminal_api_key"}"#,
            r#"Denied (HTTP 403): {"code":"terminal_inactive"}"#,
            r#"Denied (HTTP 403): {"code":"terminal_identity_mismatch"}"#,
            "Invalid API key for terminal (HTTP 401)",
        ] {
            assert!(closeout_drain_failed_offline(error).await, "{error}");
        }
    }

    #[tokio::test]
    async fn w6_unreadable_key_selects_the_existing_local_close() {
        let _keys = crate::tests::fake_keyring::install_seeded([
            ("admin_dashboard_url", "http://127.0.0.1:1"),
            ("terminal_id", "term-1"),
        ]);
        assert!(!crate::storage::is_configured());
        assert!(closeout_drain_failed_offline("Terminal not configured").await);
    }

    #[tokio::test]
    async fn k2b_unreachable_server_still_selects_local_closeout_after_drain_failure() {
        assert!(closeout_drain_failed_offline("reconcile remote orders: Cannot reach admin dashboard at https://admin.the-small.ai").await);
        assert!(!is_server_unreachable_error("REMOTE_PULL_FAILED"));
    }

    #[test]
    fn the_offline_refusal_is_typed_and_recorded_with_its_code() {
        let response = z_report_offline_response("pre_z_sync");
        assert_eq!(response["success"], false);
        assert_eq!(response["errorCode"], Z_REPORT_OFFLINE_CODE);
        assert_eq!(response["stage"], "pre_z_sync");
        let attempt = zreport::closeout_attempt_from_result(
            "pre_z_sync",
            &Ok(response),
            "2026-10-07T21:00:00Z",
        );
        assert_eq!(attempt.code, Z_REPORT_OFFLINE_CODE);
        assert_eq!(attempt.stage, "pre_z_sync");
    }

    /// Offline week (founder 21/10/2026, Ω3 α): every drain that finds the
    /// till offline closes the day on this till (the pre-Z drain, the drain
    /// of a Z the phones held, and the post-submission drain with the Z it
    /// already prepared). The typed `Z_REPORT_OFFLINE` refusal stays for a
    /// till that may not close locally.
    #[test]
    fn every_closeout_drain_that_finds_the_till_offline_closes_the_day_locally() {
        let source = include_str!("analytics.rs");
        let stages = source_slice(source, "async fn submit_z_report_through_stages(");
        let body_end = stages
            .find("\n/// The printed Z of a closed day")
            .expect("the stage function ends before its helpers");
        let body = &stages[..body_end];
        assert_eq!(
            body.matches("closeout_drain_failed_offline(&error).await")
                .count(),
            3,
            "the pre-Z drain, the drain of a Z the phones held and the post-submission drain all recognize an offline till"
        );
        assert_eq!(
            // No AppHandle is passed: the wrapper reaches the window through `main_thread`
            // (crash class #25/#126), so the call carries only the payload, the database and the stage.
            body.matches("close_z_report_without_server(payload, db, stage, None)")
                .count(),
            3,
            "both pre-prepare drains, and a Z behind local Zs, close without the server"
        );
        assert_eq!(
            body.matches("close_z_report_without_server(payload, db, stage, Some(prepared))")
                .count(),
            2,
            "the post-submission drain and a prepared Z behind local Zs close the prepared Z"
        );
        assert!(!body.contains("z_report_offline_response("));

        // The command's wrapper runs the AppHandle-free core, then prints and
        // emits; the core never prints.
        let wrapper = source_slice(source, "fn close_z_report_without_server(");
        let wrapper = &wrapper[..wrapper
            .find("\npub(crate) fn close_z_report_locally_core(")
            .expect("the core follows the wrapper")];
        let core_call = wrapper
            .find("close_z_report_locally_core(payload, db, stage, prepared)?")
            .expect("the wrapper runs the core");
        let print = wrapper
            .find("enqueue_automatic_z_report_print(")
            .expect("the wrapper prints the Z");
        assert!(core_call < print);
        assert!(wrapper.contains("main_thread::emit(\"sync_complete\""));

        // The local stages keep today's local gates and skip the server ones.
        let local = source_slice(source, "pub(crate) fn close_z_report_locally_core(");
        let position = |marker: &str| {
            local
                .find(marker)
                .unwrap_or_else(|| panic!("missing {marker} in the local close"))
        };
        let refusal = position("zreport::local_close_refusal(db, payload)?");
        let blockers = position("zreport::unsettled_payment_blockers(db, payload)?");
        let fiscal = position("zreport::fiscal_close_blocked_response(db, payload)?");
        let prepare =
            position("zreport::prepare_z_report_submission_with_phone_shifts(db, payload, None)");
        let close = position("zreport::close_prepared_z_report_locally(db, &prepared)?");
        assert!(refusal < blockers && blockers < fiscal && fiscal < prepare && prepare < close);
        let local_body = &local[..local.find("\n/// \"Record cash\"").unwrap_or(local.len())];
        assert!(!local_body.contains("check_unit_phone_shifts"));
        assert!(!local_body.contains("build_sync_closeout_blocked_response_for_stage"));
        assert!(!local_body.contains("repair_local_payment_mirrors_for_orders"));
        assert!(!local_body.contains("finalize_prepared_z_report_submission"));
        assert!(!local_body.contains("enqueue_automatic_z_report_print"));
        assert!(!local_body.contains("app.emit("));
    }

    /// A Z the till may not close locally keeps today's typed refusal, and
    /// names why (support reads it in `lastCloseoutAttempt`).
    #[test]
    fn a_till_that_may_not_close_locally_keeps_the_typed_offline_refusal() {
        let response = z_report_offline_refusal("pre_z_sync", "fiscal_plugin_active");
        assert_eq!(response["success"], false);
        assert_eq!(response["errorCode"], Z_REPORT_OFFLINE_CODE);
        assert_eq!(response["stage"], "pre_z_sync");
        assert_eq!(response["localCloseRefused"], "fiscal_plugin_active");
        let attempt = zreport::closeout_attempt_from_result(
            "pre_z_sync",
            &Ok(response),
            "2026-10-22T21:00:00Z",
        );
        assert_eq!(attempt.code, Z_REPORT_OFFLINE_CODE);

        let closed = zreport::closeout_attempt_from_result(
            "closed_local",
            &Ok(serde_json::json!({ "success": true, "localClose": true })),
            "2026-10-22T21:00:00Z",
        );
        assert_eq!(closed.code, "CLOSED_LOCAL");
        assert_eq!(closed.stage, "closed_local");
    }

    /// Local Zs the server confirmed are swept before anything else, and a
    /// new Z with earlier local Zs pending is checked before the sync gate
    /// (which would otherwise name them) and before the post-submission gate.
    #[test]
    fn a_new_z_checks_the_earlier_local_zs_before_each_sync_gate() {
        let source = include_str!("analytics.rs");
        let stages = source_slice(source, "async fn submit_z_report_through_stages(");
        let position = |marker: &str| {
            stages
                .find(marker)
                .unwrap_or_else(|| panic!("missing {marker} in the Z submission"))
        };
        let sweep = position("zreport::sweep_confirmed_z_windows_now(db)");
        let drain = position("crate::sync::force_sync_until_closeout_stable(");
        let behind = position("zreport::must_close_behind_local_zs(db, None)?");
        let sync_gate =
            position("build_sync_closeout_blocked_response_for_stage(db, \"pre-Z-report sync\")");
        let behind_prepared =
            position("zreport::must_close_behind_local_zs(db, prepared.z_report_id.as_deref())?");
        let submission_gate =
            position("build_sync_closeout_blocked_response_for_stage(db, \"Z-report submission\")");
        assert!(sweep < drain && drain < behind && behind < sync_gate);
        assert!(sync_gate < behind_prepared && behind_prepared < submission_gate);
    }
}
