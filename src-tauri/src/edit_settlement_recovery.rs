//! A local edit and its payment/refund have one immutable, scoped receipt.
//! Replaying an IPC reply never asks the operator to collect the delta again.
use crate::{db, table_session_cache};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn amount(value: &Value, key: &str) -> Result<i64, String> {
    let value = match value.get(key).filter(|v| !v.is_null()) {
        None => 0.0,
        Some(v) => v
            .as_f64()
            .or_else(|| v.as_str()?.parse().ok())
            .ok_or("EDIT_CANONICAL_SNAPSHOT_INVALID")?,
    };
    if !value.is_finite() {
        return Err("EDIT_CANONICAL_SNAPSHOT_INVALID".into());
    }
    Ok(crate::money::Cents::round_half_even(value).as_i64())
}

fn text_alias(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        value
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    })
}

// Canonical API removes _meta and renderer hydration decorates ingredient
// cache rows. Preserve every selection field and unknown ingredient field;
// only established catalogue/display decoration is irrelevant to the receipt.
fn customizations(mut value: Value) -> Value {
    if let Some(object) = value.as_object_mut() {
        object.remove("_meta");
    }
    let selections: Option<Vec<Value>> = match &value {
        Value::Array(rows) => Some(rows.clone()),
        Value::Object(rows)
            if rows.values().all(|row| {
                row.pointer("/ingredient/id")
                    .and_then(Value::as_str)
                    .is_some()
            }) =>
        {
            Some(rows.values().cloned().collect())
        }
        _ => None,
    };
    if let Some(mut rows) = selections {
        if rows.iter().all(|row| {
            row.pointer("/ingredient/id")
                .and_then(Value::as_str)
                .is_some()
        }) {
            for row in &mut rows {
                if let Some(ingredient) = row.get_mut("ingredient").and_then(Value::as_object_mut) {
                    for key in [
                        "name",
                        "name_en",
                        "name_el",
                        "name_de",
                        "name_fr",
                        "name_it",
                        "name_sq",
                        "description",
                        "category_id",
                        "category_name",
                        "allergens",
                        "cost",
                        "delivery_price",
                        "pickup_price",
                        "dine_in_price",
                        "instore_price",
                        "display_order",
                        "flavor_type",
                        "is_available",
                        "item_color",
                        "min_stock_level",
                        "stock_quantity",
                        "updated_at",
                    ] {
                        ingredient.remove(key);
                    }
                }
            }
            rows.sort_by(|a, b| {
                a.pointer("/ingredient/id")
                    .and_then(Value::as_str)
                    .cmp(&b.pointer("/ingredient/id").and_then(Value::as_str))
            });
            value = Value::Array(rows);
        }
    }
    if value.is_null()
        || value.as_array().is_some_and(Vec::is_empty)
        || value.as_object().is_some_and(|v| v.is_empty())
        || value.as_str() == Some("")
    {
        Value::Null
    } else {
        value
    }
}

/// A line's canonical UUID (never a renderer cart id or a menu id).
pub(crate) fn canonical_line_id(item: &Value) -> Option<String> {
    text_alias(
        item,
        &[
            "source_order_item_id",
            "sourceOrderItemId",
            "order_item_id",
            "orderItemId",
            "id",
        ],
    )
    .filter(|id| uuid::Uuid::parse_str(id).is_ok())
}

pub(crate) fn items(value: &Value) -> Result<Vec<Value>, String> {
    let rows = value.as_array().ok_or("EDIT_CANONICAL_SNAPSHOT_INVALID")?;
    for item in rows {
        canonical_line_id(item).ok_or("EDIT_ORIGINAL_ITEMS_UNAVAILABLE")?;
    }
    let result = line_signatures(value)?;
    if result.windows(2).any(|pair| pair[0]["id"] == pair[1]["id"]) {
        return Err("EDIT_CANONICAL_SNAPSHOT_INVALID".into());
    }
    Ok(result)
}

/// The compared shape of every line, sorted by its canonical id; a line
/// without one (a till's own cart id) keeps `id: null`.
fn line_signatures(value: &Value) -> Result<Vec<Value>, String> {
    let rows = value.as_array().ok_or("EDIT_CANONICAL_SNAPSHOT_INVALID")?;
    let mut result = Vec::new();
    for item in rows {
        let id = canonical_line_id(item);
        let quantity = item
            .get("quantity")
            .and_then(Value::as_f64)
            .ok_or("EDIT_CANONICAL_SNAPSHOT_INVALID")?;
        if !quantity.is_finite() || quantity <= 0.0 {
            return Err("EDIT_CANONICAL_SNAPSHOT_INVALID".into());
        }
        let unit = item
            .get("unit_price")
            .or_else(|| item.get("unitPrice"))
            .or_else(|| item.get("price"))
            .cloned()
            .unwrap_or(Value::Null);
        let unit_cents = amount(&json!({"unit":unit}), "unit")?;
        let custom = item
            .get("customizations")
            .or_else(|| item.get("modifiers"))
            .cloned()
            .unwrap_or(Value::Null);
        let custom = match custom {
            Value::String(raw) => serde_json::from_str::<Value>(&raw).unwrap_or(Value::String(raw)),
            other => other,
        };
        let custom = customizations(custom);
        result.push(json!({"id":id,"menu":text_alias(item,&["menu_item_id","menuItemId"]),
            "retail":text_alias(item,&["retail_product_id","retailProductId"]),"quantity":quantity,"unitCents":unit_cents,
            "totalCents":amount(&json!({"line":item.get("total_price").or_else(||item.get("totalPrice")).cloned().unwrap_or(json!((unit_cents as f64 / 100.0)*quantity))}),"line")?,
            "originalUnitCents":amount(&json!({"unit":item.get("original_unit_price").or_else(||item.get("originalUnitPrice")).filter(|v|!v.is_null()).cloned().unwrap_or(unit.clone())}),"unit")?,
            "name":text_alias(item,&["name","menu_item_name","menuItemName"]),"notes":text_alias(item,&["notes"]),"customizations":custom,
            "overridden":item.get("is_price_overridden").or_else(||item.get("isPriceOverridden")).and_then(Value::as_bool).unwrap_or(false)}));
    }
    result.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Ok(result)
}

pub(crate) const EDIT_HEADER_FIELDS: &[(&str, &str)] = &[
    ("orderType", "order_type"),
    ("customerId", "customer_id"),
    ("customerName", "customer_name"),
    ("customerPhone", "customer_phone"),
    ("customerEmail", "customer_email"),
    ("deliveryAddress", "delivery_address"),
    ("deliveryAddressId", "delivery_address_id"),
    ("deliveryCity", "delivery_city"),
    ("deliveryPostalCode", "delivery_postal_code"),
    ("deliveryFloor", "delivery_floor"),
    ("deliveryNotes", "delivery_notes"),
    ("nameOnRinger", "name_on_ringer"),
    ("deliveryLatitude", "delivery_latitude"),
    ("deliveryLongitude", "delivery_longitude"),
    ("deliveryAddressFingerprint", "delivery_address_fingerprint"),
    ("deliveryZoneId", "delivery_zone_id"),
    ("tableNumber", "table_number"),
    ("driverId", "driver_id"),
    ("driverName", "driver_name"),
];
pub(crate) fn capture_order_headers(conn: &Connection, order: &str) -> Result<Value, String> {
    let fields = EDIT_HEADER_FIELDS
        .iter()
        .map(|(_, column)| format!("'{column}',{column}"))
        .collect::<Vec<_>>()
        .join(",");
    let raw: String = conn
        .query_row(
            &format!("SELECT json_object({fields}) FROM orders WHERE id=?1"),
            [order],
            |row| row.get(0),
        )
        .map_err(storage_error)?;
    serde_json::from_str(&raw).map_err(|_| "EDIT_CANONICAL_SNAPSHOT_INVALID".to_string())
}
/// The till's header equals the server's canonical one. Null and blank text
/// are the same, text compares trimmed, and numbers compare to 1e-9: a
/// coordinate can have different JSON renderings while retaining the same
/// stored meaning. Coordinate rounding was ruled out for the reported incident.
pub(crate) fn same_canonical_header(left: &Value, right: &Value) -> bool {
    let blank = |value: &Value| {
        value.is_null() || value.as_str().is_some_and(|text| text.trim().is_empty())
    };
    if blank(left) || blank(right) {
        return blank(left) && blank(right);
    }
    let number = |value: &Value| {
        value.as_f64().or_else(|| {
            value
                .as_str()
                .and_then(|text| text.trim().parse::<f64>().ok())
        })
    };
    if left.is_number() || right.is_number() {
        return match (number(left), number(right)) {
            (Some(a), Some(b)) => a.is_finite() && b.is_finite() && (a - b).abs() <= 1e-9,
            _ => false,
        };
    }
    let text = |value: &Value| match value {
        Value::String(text) => text.trim().to_string(),
        other => other.to_string(),
    };
    text(left) == text(right)
}

// ---------------------------------------------------------------------------
// Canonical drift (Tomikro 25–26/10/2026, ORD-26102026-00072)
// ---------------------------------------------------------------------------
//
// A delivery paid cash at creation could take a customer correction, but every
// attempt to add products was refused with "Order details need a refresh" and
// pressing refresh changed nothing. The till's lines still carried the
// renderer's cart ids: the create acknowledgement never projected the
// server's line UUIDs, and the payment acknowledgement stamps the order newer
// than the server so the pull skips it. The header preflight ignores line ids;
// the paid-edit preflight requires them and refused with
// EDIT_ORIGINAL_ITEMS_UNAVAILABLE. Nothing was logged.
//
// While nothing of the order waits to be sent, the server's canonical order is
// the truth: a non-money difference (headers, notes, line identities and
// display names) is adopted and the edit continues; any other difference
// refreshes the order from the server and asks the cashier to reopen it.
// Money already recorded (payments, returns) is never rewritten here.

/// One refusal of an order edit or its preflight: a fixed code and, when a
/// comparison refused it, the name of the first differing field.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EditRefusal {
    pub code: String,
    pub field: Option<&'static str>,
    pub detail_hash: Option<String>,
}

impl EditRefusal {
    pub(crate) fn at(code: &str, field: Option<&'static str>) -> Self {
        Self {
            code: refusal_code(code).to_string(),
            field,
            detail_hash: edit_detail_hash(code),
        }
    }
}

impl From<String> for EditRefusal {
    fn from(code: String) -> Self {
        Self::at(&code, None)
    }
}

impl From<&str> for EditRefusal {
    fn from(code: &str) -> Self {
        Self::at(code, None)
    }
}

/// The new refusal: the order was refreshed from the server; reopen it.
pub(crate) const EDIT_ORDER_REFRESHED: &str = "EDIT_ORDER_REFRESHED";

pub(crate) const EDIT_REFUSAL_STAGES: &[&str] = &[
    "preview",
    "commit",
    "refresh",
    "renderer",
    "items",
    "customer_details",
];

/// Field names a refusal may name in the support log (names only, never values).
pub(crate) const EDIT_REFUSAL_FIELDS: &[&str] = &[
    "adjustments",
    "branch_id",
    "canonical_version",
    "currency",
    "customer_email",
    "customer_id",
    "customer_name",
    "customer_phone",
    "delivery_address",
    "delivery_address_fingerprint",
    "delivery_address_id",
    "delivery_city",
    "delivery_fee",
    "delivery_floor",
    "delivery_latitude",
    "delivery_longitude",
    "delivery_notes",
    "delivery_postal_code",
    "delivery_zone_id",
    "discount_amount",
    "driver_id",
    "driver_name",
    "folio_charged",
    "items",
    "items.identity",
    "items.name",
    "items.notes",
    "local_version",
    "name_on_ringer",
    "notes",
    "order_context",
    "order_type",
    "organization_id",
    "paid_cents",
    "payment_status",
    "payments",
    "quote_financials",
    "quote_input",
    "special_instructions",
    "status",
    "subtotal",
    "supabase_id",
    "sync_status",
    "table_id",
    "table_number",
    "table_session_id",
    "tax_amount",
    "tip_amount",
    "total_amount",
];

pub(crate) fn refusal_field(name: &str) -> Option<&'static str> {
    EDIT_REFUSAL_FIELDS
        .iter()
        .copied()
        .find(|known| *known == name)
}

/// SQLite's primary class wins over any private diagnostic detail.
pub(crate) fn storage_error(error: rusqlite::Error) -> String {
    use rusqlite::ErrorCode;
    let code = match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy) => "EDIT_LOCAL_STORAGE_BUSY",
        Some(ErrorCode::DatabaseLocked) => "EDIT_LOCAL_STORAGE_LOCKED",
        Some(ErrorCode::ConstraintViolation) => "EDIT_LOCAL_STORAGE_CONSTRAINT",
        Some(
            ErrorCode::SystemIoFailure
            | ErrorCode::DiskFull
            | ErrorCode::ReadOnly
            | ErrorCode::CannotOpen,
        ) => "EDIT_LOCAL_STORAGE_IO",
        _ => storage_error_code(&error.to_string()).unwrap_or("EDIT_LOCAL_STORAGE_OTHER"),
    };
    code.to_string()
}

/// Also covers SQLite errors wrapped by a dependency or an older journal.
fn storage_error_code(error: &str) -> Option<&'static str> {
    let message = error.to_ascii_lowercase();
    if message.contains("sqlite_locked")
        || message.contains("database table is locked")
        || message.contains("database schema is locked")
        || message.contains("a table in the database is locked")
    {
        Some("EDIT_LOCAL_STORAGE_LOCKED")
    } else if message.contains("sqlite_busy")
        || message.contains("database is locked")
        || message.contains("database is busy")
        || message.contains("database file is locked")
    {
        Some("EDIT_LOCAL_STORAGE_BUSY")
    } else if [
        "sqlite_constraint",
        "unique constraint",
        "foreign key constraint",
        "not null constraint",
        "check constraint",
        "constraint failed",
        "constraint violation",
    ]
    .iter()
    .any(|token| message.contains(token))
    {
        Some("EDIT_LOCAL_STORAGE_CONSTRAINT")
    } else if [
        "sqlite_ioerr",
        "sqlite_full",
        "sqlite_readonly",
        "sqlite_cantopen",
        "disk i/o",
        "disk is full",
        "disk full",
        "read-only",
        "readonly database",
        "cannot open",
        "unable to open database",
        "unable to open the database",
    ]
    .iter()
    .any(|token| message.contains(token))
    {
        Some("EDIT_LOCAL_STORAGE_IO")
    } else if [
        "sqlite_error",
        "no such table",
        "no such column",
        "syntax error",
        "database disk image is malformed",
    ]
    .iter()
    .any(|token| message.contains(token))
    {
        Some("EDIT_LOCAL_STORAGE_OTHER")
    } else {
        None
    }
}

/// String-returning queue helpers may already have a fixed business code.
pub(crate) fn storage_message(error: impl std::fmt::Display) -> String {
    let message = error.to_string();
    let code = refusal_code(&message);
    if code == "EDIT_LOCAL_OPERATION_FAILED" {
        "EDIT_LOCAL_STORAGE_OTHER".to_string()
    } else {
        code.to_string()
    }
}

fn edit_detail_hash(error: &str) -> Option<String> {
    (refusal_code(error) == "EDIT_LOCAL_OPERATION_FAILED" && error != "EDIT_LOCAL_OPERATION_FAILED")
        .then(|| crate::core_helpers::lower_hex(&Sha256::digest(error.as_bytes()))[..8].to_string())
}

