//! An unpaid pickup, priced from the same effective catalogue as the staff cart.

use super::{
    business::{self, args, owner_refusal, scope_value, BusinessApproval, BusinessOwner},
    contracts::Command,
    guards, EFFECT, NOT_PROVEN, UNSUPPORTED,
};
use chrono::{Datelike, Local};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tauri::Manager;

pub(super) struct CreateOrder;

pub(super) struct Plan {
    payload: Value,
    order: Value,
}

const MAX_MINOR: i64 = 9_007_199_254_740_991;

pub(super) fn valid_args(args: &Value) -> bool {
    args["lines"].as_array().is_some_and(|lines| {
        lines.iter().all(|line| {
            let mut ids = std::collections::HashSet::new();
            line["ingredients"].as_array().is_none_or(|picks| {
                picks.iter().all(|pick| {
                    ids.insert(pick["ingredient_id"].as_str())
                        && (pick["mode"] != "without" || pick["quantity"] == 1)
                })
            }) && line["notes"]
                .as_str()
                .is_none_or(|notes| (1..=200).contains(&notes.trim().encode_utf16().count()))
        })
    })
}

/// Mirror appCommandOrderMatches and the verification order's arithmetic refinement.
pub(super) fn order_matches(args: &Value, order: &Value) -> bool {
    let (Some(requested), Some(written)) = (args["lines"].as_array(), order["lines"].as_array())
    else {
        return false;
    };
    let mut total = 0_i64;
    requested.len() == written.len()
        && requested.iter().zip(written).all(|(request, line)| {
            let Some(unit) = line["unit_minor"].as_i64() else {
                return false;
            };
            let Some(quantity) = line["quantity"].as_i64() else {
                return false;
            };
            let Some(line_total) = unit
                .checked_mul(quantity)
                .filter(|n| (0..=MAX_MINOR).contains(n))
            else {
                return false;
            };
            let Some(next) = total.checked_add(line_total) else {
                return false;
            };
            total = next;
            let picks = request["ingredients"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            line["quantity"] == request["quantity"]
                && line["total_minor"] == line_total
                && line["notes"].as_str() == request["notes"].as_str().map(str::trim)
                && line["ingredients"].as_array().is_some_and(|ingredients| {
                    ingredients.len() == picks.len()
                        && ingredients.iter().zip(picks).all(|(ingredient, pick)| {
                            ingredient["quantity"] == pick["quantity"]
                                && ingredient["mode"] == pick["mode"]
                        })
                })
        })
        && (1..=MAX_MINOR).contains(&total)
        && order["total_minor"] == total
}

fn order_id(scope: &guards::Scope, c: &Command) -> String {
    business::derived_id("order.create", scope, c)
}

fn order_exists(conn: &Connection, id: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM orders WHERE id=?1 OR client_request_id=?1 OR supabase_id=?1)",
        [id],
        |row| row.get(0),
    )
    .map_err(guards::error)
}

fn unique_row<'a>(rows: &'a [Value], id: &str) -> Option<&'a Value> {
    let mut matching = rows.iter().filter(|row| row["id"] == id);
    let first = matching.next()?;
    matching.next().is_none().then_some(first)
}

fn checked_name(name: &Value) -> Result<&str, String> {
    name.as_str()
        .filter(|name| !name.trim().is_empty() && name.encode_utf16().count() <= 200)
        .ok_or_else(|| EFFECT.into())
}

fn visible(row: &Value, ingredient: bool) -> bool {
    let name = row["name"]
        .as_str()
        .filter(|name| !name.is_empty())
        .or_else(|| ingredient.then(|| row["name_en"].as_str()).flatten())
        .unwrap_or_default()
        .to_lowercase();
    row["is_active"] != false
        && row["is_available"] != false
        && row["is_operational"] != true
        && !name.contains("rls")
        && !name.starts_with("test ")
}

