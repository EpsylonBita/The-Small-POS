use reqwest::Url;

use crate::{
    db, value_f64, value_str, ALLOWED_EXTERNAL_HOSTS, ALLOWED_EXTERNAL_HOST_SUFFIXES,
    EXTERNAL_URL_MAX_LEN,
};

pub(crate) fn read_local_json(db: &db::DbState, key: &str) -> Result<serde_json::Value, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    read_local_json_conn(&conn, key)
}

pub(crate) fn read_local_json_conn(
    conn: &rusqlite::Connection,
    key: &str,
) -> Result<serde_json::Value, String> {
    let raw = db::get_setting(conn, "local", key);
    if let Some(raw) = raw {
        if let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(&raw) {
            if key == "customer_cache_v1" && redact_expired_customer_points(&mut parsed) {
                // A failed cleanup must not hide the address or return the expired point.
                if let Err(error) = db::set_setting(conn, "local", key, &parsed.to_string()) {
                    tracing::warn!("Customer point cleanup failed: {error}");
                }
            }
            return Ok(parsed);
        }
    }
    Ok(serde_json::Value::Null)
}

fn redact_expired_customer_points(cache: &mut serde_json::Value) -> bool {
    let now = chrono::Utc::now().timestamp_millis();
    let mut changed = false;
    for customer in cache.as_array_mut().into_iter().flatten() {
        for field in ["addresses", "customer_addresses"] {
            let Some(addresses) = customer.get_mut(field).and_then(|v| v.as_array_mut()) else {
                continue;
            };
            for address in addresses {
                let Some(row) = address.as_object_mut() else {
                    continue;
                };
                let source = row.get("coordinate_source").and_then(|v| v.as_str());
                let google = source == Some("google")
                    || ["place_id", "google_place_id"].iter().any(|key| {
                        row.get(*key)
                            .and_then(|v| v.as_str())
                            .is_some_and(|id| !id.is_empty())
                    });
                if !google || matches!(source, Some("manual" | "provider")) {
                    continue;
                }
                // Match the shared saved-address policy, including future and undated points.
                let age = row
                    .get("geocoded_at")
                    .and_then(|v| v.as_str())
                    .and_then(|date| chrono::DateTime::parse_from_rfc3339(date).ok())
                    .map(|date| now - date.timestamp_millis());
                if age.is_some_and(|ms| (0..28 * 86_400_000_i64).contains(&ms)) {
                    continue;
                }
                for key in ["coordinates", "latitude", "longitude", "lat", "lng"] {
                    changed |= row.remove(key).is_some();
                }
            }
        }
    }
    changed
}

pub(crate) fn read_local_json_array(
    db: &db::DbState,
    key: &str,
) -> Result<Vec<serde_json::Value>, String> {
    let parsed = read_local_json(db, key)?;
    Ok(parsed.as_array().cloned().unwrap_or_default())
}

pub(crate) fn write_local_json(
    db: &db::DbState,
    key: &str,
    value: &serde_json::Value,
) -> Result<(), String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    db::set_setting(&conn, "local", key, &value.to_string())
}

pub(crate) fn normalize_phone(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_ascii_digit())
        .collect::<String>()
}

pub(crate) fn resolve_order_id(conn: &rusqlite::Connection, order_id: &str) -> Option<String> {
    conn.query_row(
        "SELECT id FROM orders WHERE id = ?1 OR supabase_id = ?1 LIMIT 1",
        rusqlite::params![order_id],
        |row| row.get::<_, String>(0),
    )
    .ok()
}

/// SQL expression (correlated on `orders.id`) that derives an order's payment
/// method from its completed payment rows: `cash` / `card` / … / `split` when
/// more than one method settled it, `pending` when nothing completed. W6 (v55)
/// dropped the stored `orders.payment_method`; every report loader must use
/// this instead of the column (same rule as `sync::get_all_orders`).
pub(crate) const DERIVED_PAYMENT_METHOD_SQL: &str = "COALESCE((
    SELECT CASE
        WHEN COUNT(DISTINCT LOWER(TRIM(method))) > 1 THEN 'split'
        ELSE LOWER(TRIM(MIN(method)))
    END
    FROM order_payments op
    WHERE op.order_id = orders.id
      AND op.status = 'completed'
      AND TRIM(COALESCE(op.method, '')) != ''
), 'pending')";