pub(crate) fn valid_edit_detail_hash(value: &str) -> bool {
    value.len() == 8
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn is_edit_approval_code(code: &str) -> bool {
    matches!(
        code,
        "UNAUTHORIZED"
            | "AUTH_SESSION_REQUIRED"
            | "AUTH_SESSION_EXPIRED"
            | "AUTH_SHIFT_REQUIRED"
            | "AUTH_PIN_WRONG"
            | "AUTH_LOCKED_OUT"
    ) || crate::diagnostics::is_runtime_error_code(code)
}

/// The fixed code at the head of a refusal (`EDIT_X: detail` → `EDIT_X`).
pub(crate) fn refusal_code(error: &str) -> &str {
    // Money-action approval errors carry required scope/approval metadata.
    // Classify their fixed code for support without flattening the IPC envelope.
    if let Ok(payload) = serde_json::from_str::<Value>(error) {
        if payload["code"] == "UNAUTHORIZED" {
            return "STAFF_SESSION_EXPIRED";
        }
        if let Some(code) = payload["code"]
            .as_str()
            .filter(|code| is_edit_approval_code(code))
        {
            if let Some(start) = error.find(code) {
                return &error[start..start + code.len()];
            }
        }
    }
    let end = error
        .find(|ch: char| !(ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_'))
        .unwrap_or(error.len());
    let code = &error[..end];
    if is_edit_approval_code(code) {
        code
    } else {
        // Recognize the historic Tomikro refusals as well as new source codes.
        if error.starts_with("Requested cashier shift ") && error.contains("does not exist") {
            "EDIT_PAYMENT_COLLECTOR_UNAVAILABLE"
        } else if error.starts_with("Requested shift ")
            && error.contains("is not a cashier or manager drawer")
        {
            "PAYMENT_COLLECTOR_NOT_DRAWER_OWNER"
        } else if error.starts_with("Cashier-collected ")
            && error.contains("require a cashier shift context")
        {
            "PAYMENT_COLLECTOR_SHIFT_REQUIRED"
        } else {
            storage_error_code(error).unwrap_or("EDIT_LOCAL_OPERATION_FAILED")
        }
    }
}

pub(crate) fn normalize_edit_error(error: String) -> String {
    if serde_json::from_str::<Value>(&error)
        .ok()
        .and_then(|payload| payload["code"].as_str().map(is_edit_approval_code))
        == Some(true)
    {
        return error;
    }
    refusal_code(&error).to_string()
}

/// One fixed-code support-log event per refusal: the refusal code and the
/// name of the first differing field. The line carries no value, cart or
/// customer detail; the bundle projection keeps only allow-listed tokens.
pub(crate) fn log_edit_refusal(stage: &'static str, refusal: &EditRefusal) {
    let field = refusal.field.and_then(refusal_field).unwrap_or("none");
    tracing::warn!(
        target: "checkout::order_edit",
        event_code = "checkout_edit_refused",
        edit_stage = stage,
        edit_field = field,
        refusal = refusal_code(&refusal.code),
        edit_detail_hash = refusal.detail_hash.as_deref(),
        "Order edit refused"
    );
}

#[cfg(test)]
mod refusal_contract_tests {
    use super::*;

    #[test]
    fn edit_settlement_dependency_error_literals_have_fixed_codes() {
        // Include dependencies rather than just EDIT_* literals: payment and
        // currency errors escape through the same edit command boundary.
        for (file, source) in [
            ("orders", include_str!("commands/orders.rs")),
            ("recovery", include_str!("edit_settlement_recovery.rs")),
            ("payments", include_str!("payments.rs")),
            ("refunds", include_str!("refunds.rs")),
            ("shifts", include_str!("shifts.rs")),
            ("ownership", include_str!("order_ownership.rs")),
            ("scope", include_str!("table_session_cache.rs")),
            ("currency", include_str!("fiscal/payload_builder.rs")),
            ("headers", include_str!("order_header_preflight.rs")),
        ] {
            for marker in ["Err(", "ok_or("] {
                for rest in source.split(marker).skip(1) {
                    let Some(literal) = rest.trim_start().strip_prefix('"') else {
                        continue;
                    };
                    let literal = literal.split('"').next().unwrap();
                    let code = literal.split(':').next().unwrap();
                    if !code.is_empty()
                        && code
                            .bytes()
                            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                    {
                        assert!(
                            crate::diagnostics::is_runtime_error_code(code),
                            "{file}: {code} must be registered"
                        );
                    } else {
                        // Free text from validation, SQLite and I/O is deliberately
                        // classified at the boundary; it can never leak to support.
                        assert_ne!(refusal_code(literal), "EDIT_REFUSAL_UNCLASSIFIED");
                    }
                }
            }
        }
    }

    #[test]
    fn edit_settlement_local_failures_are_classified_without_private_details() {
        for (error, expected) in [
            (
                "read fresh payment operating scope: no such column: PRIVATE_CANARY",
                "EDIT_LOCAL_STORAGE_OTHER",
            ),
            ("database is locked", "EDIT_LOCAL_STORAGE_BUSY"),
            ("disk I/O error", "EDIT_LOCAL_STORAGE_IO"),
            (
                "poisoned lock: PRIVATE_CANARY",
                "EDIT_LOCAL_OPERATION_FAILED",
            ),
        ] {
            assert_eq!(EditRefusal::from(error).code, expected);
        }
        assert_eq!(
            refusal_code("PAYMENT_CURRENCY_UNAVAILABLE: PRIVATE_CANARY"),
            "PAYMENT_CURRENCY_UNAVAILABLE"
        );
    }

    #[test]
    fn normalize_edit_error_recognizes_the_tomikro_collector_refusals() {
        for (raw, expected) in [
            (
                "Requested shift PRIVATE_CANARY is not a cashier or manager drawer",
                "PAYMENT_COLLECTOR_NOT_DRAWER_OWNER",
            ),
            (
                "Requested cashier shift PRIVATE_CANARY does not exist for this payment",
                "EDIT_PAYMENT_COLLECTOR_UNAVAILABLE",
            ),
            (
                "Cashier-collected payments require a cashier shift context",
                "PAYMENT_COLLECTOR_SHIFT_REQUIRED",
            ),
            (
                "Cashier-collected delivery payments require a cashier shift context",
                "PAYMENT_COLLECTOR_SHIFT_REQUIRED",
            ),
        ] {
            assert_eq!(normalize_edit_error(raw.into()), expected);
            assert!(EditRefusal::from(raw).detail_hash.is_none());
        }
    }

    #[test]
    fn edit_storage_errors_keep_their_sqlite_class_without_private_detail() {
        for (primary, expected) in [
            (rusqlite::ffi::SQLITE_BUSY, "EDIT_LOCAL_STORAGE_BUSY"),
            (rusqlite::ffi::SQLITE_LOCKED, "EDIT_LOCAL_STORAGE_LOCKED"),
            (
                rusqlite::ffi::SQLITE_CONSTRAINT,
                "EDIT_LOCAL_STORAGE_CONSTRAINT",
            ),
            (rusqlite::ffi::SQLITE_IOERR, "EDIT_LOCAL_STORAGE_IO"),
            (rusqlite::ffi::SQLITE_FULL, "EDIT_LOCAL_STORAGE_IO"),
            (rusqlite::ffi::SQLITE_READONLY, "EDIT_LOCAL_STORAGE_IO"),
            (rusqlite::ffi::SQLITE_CANTOPEN, "EDIT_LOCAL_STORAGE_IO"),
            (rusqlite::ffi::SQLITE_ERROR, "EDIT_LOCAL_STORAGE_OTHER"),
        ] {
            assert_eq!(
                storage_error(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(primary),
                    Some("PRIVATE_CANARY".into()),
                )),
                expected
            );
        }
        for (raw, expected) in [
            (
                "begin transaction: database is locked",
                "EDIT_LOCAL_STORAGE_BUSY",
            ),
            (
                "commit: database table is locked",
                "EDIT_LOCAL_STORAGE_LOCKED",
            ),
            ("SQLITE_BUSY: PRIVATE_CANARY", "EDIT_LOCAL_STORAGE_BUSY"),
            ("SQLITE_LOCKED: PRIVATE_CANARY", "EDIT_LOCAL_STORAGE_LOCKED"),
            (
                "UNIQUE constraint failed: PRIVATE_CANARY",
                "EDIT_LOCAL_STORAGE_CONSTRAINT",
            ),
            (
                "FOREIGN KEY constraint failed",
                "EDIT_LOCAL_STORAGE_CONSTRAINT",
            ),
            (
                "NOT NULL constraint failed",
                "EDIT_LOCAL_STORAGE_CONSTRAINT",
            ),
            ("CHECK constraint failed", "EDIT_LOCAL_STORAGE_CONSTRAINT"),
            ("commit: disk I/O error", "EDIT_LOCAL_STORAGE_IO"),
            ("database or disk is full", "EDIT_LOCAL_STORAGE_IO"),
            (
                "attempt to write a readonly database",
                "EDIT_LOCAL_STORAGE_IO",
            ),
            (
                "unable to open database file PRIVATE_CANARY",
                "EDIT_LOCAL_STORAGE_IO",
            ),
        ] {
            assert_eq!(normalize_edit_error(raw.into()), expected);
            assert!(EditRefusal::from(raw).detail_hash.is_none());
        }
        assert_eq!(
            storage_message("no such column: PRIVATE_CANARY"),
            "EDIT_LOCAL_STORAGE_OTHER"
        );
    }

    #[test]
    fn unclassified_edit_refusal_keeps_only_a_stable_detail_hash() {
        let refusal = EditRefusal::from("unexpected PRIVATE_CANARY");
        assert_eq!(refusal.code, "EDIT_LOCAL_OPERATION_FAILED");
        assert_eq!(refusal.detail_hash.as_deref(), Some("8a6637f2"));
        assert_eq!(
            normalize_edit_error("unexpected PRIVATE_CANARY".into()),
            refusal.code
        );
        assert!(EditRefusal::from("EDIT_LOCAL_OPERATION_FAILED")
            .detail_hash
            .is_none());
        assert!(EditRefusal::from("EDIT_INVALID_REQUEST: PRIVATE_CANARY")
            .detail_hash
            .is_none());
    }

    #[test]
    fn edit_commit_and_preview_error_literals_must_start_with_registered_codes() {
        use syn::visit::Visit;
        // No free-text exceptions currently needed. Any exception must name
        // its exact source line and explain why it cannot use a fixed code.
        const FREE_TEXT_ALLOWLIST: &[(&str, &str, usize, &str)] = &[];
        struct Check<'a> {
            file: &'a str,
            function: &'a str,
        }
        impl Check<'_> {
            fn literal(&self, expression: &syn::Expr) {
                let literal = match expression {
                    syn::Expr::Lit(syn::ExprLit {
                        lit: syn::Lit::Str(literal),
                        ..
                    }) => Some(literal.clone()),
                    syn::Expr::MethodCall(call) => {
                        self.literal(&call.receiver);
                        return;
                    }
                    syn::Expr::Macro(call) if call.mac.path.is_ident("format") => call
                        .mac
                        .tokens
                        .clone()
                        .into_iter()
                        .next()
                        .and_then(|token| syn::parse_str::<syn::LitStr>(&token.to_string()).ok()),
                    _ => None, // Constants, propagated errors and structured refusals.
                };
                let Some(literal) = literal else {
                    return;
                };
                let line = literal.span().start().line;
                if FREE_TEXT_ALLOWLIST
                    .iter()
                    .any(|(file, function, allowed_line, reason)| {
                        *file == self.file
                            && *function == self.function
                            && *allowed_line == line
                            && !reason.is_empty()
                    })
                {
                    return;
                }
                let value = literal.value();
                let head = value.split(':').next().unwrap();
                assert!(
                    !head.is_empty()
                        && head.bytes().all(|byte| byte.is_ascii_uppercase()
                            || byte.is_ascii_digit()
                            || byte == b'_')
                        && crate::diagnostics::is_runtime_error_code(head),
                    "{}:{} {}: error literal must start with a registered code: {}",
                    self.file,
                    line,
                    self.function,
                    value
                );
            }
        }
        impl<'ast> Visit<'ast> for Check<'_> {
            fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
                if matches!(&*call.func, syn::Expr::Path(path) if path.path.is_ident("Err")) {
                    if let Some(argument) = call.args.first() {
                        self.literal(argument);
                    }
                }
                syn::visit::visit_expr_call(self, call);
            }
            fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
                if call.method == "ok_or" {
                    if let Some(argument) = call.args.first() {
                        self.literal(argument);
                    }
                }
                syn::visit::visit_expr_method_call(self, call);
            }
        }
        for (file, source, functions) in [
            (
                "orders.rs",
                include_str!("commands/orders.rs"),
                &[
                    "validate_journaled_edit_target_superseding",
                    "prepare_edit_settlement",
                    "apply_edit_settlement_changes",
                    "preview_edit_settlement_superseding",
                    "update_order_items_in_connection",
                    "apply_edit_settlement_order_updates",
                    "enqueue_order_edit_sync",
                    "orders_apply_edit_settlement",
                    "orders_preview_edit_settlement",
                ][..],
            ),
            (
                "payments.rs",
                include_str!("payments.rs"),
                &[
                    "record_payment_in_connection",
                    "build_payment_record_input",
                    "prepare_local_payment_currency",
                    "resolve_local_payment_currency_and_collector",
                    "load_shift_role_status_and_staff",
                ][..],
            ),
            (
                "refunds.rs",
                include_str!("refunds.rs"),
                &[
                    "refund_payment_in_connection",
                    "refund_payment_with_cash_handler",
                    "courier_still_holds_order_cash",
                ][..],
            ),
        ] {
            let parsed = syn::parse_file(source).unwrap();
            let mut checked = 0;
            for item in parsed.items {
                if let syn::Item::Fn(function) = item {
                    let name = function.sig.ident.to_string();
                    if functions.contains(&name.as_str()) {
                        Check {
                            file,
                            function: &name,
                        }
                        .visit_block(&function.block);
                        checked += 1;
                    }
                }
            }
            assert_eq!(
                checked,
                functions.len(),
                "{file}: every listed entry must be checked"
            );
        }
    }

    #[test]
    fn edit_settlement_keeps_structured_money_approval_for_the_existing_pin_flow() {
        for code in [
            "REAUTH_REQUIRED",
            "NO_APPROVER_IN_STORE",
            "APPROVALS_PAUSED",
            "AUTH_LOCKED_OUT",
            "AUTH_SESSION_REQUIRED",
            "AUTH_SESSION_EXPIRED",
            "AUTH_SHIFT_REQUIRED",
            "AUTH_PIN_WRONG",
            "MANAGER_PIN_REFUSED",
            "UNAUTHORIZED",
        ] {
            let error = json!({"code":code,"scope":"cash_drawer_control","approval":"void_payments","reason":"PRIVATE_CANARY"}).to_string();
            assert_eq!(
                refusal_code(&error),
                if code == "UNAUTHORIZED" {
                    "STAFF_SESSION_EXPIRED"
                } else {
                    code
                }
            );
            assert_eq!(normalize_edit_error(error.clone()), error);
        }
    }
}

/// The first changed field, with revisions reported after substantive changes.
pub(crate) fn snapshot_difference(left: &Value, right: &Value) -> Option<&'static str> {
    for (key, field) in [
        ("id", "supabase_id"),
        ("organization_id", "organization_id"),
        ("branch_id", "branch_id"),
        ("sync_status", "sync_status"),
        ("status", "status"),
        ("order_type", "order_type"),
        ("table_id", "table_id"),
        ("table_session_id", "table_session_id"),
        ("folio_charged", "folio_charged"),
        ("order_context", "order_context"),
        ("items", "items"),
        ("total_amount", "total_amount"),
        ("subtotal", "subtotal"),
        ("discount_amount", "discount_amount"),
        ("tax_amount", "tax_amount"),
        ("delivery_fee", "delivery_fee"),
        ("tip_amount", "tip_amount"),
        ("currency", "currency"),
        ("payment_status", "payment_status"),
        ("paidCents", "paid_cents"),
        ("payments", "payments"),
        ("notes", "notes"),
        ("special_instructions", "special_instructions"),
    ] {
        if left.get(key) != right.get(key) {
            return Some(field);
        }
    }
    for (_, column) in EDIT_HEADER_FIELDS {
        if left["headers"].get(*column) != right["headers"].get(*column) {
            return refusal_field(column);
        }
    }
    if left.get("remoteVersion") != right.get("remoteVersion") {
        return Some("canonical_version");
    }
    if left.get("localVersion") != right.get("localVersion") {
        return Some("local_version");
    }
    None
}

/// A retry may advance revisions and display/header data, but must keep the
/// sale the cashier's complete cart was built on. Compare line multisets so
/// canonical identity, display and ordering changes do not invent a new sale.
pub(crate) fn economic_snapshot_difference(
    left: &Value,
    right: &Value,
) -> Result<Option<&'static str>, String> {
    let sale_lines = |snapshot: &Value| -> Result<Vec<String>, String> {
        let mut lines = line_signatures(&snapshot["items"])?
            .iter()
            .map(|line| content_signature(line).to_string())
            .collect::<Vec<_>>();
        lines.sort();
        Ok(lines)
    };
    if sale_lines(left)? != sale_lines(right)? {
        return Ok(Some("items"));
    }
    for field in [
        "total_amount",
        "subtotal",
        "discount_amount",
        "delivery_fee",
        "tip_amount",
    ] {
        if amount(left, field)? != amount(right, field)? {
            return Ok(refusal_field(field));
        }
    }
    for (key, field) in [
        ("status", "status"),
        ("order_type", "order_type"),
        ("currency", "currency"),
        ("payment_status", "payment_status"),
        ("paidCents", "paid_cents"),
        ("payments", "payments"),
    ] {
        if left.get(key) != right.get(key) {
            return Ok(Some(field));
        }
    }
    Ok(None)
}