fn unsupported_item(row: &Value) -> bool {
    [
        "is_combo",
        "is_retail",
        "is_weighed",
        "is_manual",
        "is_service",
        "is_manual_price",
    ]
    .iter()
    .any(|flag| row[*flag] == true)
        || [
            "retail_product_id",
            "retail_variant_id",
            "service_id",
            "appointment_id",
        ]
        .iter()
        .any(|field| row[*field].is_string())
        || row["sold_by_measure"] == true
        || matches!(
            row["item_type"].as_str(),
            Some("combo" | "retail" | "weighed" | "manual" | "service")
        )
}

fn finite_price(value: &Value) -> Result<f64, String> {
    value
        .as_f64()
        .filter(|n| n.is_finite() && *n >= 0.0)
        .ok_or_else(|| EFFECT.into())
}

fn pickup_price(row: &Value, ingredient: bool) -> Result<f64, String> {
    let pickup = &row["pickup_price"];
    let price = if !pickup.is_null() {
        finite_price(pickup)?
    } else if ingredient && !row["price"].is_null() {
        finite_price(&row["price"])?
    } else {
        0.0
    };

    // MenuService invents a zero item tier. The modal and the cart disagree
    // on fallback. Likewise, an ingredient with just another tier is unpriced
    // in the staff pickup cart. A genuine explicitly free pick is allowed.
    if price == 0.0 {
        let positive_base = [&row["price"], &row["base_price"]]
            .iter()
            .any(|value| value.as_f64().is_some_and(|n| n > 0.0));
        let positive_other_tier = [
            "delivery_price",
            "dine_in_price",
            "instore_price",
            "price_modifier",
        ]
        .iter()
        .any(|key| row[*key].as_f64().is_some_and(|n| n > 0.0));
        if !ingredient || positive_base || (pickup.is_null() && positive_other_tier) {
            return Err(EFFECT.into());
        }
    }
    Ok(price)
}

fn minor(price: f64) -> Result<i64, String> {
    let scaled = (price * 100.0).round();
    if !(0.0..=MAX_MINOR as f64).contains(&scaled) || scaled / 100.0 != price {
        return Err(EFFECT.into());
    }
    Ok(scaled as i64)
}

fn major(minor: i64) -> f64 {
    minor as f64 / 100.0
}