#[allow(clippy::type_complexity)]
pub(crate) fn load_orders_for_period(
    conn: &rusqlite::Connection,
    branch_id: &str,
    date_from: &str,
    date_to: &str,
) -> Result<
    Vec<(
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
    )>,
    String,
> {
    // W6 (v55) dropped the stored `orders.payment_method`; derive it from the
    // completed payment rows exactly like `sync::get_all_orders` does. Reading
    // the dropped column made this helper fail on every till at schema ≥ v55,
    // which silently emptied the Featured («Συχνές επιλογές») ranking and the
    // day reports built on it (live 06/09/2026, a live shop).
    let mut stmt = conn
        .prepare(&format!(
            "SELECT id, status, created_at, items, staff_id, {DERIVED_PAYMENT_METHOD_SQL}
             FROM orders
             WHERE (
                    ?1 = ''
                    OR branch_id = ?1
                    OR TRIM(COALESCE(branch_id, '')) = ''
                   )
               AND COALESCE(is_ghost, 0) = 0
               AND COALESCE(is_test, 0) = 0
               AND substr(created_at, 1, 10) >= ?2
               AND substr(created_at, 1, 10) <= ?3"
        ))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(rusqlite::params![branch_id, date_from, date_to], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

pub(crate) type ReportOrderRow = (String, String, Option<String>, Option<String>, f64, String);

pub(crate) struct ReportInstantRange {
    pub start: Option<String>,
    pub end: String,
    pub calendar_day: bool,
}

pub(crate) fn load_orders_for_instant_range(
    conn: &rusqlite::Connection,
    branch_id: &str,
    range: &ReportInstantRange,
    include_legacy_branch: bool,
) -> Result<Vec<ReportOrderRow>, String> {
    // A closed Z owns its boundary; calendar days own their midnight instead.
    let (lower, upper) = if range.calendar_day {
        (">=", "<")
    } else {
        (">", "<=")
    };
    let mut stmt = conn
        .prepare(&format!(
            "SELECT status, created_at, {DERIVED_PAYMENT_METHOD_SQL}, order_type,
                COALESCE(total_amount_cents, CAST(ROUND(total_amount * 100) AS INTEGER), 0), items
         FROM orders
         WHERE (?1 = '' OR branch_id = ?1 OR (?4 AND TRIM(COALESCE(branch_id, '')) = ''))
           AND COALESCE(is_ghost, 0) = 0 AND COALESCE(is_test, 0) = 0
           AND (?2 IS NULL OR julianday(created_at) {lower} julianday(?2))
           AND julianday(created_at) {upper} julianday(?3)"
        ))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(
            rusqlite::params![branch_id, range.start, range.end, include_legacy_branch],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    crate::money::Cents::new(row.get::<_, i64>(4)?).to_f64_dp2(),
                    row.get(5)?,
                ))
            },
        )
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

pub(crate) fn parse_item_totals(items_json: &str) -> (f64, std::collections::HashMap<String, f64>) {
    let mut total = 0.0;
    let mut by_name: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    let parsed =
        serde_json::from_str::<serde_json::Value>(items_json).unwrap_or(serde_json::json!([]));
    if let Some(items) = parsed.as_array() {
        for item in items {
            let qty = value_f64(item, &["quantity"]).unwrap_or(1.0).max(0.0);
            let line_total = value_f64(item, &["total_price", "totalPrice"]).unwrap_or_else(|| {
                value_f64(item, &["unit_price", "unitPrice", "price"]).unwrap_or(0.0) * qty
            });
            total += line_total;
            let name = value_str(item, &["name", "item_name", "title"])
                .unwrap_or_else(|| "Item".to_string());
            *by_name.entry(name).or_insert(0.0) += qty.max(1.0);
        }
    }
    (total, by_name)
}