/// One difference between the till's original and the server's order.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Drift {
    pub field: &'static str,
    /// A non-money field the server's snapshot may replace on this till.
    pub adoptable: bool,
}

fn drift(field: &'static str, adoptable: bool) -> Drift {
    Drift { field, adoptable }
}

/// Lines with their identity and display removed: what makes them the same sale.
fn content_signature(line: &Value) -> Value {
    let mut line = line.clone();
    if let Some(object) = line.as_object_mut() {
        for key in ["id", "name", "notes"] {
            object.remove(key);
        }
    }
    line
}

/// Each line of the till's original matched to exactly one canonical line of
/// the same sale (product, quantity, prices, recipe), canonical ids first.
/// `None` when the lines are not the same sale.
fn match_lines(local: &[Value], canonical: &[Value]) -> Option<Vec<(usize, usize)>> {
    if local.len() != canonical.len() {
        return None;
    }
    let mut used = vec![false; canonical.len()];
    let mut pairs = Vec::new();
    // Retained canonical ids keep their own line.
    for (index, line) in local.iter().enumerate() {
        if let Some(id) = line["id"].as_str() {
            let found = canonical
                .iter()
                .position(|row| row["id"].as_str() == Some(id))?;
            if used[found] || content_signature(&canonical[found]) != content_signature(line) {
                return None;
            }
            used[found] = true;
            pairs.push((index, found));
        }
    }
    for (index, line) in local.iter().enumerate() {
        if line["id"].is_string() {
            continue;
        }
        let signature = content_signature(line);
        let found = (0..canonical.len()).find(|candidate| {
            !used[*candidate] && content_signature(&canonical[*candidate]) == signature
        })?;
        used[found] = true;
        pairs.push((index, found));
    }
    Some(pairs)
}

/// Every difference between the till's original and the server's canonical
/// order. Scope, provider and currency refusals stay errors.
pub(crate) fn canonical_drift(before: &Value, remote: &Value) -> Result<Vec<Drift>, EditRefusal> {
    let canonical = &remote["order"];
    let mut drifts = Vec::new();
    for (_, column) in EDIT_HEADER_FIELDS {
        if !same_canonical_header(&before["headers"][*column], &canonical[*column]) {
            drifts.push(drift(
                refusal_field(column).unwrap_or("items"),
                *column != "order_type",
            ));
        }
    }
    for field in ["notes", "special_instructions"] {
        if text_alias(canonical, &[field]) != text_alias(before, &[field]) {
            drifts.push(drift(refusal_field(field).unwrap(), true));
        }
    }
    if canonical["status"] != before["status"] {
        drifts.push(drift("status", false));
    }
    if canonical["order_type"] != before["order_type"]
        && !drifts.iter().any(|known| known.field == "order_type")
    {
        drifts.push(drift("order_type", false));
    }
    let canonical_lines =
        items(&canonical["items"]).map_err(|code| EditRefusal::at(&code, Some("items")))?;
    let local_lines =
        line_signatures(&before["items"]).map_err(|code| EditRefusal::at(&code, Some("items")))?;
    if canonical_lines != local_lines {
        match match_lines(&local_lines, &canonical_lines) {
            Some(pairs) => {
                if pairs.iter().any(|(local, canonical)| {
                    local_lines[*local]["id"] != canonical_lines[*canonical]["id"]
                }) {
                    drifts.push(drift("items.identity", true));
                }
                for (key, field) in [("name", "items.name"), ("notes", "items.notes")] {
                    if pairs.iter().any(|(local, canonical)| {
                        local_lines[*local][key] != canonical_lines[*canonical][key]
                    }) {
                        drifts.push(drift(field, true));
                    }
                }
            }
            None => drifts.push(drift("items", false)),
        }
    }
    // Tax is not compared: the server derives it from the lines and totals
    // checked here, and a till may hold a different or missing figure for it.
    // 06/10/2026 (1.4.123): a delivery order made from the dashboard was kept
    // with tax 0 while the server computed 4.37 of VAT, and every paid
    // correction of it was refused as "changed" before the refund question.
    for field in [
        "total_amount",
        "subtotal",
        "discount_amount",
        "delivery_fee",
        "tip_amount",
    ] {
        if amount(canonical, field)? != amount(before, field)? {
            drifts.push(drift(refusal_field(field).unwrap(), false));
        }
    }
    if canonical["currency"]
        .as_str()
        .zip(before["currency"].as_str())
        .is_some_and(|(a, b)| a != b)
    {
        return Err(EditRefusal::at(
            "PAYMENT_CURRENCY_MISMATCH",
            Some("currency"),
        ));
    }
    if remote["retained_paid_cents"].as_i64() != before["paidCents"].as_i64() {
        drifts.push(drift("paid_cents", false));
    }
    Ok(drifts)
}

/// The local revision and canonical wire revision are independent. Capture the
/// complete original before waiting on the fresh remote snapshot, never the cart.
pub(crate) fn capture_preflight(conn: &Connection, order: &str) -> Result<Value, String> {
    let mut original:Value=conn.query_row("SELECT supabase_id,organization_id,branch_id,COALESCE(version,1),status,order_type,currency,total_amount,subtotal,discount_amount,tax_amount,delivery_fee,tip_amount,items,special_instructions,sync_status,notes,table_id,table_session_id,folio_charged,order_context,payment_status,remote_version FROM orders WHERE id=?1",[order],|row|
        Ok(json!({"id":row.get::<_,Option<String>>(0)?,"organization_id":row.get::<_,Option<String>>(1)?,"branch_id":row.get::<_,Option<String>>(2)?,
            "localVersion":row.get::<_,i64>(3)?,"status":row.get::<_,String>(4)?,"order_type":row.get::<_,Option<String>>(5)?,"currency":row.get::<_,Option<String>>(6)?,
            "total_amount":row.get::<_,f64>(7)?,"subtotal":row.get::<_,Option<f64>>(8)?,"discount_amount":row.get::<_,Option<f64>>(9)?,
            "tax_amount":row.get::<_,Option<f64>>(10)?,"delivery_fee":row.get::<_,Option<f64>>(11)?,"tip_amount":row.get::<_,Option<f64>>(12)?,
            "itemsRaw":row.get::<_,String>(13)?,"special_instructions":row.get::<_,Option<String>>(14)?,"sync_status":row.get::<_,String>(15)?,"notes":row.get::<_,Option<String>>(16)?,"table_id":row.get::<_,Option<String>>(17)?,"table_session_id":row.get::<_,Option<String>>(18)?,"folio_charged":row.get::<_,Option<bool>>(19)?,"order_context":row.get::<_,Option<String>>(20)?,"payment_status":row.get::<_,Option<String>>(21)?,"remoteVersion":row.get::<_,Option<i64>>(22)?})))
        .map_err(storage_error)?;
    // A 1.4.122 edit the server refused is not "still syncing": waiting will
    // not heal it, a manager must review it (fix 1).
    if legacy_edit_review_pending(conn, order)? {
        return Err(LEGACY_EDIT_REVIEW_CODE.into());
    }
    if original["sync_status"] != "synced"
        || original["id"]
            .as_str()
            .is_none_or(|id| uuid::Uuid::parse_str(id).is_err())
    {
        return Err("EDIT_ORIGINAL_PAYMENT_SYNC_REQUIRED".into());
    }
    let pending:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE table_name='orders' AND record_id=?1 AND status NOT IN ('completed','synced','superseded'))",[order],|row|row.get(0)).map_err(storage_error)?;
    if pending {
        return Err("EDIT_PREVIOUS_SETTLEMENT_SYNC_REQUIRED".into());
    }
    original["headers"] = capture_order_headers(conn, order)?;
    original["items"] = serde_json::from_str(original["itemsRaw"].as_str().unwrap())
        .map_err(|_| "EDIT_ORIGINAL_ITEMS_UNAVAILABLE")?;
    original.as_object_mut().unwrap().remove("itemsRaw");
    let (payments, paid) = local_payment_snapshot(conn, order)?;
    original["payments"] = payments;
    original["paidCents"] = json!(paid);
    Ok(original)
}

/// The till's recorded money of an order: its receipts as the preflight
/// compares them, and the principal it holds as paid.
fn local_payment_snapshot(conn: &Connection, order: &str) -> Result<(Value, i64), String> {
    let mut statement=conn.prepare("SELECT remote_payment_id,method,COALESCE(amount_cents,CAST(ROUND(amount*100) AS INTEGER)),COALESCE(tip_amount_cents,CAST(ROUND(tip_amount*100) AS INTEGER),0),currency,status,COALESCE((SELECT SUM(COALESCE(a.amount_cents,CAST(ROUND(a.amount*100) AS INTEGER))) FROM payment_adjustments a WHERE a.payment_id=p.id AND a.adjustment_type IN ('refund','void')),0) FROM order_payments p WHERE order_id=?1 AND status IN ('completed','refunded') ORDER BY remote_payment_id").map_err(storage_error)?;
    let rows=statement.query_map([order],|row|Ok(json!({"id":row.get::<_,Option<String>>(0)?,"method":row.get::<_,String>(1)?,"amountCents":row.get::<_,i64>(2)?,"tipCents":row.get::<_,i64>(3)?,"currency":row.get::<_,String>(4)?,"status":row.get::<_,String>(5)?,"returnedCents":row.get::<_,i64>(6)?}))).map_err(storage_error)?;
    let payments = Value::Array(rows.collect::<Result<Vec<_>, _>>().map_err(storage_error)?);
    let paid = crate::money::Cents::round_half_even(
        crate::payments::load_principal_paid_for_order(conn, order)?,
    )
    .as_i64();
    Ok((payments, paid))
}

/// "Refresh the order from the server": the server's canonical snapshot
/// (`GET /api/pos/orders/edit-capabilities?order_id=`) replaces the till's
/// mirror of the order, so the cashier can retry the edit. Only while nothing
/// of the order waits to be sent, and only when the till already holds
/// exactly the server's payments and returns: recorded money is never
/// rewritten here (the ledger restore runs before).
pub(crate) fn refresh_order_from_canonical(
    conn: &Connection,
    order: &str,
    remote: &Value,
) -> Result<Vec<&'static str>, EditRefusal> {
    let captured = crate::terminal_helpers::TerminalScopeSnapshot::capture(conn)?;
    let scope = table_session_cache::scope_from_snapshot(&captured)?;
    let canonical = &remote["order"];
    let (supabase, organization, branch): (Option<String>, Option<String>, Option<String>) = conn
        .query_row(
            "SELECT NULLIF(TRIM(COALESCE(supabase_id,'')),''),organization_id,branch_id FROM orders WHERE id=?1",
            [order],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(storage_error)?;
    if organization.as_deref() != Some(scope.organization.as_str())
        || branch.as_deref() != Some(scope.branch.as_str())
        || supabase.is_none()
        || canonical["id"].as_str() != supabase.as_deref()
    {
        return Err("EDIT_SETTLEMENT_SCOPE_MISMATCH".into());
    }
    if text_alias(canonical, &["table_id", "table_session_id"]).is_some()
        || canonical["has_table_service_history"].as_bool() == Some(true)
        || canonical["order_context"] == "repair_settlement"
    {
        return Err("TABLE_EDIT_SCOPED_SETTLEMENT_REQUIRED".into());
    }
    if order_has_local_queue(conn, order)? {
        return Err(EditRefusal::at(
            "EDIT_PREVIOUS_SETTLEMENT_SYNC_REQUIRED",
            Some("sync_status"),
        ));
    }
    items(&canonical["items"]).map_err(|code| EditRefusal::at(&code, Some("items")))?;
    let (payments, paid) = local_payment_snapshot(conn, order)?;
    let own = json!({"payments": payments, "paidCents": paid});
    if let Some(first) = payment_drift(&own, remote, &scope)?.first() {
        return Err(EditRefusal::at(
            "EDIT_CANONICAL_ORIGINAL_CHANGED",
            Some(first.field),
        ));
    }
    if remote["retained_paid_cents"].as_i64() != Some(paid) {
        return Err(EditRefusal::at(
            "EDIT_CANONICAL_ORIGINAL_CHANGED",
            Some("paid_cents"),
        ));
    }
    let changed =
        adopt_canonical_order_scoped(conn, order, canonical, AdoptMode::Full, Some(&captured))?;
    conn.execute(
        "UPDATE orders SET sync_status='synced',last_synced_at=?1 WHERE id=?2 AND organization_id=?3",
        params![chrono::Utc::now().to_rfc3339(), order, scope.organization],
    )
    .map_err(storage_error)?;
    Ok(changed)
}

#[cfg(test)]
pub(crate) fn remember_canonical_preflight(
    conn: &Connection,
    order: &str,
    event: &str,
    before: &Value,
    remote: &Value,
) -> Result<(i64, i64), String> {
    remember_canonical_preflight_detailed(conn, order, event, before, remote)
        .map_err(|refusal| refusal.code)
}

/// [`remember_canonical_preflight`] naming the first differing field.
pub(crate) fn remember_canonical_preflight_detailed(
    conn: &Connection,
    order: &str,
    event: &str,
    before: &Value,
    remote: &Value,
) -> Result<(i64, i64), EditRefusal> {
    let scope = table_session_cache::current_scope(conn)?;
    let now = capture_preflight(conn, order)?;
    if now != *before {
        return Err(EditRefusal::at(
            "EDIT_SETTLEMENT_VERSION_CHANGED",
            snapshot_difference(before, &now),
        ));
    }
    if matches!(
        before["payment_status"].as_str(),
        Some("paid" | "completed")
    ) && before["paidCents"].as_i64().unwrap_or(0) < amount(before, "total_amount")?
    {
        return Err(EditRefusal::at(
            "EDIT_ORIGINAL_PAYMENT_SYNC_REQUIRED",
            Some("paid_cents"),
        ));
    }
    let canonical = &remote["order"];
    let version = canonical["version"]
        .as_i64()
        .filter(|v| *v > 0)
        .ok_or(EditRefusal::at(
            "EDIT_CANONICAL_SNAPSHOT_INVALID",
            Some("canonical_version"),
        ))?;
    if canonical["id"] != before["id"]
        || canonical["organization_id"] != scope.organization
        || canonical["branch_id"] != scope.branch
        || before["organization_id"] != scope.organization
        || before["branch_id"] != scope.branch
    {
        return Err("EDIT_SETTLEMENT_SCOPE_MISMATCH".into());
    }
    if before["remoteVersion"]
        .as_i64()
        .is_some_and(|known| version < known)
    {
        return Err(EditRefusal::at(
            "EDIT_CANONICAL_ORIGINAL_CHANGED",
            Some("canonical_version"),
        ));
    }
    if text_alias(canonical, &["table_id", "table_session_id"]).is_some()
        || canonical["has_table_service_history"].as_bool() == Some(true)
        || canonical["folio_charged"].as_bool() == Some(true)
        || canonical["order_context"] == "repair_settlement"
        || matches!(
            canonical["order_type"].as_str(),
            Some("dine-in" | "dine_in" | "table")
        )
    {
        return Err("TABLE_EDIT_SCOPED_SETTLEMENT_REQUIRED".into());
    }
    let mut drifts = canonical_drift(before, remote)?;
    drifts.extend(payment_drift(before, remote, &scope)?);
    if let Some(first) = drifts.first() {
        return Err(EditRefusal::at(
            "EDIT_CANONICAL_ORIGINAL_CHANGED",
            Some(first.field),
        ));
    }
    let local = before["localVersion"].as_i64().ok_or(EditRefusal::at(
        "EDIT_CANONICAL_SNAPSHOT_INVALID",
        Some("local_version"),
    ))?;
    db::set_setting(conn,"edit_settlement_preflight_v1",&format!("{}:{}:{}:{event}",scope.organization,scope.branch,scope.terminal),
        &json!({"orderId":order,"canonicalVersion":version,"localVersion":local,"original":before,"canonicalOrderId":canonical["id"],"fulfillmentRepricing":remote["fulfillment_repricing"],
            "methodPolicy":edit_method_policy(conn, remote)}).to_string())?;
    Ok((version, local))
}