fn price_line(
    request: &Value,
    item: &Value,
    ingredients: &[Value],
    categories: &[Value],
) -> Result<(Value, Value), String> {
    if unsupported_item(item) {
        return Err(UNSUPPORTED.into());
    }
    if !visible(item, false) {
        return Err(EFFECT.into());
    }
    let name = checked_name(&item["name"])?;
    let category = item["category_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or(EFFECT)?;
    let parent = unique_row(categories, category)
        .filter(|row| visible(row, false))
        .ok_or(EFFECT)?;
    let category_name = checked_name(&parent["name"])?;
    let picks = request["ingredients"].as_array().map(Vec::as_slice);
    let customizable = item["is_customizable"] == true;
    if (customizable && picks.is_none()) || (!customizable && picks.is_some_and(|p| !p.is_empty()))
    {
        return Err(EFFECT.into());
    }
    let base = pickup_price(item, false)?;
    let mut gross = minor(base)?;
    let mut modifiers = Vec::new();
    let mut verification_picks = Vec::new();
    for pick in picks.unwrap_or_default() {
        let id = pick["ingredient_id"].as_str().ok_or(EFFECT)?;
        let ingredient = unique_row(ingredients, id).ok_or(EFFECT)?;
        let flavor = ingredient["ingredient_categories"]["flavor_type"]
            .as_str()
            .map(str::to_ascii_lowercase)
            .filter(|flavor| matches!(flavor.as_str(), "savory" | "sweet"))
            .or_else(|| {
                ingredient["category_flavor_type"]
                    .as_str()
                    .filter(|flavor| matches!(*flavor, "savory" | "sweet"))
                    .map(str::to_owned)
            })
            .or_else(|| ingredient["flavor_type"].as_str().map(str::to_owned));
        if !visible(ingredient, true) || !matches!(flavor.as_deref(), Some("sweet" | "savory")) {
            return Err(EFFECT.into());
        }
        uuid::Uuid::parse_str(id).map_err(|_| EFFECT)?;
        let name = checked_name(
            ingredient
                .get("name_en")
                .filter(|value| value.as_str().is_some_and(|name| !name.is_empty()))
                .unwrap_or(&ingredient["name"]),
        )?;
        let pickup = pickup_price(ingredient, true)?;
        let unit = minor(pickup)?;
        let quantity = pick["quantity"].as_i64().ok_or(EFFECT)?;
        let without = pick["mode"] == "without";
        let charged = if without { 0 } else { unit };
        gross = charged
            .checked_mul(quantity)
            .and_then(|extra| gross.checked_add(extra))
            .ok_or(EFFECT)?;
        let base = if ingredient["price"].is_null() {
            0.0
        } else {
            finite_price(&ingredient["price"])?
        };
        let delivery = if ingredient["delivery_price"].is_null() {
            base
        } else {
            finite_price(&ingredient["delivery_price"])?
        };
        let item_color = ["item_color", "category_color"]
            .iter()
            .filter_map(|key| ingredient[*key].as_str())
            .chain(ingredient["ingredient_categories"]["color_code"].as_str())
            .find(|color| !color.is_empty())
            .unwrap_or("#6B7280");
        let mut normalized = json!({
            "id":id,"name":name,"price":base,"pickup_price":pickup,"delivery_price":delivery,
            "flavor_type":flavor,"is_available":true,
            "description":ingredient["description"].as_str().unwrap_or(""),
            "cost":ingredient["cost_per_unit"].as_f64().unwrap_or(0.0),
            "stock_quantity":ingredient["stock_quantity"].as_f64().filter(|n| *n != 0.0)
                .unwrap_or_else(|| ingredient["current_stock"].as_f64().unwrap_or(0.0).floor()),
            "min_stock_level":ingredient["min_stock_level"].as_f64().filter(|n| *n != 0.0)
                .unwrap_or_else(|| ingredient["minimum_stock"].as_f64().unwrap_or(0.0).floor()),
            "allergens":ingredient["allergen_info"].as_array().map(Vec::as_slice).unwrap_or_default(),
            "display_order":ingredient["display_order"].as_i64().unwrap_or(0),
            "item_color":item_color,
        });
        for key in ["category_id", "image_url", "created_at", "updated_at"] {
            if let Some(value) = ingredient.get(key).filter(|value| {
                key != "category_id" || value.as_str().is_some_and(|id| !id.is_empty())
            }) {
                normalized[key] = value.clone();
            }
        }
        if let Some(name) = ingredient["ingredient_categories"]["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .or_else(|| {
                ingredient["category_name"]
                    .as_str()
                    .filter(|name| !name.is_empty())
            })
        {
            normalized["category_name"] = json!(name);
        }
        modifiers.push(json!({
            "ingredient":normalized,
            "quantity":quantity,"isLittle":pick["mode"] == "little","isWithout":without,
        }));
        let mut output = json!({"ingredient":name,"quantity":quantity,"unit_minor":charged});
        if let Some(mode) = pick.get("mode") {
            output["mode"] = mode.clone();
        }
        verification_picks.push(output);
    }
    let qty = request["quantity"].as_i64().ok_or(EFFECT)?;
    let line_total = gross
        .checked_mul(qty)
        .filter(|n| (1..=MAX_MINOR).contains(n))
        .ok_or(EFFECT)?;
    let mut line = json!({
        "menuItemId":item["id"],"menu_item_id":item["id"],"category_id":category,
        "categoryName":category_name,"category_name":category_name,
        "name":name,"quantity":qty,"price":major(gross),"unitPrice":major(gross),
        "unit_price":major(gross),"totalPrice":major(line_total),"total_price":major(line_total),
        "basePrice":base,"pickup_price":base,
        "originalUnitPrice":major(gross),"isPriceOverridden":false,"customizations":modifiers,
        "is_manual":false,"service_id":null,"appointment_id":null,
        "vat_class":item["vat_class"],
        "vat_category_code":item.get("vat_category_code").or_else(|| item.get("vatCategoryCode")),
        "price_includes_vat":item.get("price_includes_vat").or_else(|| item.get("priceIncludesVat"))
            .and_then(Value::as_bool).unwrap_or(true),
    });
    let mut verification = json!({
        "item":name,"quantity":qty,"unit_minor":gross,"total_minor":line_total,
        "ingredients":verification_picks,
    });
    if let Some(notes) = request["notes"].as_str() {
        line["notes"] = json!(notes.trim());
        verification["notes"] = json!(notes.trim());
    }
    Ok((line, verification))
}