pub(crate) fn validate_external_url(
    url_raw: &str,
    db: Option<&db::DbState>,
) -> Result<Url, String> {
    let trimmed = url_raw.trim();
    if trimmed.is_empty() {
        return Err("External URL cannot be empty".into());
    }
    if trimmed.len() > EXTERNAL_URL_MAX_LEN {
        return Err("External URL is too long".into());
    }

    let parsed = Url::parse(trimmed).map_err(|e| format!("Invalid external URL: {e}"))?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if scheme != "https" && scheme != "http" {
        return Err("Only http/https URLs are allowed".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Credentialed URLs are not allowed".into());
    }

    let host = parsed
        .host_str()
        .ok_or("External URL is missing a host")?
        .to_ascii_lowercase();
    let localhost_http = scheme == "http" && matches!(host.as_str(), "localhost" | "127.0.0.1");

    let legal_page = matches!(
        trimmed,
        "https://www.the-small.ai/privacy" | "https://www.the-small.ai/terms"
    );
    if !localhost_http && !legal_page {
        let mut custom_hosts: Vec<String> = Vec::new();
        if let Some(db_state) = db {
            if let Ok(conn) = db_state.conn.lock() {
                let raw = db::get_setting(&conn, "security", "allowed_external_hosts")
                    .or_else(|| db::get_setting(&conn, "system", "allowed_external_hosts"))
                    .unwrap_or_default();
                if let Ok(arr) = serde_json::from_str::<Vec<String>>(&raw) {
                    custom_hosts = arr
                        .into_iter()
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                        .collect();
                } else if !raw.trim().is_empty() {
                    custom_hosts = raw
                        .split(',')
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                        .collect();
                }
            }
        }

        let exact_allowed =
            ALLOWED_EXTERNAL_HOSTS.iter().any(|h| host == *h) || custom_hosts.contains(&host);
        let suffix_allowed = ALLOWED_EXTERNAL_HOST_SUFFIXES
            .iter()
            .any(|suffix| host.ends_with(suffix))
            || custom_hosts
                .iter()
                .any(|base| host.ends_with(&format!(".{base}")));
        if !exact_allowed && !suffix_allowed {
            return Err(format!("External host is not allowlisted: {host}"));
        }
    }

    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn till_screen_customer_cache_removes_only_expired_google_points_on_read() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        db::run_migrations_for_test(&conn);
        let cache = serde_json::json!([{
            "addresses": [
                {"coordinate_source":"google","geocoded_at":"2020-01-01T00:00:00Z","latitude":38,"longitude":23,"city":"Athens"},
                {"coordinate_source":"manual","place_id":"id","latitude":38},
                {"place_id":"fresh","geocoded_at":chrono::Utc::now().to_rfc3339(),"lat":37}
            ],
            "customer_addresses":[{"google_place_id":"old","coordinates":[38,23],"lng":23}]
        }]);
        db::set_setting(&conn, "local", "customer_cache_v1", &cache.to_string()).unwrap();
        let state = db::DbState {
            conn: std::sync::Mutex::new(conn),
            db_path: std::path::PathBuf::from(":memory:"),
        };
        let read = read_local_json(&state, "customer_cache_v1").unwrap();
        assert!(read[0]["addresses"][0].get("latitude").is_none());
        assert_eq!(read[0]["addresses"][0]["city"], "Athens");
        assert_eq!(read[0]["addresses"][1]["latitude"], 38);
        assert_eq!(read[0]["addresses"][2]["lat"], 37);
        assert_eq!(
            read[0]["customer_addresses"][0],
            serde_json::json!({"google_place_id":"old"})
        );
        let stored = db::get_setting(&state.conn.lock().unwrap(), "local", "customer_cache_v1");
        assert_eq!(stored, Some(read.to_string()));
    }

    #[test]
    fn till_screen_opens_only_the_two_public_legal_pages() {
        for page in ["privacy", "terms"] {
            assert!(
                validate_external_url(&format!("https://www.the-small.ai/{page}"), None).is_ok()
            );
        }
        for url in [
            "http://www.the-small.ai/privacy",
            "https://www.the-small.ai/other",
            "https://www.the-small.ai/terms?redirect=other",
            "https://www.the-small.ai.example.com/terms",
        ] {
            assert!(validate_external_url(url, None).is_err());
        }
    }

    // The fixture runs the REAL migrations: a hand-written `orders` table
    // with a `payment_method` column kept this test green after v55 dropped
    // that column in production, so the helper's `SELECT … payment_method`
    // failed on every till and nobody noticed (Featured ranking, today's
    // statistics, sales trend and staff performance all read empty).
    fn seed_order(
        conn: &rusqlite::Connection,
        id: &str,
        created_at: &str,
        branch_id: Option<&str>,
        is_test: i64,
    ) {
        conn.execute(
            "INSERT INTO orders (
                id, order_number, branch_id, items, total_amount, total_amount_cents,
                status, payment_status, is_test, created_at, updated_at
             ) VALUES (?1, ?1, ?2, '[]', 5.0, 500, 'completed', 'paid', ?3, ?4, ?4)",
            rusqlite::params![id, branch_id, is_test, created_at],
        )
        .expect("seed order");
    }

    #[test]
    fn instant_range_preserves_each_reports_legacy_branch_scope() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::run_migrations_for_test(&conn);
        for (id, branch, is_test) in [
            ("matching", Some("branch-A"), 0),
            ("legacy-null", None, 0),
            ("legacy-blank", Some(""), 0),
            ("other", Some("branch-B"), 0),
            ("sandbox", Some("branch-A"), 1),
        ] {
            seed_order(&conn, id, "2026-11-09T22:30:00Z", branch, is_test);
        }
        let range = ReportInstantRange {
            start: Some("2026-11-09T04:00:00+00:00".to_string()),
            end: "2026-11-09T22:45:00+00:00".to_string(),
            calendar_day: false,
        };
        let strict = load_orders_for_instant_range(&conn, "branch-A", &range, false).unwrap();
        assert_eq!(strict.len(), 1);
        assert_eq!(strict[0].4, 5.0);
        let legacy = load_orders_for_instant_range(&conn, "branch-A", &range, true).unwrap();
        assert_eq!(legacy.len(), 3);
    }

    #[test]
    fn branch_period_load_includes_legacy_unscoped_rows_but_excludes_other_branches() {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory database");
        crate::db::run_migrations_for_test(&conn);
        seed_order(
            &conn,
            "matching",
            "2026-07-29T10:00:00Z",
            Some("branch-A"),
            0,
        );
        seed_order(&conn, "legacy-blank", "2026-07-29T11:00:00Z", Some(""), 0);
        seed_order(&conn, "legacy-null", "2026-07-29T12:00:00Z", None, 0);
        seed_order(&conn, "other", "2026-07-29T13:00:00Z", Some("branch-B"), 0);
        seed_order(
            &conn,
            "sandbox",
            "2026-07-29T14:00:00Z",
            Some("branch-A"),
            1,
        );

        let rows = load_orders_for_period(&conn, "branch-A", "2026-07-29", "2026-07-29")
            .expect("load period");
        let ids: std::collections::HashSet<_> = rows.into_iter().map(|row| row.0).collect();

        assert!(ids.contains("matching"));
        assert!(ids.contains("legacy-blank"));
        assert!(ids.contains("legacy-null"));
        assert!(!ids.contains("other"));
        assert!(
            !ids.contains("sandbox"),
            "sandbox/test orders must never reach report aggregations"
        );
    }

    #[test]
    fn branch_period_load_derives_payment_method_from_completed_payments_after_v55() {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory database");
        crate::db::run_migrations_for_test(&conn);
        assert!(
            !crate::db::column_exists(&conn, "orders", "payment_method").unwrap(),
            "v55 must have dropped orders.payment_method — otherwise this test proves nothing"
        );
        seed_order(
            &conn,
            "cash-order",
            "2026-09-05T18:00:00Z",
            Some("branch-A"),
            0,
        );
        seed_order(
            &conn,
            "split-order",
            "2026-09-05T18:30:00Z",
            Some("branch-A"),
            0,
        );
        seed_order(
            &conn,
            "unpaid-order",
            "2026-09-05T19:00:00Z",
            Some("branch-A"),
            0,
        );
        let seed_payment = |id: &str, order_id: &str, method: &str| {
            conn.execute(
                "INSERT INTO order_payments (
                    id, order_id, method, amount, amount_cents, status, sync_status, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, 2.5, 250, 'completed', 'synced', datetime('now'), datetime('now'))",
                rusqlite::params![id, order_id, method],
            )
            .expect("seed payment");
        };
        seed_payment("p1", "cash-order", "cash");
        seed_payment("p2", "split-order", "cash");
        seed_payment("p3", "split-order", "card");

        let rows = load_orders_for_period(&conn, "branch-A", "2026-09-05", "2026-09-05")
            .expect("load period must not read the dropped column");
        let method_by_id: std::collections::HashMap<String, Option<String>> =
            rows.into_iter().map(|row| (row.0, row.5)).collect();
        assert_eq!(method_by_id["cash-order"].as_deref(), Some("cash"));
        assert_eq!(method_by_id["split-order"].as_deref(), Some("split"));
        assert_eq!(method_by_id["unpaid-order"].as_deref(), Some("pending"));
    }
}