/// The server's payments and returns against the till's own: a difference is
/// money and is never adopted here. Scope, provider and currency refusals
/// stay errors.
fn payment_drift(
    before: &Value,
    remote: &Value,
    scope: &table_session_cache::Scope,
) -> Result<Vec<Drift>, EditRefusal> {
    let canonical = &remote["order"];
    let invalid = || EditRefusal::at("EDIT_CANONICAL_SNAPSHOT_INVALID", Some("payments"));
    let mut drifts = Vec::new();
    let adjustments = remote["adjustments"].as_array().ok_or_else(invalid)?;
    let server_payments = remote["payments"].as_array().ok_or_else(invalid)?;
    for adjustment in adjustments {
        if adjustment["organization_id"] != scope.organization
            || adjustment["branch_id"] != scope.branch
            || adjustment["order_id"] != canonical["id"]
        {
            return Err("EDIT_SETTLEMENT_SCOPE_MISMATCH".into());
        }
        if !matches!(
            adjustment["adjustment_type"].as_str(),
            Some("refund" | "void")
        ) || !server_payments
            .iter()
            .any(|p| p["id"] == adjustment["payment_id"])
        {
            drifts.push(drift("adjustments", false));
        }
    }
    let mut payments = Vec::new();
    for payment in server_payments {
        if payment["status"] == "voided" {
            continue;
        }
        if !matches!(payment["status"].as_str(), Some("completed" | "refunded")) {
            drifts.push(drift("payments", false));
            continue;
        }
        if canonical["currency"]
            .as_str()
            .is_some_and(|unit| payment["currency"].as_str() != Some(unit))
        {
            return Err(EditRefusal::at(
                "PAYMENT_CURRENCY_MISMATCH",
                Some("payments"),
            ));
        }
        let metadata = &payment["metadata"];
        let origin = text_alias(metadata, &["payment_origin", "paymentOrigin"])
            .unwrap_or_else(|| "manual".into());
        let device =
            text_alias(metadata, &["terminal_device_id", "terminalDeviceId"]).unwrap_or_default();
        let reference = text_alias(payment, &["external_transaction_id"]).unwrap_or_default();
        let protected = [
            "provider",
            "terminal_reference",
            "terminalReference",
            "ecr_terminal_reference",
            "terminalTransactionId",
        ]
        .iter()
        .any(|key| {
            metadata
                .get(key)
                .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
        }) || ["terminal_processed", "terminalProcessed"]
            .iter()
            .any(|key| {
                metadata
                    .get(key)
                    .is_some_and(|v| v.as_bool() == Some(true) || v.as_str() == Some("true"))
            });
        if !crate::manual_order_cancellation::original_is_manual(
            payment["payment_method"].as_str().unwrap_or(""),
            &origin,
            &device,
            &reference,
        ) || protected
        {
            return Err(EditRefusal::at(
                "EDIT_ORIGINAL_PROVIDER_REFUND_REQUIRED",
                Some("payments"),
            ));
        }
        if payment["organization_id"] != scope.organization
            || payment["branch_id"] != scope.branch
            || payment["order_id"] != canonical["id"]
        {
            return Err("EDIT_SETTLEMENT_SCOPE_MISMATCH".into());
        }
        let mut returned = 0;
        for adjustment in adjustments.iter().filter(|a| {
            a["payment_id"] == payment["id"]
                && matches!(a["adjustment_type"].as_str(), Some("refund" | "void"))
        }) {
            returned += adjustment["amount_cents"]
                .as_i64()
                .map(Ok)
                .unwrap_or_else(|| amount(adjustment, "amount"))?;
        }
        payments.push(json!({"id":payment["id"],"method":payment["payment_method"],
            "amountCents":payment["amount_cents"].as_i64().map(Ok).unwrap_or_else(||amount(payment,"amount"))?,
            "tipCents":payment["tip_amount_cents"].as_i64().map(Ok).unwrap_or_else(||amount(payment,"tip_amount"))?,
            "currency":payment["currency"],"status":payment["status"],"returnedCents":returned}));
    }
    payments.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    if Value::Array(payments) != before["payments"] {
        drifts.push(drift("payments", false));
    }
    Ok(drifts)
}

/// What the preview does after a canonical difference.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DriftResolution {
    /// Only non-money fields differed; the server's are now the till's.
    /// Capture and quote again.
    Adopted(Vec<&'static str>),
    /// The order itself differed and was refreshed from the server: the
    /// cart was built on the old order, so the cashier reopens it.
    Refreshed(Vec<&'static str>),
    /// Something of the order still waits to be sent: the difference may be
    /// this till's own unsent change. Wait for the sync.
    Queued,
    /// Recorded money differs (payments, returns), or nothing explains the
    /// refusal: never rewritten here.
    Kept,
}

/// Anything of the order not yet on the server: its own rows, its payments,
/// returns and edit children, or an unresolved confirmed edit.
pub(crate) fn order_has_local_queue(conn: &Connection, order: &str) -> Result<bool, String> {
    let queued: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM parity_sync_queue q WHERE q.status NOT IN ('completed','synced','superseded') AND (
                (q.table_name='orders' AND q.record_id=?1)
                OR (q.table_name='payments' AND q.record_id IN (SELECT id FROM order_payments WHERE order_id=?1))
                OR (q.table_name='payment_adjustments' AND q.record_id IN (SELECT id FROM payment_adjustments WHERE order_id=?1))
                OR (json_valid(q.data) AND COALESCE(json_extract(q.data,'$.parentEditOrderId'),'')=?1)))",
            [order],
            |row| row.get(0),
        )
        .map_err(storage_error)?;
    Ok(queued
        || crate::sync::has_outstanding_local_order_queue(conn, order)
        || pending_financial_edits(conn, "")?
            .iter()
            .any(|id| id == order))
}

/// After a canonical difference in a paid-edit preview: adopt the server's
/// non-money fields, refresh the order, or keep the refusal.
pub(crate) fn reconcile_canonical_drift(
    conn: &Connection,
    order: &str,
    before: &Value,
    remote: &Value,
) -> Result<DriftResolution, EditRefusal> {
    let captured = crate::terminal_helpers::TerminalScopeSnapshot::capture(conn)?;
    let scope = table_session_cache::scope_from_snapshot(&captured)?;
    let mut drifts = canonical_drift(before, remote)?;
    drifts.extend(payment_drift(before, remote, &scope)?);
    if drifts.is_empty() {
        return Ok(DriftResolution::Kept);
    }
    if order_has_local_queue(conn, order)? {
        return Ok(DriftResolution::Queued);
    }
    if drifts
        .iter()
        .any(|known| matches!(known.field, "payments" | "adjustments" | "paid_cents"))
    {
        return Ok(DriftResolution::Kept);
    }
    let canonical = &remote["order"];
    if drifts.iter().all(|known| known.adoptable) {
        return Ok(DriftResolution::Adopted(adopt_canonical_order_scoped(
            conn,
            order,
            canonical,
            AdoptMode::NonMoney,
            Some(&captured),
        )?));
    }
    Ok(DriftResolution::Refreshed(adopt_canonical_order_scoped(
        conn,
        order,
        canonical,
        AdoptMode::Full,
        Some(&captured),
    )?))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum AdoptMode {
    /// Headers (not the fulfillment) and notes only.
    Headers,
    /// Headers (not the fulfillment), notes, line identities and display.
    NonMoney,
    /// The whole order row: also lines, money, status and fulfillment. Its
    /// payment status is then derived again from the till's own ledger.
    Full,
}

/// SQLite value of one canonical column.
pub(crate) fn bind_canonical_value(value: &Value) -> rusqlite::types::Value {
    match value {
        Value::Null => rusqlite::types::Value::Null,
        Value::Bool(flag) => rusqlite::types::Value::Integer(i64::from(*flag)),
        Value::Number(number) => number
            .as_i64()
            .map(rusqlite::types::Value::Integer)
            .or_else(|| number.as_f64().map(rusqlite::types::Value::Real))
            .unwrap_or(rusqlite::types::Value::Null),
        Value::String(text) => rusqlite::types::Value::Text(text.clone()),
        other => rusqlite::types::Value::Text(other.to_string()),
    }
}

/// The compared shape of each raw line, in raw order.
fn raw_line_signatures(rows: &[Value]) -> Result<Vec<Value>, String> {
    rows.iter()
        .map(|row| {
            line_signatures(&json!([row.clone()]))?
                .pop()
                .ok_or_else(|| "EDIT_CANONICAL_SNAPSHOT_INVALID".to_string())
        })
        .collect()
}

/// The server's lines, each keeping the till's former id of the same sale
/// as `client_line_id` (a cart built on the old mirror still names it).
/// `None` when the lines are not the same sale.
pub(crate) fn lines_with_client_ids(
    local_rows: &[Value],
    canonical_rows: &[Value],
) -> Option<Vec<Value>> {
    if canonical_rows
        .iter()
        .any(|row| canonical_line_id(row).is_none())
    {
        return None;
    }
    let local = raw_line_signatures(local_rows).ok()?;
    let canonical = raw_line_signatures(canonical_rows).ok()?;
    let pairs = match_lines(&local, &canonical)?;
    let mut adopted = canonical_rows.to_vec();
    for (local_index, canonical_index) in pairs {
        let row = &local_rows[local_index];
        let former = if canonical_line_id(row).is_none() {
            text_alias(row, &["id"])
        } else {
            text_alias(row, &["client_line_id"])
        };
        if let Some(former) = former {
            adopted[canonical_index]["client_line_id"] = json!(former);
        }
    }
    Some(adopted)
}

/// Write the server's canonical order onto the till's mirror. Only columns
/// the snapshot carries are written; a missing key is never a NULL.
#[cfg(test)]
pub(crate) fn adopt_canonical_order(
    conn: &Connection,
    order: &str,
    canonical: &Value,
    mode: AdoptMode,
) -> Result<Vec<&'static str>, String> {
    adopt_canonical_order_scoped(conn, order, canonical, mode, None)
}

/// Caller-owned transactions pass the scope captured before their admission.
/// The mirror-only fallback deliberately never consults the credential store.
pub(crate) fn adopt_canonical_order_scoped(
    conn: &Connection,
    order: &str,
    canonical: &Value,
    mode: AdoptMode,
    captured: Option<&crate::terminal_helpers::TerminalScopeSnapshot>,
) -> Result<Vec<&'static str>, String> {
    let fallback;
    let captured = match captured {
        Some(captured) => captured,
        None => {
            fallback = if conn.is_autocommit() {
                crate::terminal_helpers::TerminalScopeSnapshot::capture(conn)?
            } else {
                crate::terminal_helpers::TerminalScopeSnapshot::from_mirrors(conn)
            };
            &fallback
        }
    };
    let scope = table_session_cache::scope_from_snapshot(captured)?;
    if conn.is_autocommit()
        && !canonical_adoption_needs_write(conn, &scope, order, canonical, mode)?
    {
        return Ok(Vec::new());
    }
    // Keep a durable preimage and one automatic adoption per canonical
    // revision/mode. The savepoint makes both the guard and the complete
    // projection atomic, including when a later column cannot be written.
    crate::db::with_immediate_admission(conn, || {
        captured.revalidate(conn)?;
        conn.execute_batch("SAVEPOINT edit_canonical_adoption")
            .map_err(storage_error)?;
        let result = (|| {
            let local = capture_order_headers(conn, order)?;
            let original: String = conn.query_row(
            "SELECT json_object('id',supabase_id,'organization_id',organization_id,'branch_id',branch_id,
                'items',items,'notes',notes,'special_instructions',special_instructions,'total_amount',total_amount,
                'subtotal',subtotal,'discount_amount',discount_amount,'delivery_fee',delivery_fee,'tip_amount',tip_amount,
                'tax_amount',tax_amount,'tax_breakdown',tax_breakdown,'status',status,'payment_status',payment_status,
                'version',version,'remote_version',remote_version,'updated_at',updated_at,'sync_status',sync_status)
             FROM orders WHERE id=?1", [order], |row| row.get(0)).map_err(storage_error)?;
            let original: Value = serde_json::from_str(&original)
                .map_err(|_| "EDIT_CANONICAL_SNAPSHOT_INVALID".to_string())?;
            if original["id"] != canonical["id"]
                || original["organization_id"] != scope.organization
                || original["branch_id"] != scope.branch
            {
                return Err("EDIT_SETTLEMENT_SCOPE_MISMATCH".into());
            }
            let version = canonical["version"]
                .as_i64()
                .filter(|version| *version > 0)
                .ok_or("EDIT_CANONICAL_SNAPSHOT_INVALID")?;
            if original["remote_version"]
                .as_i64()
                .is_some_and(|known| version < known)
            {
                return Err("EDIT_CANONICAL_ORIGINAL_CHANGED".into());
            }
            let key = format!(
                "{}:{}:{}:{order}:{version}:{mode:?}",
                scope.organization, scope.branch, scope.terminal
            );
            // A repeated canonical snapshot is idempotent. A later, different
            // local state at this same revision needs explicit server refresh.
            let repeated = db::get_setting(conn, "edit_canonical_adoption_v1", &key);
            let changed = adopt_canonical_order_inner(conn, &scope, order, canonical, mode)?;
            if repeated.is_some() && !changed.is_empty() {
                return Err("EDIT_CANONICAL_ORIGINAL_CHANGED".into());
            }
            if !changed.is_empty() {
                db::set_setting(
                    conn,
                    "edit_canonical_adoption_v1",
                    &key,
                    &json!({"original":original,"headers":local,
                "canonical":canonical,"at":chrono::Utc::now().to_rfc3339()})
                    .to_string(),
                )?;
            }
            Ok(changed)
        })();
        match result {
            Ok(changed) => {
                conn.execute_batch("RELEASE edit_canonical_adoption")
                    .map_err(storage_error)?;
                if !changed.is_empty() {
                    tracing::info!(target: "checkout::order_edit", event_code = "checkout_edit_adopted",
                    adopted_fields = changed.len(), adopt_mode = ?mode,
                    "Order adopted from the server's canonical snapshot");
                }
                Ok(changed)
            }
            Err(error) => {
                let _ = conn.execute_batch(
                    "ROLLBACK TO edit_canonical_adoption; RELEASE edit_canonical_adoption",
                );
                Err(error)
            }
        }
    })
}