fn offer_is_current(offer: &Value, now: chrono::DateTime<Local>) -> bool {
    if offer["is_active"] != true {
        return false;
    }
    if offer["has_time_restriction"] != true {
        return true;
    }
    let iso = |key: &str| {
        offer[key]
            .as_str()
            .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
            .map(|date| date.with_timezone(&Local))
    };
    let time = now.format("%H:%M").to_string();
    !iso("valid_from").is_some_and(|date| date > now)
        && !iso("valid_until").is_some_and(|date| date < now)
        && offer["available_days"]
            .as_array()
            .is_some_and(|days| days.contains(&json!(now.weekday().num_days_from_sunday())))
        && offer["start_time"]
            .as_str()
            .is_none_or(|start| time.as_str() >= start)
        && offer["end_time"]
            .as_str()
            .is_none_or(|end| time.as_str() <= end)
}

fn offer_matches(offer: &Value, items: &[Value]) -> bool {
    let (Some(triggers), Some(rewards)) =
        (offer["triggers"].as_array(), offer["rewards"].as_array())
    else {
        return false;
    };
    if triggers.is_empty() || rewards.is_empty() {
        return false;
    }
    let mut triggers: Vec<_> = triggers.iter().collect();
    triggers.sort_by_key(|trigger| trigger["display_order"].as_i64().unwrap_or(0));
    let mut quantities: Vec<_> = items
        .iter()
        .map(|item| item["quantity"].as_i64().unwrap_or(0))
        .collect();
    let mut expensive: Vec<_> = (0..items.len()).collect();
    expensive.sort_by(|a, b| {
        items[*b]["unit_price"]
            .as_f64()
            .unwrap_or_default()
            .total_cmp(&items[*a]["unit_price"].as_f64().unwrap_or_default())
    });
    triggers.into_iter().all(|trigger| {
        let Some(mut needed) = trigger["quantity"].as_i64().filter(|n| *n > 0) else {
            return false;
        };
        let specific = trigger["trigger_type"] == "specific_item";
        let indices: Vec<_> = if specific {
            (0..items.len()).collect()
        } else {
            expensive.clone()
        };
        for index in indices {
            let item = &items[index];
            let applies = match trigger["trigger_type"].as_str() {
                Some("specific_item") => item["menu_item_id"] == trigger["item_id"],
                Some("category_quantity") => item["category_id"] == trigger["category_id"],
                Some("item_set_quantity") => trigger["item_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&item["menu_item_id"])),
                _ => false,
            };
            if applies {
                let taken = needed.min(quantities[index]);
                quantities[index] -= taken;
                needed -= taken;
                if needed == 0 {
                    return true;
                }
            }
        }
        false
    })
}

fn require_no_offers(conn: &Connection, branch: &str, items: &[Value]) -> Result<(), String> {
    let offers =
        crate::commands::branch_data::cached_menu_offers(conn, branch).map_err(owner_refusal)?;
    let now = Local::now();
    if offers
        .iter()
        .any(|offer| offer_is_current(offer, now) && offer_matches(offer, items))
    {
        return Err(UNSUPPORTED.into());
    }
    Ok(())
}

pub(super) fn require_supported_terminal(conn: &Connection) -> Result<(), String> {
    if crate::offline_check_in::waiter_terminal(conn)
        || crate::db::get_setting(conn, "terminal", "terminal_type").as_deref() == Some("kiosk")
        || crate::db::get_setting(conn, "terminal", "pos_operating_mode").as_deref()
            == Some("kiosk")
    {
        return Err(UNSUPPORTED.into());
    }
    Ok(())
}

impl BusinessOwner for CreateOrder {
    const NAME: &'static str = "order.create";
    const TABLES: &'static [&'static str] = &[
        "orders",
        "local_settings",
        "parity_sync_queue",
        "fiscal_sequence_counters",
        "print_jobs",
        "recovery_action_log",
    ];
    type Plan = Plan;

    fn prepare(
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
    ) -> Result<(String, Plan, Value, Option<String>), String> {
        let id = order_id(scope, c);
        if order_exists(conn, &id)? {
            return Err(EFFECT.into());
        }
        let shift = crate::sync::require_active_cashier_for_order_create(
            conn,
            &scope.branch_id,
            &scope.terminal_id,
        )
        .map_err(owner_refusal)?;
        let opened: String = conn
            .query_row(
                "SELECT check_in_time FROM staff_shifts WHERE id=?1",
                [&shift.0],
                |row| row.get(0),
            )
            .map_err(guards::error)?;
        if chrono::DateTime::parse_from_rfc3339(&opened).is_err()
            || super::super::confirmed_payment_receipt::order_day_closed(
                conn,
                &scope.branch_id,
                &opened,
                &opened,
            )?
        {
            return Err("APP_COMMAND_DENIED: z".into());
        }
        let currency = crate::shifts::require_operating_currency(conn, &scope.branch_id)
            .map_err(owner_refusal)?;
        if crate::shifts::require_shift_operating_currency(conn, &shift.0).map_err(owner_refusal)?
            != currency
        {
            return Err(owner_refusal("SHIFT_CURRENCY_MISMATCH".into()));
        }
        if conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM parity_sync_queue WHERE record_id=?1 AND table_name IN ('orders','fiscal_submission'))
             OR EXISTS(SELECT 1 FROM print_jobs WHERE entity_id=?1 AND entity_type='kitchen_ticket')
             OR EXISTS(SELECT 1 FROM local_settings WHERE setting_category='fiscal_admission_owed' AND setting_key=?1)",
            [&id], |row| row.get::<_, bool>(0),
        ).map_err(guards::error)? {
            return Err(EFFECT.into());
        }

        let scope_json = scope_value(scope);
        let (items, ingredients, categories) =
            crate::menu::read_support_pickup_rows(conn, &scope_json).ok_or(EFFECT)?;
        let mut lines = Vec::new();
        let mut priced = Vec::new();
        let mut total = 0_i64;
        let requests = args(c)["lines"].as_array().ok_or(EFFECT)?;
        for request in requests {
            let item_id = request["menu_item_id"].as_str().ok_or(EFFECT)?;
            let item = match unique_row(&items, item_id) {
                Some(item) => item,
                None if crate::menu::support_non_menu_item(conn, item_id)
                    .map_err(guards::error)? =>
                {
                    return Err(UNSUPPORTED.into())
                }
                None => return Err(EFFECT.into()),
            };
            uuid::Uuid::parse_str(item_id).map_err(|_| EFFECT)?;
            let (line, verification) = price_line(request, item, &ingredients, &categories)?;
            total = total
                .checked_add(verification["total_minor"].as_i64().ok_or(EFFECT)?)
                .filter(|n| *n <= MAX_MINOR)
                .ok_or(EFFECT)?;
            lines.push(line);
            priced.push(verification);
        }
        require_no_offers(conn, &scope.branch_id, &lines)?;
        let order = json!({
            "order_id":id,"currency":currency,"total_minor":total,"lines":priced,
            "kitchen_ticket":crate::print::support_kitchen_ticket_enabled(conn).map_err(guards::error)?,
        });
        if !order_matches(args(c), &order) {
            return Err(EFFECT.into());
        }
        let payload = json!({
            "client_request_id":id, "items":lines, "order_type":"pickup", "status":"pending",
            "payment_status":"pending", "subtotal":major(total),"total_amount":major(total),
            "currency":currency,"organization_id":scope.organization_id,
            "branch_id":scope.branch_id,"terminal_id":scope.terminal_id,
        });
        // Catalog rows also carry stock and sync metadata. Only the quoted
        // prices enter the proof, including the catalog tier of a removal.
        let base_and_pickup_prices: Vec<_> = payload["items"]
            .as_array()
            .ok_or(EFFECT)?
            .iter()
            .map(|line| {
                let picks: Vec<_> = line["customizations"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|pick| &pick["ingredient"]["pickup_price"])
                    .collect();
                json!([line["basePrice"], picks])
            })
            .collect();
        let evidence = json!([
            scope_json,
            args(c),
            order,
            base_and_pickup_prices,
            "inactive"
        ]);
        Ok((id, Plan { payload, order }, evidence, None))
    }

    fn apply(
        conn: &Connection,
        _: &guards::Scope,
        c: &Command,
        plan: &Plan,
        approval: &BusinessApproval<'_>,
    ) -> Result<(Value, Value), String> {
        let id = plan.order["order_id"].as_str().ok_or(EFFECT)?;
        if order_exists(conn, id)? {
            return Err(EFFECT.into());
        }
        let vat =
            crate::sync::create_support_order_in_transaction(conn, &plan.payload, id, approval)
                .map_err(owner_refusal)?;
        let mut order = plan.order.clone();
        order["vat_minor"] = json!(vat);
        if !(0..=MAX_MINOR).contains(&vat) || !order_matches(args(c), &order) {
            return Err(EFFECT.into());
        }
        crate::fiscal::dispatcher::enqueue_for_support_create(conn, id).map_err(owner_refusal)?;
        if order["kitchen_ticket"] == true {
            crate::print::enqueue_support_kitchen_ticket(conn, id, &c.command_id)
                .map_err(owner_refusal)?;
        }
        let tax_breakdown: String = conn.query_row(
            "SELECT tax_breakdown FROM orders WHERE id=?1 AND staff_id IS NULL AND staff_shift_id IS NULL
               AND payment_status='pending' AND NOT EXISTS(SELECT 1 FROM order_payments WHERE order_id=?1)",
            [id], |row| row.get(0),
        ).map_err(guards::error)?;
        let vat = serde_json::from_str::<Value>(&tax_breakdown).map_err(|_| NOT_PROVEN)?;
        Ok((json!([]), json!({"order":order,"vat":vat})))
    }

    fn did_not_apply(conn: &Connection, scope: &guards::Scope, c: &Command, _: &Value) -> bool {
        order_exists(conn, &order_id(scope, c)).is_ok_and(|exists| !exists)
    }

    fn applied(
        conn: &Connection,
        scope: &guards::Scope,
        c: &Command,
        target: &str,
        evidence: &Value,
    ) -> Result<bool, String> {
        if target != order_id(scope, c)
            || evidence["order"]["order_id"] != target
            || !order_matches(args(c), &evidence["order"])
        {
            return Ok(false);
        }
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM orders WHERE id=?1 AND client_request_id=?1
              AND organization_id=?2 AND branch_id=?3 AND terminal_id=?4)",
            params![
                target,
                scope.organization_id,
                scope.branch_id,
                scope.terminal_id
            ],
            |row| row.get(0),
        )
        .map_err(guards::error)
    }

    fn notify(app: &tauri::AppHandle, order: &str, evidence: &Value) {
        if evidence["order"]["kitchen_ticket"] == true {
            crate::print::notify_print_queue_changed(app);
        }
        let db = app.state::<crate::db::DbState>();
        if let Ok(data) = crate::sync::get_order_by_id(&db, order) {
            let _ = crate::main_thread::emit("order_created", data);
        }
    }
}