/// A read-only eligibility probe. All scope/version/column decisions run again
/// in the admitted body; no probe snapshot is upgraded.
fn canonical_adoption_needs_write(
    conn: &Connection,
    scope: &table_session_cache::Scope,
    order: &str,
    canonical: &Value,
    mode: AdoptMode,
) -> Result<bool, String> {
    let (remote, org, branch, known): (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
    ) = conn
        .query_row(
            "SELECT supabase_id,organization_id,branch_id,remote_version FROM orders WHERE id=?1",
            [order],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(|e| e.to_string())?;
    if remote.as_deref() != canonical["id"].as_str()
        || org.as_deref() != Some(&scope.organization)
        || branch.as_deref() != Some(&scope.branch)
    {
        return Err("EDIT_SETTLEMENT_SCOPE_MISMATCH".into());
    }
    let version = canonical["version"]
        .as_i64()
        .filter(|version| *version > 0)
        .ok_or("EDIT_CANONICAL_SNAPSHOT_INVALID")?;
    if known.is_some_and(|known| version < known) {
        return Err("EDIT_CANONICAL_ORIGINAL_CHANGED".into());
    }
    if mode == AdoptMode::Full {
        return Ok(true);
    }
    let headers = capture_order_headers(conn, order)?;
    for (_, column) in EDIT_HEADER_FIELDS {
        if *column == "order_type" {
            continue;
        }
        if canonical
            .get(*column)
            .is_some_and(|value| !same_canonical_header(&headers[*column], value))
        {
            return Ok(true);
        }
    }
    let (notes, kitchen, raw): (Option<String>, Option<String>, String) = conn
        .query_row(
            "SELECT notes,special_instructions,COALESCE(items,'[]') FROM orders WHERE id=?1",
            [order],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|e| e.to_string())?;
    for (column, local) in [("notes", notes), ("special_instructions", kitchen)] {
        if let Some(value) = canonical.get(column) {
            let normalized = |value: Option<&str>| {
                value
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            };
            if normalized(local.as_deref()) != normalized(value.as_str()) {
                return Ok(true);
            }
        }
    }
    if mode != AdoptMode::Headers {
        if let Some(rows) = canonical["items"]
            .as_array()
            .filter(|rows| !rows.is_empty() && items(&canonical["items"]).is_ok())
        {
            let local: Vec<Value> = serde_json::from_str(&raw).unwrap_or_default();
            if let Some(next) = lines_with_client_ids(&local, rows) {
                if serde_json::from_str::<Value>(&raw).ok().as_ref() != Some(&Value::Array(next)) {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn adopt_canonical_order_inner(
    conn: &Connection,
    scope: &table_session_cache::Scope,
    order: &str,
    canonical: &Value,
    mode: AdoptMode,
) -> Result<Vec<&'static str>, String> {
    if canonical["organization_id"] != scope.organization || canonical["branch_id"] != scope.branch
    {
        return Err("EDIT_SETTLEMENT_SCOPE_MISMATCH".into());
    }
    let mut changed: Vec<&'static str> = Vec::new();
    let local_headers = capture_order_headers(conn, order)?;
    for (_, column) in EDIT_HEADER_FIELDS {
        if *column == "order_type" && mode != AdoptMode::Full {
            continue;
        }
        let Some(value) = canonical.get(*column) else {
            continue;
        };
        if same_canonical_header(&local_headers[*column], value) {
            continue;
        }
        conn.execute(
            &format!("UPDATE orders SET {column}=?1 WHERE id=?2 AND organization_id=?3"),
            params![bind_canonical_value(value), order, scope.organization],
        )
        .map_err(storage_error)?;
        if let Some(field) = refusal_field(column) {
            changed.push(field);
        }
    }
    let (notes, kitchen, raw_items): (Option<String>, Option<String>, String) = conn
        .query_row(
            "SELECT notes,special_instructions,COALESCE(items,'[]') FROM orders WHERE id=?1",
            [order],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(storage_error)?;
    for (column, local) in [("notes", notes), ("special_instructions", kitchen)] {
        let Some(value) = canonical.get(column) else {
            continue;
        };
        let wanted = value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        if local
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            == wanted
        {
            continue;
        }
        conn.execute(
            &format!("UPDATE orders SET {column}=?1 WHERE id=?2 AND organization_id=?3"),
            params![value.as_str(), order, scope.organization],
        )
        .map_err(storage_error)?;
        changed.push(refusal_field(column).unwrap_or("notes"));
    }
    if let Some(canonical_rows) = canonical["items"].as_array().filter(|rows| {
        mode != AdoptMode::Headers && !rows.is_empty() && items(&canonical["items"]).is_ok()
    }) {
        let local_rows: Vec<Value> = serde_json::from_str(&raw_items).unwrap_or_default();
        let (next, field) = match lines_with_client_ids(&local_rows, canonical_rows) {
            Some(adopted) => (Some(Value::Array(adopted)), "items.identity"),
            None if mode == AdoptMode::Full => {
                (Some(Value::Array(canonical_rows.clone())), "items")
            }
            None => (None, "items"),
        };
        if let Some(next) = next
            .filter(|next| serde_json::from_str::<Value>(&raw_items).ok().as_ref() != Some(next))
        {
            conn.execute(
                "UPDATE orders SET items=?1 WHERE id=?2 AND organization_id=?3",
                params![next.to_string(), order, scope.organization],
            )
            .map_err(storage_error)?;
            changed.push(field);
        }
    }
    if mode == AdoptMode::Full {
        for column in [
            "total_amount",
            "subtotal",
            "discount_amount",
            "delivery_fee",
            "tip_amount",
        ] {
            let Some(value) = canonical[column].as_f64().filter(|value| value.is_finite()) else {
                continue;
            };
            let local: Option<f64> = conn
                .query_row(
                    &format!("SELECT {column} FROM orders WHERE id=?1"),
                    [order],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if local.is_some_and(|local| {
                crate::money::Cents::round_half_even(local)
                    == crate::money::Cents::round_half_even(value)
            }) {
                continue;
            }
            conn.execute(
                &format!(
                    "UPDATE orders SET {column}=?1,{column}_cents=?2 WHERE id=?3 AND organization_id=?4"
                ),
                params![
                    value,
                    crate::money::Cents::round_half_even(value).as_i64(),
                    order,
                    scope.organization
                ],
            )
            .map_err(storage_error)?;
            changed.push(refusal_field(column).unwrap_or("total_amount"));
        }
        if let Some(status) = canonical["status"]
            .as_str()
            .filter(|status| !status.trim().is_empty())
        {
            let updated = conn
                .execute(
                    "UPDATE orders SET status=?1 WHERE id=?2 AND organization_id=?3 AND status<>?1",
                    params![status, order, scope.organization],
                )
                .map_err(storage_error)?;
            if updated > 0 {
                changed.push("status");
            }
        }
        if let Some(version) = canonical["version"].as_i64().filter(|version| *version > 0) {
            conn.execute(
                "UPDATE orders SET remote_version=?1 WHERE id=?2 AND organization_id=?3
                 AND (remote_version IS NULL OR remote_version<?1)",
                params![version, order, scope.organization],
            )
            .map_err(storage_error)?;
        }
    }
    if !changed.is_empty() {
        conn.execute(
            "UPDATE orders SET sync_status='synced',last_synced_at=?1 WHERE id=?2 AND organization_id=?3",
            params![chrono::Utc::now().to_rfc3339(), order, scope.organization],
        )
        .map_err(storage_error)?;
        crate::fiscal::greece_vat::adopt_server_order_vat(conn, order, canonical);
        if mode == AdoptMode::Full {
            crate::sync::recompute_local_order_payment_snapshot(
                conn,
                order,
                &chrono::Utc::now().to_rfc3339(),
            )?;
        }
    }
    Ok(changed)
}

/// The order PATCH accepts at most this many lines (`UpdateOrderStatusSchema`
/// items .max(50)), while the read-only quote accepts 500.
pub(crate) const EDIT_PATCH_MAX_LINES: i64 = 50;

pub(crate) fn feature_flag(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => match number.as_i64() {
            Some(1) => Some(true),
            Some(0) => Some(false),
            _ => None,
        },
        Value::String(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Some(true),
            "false" | "0" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// The terminal's synced feature flags, normalized like the server gate
/// (`requirePosTerminalFeature`): an explicit cash/card flag wins, otherwise
/// the legacy `payment_processing` flag, otherwise allowed; an explicit
/// `payment_processing: false` disables every tender.
fn local_method_policy(conn: &Connection) -> (bool, bool) {
    let raw = db::get_setting(conn, "terminal", "enabled_features")
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let read = |snake: &str, camel: &str| {
        raw.get(snake)
            .and_then(feature_flag)
            .or_else(|| raw.get(camel).and_then(feature_flag))
    };
    let processing = read("payment_processing", "paymentProcessing");
    let cash = read("cash_payments", "cashPayments")
        .or(processing)
        .unwrap_or(true);
    let card = read("card_payments", "cardPayments")
        .or(processing)
        .unwrap_or(true);
    let disabled = processing == Some(false);
    (cash && !disabled, card && !disabled)
}

/// Which manual tenders this terminal may record for an edit difference and
/// the PATCH line limit (fix 5, 06/10/2026). The server's own gate answer in
/// the capability (`method_policy`, `max_lines`) wins; an older server
/// without it falls back to the synced terminal flags and the known limit.
pub(crate) fn edit_method_policy(conn: &Connection, capability: &Value) -> Value {
    let server = capability.get("method_policy").filter(|policy| {
        ["cash", "card", "cash_payments", "card_payments"]
            .iter()
            .any(|key| policy.get(*key).and_then(Value::as_bool).is_some())
    });
    let (cash, card, source) = match server {
        Some(policy) => {
            let flag = |primary: &str, alias: &str| {
                policy
                    .get(primary)
                    .and_then(Value::as_bool)
                    .or_else(|| policy.get(alias).and_then(Value::as_bool))
                    .unwrap_or(false)
            };
            let processing = policy
                .get("payment_processing")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            (
                processing && flag("cash", "cash_payments"),
                processing && flag("card", "card_payments"),
                "server",
            )
        }
        None => {
            let (cash, card) = local_method_policy(conn);
            (cash, card, "terminal_settings")
        }
    };
    let max_lines = capability
        .get("max_lines")
        .and_then(Value::as_i64)
        .filter(|limit| *limit > 0)
        .unwrap_or(EDIT_PATCH_MAX_LINES);
    let allowed: Vec<&str> = [("cash", cash), ("card", card)]
        .into_iter()
        .filter(|(_, allowed)| *allowed)
        .map(|(method, _)| method)
        .collect();
    json!({"cash":cash,"card":card,"allowedMethods":allowed,"maxLines":max_lines,"source":source})
}

/// The confirmed tenders and line count must fit the policy the picker was
/// gated on; the server enforces the same policy with 403 / 400 only after
/// money changed hands.
pub(crate) fn require_edit_policy(
    conn: &Connection,
    order: &str,
    event: &str,
    methods: &[String],
    lines: usize,
) -> Result<(), String> {
    let scope = table_session_cache::current_scope(conn)?;
    let policy = db::get_setting(
        conn,
        "edit_settlement_preflight_v1",
        &format!(
            "{}:{}:{}:{event}",
            scope.organization, scope.branch, scope.terminal
        ),
    )
    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
    .filter(|proof| proof["orderId"] == order)
    .map(|proof| proof["methodPolicy"].clone())
    .filter(Value::is_object)
    .unwrap_or_else(|| edit_method_policy(conn, &Value::Null));
    if lines as i64 > policy["maxLines"].as_i64().unwrap_or(EDIT_PATCH_MAX_LINES) {
        return Err("EDIT_TOO_MANY_LINES".into());
    }
    if methods
        .iter()
        .any(|method| policy.get(method.as_str()).and_then(Value::as_bool) != Some(true))
    {
        return Err("EDIT_SETTLEMENT_METHOD_UNAVAILABLE".into());
    }
    Ok(())
}

pub(crate) fn require_canonical_preflight(
    conn: &Connection,
    order: &str,
    event: &str,
    version: i64,
    local: i64,
) -> Result<(), String> {
    require_canonical_preflight_detailed(conn, order, event, version, local)
        .map_err(|refusal| refusal.code)
}

/// [`require_canonical_preflight`] naming what changed since the preview.
pub(crate) fn require_canonical_preflight_detailed(
    conn: &Connection,
    order: &str,
    event: &str,
    version: i64,
    local: i64,
) -> Result<(), EditRefusal> {
    checked_canonical_local_version(conn, order, event, version, local, false).map(|_| ())
}

/// Inside the commit transaction, the mirror may catch up to the revision this
/// exact preview already verified (ORD-00008, 05/12/2026): the pull writes the
/// local and the remote revision of an order whose captured fields are all
/// unchanged. Both revisions are adopted only forwards and never past the
/// verified canonical revision; any other difference stays refused. The frozen
/// request (and its wire `expected_version`) and the proof preimage are kept.
fn checked_canonical_local_version(
    conn: &Connection,
    order: &str,
    event: &str,
    version: i64,
    local: i64,
    adopt_caught_up_version: bool,
) -> Result<i64, EditRefusal> {
    let scope = table_session_cache::current_scope(conn)?;
    let key = format!(
        "{}:{}:{}:{event}",
        scope.organization, scope.branch, scope.terminal
    );
    let raw = db::get_setting(conn, "edit_settlement_preflight_v1", &key)
        .ok_or("EDIT_CANONICAL_PREFLIGHT_REQUIRED")?;
    let mut proof: Value =
        serde_json::from_str(&raw).map_err(|_| "EDIT_CANONICAL_PREFLIGHT_REQUIRED")?;
    let changed = |field| {
        Err(EditRefusal::at(
            "EDIT_CANONICAL_ORIGINAL_CHANGED",
            Some(field),
        ))
    };
    if proof["orderId"] != order || proof["canonicalVersion"] != version {
        return changed("canonical_version");
    }
    let mut now = capture_preflight(conn, order)?;
    let original = &proof["original"];
    // Revisions are named last, so they never hide a substantive change.
    if let Some(field) = snapshot_difference(original, &now)
        .filter(|field| !matches!(*field, "local_version" | "canonical_version"))
    {
        return changed(field);
    }
    if proof["localVersion"] != local || original["localVersion"] != local {
        return changed("local_version");
    }
    if *original == now {
        return Ok(local);
    }
    let fresh_local = now["localVersion"].as_i64().ok_or(EditRefusal::at(
        "EDIT_CANONICAL_SNAPSHOT_INVALID",
        Some("local_version"),
    ))?;
    let known_remote = original["remoteVersion"].as_i64();
    let fresh_remote = now["remoteVersion"].as_i64();
    now["localVersion"] = json!(local);
    now["remoteVersion"] = original["remoteVersion"].clone();
    if *original != now {
        return changed("items");
    }
    if fresh_remote != known_remote {
        // A remote revision is never forgotten (Some → None) and never goes back.
        let forwards = match (known_remote, fresh_remote) {
            (None, Some(fresh)) => fresh <= version,
            (Some(known), Some(fresh)) => known < fresh && fresh <= version,
            _ => false,
        };
        if !adopt_caught_up_version || !forwards {
            return changed("canonical_version");
        }
        proof["adoptedRemoteVersion"] = json!(fresh_remote);
        proof["replacedRemoteVersion"] = json!(known_remote);
    }
    if fresh_local != local {
        if !adopt_caught_up_version || fresh_local < local || fresh_local > version {
            return changed("local_version");
        }
        proof["adoptedLocalVersion"] = json!(fresh_local);
        proof["replacedLocalVersion"] = json!(local);
    }
    db::set_setting(
        conn,
        "edit_settlement_preflight_v1",
        &key,
        &proof.to_string(),
    )?;
    Ok(fresh_local)
}

pub(crate) fn require_fulfillment_capability(
    conn: &Connection,
    order: &str,
    event: &str,
    target: Option<&str>,
) -> Result<(), String> {
    let Some(target) = target else {
        return Ok(());
    };
    let scope = table_session_cache::current_scope(conn)?;
    let raw = db::get_setting(
        conn,
        "edit_settlement_preflight_v1",
        &format!(
            "{}:{}:{}:{event}",
            scope.organization, scope.branch, scope.terminal
        ),
    )
    .ok_or("EDIT_CANONICAL_PREFLIGHT_REQUIRED")?;
    let proof: Value =
        serde_json::from_str(&raw).map_err(|_| "EDIT_CANONICAL_PREFLIGHT_REQUIRED")?;
    if proof["orderId"] != order {
        return Err("EDIT_SETTLEMENT_SCOPE_MISMATCH".into());
    }
    if proof["original"]["order_type"].as_str() != Some(target)
        && proof["fulfillmentRepricing"] != true
    {
        return Err("POS_ORDER_SETTLEMENT_UNAVAILABLE".into());
    }
    Ok(())
}

pub(crate) fn schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS edit_settlement_attempts_v1 (
        organization_id TEXT NOT NULL, branch_id TEXT NOT NULL, terminal_id TEXT NOT NULL,
        client_event_id TEXT NOT NULL, order_id TEXT NOT NULL, request_json TEXT NOT NULL,
        state TEXT NOT NULL, response_json TEXT, created_at TEXT NOT NULL,
        PRIMARY KEY(organization_id,branch_id,terminal_id,client_event_id));",
    )
    .map_err(storage_error)
}

pub(crate) fn require_original_financial_attempt(
    conn: &Connection,
    order: &str,
    key: Option<&str>,
) -> Result<(), String> {
    require_original_financial_attempt_superseding(conn, order, key, &[])
}

/// The same fence, except that a NEW edit may name earlier attempts it
/// replaces. Only an attempt proven never applied can be replaced (fix 4,
/// 06/10/2026): its declared money was not recorded anywhere, so the new
/// event records it once instead. Anything else still holds the order.
pub(crate) fn require_original_financial_attempt_superseding(
    conn: &Connection,
    order: &str,
    key: Option<&str>,
    supersedes: &[String],
) -> Result<(), String> {
    if crate::table_manual_cancellation::pending(conn, "")?
        .iter()
        .any(|id| id == order)
    {
        return Err("TABLE_CANCELLATION_PENDING".into());
    }
    let exists:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='edit_settlement_attempts_v1')",[],|row|row.get(0)).map_err(storage_error)?;
    if !exists {
        return Ok(());
    }
    // A refused attempt that confirmed no money (`none`) cannot hide a tender;
    // it never holds the order. A prepared one may still be in its commit.
    let mut statement=conn.prepare("SELECT client_event_id FROM edit_settlement_attempts_v1 WHERE order_id=?1
        AND (state='prepared' OR (state='refused' AND (NOT json_valid(request_json) OR COALESCE(json_extract(request_json,'$.action.type'),'')<>'none')))").map_err(storage_error)?;
    let rows = statement
        .query_map([order], |row| row.get::<_, String>(0))
        .map_err(storage_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(storage_error)?;
    drop(statement);
    for event in rows {
        if key.is_some_and(|key| key.starts_with(&format!("edit:{event}:"))) {
            continue;
        }
        if supersedes.iter().any(|replaced| replaced == &event)
            && proven_not_applied(conn, order, &event)?
        {
            continue;
        }
        return Err("ORDER_EDIT_SETTLEMENT_PENDING".into());
    }
    Ok(())
}

/// An attempt that can be replaced or reconciled: its journal never reached
/// `applied` and nothing carries its identity. The applied state commits in
/// the same SQLite transaction as every financial write and outbox row, so a
/// `prepared` journal read under the connection lock is a crashed attempt.
pub(crate) fn proven_not_applied(
    conn: &Connection,
    order: &str,
    event: &str,
) -> Result<bool, String> {
    let Some(journal) = inspect(conn, event, order)? else {
        return Ok(false);
    };
    if journal["request"]["support"].is_object()
        || !matches!(journal["state"].as_str(), Some("prepared" | "refused"))
    {
        return Ok(false);
    }
    has_no_application_records(conn, event)
}

pub(crate) fn has_no_application_records(conn: &Connection, event: &str) -> Result<bool, String> {
    let key = format!("edit:{event}:%");
    let carried:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM order_payments WHERE idempotency_key LIKE ?1)
        OR EXISTS(SELECT 1 FROM payment_adjustments WHERE idempotency_key LIKE ?1)
        OR EXISTS(SELECT 1 FROM parity_sync_queue WHERE json_valid(data) AND (COALESCE(json_extract(data,'$.client_event_id'),'')=?2
            OR COALESCE(json_extract(data,'$.parentEditEventId'),'')=?2))",params![key,event],|row|row.get(0)).map_err(storage_error)?;
    Ok(!carried)
}

fn supersede_unapplied(
    conn: &Connection,
    scope: &table_session_cache::Scope,
    order: &str,
    supersedes: &[String],
    event: &str,
) -> Result<(), String> {
    for replaced in supersedes
        .iter()
        .filter(|replaced| replaced.as_str() != event)
    {
        if !proven_not_applied(conn, order, replaced)? {
            return Err("ORDER_EDIT_SETTLEMENT_PENDING".into());
        }
        conn.execute("UPDATE edit_settlement_attempts_v1 SET state='superseded',
            response_json=json_set(CASE WHEN json_valid(response_json) THEN response_json ELSE '{}' END,'$.supersededBy',?1,'$.supersededAt',?2)
            WHERE organization_id=?3 AND branch_id=?4 AND terminal_id=?5 AND client_event_id=?6 AND order_id=?7 AND state IN ('prepared','refused')",
            params![event,chrono::Utc::now().to_rfc3339(),scope.organization,scope.branch,scope.terminal,replaced,order]).map_err(storage_error)?;
    }
    Ok(())
}

/// A renewal replaces the whole held chain, including attempts left open by
/// older versions. A retry may already have committed its own replacements.
pub(crate) fn replacement_events(
    conn: &Connection,
    order: &str,
    named: &[String],
    event: &str,
) -> Result<Vec<String>, String> {
    if named.is_empty() {
        return Ok(Vec::new());
    }
    let mut events = named.to_vec();
    events.extend(pending_financial_events(conn, order)?);
    events.sort();
    events.dedup();
    events.retain(|replaced| replaced != event);
    let mut replacements = Vec::new();
    for replaced in events {
        if inspect(conn, &replaced, order)?.is_some_and(|journal| {
            journal["state"] == "superseded" && journal["response"]["supersededBy"] == event
        }) {
            continue;
        }
        if !proven_not_applied(conn, order, &replaced)? {
            return Err("ORDER_EDIT_SETTLEMENT_PENDING".into());
        }
        replacements.push(replaced);
    }
    Ok(replacements)
}

/// Close only wholly proven legacy chains. The newest attempt retains the
/// hold, and every original request remains untouched. Safe to repeat.
pub(crate) fn collapse_proven_chains_on_startup(conn: &Connection) -> Result<usize, String> {
    let orders = pending_financial_edits(conn, "")?;
    if orders.is_empty() {
        return Ok(0);
    }
    let scope = table_session_cache::current_scope(conn)?;
    db::with_full_sync(conn, |conn| {
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
                .map_err(storage_error)?;
        let mut changed = 0;
        for order in orders {
            let events = pending_financial_events(&tx, &order)?;
            if events.len() < 2 {
                continue;
            }
            let mut proven = true;
            for event in &events {
                if !matches!(proven_not_applied(&tx, &order, event), Ok(true)) {
                    proven = false;
                    break;
                }
            }
            if !proven {
                continue;
            }
            let newest = events.last().unwrap();
            let older = &events[..events.len() - 1];
            supersede_unapplied(&tx, &scope, &order, older, newest)?;
            for event in older {
                tx.execute("UPDATE edit_settlement_attempts_v1 SET response_json=json_set(response_json,'$.reason','chain_collapsed_on_startup')
                    WHERE organization_id=?1 AND branch_id=?2 AND terminal_id=?3 AND client_event_id=?4 AND order_id=?5 AND state='superseded'",
                    params![scope.organization,scope.branch,scope.terminal,event,order]).map_err(storage_error)?;
            }
            changed += older.len();
        }
        tx.commit().map_err(storage_error)?;
        if changed > 0 {
            tracing::info!(target: "checkout::order_edit", event_code = "checkout_edit_chain_collapsed", "Held edit chain collapsed");
        }
        Ok(changed)
    })
}

/// Requested replacements of earlier attempts, from the confirmed request.
pub(crate) fn superseded_events(request: &Value) -> Vec<String> {
    let mut events: Vec<String> = Vec::new();
    for key in ["supersedes_client_event_id", "supersedesClientEventId"] {
        match request.get(key) {
            Some(Value::String(event)) if !event.trim().is_empty() => {
                events.push(event.trim().to_string())
            }
            Some(Value::Array(rows)) => events.extend(
                rows.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|event| !event.is_empty())
                    .map(str::to_string),
            ),
            _ => {}
        }
    }
    events.sort();
    events.dedup();
    events
}

/// A manager closes an attempt that can never apply without recording money
/// (fix 5, 06/10/2026). Nothing is charged, returned or rewritten: the
/// original evidence stays in the journal and an audit row names who decided.
/// The drawer count then shows any physical difference.
pub(crate) fn reconcile_unapplied(
    conn: &Connection,
    order: &str,
    event: &str,
    approval: &Value,
    reason: &str,
) -> Result<Value, String> {
    schema(conn)?;
    let scope = table_session_cache::current_scope(conn)?;
    let reason = reason.trim();
    if reason.is_empty() || reason.len() > 500 {
        return Err("EDIT_RECONCILIATION_REASON_REQUIRED".into());
    }
    let journal = inspect(conn, event, order)?.ok_or("RECOVERY_ORIGINAL_REQUEST_REQUIRED")?;
    if journal["state"] == "reconciled" {
        return Ok(
            json!({"success":true,"state":"reconciled","clientEventId":event,"orderId":order,"replayed":true}),
        );
    }
    if !proven_not_applied(conn, order, event)? {
        return Err("EDIT_RECONCILIATION_NOT_PROVEN".into());
    }
    let now = chrono::Utc::now().to_rfc3339();
    let audit = json!({"decision":"closed_without_money","reason":reason,"approval":approval,"at":now,
        "previousState":journal["state"],"charged":false});
    db::with_full_sync(conn, |conn| {
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(storage_error)?;
        let result = (|| -> Result<(), String> {
            begin_reconciliations(conn)?;
            mark_reconciled(
                conn,
                &scope.organization,
                &scope.branch,
                &scope.terminal,
                order,
                event,
                &audit,
            )?;
            conn.execute(
                "INSERT INTO edit_settlement_reconciliations_v1 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    scope.organization,
                    scope.branch,
                    scope.terminal,
                    event,
                    order,
                    journal["request"].to_string(),
                    journal["response"].to_string(),
                    audit.to_string(),
                    now
                ],
            )
            .map_err(storage_error)?;
            Ok(())
        })();
        match result {
            Ok(()) => conn.execute_batch("COMMIT").map_err(storage_error),
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    })?;
    Ok(
        json!({"success":true,"state":"reconciled","clientEventId":event,"orderId":order,"audit":audit}),
    )
}

pub(crate) fn begin_reconciliations(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS edit_settlement_reconciliations_v1 (
                organization_id TEXT NOT NULL, branch_id TEXT NOT NULL, terminal_id TEXT NOT NULL,
                client_event_id TEXT NOT NULL, order_id TEXT NOT NULL, request_json TEXT NOT NULL,
                previous_response_json TEXT, audit_json TEXT NOT NULL, created_at TEXT NOT NULL,
                PRIMARY KEY(organization_id,branch_id,terminal_id,client_event_id));",
    )
    .map_err(storage_error)?;
    Ok(())
}

fn mark_reconciled(
    conn: &Connection,
    organization: &str,
    branch: &str,
    terminal: &str,
    order: &str,
    event: &str,
    audit: &Value,
) -> Result<(), String> {
    let changed=conn.execute("UPDATE edit_settlement_attempts_v1 SET state='reconciled',
                response_json=json_set(CASE WHEN json_valid(response_json) THEN response_json ELSE '{}' END,'$.reconciliation',json(?1))
                WHERE organization_id=?2 AND branch_id=?3 AND terminal_id=?4 AND client_event_id=?5 AND order_id=?6 AND state IN ('prepared','refused')",
                params![audit.to_string(),organization,branch,terminal,event,order]).map_err(storage_error)?;
    if changed != 1 {
        return Err("EDIT_RECONCILIATION_NOT_PROVEN".into());
    }
    Ok(())
}

/// The caller owns the immediate transaction and proves the whole set before
/// entering the same reconciliation transition as `reconcile_unapplied`: the
/// support executor, and the manager's order-wide close, whose `approval`
/// names the real approver.
pub(crate) fn reconcile_support_attempt(
    tx: &Connection,
    scope: &crate::support::guards::Scope,
    order: &str,
    event: &str,
    state: &str,
    approval: &Value,
    reason: &str,
) -> Result<(), String> {
    let now = chrono::Utc::now().to_rfc3339();
    let audit = json!({"decision":"closed_without_money","reason":reason,"approval":approval,"at":now,
        "previousState":state,"charged":false});
    let inserted = tx.execute(
        "INSERT INTO edit_settlement_reconciliations_v1
         SELECT organization_id,branch_id,terminal_id,client_event_id,order_id,request_json,
                COALESCE(previous.response_json,'null'),?6,?7
           FROM edit_settlement_attempts_v1 previous
          WHERE organization_id=?1 AND branch_id=?2 AND terminal_id=?3 AND order_id=?4 AND client_event_id=?5
            AND state IN ('prepared','refused') AND json_valid(request_json)
            AND (response_json IS NULL OR json_valid(response_json))",
        params![scope.organization_id, scope.branch_id, scope.terminal_id, order, event, audit.to_string(), now],
    ).map_err(storage_error)?;
    if inserted != 1 {
        return Err("EDIT_RECONCILIATION_NOT_PROVEN".into());
    }
    mark_reconciled(
        tx,
        &scope.organization_id,
        &scope.branch_id,
        &scope.terminal_id,
        order,
        event,
        &audit,
    )
}

/// Require a live native session and a checked-in actor on this till.
/// Terminal-PIN sessions use placeholder identities; for those, as in money
/// approval, the till's active cashier/manager shift identifies the actor.
fn discard_actor(conn: &Connection, session: &Value) -> Result<Value, String> {
    let staff = session["staffId"]
        .as_str()
        .filter(|id| !id.trim().is_empty())
        .ok_or("STAFF_SESSION_EXPIRED")?;
    let scope = table_session_cache::current_scope(conn)?;
    let terminal_session = matches!(staff, "staff-user" | "admin-user");
    // PIN-free discard borrows the shift's identity. Staff can first enter their own PIN
    // through the existing check-in step, leaving this edit open in the meantime.
    let mut stmt = conn
        .prepare(
            "SELECT id,staff_id,NULLIF(TRIM(staff_name),''),
        instr(COALESCE(notes,''), '[OPENED_BY_SUPPORT]') != 0, check_in_time FROM staff_shifts
        WHERE (?1 OR staff_id=?2) AND branch_id=?3 AND terminal_id=?4 AND status='active'
        AND role_type IN ('cashier','manager')
        ORDER BY check_in_time DESC,id",
        )
        .map_err(storage_error)?;
    let mut rows = stmt
        .query(params![
            terminal_session,
            staff,
            scope.branch,
            scope.terminal
        ])
        .map_err(storage_error)?;
    let now = chrono::Utc::now();
    let mut actor = loop {
        let row = rows
            .next()
            .map_err(storage_error)?
            .ok_or("CASHIER_REQUIRED")?;
        let staff_id: String = row.get(1).map_err(storage_error)?;
        if !terminal_session
            || crate::auth::shift_can_lend_authority(
                &staff_id,
                &scope.terminal,
                row.get(3).map_err(storage_error)?,
                &row.get::<_, String>(4).map_err(storage_error)?,
                now,
                || crate::hosted_staff_sessions::usable(&staff_id, now),
            )
        {
            break json!({"staffId":staff_id,"staffShiftId":row.get::<_,String>(0).map_err(storage_error)?,"name":row.get::<_,Option<String>>(2).map_err(storage_error)?});
        }
    };
    if actor["name"].is_null() {
        let directory = db::get_setting(
            conn,
            "staff_auth_cache",
            &format!("branch_{}", scope.branch),
        )
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
        let name = directory
            .as_ref()
            .and_then(|value| value["staff"].as_array())
            .and_then(|rows| rows.iter().find(|row| row["id"] == actor["staffId"]))
            .and_then(|row| {
                ["name", "full_name", "fullName", "staff_name"]
                    .iter()
                    .find_map(|key| row[*key].as_str().filter(|name| !name.trim().is_empty()))
            });
        actor["name"] = json!(name.unwrap_or("—"));
    }
    Ok(actor)
}

fn discarded_action(request: &Value) -> Result<Value, String> {
    let action = request["action"]["type"]
        .as_str()
        .ok_or("EDIT_RECONCILIATION_NOT_PROVEN")?;
    let (rows, method_key) = match action {
        "collect" => (request["action"]["payments"].as_array(), "method"),
        "refund" => (request["action"]["refunds"].as_array(), "refundMethod"),
        "none" => return Ok(json!({"action":action,"methods":[],"amountCents":0})),
        _ => return Err("EDIT_RECONCILIATION_NOT_PROVEN".into()),
    };
    let mut methods = std::collections::BTreeMap::<String, i64>::new();
    for row in rows.ok_or("EDIT_RECONCILIATION_NOT_PROVEN")? {
        let method = row
            .get(method_key)
            .or_else(|| row.get("refund_method"))
            .and_then(Value::as_str)
            .ok_or("EDIT_RECONCILIATION_NOT_PROVEN")?
            .trim()
            .to_ascii_lowercase();
        let amount = row["amount"]
            .as_f64()
            .filter(|amount| amount.is_finite() && *amount >= 0.0)
            .ok_or("EDIT_RECONCILIATION_NOT_PROVEN")?;
        *methods.entry(method).or_default() +=
            crate::money::Cents::round_half_even(amount).as_i64();
    }
    let total: i64 = methods.values().sum();
    Ok(
        json!({"action":action,"amountCents":total,"methods":methods.into_iter()
        .map(|(method,cents)|json!({"method":method,"amountCents":cents})).collect::<Vec<_>>()}),
    )
}

/// A cashier declaration closes only an unchanged, proven un-applied set.
/// Use the existing closed state so every blocker and replay reader agrees.
pub(crate) fn discard_by_cashier(
    conn: &Connection,
    order: &str,
    events: &[String],
    order_scope: bool,
    session: &Value,
    money_changed_hands: Option<&Value>,
) -> Result<Value, String> {
    if money_changed_hands.and_then(Value::as_bool) != Some(false) {
        return Err("EDIT_DISCARD_MONEY_DECLARED".into());
    }
    discard_actor(conn, session)?;
    if events.is_empty() {
        return Err("EDIT_RECONCILIATION_NOT_PROVEN".into());
    }
    for event in events {
        if !proven_not_applied(conn, order, event)? {
            return Err("EDIT_RECONCILIATION_NOT_PROVEN".into());
        }
    }
    db::with_full_sync(conn, |conn| {
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(storage_error)?;
        let result = (|| {
            let scope = table_session_cache::current_scope(conn)?;
            let actor = discard_actor(conn, session)?;
            if order_scope && pending_financial_events(conn, order)?.as_slice() != events {
                return Err("EDIT_RECONCILIATION_NOT_PROVEN".to_string());
            }
            let now = chrono::Utc::now().to_rfc3339();
            let number: Option<String> = conn
                .query_row(
                    "SELECT order_number FROM orders WHERE id=?1 AND organization_id=?2",
                    params![order, scope.organization],
                    |row| row.get(0),
                )
                .optional()
                .map_err(storage_error)?
                .flatten();
            let mut audits = Vec::new();
            // Prove the complete set before changing any attempt, including
            // the admitted-provider gate. Never inspect transaction-id shapes.
            for event in events {
                if !proven_not_applied(conn, order, event)? {
                    return Err("EDIT_RECONCILIATION_NOT_PROVEN".into());
                }
                let journal =
                    inspect(conn, event, order)?.ok_or("RECOVERY_ORIGINAL_REQUEST_REQUIRED")?;
                let mut audit = discarded_action(&journal["request"])?;
                if crate::device_admission::is_admitted(conn, "payment_terminal")
                    && audit["methods"]
                        .as_array()
                        .is_some_and(|rows| rows.iter().any(|row| row["method"] == "card"))
                {
                    return Err("EDIT_DISCARD_PROVIDER_CHECK_REQUIRED".into());
                }
                for (key, value) in [
                    ("decision", json!("discarded_by_cashier")),
                    ("actor", actor.clone()),
                    ("at", json!(now)),
                    ("charged", json!(false)),
                    ("moneyChangedHands", json!(false)),
                    ("previousState", journal["state"].clone()),
                    ("orderNumber", json!(number)),
                ] {
                    audit[key] = value;
                }
                audits.push((event, journal, audit));
            }
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS edit_settlement_reconciliations_v1 (
                organization_id TEXT NOT NULL, branch_id TEXT NOT NULL, terminal_id TEXT NOT NULL,
                client_event_id TEXT NOT NULL, order_id TEXT NOT NULL, request_json TEXT NOT NULL,
                previous_response_json TEXT, audit_json TEXT NOT NULL, created_at TEXT NOT NULL,
                PRIMARY KEY(organization_id,branch_id,terminal_id,client_event_id));",
            )
            .map_err(storage_error)?;
            for (event, journal, audit) in audits {
                let changed = conn.execute("UPDATE edit_settlement_attempts_v1 SET state='reconciled',
                    response_json=json_set(CASE WHEN json_valid(response_json) THEN response_json ELSE '{}' END,'$.reconciliation',json(?1))
                    WHERE organization_id=?2 AND branch_id=?3 AND terminal_id=?4 AND client_event_id=?5 AND order_id=?6 AND state IN ('prepared','refused')",
                    params![audit.to_string(),scope.organization,scope.branch,scope.terminal,event,order]).map_err(storage_error)?;
                if changed != 1 {
                    return Err("EDIT_RECONCILIATION_NOT_PROVEN".into());
                }
                conn.execute("INSERT INTO edit_settlement_reconciliations_v1 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                    params![scope.organization,scope.branch,scope.terminal,event,order,journal["request"].to_string(),journal["response"].to_string(),audit.to_string(),now]).map_err(storage_error)?;
            }
            Ok(
                json!({"success":true,"state":"reconciled","orderId":order,"closedEvents":events,"decision":"discarded_by_cashier"}),
            )
        })();
        match result {
            Ok(reply) => match conn.execute_batch("COMMIT").map_err(storage_error) {
                Ok(()) => Ok(reply),
                Err(error) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(error)
                }
            },
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    })
}

/// Information only: never counted as sales, refunds or a Z blocker.
pub(crate) fn discarded_corrections(
    conn: &Connection,
    branch: &str,
    start: &str,
    end: &str,
) -> Result<Vec<Value>, String> {
    let exists: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='edit_settlement_reconciliations_v1')",[],|row|row.get(0)).map_err(storage_error)?;
    if !exists {
        return Ok(Vec::new());
    }
    let scope = table_session_cache::current_scope(conn)?;
    let mut statement = conn
        .prepare(
            "SELECT audit_json FROM edit_settlement_reconciliations_v1
        WHERE organization_id=?1 AND branch_id=?2 AND terminal_id=?3
        AND julianday(created_at)>julianday(?4) AND julianday(created_at)<=julianday(?5)
        AND json_valid(audit_json) AND json_extract(audit_json,'$.decision')='discarded_by_cashier'
        ORDER BY created_at,client_event_id",
        )
        .map_err(storage_error)?;
    let audits = statement
        .query_map(
            params![scope.organization, branch, scope.terminal, start, end],
            |row| row.get::<_, String>(0),
        )
        .map_err(storage_error)?;
    let mut rows = Vec::new();
    for audit in audits {
        let audit: Value = serde_json::from_str(&audit.map_err(storage_error)?)
            .map_err(|_| "EDIT_CANONICAL_SNAPSHOT_INVALID")?;
        let mut methods = audit["methods"].as_array().cloned().unwrap_or_default();
        if methods.is_empty() {
            methods.push(json!({"method":null,"amountCents":0}));
        }
        for method in &methods {
            rows.push(json!({"orderNumber":audit["orderNumber"],"action":audit["action"],"method":method["method"],
                "amountCents":method["amountCents"],"actorName":audit["actor"]["name"],"at":audit["at"]}));
        }
    }
    Ok(rows)
}

pub(crate) fn pending_financial_edits(
    conn: &Connection,
    branch: &str,
) -> Result<Vec<String>, String> {
    let exists:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='edit_settlement_attempts_v1')",[],|row|row.get(0)).map_err(storage_error)?;
    if !exists {
        return Ok(Vec::new());
    }
    let mut statement=conn.prepare("SELECT DISTINCT order_id FROM edit_settlement_attempts_v1 WHERE state IN ('prepared','refused') AND (?1='' OR branch_id=?1) AND (NOT json_valid(request_json) OR json_extract(request_json,'$.action.type') IN ('collect','refund') OR json_type(request_json,'$.support')='object')").map_err(storage_error)?;
    let rows = statement
        .query_map([branch], |row| row.get::<_, String>(0))
        .map_err(storage_error)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(storage_error)
}

/// The held money corrections of one order: the attempts that make
/// `pending_financial_edits` list it.
pub(crate) fn pending_financial_events(
    conn: &Connection,
    order: &str,
) -> Result<Vec<String>, String> {
    let exists:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='edit_settlement_attempts_v1')",[],|row|row.get(0)).map_err(storage_error)?;
    if !exists {
        return Ok(Vec::new());
    }
    let scope = table_session_cache::current_scope(conn)?;
    let mut statement=conn.prepare("SELECT client_event_id FROM edit_settlement_attempts_v1 WHERE order_id=?1 AND organization_id=?2 AND branch_id=?3 AND terminal_id=?4 AND state IN ('prepared','refused')
        AND (NOT json_valid(request_json) OR json_extract(request_json,'$.action.type') IN ('collect','refund') OR json_type(request_json,'$.support')='object') ORDER BY created_at,client_event_id").map_err(storage_error)?;
    let rows = statement
        .query_map(
            params![order, scope.organization, scope.branch, scope.terminal],
            |row| row.get::<_, String>(0),
        )
        .map_err(storage_error)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(storage_error)
}

/// Closed/missing orders need different Z guidance; live and closed orders
/// may both have proven held corrections closed by a manager.
pub(crate) fn order_closed_for_edits(conn: &Connection, order: &str) -> Result<bool, String> {
    let status: Option<String> = conn
        .query_row(
            "SELECT LOWER(TRIM(COALESCE(status,''))) FROM orders WHERE id=?1 OR supabase_id=?1 LIMIT 1",
            [order],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage_error)?;
    Ok(status.is_none_or(|status| matches!(status.as_str(), "cancelled" | "canceled")))
}

pub(crate) fn inspect(
    conn: &Connection,
    event: &str,
    order: &str,
) -> Result<Option<Value>, String> {
    schema(conn)?;
    let scope = table_session_cache::current_scope(conn)?;
    inspect_existing(conn, &scope, event, order)
}

pub(crate) fn inspect_existing(
    conn: &Connection,
    scope: &table_session_cache::Scope,
    event: &str,
    order: &str,
) -> Result<Option<Value>, String> {
    if !crate::payment_review::table_exists(conn, "edit_settlement_attempts_v1")? {
        return Ok(None);
    }
    let row: Option<(String, String, Option<String>)> = conn.query_row(
        "SELECT request_json,state,response_json FROM edit_settlement_attempts_v1
         WHERE organization_id=?1 AND branch_id=?2 AND terminal_id=?3 AND client_event_id=?4 AND order_id=?5",
        params![scope.organization,scope.branch,scope.terminal,event,order],
        |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
    ).optional().map_err(storage_error)?;
    row.map(|(request,state,response)| Ok(json!({"request":serde_json::from_str::<Value>(&request).map_err(|_| "EDIT_CANONICAL_SNAPSHOT_INVALID".to_string())?,
        "state":state,"response":response.map(|raw|serde_json::from_str::<Value>(&raw)).transpose().map_err(|_| "EDIT_CANONICAL_SNAPSHOT_INVALID".to_string())?}))).transpose()
}

pub(crate) fn validate_target(conn: &Connection, order: &str, expected: i64) -> Result<(), String> {
    validate_versioned_target(conn, order, expected, false)
}

pub(crate) fn validate_local_target(
    conn: &Connection,
    order: &str,
    expected: i64,
) -> Result<(), String> {
    validate_versioned_target(conn, order, expected, true)
}

fn validate_versioned_target(
    conn: &Connection,
    order: &str,
    expected: i64,
    local: bool,
) -> Result<(), String> {
    let scope = table_session_cache::current_scope(conn)?;
    let (organization,branch,version,table,status):(Option<String>,String,i64,bool,String)=conn.query_row(
        "SELECT organization_id,COALESCE(branch_id,''),CASE WHEN ?2 THEN COALESCE(version,1) ELSE COALESCE(remote_version,version,1) END,
         (NULLIF(TRIM(table_id),'') IS NOT NULL OR NULLIF(TRIM(table_session_id),'') IS NOT NULL),status FROM orders WHERE id=?1",
        params![order,local],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?))).map_err(storage_error)?;
    if organization.as_deref() != Some(&scope.organization) || branch != scope.branch {
        return Err("EDIT_SETTLEMENT_SCOPE_MISMATCH".into());
    }
    if expected < 1 || expected != version {
        return Err("EDIT_SETTLEMENT_VERSION_CHANGED".into());
    }
    if table {
        return Err("TABLE_EDIT_SCOPED_SETTLEMENT_REQUIRED".into());
    }
    if matches!(status.as_str(), "cancelled" | "canceled" | "refunded") {
        return Err("EDIT_SETTLEMENT_ORDER_NOT_EDITABLE".into());
    }
    Ok(())
}

pub(crate) fn run(
    conn: &Connection,
    order: &str,
    request: &Value,
    admission: impl FnOnce(&Connection) -> Result<(), String>,
    apply: impl FnOnce(&Connection) -> Result<Value, String>,
) -> Result<Value, String> {
    let event = request
        .get("client_event_id")
        .or_else(|| request.get("clientEventId"))
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty() && id.len() <= 255)
        .ok_or("EDIT_SETTLEMENT_ID_REQUIRED")?;
    let expected = request
        .get("expected_version")
        .or_else(|| request.get("expectedVersion"))
        .and_then(Value::as_i64)
        .ok_or("EDIT_SETTLEMENT_VERSION_REQUIRED")?;
    schema(conn)?;
    let scope = table_session_cache::current_scope(conn)?;
    if let Some(original) = inspect(conn, event, order)? {
        if original["request"]["support"].is_object() || original["request"] != *request {
            return Err("RECOVERY_ORIGINAL_REQUEST_REQUIRED".into());
        }
        match original["state"].as_str() {
            Some("applied") => return Ok(original["response"].clone()),
            // Closed attempts never run again; their answer stays readable.
            Some("superseded" | "reconciled") => {
                let mut closed = original["response"].clone();
                if !closed.is_object() {
                    closed = json!({});
                }
                closed["success"] = json!(false);
                closed["code"] = json!("EDIT_SETTLEMENT_CLOSED");
                closed["state"] = original["state"].clone();
                return Ok(closed);
            }
            _ => {}
        }
    }
    let supersedes = superseded_events(request);
    let replacements = replacement_events(conn, order, &supersedes, event)?;
    // Another unresolved attempt holds the order (the preview refuses this
    // before any picker); a new attempt never becomes a second hold.
    require_original_financial_attempt_superseding(
        conn,
        order,
        Some(&format!("edit:{event}:")),
        &replacements,
    )?;
    let not_applied = |refusal: EditRefusal| {
        // Rollback only describes the edit transaction. Retain the confirmed
        // action for an exact retry, a re-quote or manager reconciliation.
        let mut response = json!({"success":false,"code":"EDIT_SETTLEMENT_NOT_APPLIED","error":refusal.code,
            "clientEventId":event,"orderId":order,"transactionRolledBack":true,
            "paymentPersisted":false,"requiresReconciliation":true,"requoteAllowed":true});
        if let Some(field) = refusal.field {
            response["edit_field"] = json!(field);
        }
        if let Some(hash) = refusal.detail_hash {
            response["edit_detail_hash"] = json!(hash);
        }
        response
    };
    // Fix 4 (06/10/2026): the confirmed action is journaled BEFORE anything is
    // re-validated. A check that fails after the operator confirmed money
    // used to leave the declared cash untraced: no journal, no Z blocker.
    // The applied receipt still commits WITH all financial writes.
    db::with_full_sync(conn, |conn| {
        journal_prepared(
            conn,
            &scope,
            event,
            order,
            request,
            &chrono::Utc::now().to_rfc3339(),
        )?;
        // Reusing an event for another order is never a new operation.
        let owner:String=conn.query_row("SELECT order_id FROM edit_settlement_attempts_v1 WHERE organization_id=?1 AND branch_id=?2 AND terminal_id=?3 AND client_event_id=?4",
            params![scope.organization,scope.branch,scope.terminal,event],|row|row.get(0)).map_err(storage_error)?;
        if owner != order {
            return Err("RECOVERY_ORIGINAL_REQUEST_REQUIRED".into());
        }
        // Replacement survives admission and financial rollback: a refused
        // renewal must never reopen its predecessors.
        if !replacements.is_empty() {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )
            .map_err(storage_error)?;
            supersede_unapplied(&tx, &scope, order, &replacements, event)?;
            tx.commit().map_err(storage_error)?;
        }
        // The proof, the effective local revision and all edit writes share
        // the same SQLite snapshot once the confirmed request is durable.
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
                .map_err(storage_error)?;
        let applied = (|| -> Result<Value, EditRefusal> {
            let local = request
                .get("expected_local_version")
                .or_else(|| request.get("expectedLocalVersion"))
                .and_then(Value::as_i64);
            if let Some(local) = local {
                let effective =
                    checked_canonical_local_version(&tx, order, event, expected, local, true)?;
                validate_local_target(&tx, order, effective)?;
            }
            admission(&tx)?;
            if local.is_none() {
                validate_target(&tx, order, expected)?;
            }
            let response = apply(&tx)?;
            finish(&tx, &scope, event, "applied", &response)?;
            Ok(response)
        })();
        match applied {
            Ok(response) => {
                tx.commit().map_err(storage_error)?;
                Ok(response)
            }
            Err(error) => {
                tx.rollback().map_err(storage_error)?;
                let response = not_applied(error);
                finish(conn, &scope, event, "refused", &response)?;
                Ok(response)
            }
        }
    })
}

pub(crate) fn journal_prepared(
    conn: &Connection,
    scope: &table_session_cache::Scope,
    event: &str,
    order: &str,
    request: &Value,
    at: &str,
) -> Result<usize, String> {
    conn.execute(
        "INSERT OR IGNORE INTO edit_settlement_attempts_v1
         (organization_id,branch_id,terminal_id,client_event_id,order_id,request_json,state,created_at)
         VALUES(?1,?2,?3,?4,?5,?6,'prepared',?7)",
        params![scope.organization, scope.branch, scope.terminal, event, order, request.to_string(), at],
    ).map_err(storage_error)
}

pub(crate) fn finish(
    conn: &Connection,
    scope: &table_session_cache::Scope,
    event: &str,
    state: &str,
    response: &Value,
) -> Result<(), String> {
    conn.execute(
        "UPDATE edit_settlement_attempts_v1 SET state=?1,response_json=?2
        WHERE organization_id=?3 AND branch_id=?4 AND terminal_id=?5 AND client_event_id=?6",
        params![
            state,
            response.to_string(),
            scope.organization,
            scope.branch,
            scope.terminal,
            event
        ],
    )
    .map_err(storage_error)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Fix 1 (06/10/2026): identity-less 1.4.122 paid edits
// ---------------------------------------------------------------------------
//
// Desktop 1.4.122 saved a paid edit as an `orders` UPDATE carrying the complete
// item snapshot but no `client_event_id`/`expected_version`, plus the
// difference as an untagged `payments` INSERT (or `payment_adjustments` for a
// return) in the same transaction. The server's atomic editor refused that
// UPDATE ("Stable client_event_id and request identity required"); the payment
// then waited 50 times for its parent and was escalated, and the store's Z
// failed with PARITY_SYNC_PARTIAL.
//
// Server hotfix (PR #329) adopts such a legacy item edit through
// `edit_pos_order_atomic` with `client_event_id = 'legacy-edit:' +
// sha256(request)`, the current server version, only from the order's owning
// terminal, only for internal POS orders, only while the order has no edit
// event, never moving its status and re-deriving the payment snapshot from the
// ledger. The identity is derived from the UNCHANGED request, so the till
// never rewrites the legacy row's payload. It only:
// 1. puts a row the old server refused for its missing identity back in line,
//    unchanged, with a persisted guard (cooldown, attempt cap, audit);
// 2. releases the difference rows that were parked waiting for that parent
//    once the server acknowledges it (`release_legacy_edit_dependents`); they
//    then sync idempotently on their original identity (`payment:<id>`);
// 3. names a legacy edit the server refused for any other reason (a newer
//    canonical edit exists, another terminal owns the order) for a manager.

/// The server's refusal of an identity-less item edit (pre-hotfix).
pub(crate) const LEGACY_IDENTITY_REFUSAL: &str =
    "Stable client_event_id and request identity required";
/// Exported, stable marker of a legacy edit a manager must review.
pub(crate) const LEGACY_EDIT_REVIEW_CODE: &str = "LEGACY_EDIT_REVIEW_REQUIRED";
const LEGACY_EDIT_MAX_REQUEUES: i64 = 3;
const LEGACY_EDIT_REQUEUE_COOLDOWN_MINUTES: i64 = 15;

/// SQL predicate for an identity-less item UPDATE of an order (alias `q`).
const LEGACY_EDIT_ROW_PREDICATE: &str = "q.table_name='orders' AND q.operation='UPDATE'
    AND json_valid(q.data) AND json_type(q.data,'$.items')='array' AND json_array_length(q.data,'$.items')>0
    AND COALESCE(json_extract(q.data,'$.client_event_id'),'')=''
    AND json_type(q.data,'$.settlement_context') IS NULL";

/// An `orders` UPDATE payload in the identity-less 1.4.122 item-edit shape.
pub(crate) fn is_legacy_edit_payload(payload: &Value) -> bool {
    payload["items"]
        .as_array()
        .is_some_and(|items| !items.is_empty())
        && payload
            .get("client_event_id")
            .and_then(Value::as_str)
            .is_none_or(|event| event.trim().is_empty())
        && payload.get("settlement_context").is_none_or(Value::is_null)
}

fn legacy_edit_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS legacy_edit_replays_v1 (
        queue_id TEXT PRIMARY KEY, organization_id TEXT NOT NULL, branch_id TEXT NOT NULL,
        terminal_id TEXT NOT NULL, order_id TEXT NOT NULL, state TEXT NOT NULL,
        attempts INTEGER NOT NULL DEFAULT 0, next_attempt_at TEXT, audit_json TEXT NOT NULL,
        created_at TEXT NOT NULL, updated_at TEXT NOT NULL);",
    )
    .map_err(storage_error)
}

/// Put identity-refused legacy edit rows back in line, unchanged (bounded).
///
/// Narrow eligibility: an identity-less item UPDATE the server refused with
/// exactly [`LEGACY_IDENTITY_REFUSAL`]. Only scheduling metadata changes; the
/// previous metadata is snapshotted in the guard row in the same transaction.
/// The server adopts the edit at most once (it refuses a second adoption once
/// the order has an edit event), so a retry can never apply twice.
pub(crate) fn requeue_legacy_edits(conn: &Connection) -> Result<usize, String> {
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM parity_sync_queue q WHERE q.status IN ('conflict','failed') AND q.table_name='orders'
             AND COALESCE(q.error_message,'') LIKE ?1)",
            [format!("%{LEGACY_IDENTITY_REFUSAL}%")],
            |row| row.get(0),
        )
        .map_err(storage_error)?;
    if !exists {
        return Ok(0);
    }
    legacy_edit_schema(conn)?;
    let scope = table_session_cache::current_scope(conn)?;
    let now = chrono::Utc::now();
    let sql = format!(
        "SELECT q.id,q.record_id,q.data,q.status,q.attempts,q.error_message,q.next_retry_at
         FROM parity_sync_queue q JOIN orders o ON o.id=q.record_id
         WHERE {LEGACY_EDIT_ROW_PREDICATE} AND q.status IN ('conflict','failed')
           AND COALESCE(q.error_message,'') LIKE ?1
           AND o.organization_id=?2 AND o.branch_id=?3
           AND NULLIF(TRIM(COALESCE(o.supabase_id,'')),'') IS NOT NULL
           AND NOT EXISTS(SELECT 1 FROM legacy_edit_replays_v1 r WHERE r.queue_id=q.id
             AND (r.attempts>=?4 OR (r.next_attempt_at IS NOT NULL AND r.next_attempt_at>?5)))
         ORDER BY q.created_at,q.id LIMIT 5"
    );
    let rows: Vec<(
        String,
        String,
        String,
        String,
        i64,
        Option<String>,
        Option<String>,
    )> = {
        let mut statement = conn.prepare(&sql).map_err(storage_error)?;
        let rows = statement
            .query_map(
                params![
                    format!("%{LEGACY_IDENTITY_REFUSAL}%"),
                    scope.organization,
                    scope.branch,
                    LEGACY_EDIT_MAX_REQUEUES,
                    now.to_rfc3339()
                ],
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
            .map_err(storage_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(storage_error)?;
        rows
    };
    let mut requeued = 0;
    for (id, order, data, status, attempts, error, next_retry) in rows {
        let next =
            (now + chrono::Duration::minutes(LEGACY_EDIT_REQUEUE_COOLDOWN_MINUTES)).to_rfc3339();
        let audit = json!({"action":"requeue_unchanged","at":now.to_rfc3339(),"previous":{
            "status":status,"attempts":attempts,"error_message":error,"next_retry_at":next_retry}});
        conn.execute_batch("SAVEPOINT legacy_edit_requeue")
            .map_err(storage_error)?;
        let result = (|| -> Result<usize, String> {
            conn.execute("INSERT INTO legacy_edit_replays_v1(queue_id,organization_id,branch_id,terminal_id,order_id,state,attempts,next_attempt_at,audit_json,created_at,updated_at)
                VALUES(?1,?2,?3,?4,?5,'requeued',1,?6,json_array(json(?7)),?8,?8) ON CONFLICT(queue_id) DO UPDATE SET state='requeued',
                attempts=legacy_edit_replays_v1.attempts+1,next_attempt_at=excluded.next_attempt_at,
                audit_json=json_insert(legacy_edit_replays_v1.audit_json,'$[#]',json(?7)),updated_at=excluded.updated_at",
                params![id,scope.organization,scope.branch,scope.terminal,order,next,audit.to_string(),now.to_rfc3339()]).map_err(storage_error)?;
            conn.execute(
                &format!(
                    "UPDATE parity_sync_queue SET status='pending',attempts=0,error_message=NULL,next_retry_at=NULL,last_attempt=NULL
                     WHERE id=?1 AND data=?2 AND status IN ('conflict','failed') AND {}",
                    crate::sync_queue::set_aside_exclusion_sql("parity_sync_queue")
                ),
                params![id, data],
            )
            .map_err(storage_error)
        })();
        match result {
            Ok(changed) => {
                conn.execute_batch("RELEASE legacy_edit_requeue")
                    .map_err(storage_error)?;
                requeued += changed;
            }
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK TO legacy_edit_requeue");
                let _ = conn.execute_batch("RELEASE legacy_edit_requeue");
                return Err(error);
            }
        }
    }
    Ok(requeued)
}

/// Name a legacy edit the server refused for a reason other than its
/// missing identity (after the hotfix: a newer canonical edit exists, or
/// only the order's owning terminal may replay it). Its payload stays
/// untouched; its exported reason tells the manager what to review.
pub(crate) fn mark_legacy_edits_for_review(conn: &Connection) -> Result<usize, String> {
    let sql = format!(
        "SELECT q.id,q.error_message FROM parity_sync_queue q
         WHERE {LEGACY_EDIT_ROW_PREDICATE} AND q.status='conflict'
           AND NULLIF(TRIM(COALESCE(q.error_message,'')),'') IS NOT NULL
           AND COALESCE(q.error_message,'') NOT LIKE ?1
           AND COALESCE(q.error_message,'') NOT LIKE ?2
           AND (COALESCE(q.error_message,'') LIKE '%POS_ORDER_EDIT_CONFLICT%'
             OR lower(COALESCE(q.error_message,'')) LIKE '%newer canonical edit%'
             OR lower(COALESCE(q.error_message,'')) LIKE '%terminal that owns the order%')"
    );
    let rows: Vec<(String, String)> = {
        let mut statement = conn.prepare(&sql).map_err(storage_error)?;
        let rows = statement
            .query_map(
                params![
                    format!("%{LEGACY_IDENTITY_REFUSAL}%"),
                    format!("{LEGACY_EDIT_REVIEW_CODE}%")
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(storage_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(storage_error)?;
        rows
    };
    let mut marked = 0;
    for (id, reason) in rows {
        let reason = reason.trim();
        let reason: String = reason.chars().take(200).collect();
        let message = format!(
            "{LEGACY_EDIT_REVIEW_CODE}: {reason} | An order edit saved by an older version of this till was refused by the server. The server keeps the original order and payments; this till holds the edit and its receipt. Nothing was collected again. A manager must review this order before the Z."
        );
        marked += conn
            .execute(
                "UPDATE parity_sync_queue SET error_message=?1 WHERE id=?2 AND status='conflict'",
                params![message, id],
            )
            .map_err(storage_error)?;
    }
    Ok(marked)
}

/// Whether an order holds a legacy edit a manager must review.
pub(crate) fn legacy_edit_review_pending(conn: &Connection, order: &str) -> Result<bool, String> {
    let sql = format!(
        "SELECT EXISTS(SELECT 1 FROM parity_sync_queue q WHERE q.record_id=?1 AND {LEGACY_EDIT_ROW_PREDICATE}
         AND q.status='conflict' AND COALESCE(q.error_message,'') LIKE ?2)"
    );
    conn.query_row(
        &sql,
        params![order, format!("{LEGACY_EDIT_REVIEW_CODE}%")],
        |row| row.get(0),
    )
    .map_err(storage_error)
}

/// Once the server acknowledges an order's legacy edit, its difference rows
/// that were parked waiting on that parent go back in line unchanged. They
/// sync on their original identity (`payment:<id>`), so the server keeps one
/// receipt each and nothing is collected or returned again. Rows the server
/// refused for their own reason are left for review.
pub(crate) fn release_legacy_edit_dependents(
    conn: &Connection,
    order: &str,
) -> Result<usize, String> {
    let parent_wait =
        "(q.status IN ('pending','deferred') OR (q.status IN ('conflict','failed') AND
        (lower(COALESCE(q.error_message,'')) LIKE '%waiting for parent order%'
         OR lower(COALESCE(q.error_message,'')) LIKE '%deferred too many times%')))";
    let untagged =
        "(NOT json_valid(q.data) OR COALESCE(json_extract(q.data,'$.parentEditEventId'),'')='')";
    let not_set_aside = crate::sync_queue::set_aside_exclusion_sql("q");
    let mut released = conn
        .execute(
            &format!(
                "UPDATE parity_sync_queue AS q SET status='pending',attempts=0,error_message=NULL,next_retry_at=NULL,last_attempt=NULL
                 WHERE q.table_name='payments' AND {parent_wait} AND {untagged} AND {not_set_aside}
                   AND q.record_id IN (SELECT p.id FROM order_payments p WHERE p.order_id=?1 AND p.status='completed'
                     AND NULLIF(TRIM(COALESCE(p.remote_payment_id,'')),'') IS NULL)"
            ),
            [order],
        )
        .map_err(storage_error)?;
    released += conn
        .execute(
            &format!(
                "UPDATE parity_sync_queue AS q SET status='pending',attempts=0,error_message=NULL,next_retry_at=NULL,last_attempt=NULL
                 WHERE q.table_name='payment_adjustments' AND {parent_wait} AND {untagged} AND {not_set_aside}
                   AND q.record_id IN (SELECT a.id FROM payment_adjustments a WHERE a.order_id=?1
                     AND COALESCE(a.sync_state,'')<>'applied')"
            ),
            [order],
        )
        .map_err(storage_error)?;
    Ok(released)
}

#[cfg(test)]
#[path = "admission_tests/adoption.rs"]
mod admission_regression_tests;

#[cfg(test)]
mod discard_actor_tests {
    use super::*;

    fn assert_discard_actor(marked: bool, checked_in: bool) {
        let _keys = crate::tests::fake_keyring::install_empty();
        let db = crate::tests::harness::TestDb::open();
        let conn = db.state.conn.lock().unwrap();
        let staff = "c019e7a0-c77e-47b5-86c4-24595f484950";
        let terminal = "marked-discard-till";
        let now = chrono::Utc::now();
        for (key, value) in [
            ("organization_id", "org"),
            ("branch_id", "branch"),
            ("terminal_id", terminal),
        ] {
            db::set_setting(&conn, "terminal", key, value).unwrap();
        }
        conn.execute("INSERT INTO staff_shifts(id,staff_id,staff_name,branch_id,terminal_id,role_type,check_in_time,status,created_at,updated_at,notes)
          VALUES('discard-shift',?1,'Maria','branch',?2,'cashier',?3,'active',?3,?3,?4)",
          params![staff,terminal,(now-chrono::Duration::minutes(5)).to_rfc3339(),marked.then_some(crate::shifts::SUPPORT_OPENING_NOTE)]).unwrap();
        if checked_in {
            let reply = crate::hosted_staff_sessions::check_in_reply(
                staff,
                "47bdb9be-000f-48a3-b728-2a14dd7aeccf",
                terminal,
                "cashier",
                &[],
                now + chrono::Duration::hours(1),
            );
            crate::hosted_staff_sessions::record_check_in(&reply, staff, now);
        }
        let session = json!({"staffId":"staff-user"});
        let actor = discard_actor(&conn, &session);
        if marked && !checked_in {
            assert_eq!(actor.unwrap_err(), "CASHIER_REQUIRED");
        } else {
            assert_eq!(
                actor.unwrap(),
                json!({"staffId":staff,"staffShiftId":"discard-shift","name":"Maria"})
            );
        }
    }

    #[test]
    fn marked_cashier_without_own_pin_cannot_discard() {
        assert_discard_actor(true, false);
    }

    #[test]
    fn marked_cashier_can_discard_after_own_pin_check_in() {
        assert_discard_actor(true, true);
    }

    #[test]
    fn unmarked_cashier_keeps_the_pin_free_discard() {
        assert_discard_actor(false, false);
    }
}
