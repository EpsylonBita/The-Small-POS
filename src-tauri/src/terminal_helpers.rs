use crate::{api, db, storage};

pub(crate) trait TerminalEventSink {
    fn emit_json(&self, event: &str, payload: serde_json::Value);
}

impl<R: tauri::Runtime> TerminalEventSink for tauri::AppHandle<R> {
    fn emit_json(&self, event: &str, payload: serde_json::Value) {
        let _ = crate::main_thread::emit(event, payload);
    }
}

fn nested_value_str(v: &serde_json::Value, pointers: &[&str]) -> Option<String> {
    for pointer in pointers {
        if let Some(s) = v.pointer(pointer).and_then(|x| x.as_str()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn nested_value_bool(v: &serde_json::Value, pointers: &[&str]) -> Option<bool> {
    for pointer in pointers {
        if let Some(value) = v.pointer(pointer) {
            if let Some(flag) = value.as_bool() {
                return Some(flag);
            }
            if let Some(flag) = value.as_i64() {
                return Some(flag == 1);
            }
            if let Some(flag) = value.as_str() {
                let normalized = flag.trim().to_ascii_lowercase();
                if normalized == "true"
                    || normalized == "1"
                    || normalized == "yes"
                    || normalized == "on"
                {
                    return Some(true);
                }
                if normalized == "false"
                    || normalized == "0"
                    || normalized == "no"
                    || normalized == "off"
                {
                    return Some(false);
                }
            }
        }
    }
    None
}

fn nested_object_value(v: &serde_json::Value, pointers: &[&str]) -> Option<serde_json::Value> {
    for pointer in pointers {
        if let Some(value) = v.pointer(pointer) {
            if value.is_object() {
                return Some(value.clone());
            }
        }
    }
    None
}

fn nested_value_number_string(v: &serde_json::Value, pointers: &[&str]) -> Option<String> {
    for pointer in pointers {
        if let Some(value) = v.pointer(pointer) {
            if let Some(number) = value.as_f64() {
                if number.is_finite() {
                    return Some(number.to_string());
                }
            }
            if let Some(text) = value.as_str() {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

/// The server says the branch has NO value for `field`: `branch_info.<field>`
/// is present and null (or blank). An absent field means "not known" (an older
/// server, or a branch row read without that column) and keeps the cached
/// value, so only an explicit clear removes a receipt-header line.
fn branch_info_field_cleared(resp: &serde_json::Value, field: &str) -> bool {
    match resp.get("branch_info").and_then(|info| info.get(field)) {
        Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::String(text)) => text.trim().is_empty(),
        _ => false,
    }
}

pub(crate) fn extract_org_id_from_terminal_settings_response(
    resp: &serde_json::Value,
) -> Option<String> {
    crate::value_str(resp, &["organization_id"]).or_else(|| {
        nested_value_str(
            resp,
            &[
                "/settings/terminal/organization_id",
                "/settings/general/organization_id",
                "/terminal/organization_id",
                "/organization/id",
            ],
        )
    })
}

pub(crate) fn extract_branch_id_from_terminal_settings_response(
    resp: &serde_json::Value,
) -> Option<String> {
    crate::value_str(resp, &["branch_id"]).or_else(|| {
        nested_value_str(
            resp,
            &[
                "/settings/terminal/branch_id",
                "/terminal/branch_id",
                "/branch/id",
            ],
        )
    })
}

pub(crate) fn extract_ghost_mode_feature_from_terminal_settings_response(
    resp: &serde_json::Value,
) -> Option<bool> {
    if let Some(value) = resp.get("ghost_mode_feature_enabled") {
        if let Some(flag) = value.as_bool() {
            return Some(flag);
        }
        if let Some(flag) = value.as_i64() {
            return Some(flag == 1);
        }
        if let Some(flag) = value.as_str() {
            let normalized = flag.trim().to_ascii_lowercase();
            if normalized == "true"
                || normalized == "1"
                || normalized == "yes"
                || normalized == "on"
            {
                return Some(true);
            }
            if normalized == "false"
                || normalized == "0"
                || normalized == "no"
                || normalized == "off"
            {
                return Some(false);
            }
        }
    }

    nested_value_bool(
        resp,
        &[
            "/settings/terminal/ghost_mode_feature_enabled",
            "/terminal/ghost_mode_feature_enabled",
            "/terminal/enabled_features/ghost_mode",
            "/enabled_features/ghost_mode",
        ],
    )
}

fn is_local_only_setting_category(category: &str) -> bool {
    matches!(
        category.trim().to_ascii_lowercase().as_str(),
        "ui" | "hardware"
            | "peripherals"
            | "display"
            | "scanner"
            | "scale"
            | "printer"
            | "payment_terminal"
            | "system"
    )
}

fn is_syncable_system_setting(setting_key: &str) -> bool {
    matches!(
        setting_key.trim().to_ascii_lowercase().as_str(),
        "business_day_start_hour" | "business_day_start"
    )
}

fn is_local_only_terminal_setting(setting_key: &str) -> bool {
    matches!(
        setting_key.trim().to_ascii_lowercase().as_str(),
        "pin_set_at"
            | "pin_reset_handled_at"
            | "group_id"
            | "group_name"
            | "group_business_type"
            | "group_organization_id"
            | "group_branch_id"
            | "group_terminal_id"
            | "admin_dashboard_url"
            | "admin_url"
            | "display_brightness"
            | "screen_timeout"
            | "touch_sensitivity"
            | "audio_enabled"
            | "receipt_auto_print"
            | "auto_print_receipts"
            | "cash_drawer_enabled"
            | "barcode_scanner_enabled"
            | "customer_display_enabled"
            | "cash_drawer_port"
            | "barcode_scanner_port"
            | "card_reader_enabled"
            | "scale_enabled"
            | "scale_port"
            | "scale_baud_rate"
            | "scale_protocol"
            | "loyalty_card_reader"
            | "wifi_ssid"
            | "ethernet_enabled"
            | "display_connection_type"
            | "display_port"
            | "display_baud_rate"
            | "display_tcp_port"
            | "scanner_baud_rate"
    )
}

pub(crate) fn extract_terminal_type_from_terminal_settings_response(
    resp: &serde_json::Value,
) -> Option<String> {
    crate::value_str(resp, &["terminal_type"]).or_else(|| {
        nested_value_str(
            resp,
            &[
                "/settings/terminal/terminal_type",
                "/terminal/terminal_type",
                "/terminal/type",
            ],
        )
    })
}

pub(crate) fn extract_parent_terminal_id_from_terminal_settings_response(
    resp: &serde_json::Value,
) -> Option<String> {
    crate::value_str(resp, &["parent_terminal_id"]).or_else(|| {
        nested_value_str(
            resp,
            &[
                "/settings/terminal/parent_terminal_id",
                "/terminal/parent_terminal_id",
                "/terminal/parent/id",
            ],
        )
    })
}

pub(crate) fn extract_owner_terminal_id_from_terminal_settings_response(
    resp: &serde_json::Value,
) -> Option<String> {
    crate::value_str(resp, &["owner_terminal_id"]).or_else(|| {
        nested_value_str(
            resp,
            &[
                "/settings/terminal/owner_terminal_id",
                "/terminal/owner_terminal_id",
                "/terminal/owner/id",
            ],
        )
    })
}

pub(crate) fn extract_owner_terminal_db_id_from_terminal_settings_response(
    resp: &serde_json::Value,
) -> Option<String> {
    crate::value_str(resp, &["owner_terminal_db_id"]).or_else(|| {
        nested_value_str(
            resp,
            &[
                "/settings/terminal/owner_terminal_db_id",
                "/terminal/owner_terminal_db_id",
                "/terminal/owner/db_id",
            ],
        )
    })
}

pub(crate) fn extract_source_terminal_id_from_terminal_settings_response(
    resp: &serde_json::Value,
) -> Option<String> {
    crate::value_str(resp, &["source_terminal_id"]).or_else(|| {
        nested_value_str(
            resp,
            &[
                "/settings/terminal/source_terminal_id",
                "/terminal/source_terminal_id",
                "/terminal/source/id",
            ],
        )
    })
}

pub(crate) fn extract_source_terminal_db_id_from_terminal_settings_response(
    resp: &serde_json::Value,
) -> Option<String> {
    crate::value_str(resp, &["source_terminal_db_id"]).or_else(|| {
        nested_value_str(
            resp,
            &[
                "/settings/terminal/source_terminal_db_id",
                "/terminal/source_terminal_db_id",
                "/terminal/source/db_id",
            ],
        )
    })
}

pub(crate) fn extract_pos_operating_mode_from_terminal_settings_response(
    resp: &serde_json::Value,
) -> Option<String> {
    crate::value_str(resp, &["pos_operating_mode"]).or_else(|| {
        nested_value_str(
            resp,
            &[
                "/settings/terminal/pos_operating_mode",
                "/terminal/pos_operating_mode",
                "/branch/pos_operating_mode",
            ],
        )
    })
}

pub(crate) fn extract_enabled_features_from_terminal_settings_response(
    resp: &serde_json::Value,
) -> Option<serde_json::Value> {
    if let Some(value) = resp.get("enabled_features") {
        if value.is_object() {
            return Some(value.clone());
        }
    }

    nested_object_value(
        resp,
        &[
            "/settings/terminal/enabled_features",
            "/terminal/enabled_features",
        ],
    )
}

pub(crate) fn normalize_terminal_identity(value: Option<String>) -> Option<String> {
    value.and_then(|raw| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }

        let normalized = trimmed.to_ascii_lowercase();
        if matches!(
            normalized.as_str(),
            "default-terminal" | "default" | "terminal-001"
        ) {
            return None;
        }

        Some(trimmed.to_string())
    })
}

pub(crate) fn resolve_managed_terminal_identity(
    terminal_type: Option<&str>,
    pos_operating_mode: Option<&str>,
    owner_terminal_id: Option<&str>,
    source_terminal_id: Option<&str>,
) -> Option<String> {
    let owner = normalize_terminal_identity(owner_terminal_id.map(|value| value.to_string()));
    let source = normalize_terminal_identity(source_terminal_id.map(|value| value.to_string()));

    let owner = owner?;
    let source = source?;
    if owner != source {
        return None;
    }

    let terminal_type = terminal_type.unwrap_or("").trim().to_ascii_lowercase();
    let pos_operating_mode = pos_operating_mode.unwrap_or("").trim().to_ascii_lowercase();
    if matches!(terminal_type.as_str(), "main" | "primary")
        || matches!(pos_operating_mode.as_str(), "main_isolated" | "main")
    {
        return Some(owner);
    }

    None
}

fn setting_value_to_string(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::Null => None,
        serde_json::Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        serde_json::Value::Bool(flag) => Some(if *flag { "true" } else { "false" }.to_string()),
        serde_json::Value::Number(num) => Some(num.to_string()),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            serde_json::to_string(value).ok().and_then(|encoded| {
                let trimmed = encoded.trim().to_string();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed)
                }
            })
        }
    }
}

/// Credential-derived identity is captured before admission. Only this SQLite
/// preimage is consulted again while holding the writer (under the caller's lease).
pub(crate) struct TerminalScopeSnapshot {
    mirrors: std::collections::BTreeMap<String, Option<String>>,
    values: std::collections::BTreeMap<String, Option<String>>,
    folio_credentials: Option<[Option<String>; 2]>,
    canonical_terminal_fallback: Option<String>,
}

impl TerminalScopeSnapshot {
    const KEYS: &'static [&'static str] = &[
        "organization_id",
        "branch_id",
        "terminal_id",
        "owner_terminal_db_id",
        "owner_terminal_id",
        "parent_terminal_id",
        "source_terminal_id",
        "source_terminal_db_id",
        "terminal_type",
        "pos_operating_mode",
        "pos_api_key",
        "api_key",
    ];

    pub(crate) fn capture(conn: &rusqlite::Connection) -> Result<Self, String> {
        Self::capture_with(conn, |_, key| storage::get_credential(key))
    }

    pub(crate) fn capture_for_canonical(
        conn: &rusqlite::Connection,
        response: &serde_json::Value,
    ) -> Result<Self, String> {
        let mut captured = Self::capture(conn)?;
        fn has_folio(value: &serde_json::Value) -> bool {
            crate::hotel_folio::is_settlement(value)
                || match value {
                    serde_json::Value::Object(map) => map.values().any(has_folio),
                    serde_json::Value::Array(rows) => rows.iter().any(has_folio),
                    _ => false,
                }
        }
        if has_folio(response) {
            // Folio import has always required keyring authority, independently
            // of legacy mirrors. Preserve that stricter source before admission.
            captured.folio_credentials = Some([
                storage::get_credential("organization_id"),
                storage::get_credential("branch_id"),
            ]);
        }
        Ok(captured)
    }

    pub(crate) fn folio_credential(&self, key: &str) -> Option<&str> {
        self.folio_credentials.as_ref()?[usize::from(key == "branch_id")].as_deref()
    }

    pub(crate) fn capture_with(
        conn: &rusqlite::Connection,
        mut credential: impl FnMut(&rusqlite::Connection, &str) -> Option<String>,
    ) -> Result<Self, String> {
        if !conn.is_autocommit() {
            return Err("Terminal scope must be captured before write admission".into());
        }
        let mirrors = Self::read_mirrors(conn)?;
        let mut result = Self {
            values: mirrors.clone(),
            mirrors,
            folio_credentials: None,
            canonical_terminal_fallback: None,
        };
        for key in Self::KEYS {
            if result.values[*key].is_none() && !matches!(*key, "pos_api_key" | "api_key") {
                result.values.insert((*key).into(), credential(conn, key));
            }
        }
        if result.mirrors["terminal_id"].is_some() && result.canonical_terminal().is_none() {
            result.canonical_terminal_fallback =
                normalize_terminal_identity(credential(conn, "terminal_id"));
        }
        Ok(result)
    }

    pub(crate) fn from_mirrors(conn: &rusqlite::Connection) -> Self {
        let mirrors = Self::read_mirrors(conn).unwrap_or_else(|_| {
            Self::KEYS
                .iter()
                .map(|key| ((*key).to_owned(), None))
                .collect()
        });
        Self {
            values: mirrors.clone(),
            mirrors,
            folio_credentials: None,
            canonical_terminal_fallback: None,
        }
    }

    fn read_mirrors(
        conn: &rusqlite::Connection,
    ) -> Result<std::collections::BTreeMap<String, Option<String>>, String> {
        // One statement gives a coherent preimage and is dropped before any
        // credential read. Revalidation fails closed on an unreadable mirror.
        let mut mirrors: std::collections::BTreeMap<_, _> = Self::KEYS
            .iter()
            .map(|key| ((*key).to_owned(), None))
            .collect();
        let mut statement = conn.prepare("SELECT setting_key,setting_value FROM local_settings WHERE setting_category='terminal'").map_err(|e| e.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (key, value) = row.map_err(|e| e.to_string())?;
            if Self::KEYS.contains(&key.as_str()) {
                mirrors.insert(key, value);
            }
        }
        Ok(mirrors)
    }

    pub(crate) fn value(&self, key: &str) -> Option<String> {
        self.values.get(key).cloned().flatten()
    }

    pub(crate) fn canonical_terminal(&self) -> Option<String> {
        self.value("pos_api_key")
            .or_else(|| self.value("api_key"))
            .and_then(|raw| api::extract_terminal_id_from_connection_string(raw.trim()))
            .and_then(|value| normalize_terminal_identity(Some(value)))
            .or_else(|| {
                resolve_managed_terminal_identity(
                    self.mirrors["terminal_type"].as_deref(),
                    self.mirrors["pos_operating_mode"].as_deref(),
                    self.mirrors["owner_terminal_id"].as_deref(),
                    self.mirrors["source_terminal_id"].as_deref(),
                )
            })
            .or_else(|| normalize_terminal_identity(self.value("terminal_id")))
            .or_else(|| self.canonical_terminal_fallback.clone())
    }

    pub(crate) fn revalidate(&self, conn: &rusqlite::Connection) -> Result<(), String> {
        if self.mirrors != Self::read_mirrors(conn)? {
            return Err("Terminal scope changed before write admission".into());
        }
        Ok(())
    }
}

/// Persist the authenticated settings snapshot for offline rendering.
pub(crate) fn cache_terminal_settings_snapshot(
    db: &db::DbState,
    resp: &serde_json::Value,
) -> Result<Vec<String>, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let mirrored_scope = TerminalScopeSnapshot::from_mirrors(&conn);
    let (changes, mut updated) = terminal_settings_snapshot_plan(&conn, resp, &mirrored_scope)?;
    if changes.is_empty() {
        return Ok(updated);
    }
    let scope = TerminalScopeSnapshot::capture(&conn)?;
    let transaction = crate::db::immediate_transaction(&conn).map_err(|e| e.to_string())?;
    scope.revalidate(&transaction)?;
    // Re-plan DB-dependent deletions against the admitted snapshot.
    let (changes, fresh_updated) = terminal_settings_snapshot_plan(&transaction, resp, &scope)?;
    updated = fresh_updated;
    let old_shared_scope = crate::group_scope::SharedScope::read(&transaction);
    crate::group_scope::migrate_legacy_settings(&transaction)?;
    for (category, key, value) in changes {
        match value {
            Some(value) => db::set_setting(&transaction, &category, &key, &value)?,
            None => {
                db::delete_setting(&transaction, &category, &key)?;
            }
        }
    }
    crate::group_scope::adopt_legacy_queue_scope(&transaction, &old_shared_scope)?;
    crate::group_scope::cleanup_old_settings(&transaction)?;
    crate::group_scope::cleanup_old_loyalty_caches(&transaction)?;
    transaction.commit().map_err(|e| e.to_string())?;
    drop(conn);
    if let Some((url, Some(version))) = organization_logo(resp) {
        crate::print::refresh_cached_logo(url, version);
    }
    Ok(updated)
}

fn organization_logo(resp: &serde_json::Value) -> Option<(&str, Option<&str>)> {
    ["organization_branding", "organization"]
        .iter()
        .find_map(|key| {
            let org = resp.get(*key)?;
            let url = org.get("logo_url")?.as_str()?.trim();
            let version = org
                .get("logo_version")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty());
            (!url.is_empty()).then_some((url, version))
        })
}

pub(crate) fn heartbeat_logo(
    conn: &rusqlite::Connection,
    resp: &serde_json::Value,
) -> Result<(), String> {
    let Some((url, version)) = organization_logo(resp) else {
        return Ok(());
    };
    if db::get_setting(conn, "organization", "logo_url").as_deref() != Some(url)
        || db::get_setting(conn, "organization", "logo_version").as_deref() != version
    {
        let tx = db::immediate_transaction(conn).map_err(|e| e.to_string())?;
        db::set_setting(&tx, "organization", "logo_url", url)?;
        if let Some(version) = version {
            db::set_setting(&tx, "organization", "logo_version", version)?;
        } else {
            db::delete_setting(&tx, "organization", "logo_version")?;
        }
        tx.commit().map_err(|e| e.to_string())?;
    }
    if let Some(version) = version {
        crate::print::refresh_cached_logo(url, version);
    }
    Ok(())
}

fn plan_setting(
    changes: &mut SnapshotChanges,
    category: &str,
    key: &str,
    value: &str,
) -> Result<(), String> {
    changes.push((category.to_owned(), key.to_owned(), Some(value.to_owned())));
    Ok(())
}
fn plan_deletion(
    conn: &rusqlite::Connection,
    changes: &mut SnapshotChanges,
    category: &str,
    key: &str,
) -> bool {
    if db::get_setting(conn, category, key).is_none() {
        return false;
    }
    changes.push((category.to_owned(), key.to_owned(), None));
    true
}
fn plan_deletions(
    conn: &rusqlite::Connection,
    changes: &mut SnapshotChanges,
    keys: &[(&str, &str)],
    updated: &mut Vec<String>,
) -> Result<(), String> {
    for (category, key) in keys {
        if plan_deletion(conn, changes, category, key) {
            updated.push(format!("{category}.{key}"));
        }
    }
    Ok(())
}

type SnapshotChanges = Vec<(String, String, Option<String>)>;

fn terminal_settings_snapshot_plan(
    conn: &rusqlite::Connection,
    resp: &serde_json::Value,
    scope: &TerminalScopeSnapshot,
) -> Result<(SnapshotChanges, Vec<String>), String> {
    crate::group_scope::validate_group_payload(resp)?;
    let mut changes = Vec::new();
    let mut updated = Vec::new();
    // Only branch_info from the terminal-authenticated settings response owns the group.
    // Missing fields on an older server explicitly restore org-as-group compatibility.
    for (key, value) in [
        (
            "group_id",
            resp.pointer("/branch_info/group_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
        (
            "group_name",
            resp.pointer("/branch_info/group_name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
        (
            "group_business_type",
            resp.pointer("/branch_info/group_business_type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
        (
            "group_organization_id",
            scope.value("organization_id").unwrap_or_default(),
        ),
        (
            "group_branch_id",
            scope.value("branch_id").unwrap_or_default(),
        ),
        (
            "group_terminal_id",
            scope.value("terminal_id").unwrap_or_default(),
        ),
    ] {
        // A snapshot without branch_info (e.g. an empty maintenance payload) does
        // not speak for the group; an unchanged value needs no writer reservation.
        if resp.get("branch_info").is_none()
            || db::get_setting(conn, "terminal", key).as_deref() == Some(value.as_str())
        {
            continue;
        }
        plan_setting(&mut changes, "terminal", key, &value)?;
        updated.push(format!("terminal.{key}"));
    }

    if let Some(settings_obj) = resp.get("settings").and_then(|value| value.as_object()) {
        if let Some(terminal) = settings_obj.get("terminal") {
            if terminal.get("pin_reset_required").is_some()
                && terminal
                    .get("pin_reset_requested_at")
                    .and_then(|v| v.as_str())
                    .is_none()
                && plan_deletion(conn, &mut changes, "terminal", "pin_reset_requested_at")
            {
                updated.push("terminal.pin_reset_requested_at".to_string());
            }
        }
        for (category, category_values) in settings_obj {
            let normalized_category = category.trim().to_ascii_lowercase();
            if is_local_only_setting_category(category) && normalized_category != "system" {
                continue;
            }
            let Some(values_obj) = category_values.as_object() else {
                continue;
            };
            for (key, raw_value) in values_obj {
                if normalized_category == "local" && key == "pin_upload_pending" {
                    continue;
                }
                // A settings read started before setup can arrive after the local commit.
                if normalized_category == "terminal"
                    && key == "pin_reset_required"
                    && category_values["pin_reset_requested_at"]
                        .as_str()
                        .is_some_and(|request| {
                            db::get_setting(conn, "terminal", "pin_reset_handled_at").as_deref()
                                == Some(request)
                        })
                    && (raw_value == true || raw_value == "true")
                {
                    continue;
                }
                // Only the authenticated top-level country verdict may replace
                // monetary aliases. A legacy cached envelope must not overwrite
                // a previously validated offline snapshot with a manual choice.
                if (matches!(
                    normalized_category.as_str(),
                    "restaurant" | "organization" | "payment" | "terminal" | "general"
                ) && key == "currency")
                    || key.starts_with("hotel_timezone")
                    || key.starts_with("store_currency_")
                {
                    continue;
                }
                // Native repair state is keyring-only and renderer-opaque.  Do
                // this check independently of the server-supplied category so
                // a malformed settings payload cannot persist a plaintext
                // shadow under another local_settings namespace.
                if is_sensitive_setting_path(category, key) {
                    continue;
                }
                if normalized_category == "system" && !is_syncable_system_setting(key) {
                    continue;
                }
                if normalized_category == "terminal" && is_local_only_terminal_setting(key) {
                    continue;
                }
                // The owner's VAT rate decides the printed VAT. The server
                // sends an explicit null when it verified that no rate is
                // configured anywhere (absent means it could not tell), so a
                // null clears a rate cached earlier, e.g. the old 8.25
                // default every till received before 07/10/2026.
                if normalized_category
                    == crate::fiscal::receipt_vat::OWNER_VAT_RATE_SETTING_CATEGORY
                    && key == crate::fiscal::receipt_vat::OWNER_VAT_RATE_SETTING_KEY
                    && raw_value.is_null()
                {
                    if plan_deletion(conn, &mut changes, category, key) {
                        updated.push(format!("{category}.{key}"));
                    }
                    continue;
                }
                let Some(serialized) = setting_value_to_string(raw_value) else {
                    continue;
                };
                if normalized_category == "terminal"
                    && matches!(
                        key.as_str(),
                        "pin_reset_required" | "pin_reset_requested_at"
                    )
                    && db::get_setting(conn, category, key).as_deref() == Some(serialized.as_str())
                {
                    continue;
                }
                plan_setting(&mut changes, category, key, &serialized)?;
                updated.push(format!("{category}.{key}"));
            }
        }
    }

    // Hotel business dates use only the authenticated branch-location zone.
    // An unresolved branch verdict clears it; generic organisation settings cannot admit dates.
    if resp.get("branch_info").is_some() {
        let branch = scope.value("branch_id").unwrap_or_default();
        let zone = resp
            .pointer("/branch_info/timezone")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        plan_setting(&mut changes, "terminal", "hotel_timezone", zone)?;
        plan_setting(
            &mut changes,
            "terminal",
            "hotel_timezone_branch_id",
            &branch,
        )?;
        updated.extend([
            "terminal.hotel_timezone".to_string(),
            "terminal.hotel_timezone_branch_id".to_string(),
        ]);
    }

    // Country-derived currency is authoritative, including an explicit unknown.
    // Nulls normally leave settings untouched; doing that here would retain the
    // previous store's money unit after a country change or a failed country read.
    if let Some(available) = resp
        .get("store_currency_available")
        .and_then(serde_json::Value::as_bool)
    {
        for key in [
            "store_currency_branch_id",
            "store_currency_source",
            "store_currency_reason",
        ] {
            let value = resp
                .get(key)
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            plan_setting(&mut changes, "restaurant", key, value)?;
            updated.push(format!("restaurant.{key}"));
        }
        let code = resp
            .get("store_currency")
            .and_then(serde_json::Value::as_str)
            .and_then(crate::fiscal::payload_builder::normalize_currency_code);
        let available = available && code.is_some();
        plan_setting(
            &mut changes,
            "restaurant",
            "store_currency_available",
            if available { "true" } else { "false" },
        )?;
        updated.push("restaurant.store_currency_available".to_string());
        // Override legacy aliases too, so consumers cannot prefer stale org data.
        for category in [
            "restaurant",
            "organization",
            "payment",
            "terminal",
            "general",
        ] {
            plan_setting(
                &mut changes,
                category,
                "currency",
                if available {
                    code.as_deref().unwrap_or("")
                } else {
                    ""
                },
            )?;
            updated.push(format!("{category}.currency"));
        }
    }

    if let Some(org) = resp
        .get("organization_branding")
        .and_then(|value| value.as_object())
    {
        if let Some(name) = org
            .get("name")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            plan_setting(&mut changes, "organization", "name", name)?;
            updated.push("organization.name".to_string());
        }
    }
    if let Some((url, version)) = organization_logo(resp) {
        plan_setting(&mut changes, "organization", "logo_url", url)?;
        updated.push("organization.logo_url".to_string());
        if let Some(version) = version {
            plan_setting(&mut changes, "organization", "logo_version", version)?;
            updated.push("organization.logo_version".to_string());
        } else {
            plan_deletion(conn, &mut changes, "organization", "logo_version");
        }
    }

    if let Some(branch_name) =
        nested_value_str(resp, &["/branch_info/name", "/branch_info/display_name"])
    {
        plan_setting(&mut changes, "restaurant", "name", &branch_name)?;
        updated.push("restaurant.name".to_string());

        let branch_subtitle = nested_value_str(
            resp,
            &[
                "/branch_info/subtitle",
                "/branch_info/display_name",
                "/settings/restaurant/subtitle",
            ],
        )
        .unwrap_or_else(|| branch_name.clone());
        plan_setting(&mut changes, "restaurant", "subtitle", &branch_subtitle)?;
        updated.push("restaurant.subtitle".to_string());
    }

    if let Some(terminal_name) = nested_value_str(
        resp,
        &[
            "/terminal_name",
            "/terminal_info/name",
            "/settings/terminal/name",
            "/settings/terminal/display_name",
        ],
    ) {
        plan_setting(&mut changes, "terminal", "name", &terminal_name)?;
        updated.push("terminal.name".to_string());
    }

    if let Some(terminal_location) = nested_value_str(
        resp,
        &[
            "/terminal_location",
            "/terminal_info/location",
            "/settings/terminal/location",
        ],
    ) {
        plan_setting(&mut changes, "terminal", "location", &terminal_location)?;
        updated.push("terminal.location".to_string());
    }

    // Persist explicit terminal fallbacks for printing paths.
    if let Some(store_name) = nested_value_str(
        resp,
        &[
            "/settings/restaurant/name",
            "/settings/terminal/store_name",
            "/branch_info/name",
            "/branch_info/display_name",
            "/organization_branding/name",
        ],
    ) {
        plan_setting(&mut changes, "terminal", "store_name", &store_name)?;
        updated.push("terminal.store_name".to_string());
    }
    if let Some(store_address) = nested_value_str(
        resp,
        &[
            "/settings/restaurant/address",
            "/settings/terminal/store_address",
            "/branch_info/address",
            "/organization_branding/address",
        ],
    ) {
        // Compose "address, city" if branch_info provides both.
        let city = nested_value_str(resp, &["/branch_info/city"]);
        let full_address = if let Some(city) = city.as_deref().filter(|c| !c.is_empty()) {
            if store_address.contains(city) {
                store_address.clone()
            } else {
                format!("{store_address}, {city}")
            }
        } else {
            store_address
        };
        plan_setting(&mut changes, "restaurant", "address", &full_address)?;
        plan_setting(&mut changes, "terminal", "store_address", &full_address)?;
        updated.push("restaurant.address".to_string());
    } else if branch_info_field_cleared(resp, "address") {
        // The owner cleared the branch address and nothing else supplies one:
        // the receipt header loses it too, instead of printing the old one.
        plan_deletions(
            conn,
            &mut changes,
            &[("restaurant", "address"), ("terminal", "store_address")],
            &mut updated,
        )?;
    }
    if let Some(store_phone) = nested_value_str(
        resp,
        &[
            "/settings/restaurant/phone",
            "/settings/terminal/store_phone",
            "/branch_info/phone",
            "/organization_branding/phone",
        ],
    ) {
        plan_setting(&mut changes, "restaurant", "phone", &store_phone)?;
        plan_setting(&mut changes, "terminal", "store_phone", &store_phone)?;
        updated.push("restaurant.phone".to_string());
    } else if branch_info_field_cleared(resp, "phone") {
        plan_deletions(
            conn,
            &mut changes,
            &[("restaurant", "phone"), ("terminal", "store_phone")],
            &mut updated,
        )?;
    }

    // The branch's ISO-3166 country, resolved server-side from the branch row
    // (`shared/services/branch-phone-country.ts`). It is the terminal's only
    // authoritative context for normalizing a national customer phone number
    // such as "6912345678". The server omits the field when the branch has no
    // country this platform recognises, and the absence is meaningful: the
    // replay then refuses to guess instead of binding the customer to a
    // country nobody chose. Only ever written from an explicit server value —
    // a missing field leaves whatever was cached before untouched rather than
    // clearing it, so a transient partial payload cannot strand a working
    // terminal.
    if let Some(phone_country) = nested_value_str(
        resp,
        &[
            "/branch_info/phone_country_code",
            "/settings/restaurant/phone_country_code",
        ],
    ) {
        let normalized = phone_country.trim().to_ascii_uppercase();
        if normalized.len() == 2 && normalized.chars().all(|ch| ch.is_ascii_alphabetic()) {
            plan_setting(
                &mut changes,
                "restaurant",
                "phone_country_code",
                &normalized,
            )?;
            updated.push("restaurant.phone_country_code".to_string());
        }
    }
    if let Some(latitude) = nested_value_number_string(
        resp,
        &[
            "/settings/restaurant/latitude",
            "/settings/terminal/store_latitude",
            "/branch_info/latitude",
        ],
    ) {
        plan_setting(&mut changes, "restaurant", "latitude", &latitude)?;
        plan_setting(&mut changes, "terminal", "store_latitude", &latitude)?;
        updated.push("restaurant.latitude".to_string());
    }
    if let Some(longitude) = nested_value_number_string(
        resp,
        &[
            "/settings/restaurant/longitude",
            "/settings/terminal/store_longitude",
            "/branch_info/longitude",
        ],
    ) {
        plan_setting(&mut changes, "restaurant", "longitude", &longitude)?;
        plan_setting(&mut changes, "terminal", "store_longitude", &longitude)?;
        updated.push("restaurant.longitude".to_string());
    }

    if let Some(delivery_fee) = nested_value_number_string(resp, &["/branch_info/delivery_fee"]) {
        plan_setting(&mut changes, "delivery", "delivery_fee", &delivery_fee)?;
        updated.push("delivery.delivery_fee".to_string());
    }

    // Branch tax_id → organization.vat_number (for receipt header).
    // Falls back to organization_branding.vat_number when branch lacks tax_id.
    if let Some(tax_id) = nested_value_str(
        resp,
        &["/branch_info/tax_id", "/organization_branding/vat_number"],
    ) {
        plan_setting(&mut changes, "organization", "vat_number", &tax_id)?;
        updated.push("organization.vat_number".to_string());
    } else if branch_info_field_cleared(resp, "tax_id") {
        plan_deletions(
            conn,
            &mut changes,
            &[("organization", "vat_number")],
            &mut updated,
        )?;
    }

    // Branch tax_office → organization.tax_office (for receipt header).
    if let Some(tax_office) = nested_value_str(resp, &["/branch_info/tax_office"]) {
        plan_setting(&mut changes, "organization", "tax_office", &tax_office)?;
        updated.push("organization.tax_office".to_string());
    } else if branch_info_field_cleared(resp, "tax_office") {
        plan_deletions(
            conn,
            &mut changes,
            &[("organization", "tax_office")],
            &mut updated,
        )?;
    }

    Ok((changes, updated))
}

pub(crate) fn credential_key_for_terminal_setting(setting_key: &str) -> Option<&'static str> {
    match setting_key {
        "terminal_id" => Some("terminal_id"),
        "pos_api_key" => Some("pos_api_key"),
        "admin_dashboard_url" | "admin_url" => Some("admin_dashboard_url"),
        "branch_id" => Some("branch_id"),
        "organization_id" => Some("organization_id"),
        "business_type" => Some("business_type"),
        "supabase_url" => Some("supabase_url"),
        "supabase_anon_key" => Some("supabase_anon_key"),
        "ghost_mode_feature_enabled" => Some("ghost_mode_feature_enabled"),
        _ => None,
    }
}

pub(crate) fn is_sensitive_terminal_setting(setting_key: &str) -> bool {
    let key = setting_key.trim().to_ascii_lowercase();
    let compact_key = key.replace('_', "");
    matches!(
        key.as_str(),
        "pos_api_key"
            | "supabase_anon_key"
            | "service_role_key"
            | "supabase_service_role_key"
            | "supabase_service_key"
            | "jwt_secret"
            | "supabase_jwt_secret"
            | "admin_api_token"
            | "access_token"
            | "refresh_token"
            | "client_secret"
            | "simple_pin"
            | "repair_queue_aes_key_v1"
            | "repair_scope_v1"
            | "repair_entitlement_v1"
            | "repair_actor_attestation_v1"
            | "repair_scope_transition_journal_v1"
    ) || key.contains("service_role")
        || key.ends_with("_secret")
        || key.ends_with("_token")
        || compact_key.contains("pinhash")
        || compact_key.contains("pinverifier")
        || compact_key.contains("pinfastverifier")
}

pub(crate) fn is_protected_terminal_setting(setting_key: &str) -> bool {
    let key = setting_key.trim().to_ascii_lowercase();
    matches!(
        key.as_str(),
        "terminal_id"
            | "organization_id"
            | "branch_id"
            | "admin_dashboard_url"
            | "admin_url"
            | "pos_api_key"
            | "api_key"
            | "connection_string"
            | "terminal_connection_string"
            | "pos_connection_string"
            | "pos_session"
    ) || is_sensitive_terminal_setting(&key)
}

pub(crate) fn is_sensitive_setting_path(category: &str, setting_key: &str) -> bool {
    if category
        .trim()
        .to_ascii_lowercase()
        .contains("cafe_lan_pair_v1:")
        || setting_key
            .trim()
            .to_ascii_lowercase()
            .contains("cafe_lan_pair_v1:")
        || category
            .trim()
            .to_ascii_lowercase()
            .contains("cafe_lan_pairs_v1")
        || setting_key
            .trim()
            .to_ascii_lowercase()
            .contains("cafe_lan_pairs_v1")
        || crate::storage::is_hosted_staff_session_key(category)
        || crate::storage::is_hosted_staff_session_key(setting_key)
    {
        return true;
    }
    category
        .split('.')
        .chain(setting_key.split('.'))
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .any(is_protected_terminal_setting)
}

pub(crate) fn scrub_sensitive_local_settings(db: &db::DbState) {
    let _ = scrub_sensitive_local_settings_checked(db);
}

fn sensitive_local_rows(conn: &rusqlite::Connection) -> Result<Vec<(String, String)>, String> {
    Ok({
        let mut statement = conn
            .prepare("SELECT setting_category, setting_key FROM local_settings")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?
            .into_iter()
            .filter(|(category, key)| {
                // These are the native login verifiers, not credential shadows.
                !(category == "staff"
                    && matches!(key.as_str(), "admin_pin_hash" | "staff_pin_hash"))
                    && is_sensitive_setting_path(category, key)
            })
            .collect::<Vec<_>>()
    })
}

pub(crate) fn scrub_sensitive_local_settings_checked(db: &db::DbState) -> Result<(), String> {
    let conn = db.conn.lock().map_err(|error| error.to_string())?;
    if sensitive_local_rows(&conn)?.is_empty() {
        return Ok(());
    }
    let transaction = crate::db::immediate_transaction(&conn).map_err(|error| error.to_string())?;
    for (category, key) in sensitive_local_rows(&transaction)? {
        transaction
            .execute(
                "DELETE FROM local_settings WHERE setting_category = ?1 AND setting_key = ?2",
                rusqlite::params![category, key],
            )
            .map_err(|error| error.to_string())?;
    }
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(())
}

/// Clear terminal metadata that is derived from a successful admin settings
/// sync. When the operator saves a new connection code, stale values from the
/// previous org must not participate in terminal identity reconciliation.
#[cfg(test)]
pub(crate) fn clear_derived_terminal_context_checked(db: &db::DbState) -> Result<(), String> {
    const DERIVED_CREDENTIAL_KEYS: &[&str] = &[
        "business_type",
        "supabase_url",
        "supabase_anon_key",
        "ghost_mode_feature_enabled",
    ];
    const DERIVED_LOCAL_SETTING_KEYS: &[&str] = &[
        "business_type",
        "supabase_url",
        "supabase_anon_key",
        "ghost_mode_feature_enabled",
        "terminal_type",
        "parent_terminal_id",
        "parent_terminal_db_id",
        "owner_terminal_id",
        "owner_terminal_db_id",
        "source_terminal_id",
        "source_terminal_db_id",
        "pos_operating_mode",
        "enabled_features",
        "repair_queue_aes_key_v1",
        "repair_scope_v1",
        "repair_entitlement_v1",
        "repair_actor_attestation_v1",
    ];

    for key in DERIVED_CREDENTIAL_KEYS {
        storage::delete_credential(key)?;
    }

    let conn = db.conn.lock().map_err(|error| error.to_string())?;
    for key in DERIVED_LOCAL_SETTING_KEYS {
        db::delete_setting(&conn, "terminal", key)?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn clear_derived_terminal_context(db: &db::DbState) {
    let _ = clear_derived_terminal_context_checked(db);
}

pub(crate) fn read_local_setting(db: &db::DbState, category: &str, key: &str) -> Option<String> {
    let conn = db.conn.lock().ok()?;
    db::get_setting(&conn, category, key)
}

pub(crate) fn resolve_canonical_local_terminal_identity(db: &db::DbState) -> Option<String> {
    let conn = db.conn.lock().ok()?;
    resolve_canonical_terminal_identity_in_connection(&conn)
}

pub(crate) fn resolve_canonical_terminal_identity_in_connection(
    conn: &rusqlite::Connection,
) -> Option<String> {
    db::get_setting(conn, "terminal", "pos_api_key")
        .or_else(|| db::get_setting(conn, "terminal", "api_key"))
        .and_then(|raw| api::extract_terminal_id_from_connection_string(raw.trim()))
        .and_then(|value| normalize_terminal_identity(Some(value)))
        .or_else(|| {
            resolve_managed_terminal_identity(
                db::get_setting(conn, "terminal", "terminal_type").as_deref(),
                db::get_setting(conn, "terminal", "pos_operating_mode").as_deref(),
                db::get_setting(conn, "terminal", "owner_terminal_id").as_deref(),
                db::get_setting(conn, "terminal", "source_terminal_id").as_deref(),
            )
        })
        .or_else(|| normalize_terminal_identity(db::get_setting(conn, "terminal", "terminal_id")))
        .or_else(|| normalize_terminal_identity(storage::get_credential("terminal_id")))
}

pub(crate) fn reconcile_terminal_identity_from_local_sources(db: &db::DbState) -> Option<String> {
    resolve_canonical_local_terminal_identity(db)
}

#[cfg(test)]
fn normalized_keyring_credential(credential_key: &str) -> Option<String> {
    let value = storage::get_credential(credential_key)?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    let normalized = if credential_key == "admin_dashboard_url" {
        api::normalize_admin_url(trimmed)
    } else {
        trimmed.to_string()
    };

    if normalized.trim().is_empty() {
        None
    } else {
        Some(normalized)
    }
}

#[cfg(test)]
fn keyring_matches_expected_value(credential_key: &str, expected_value: &str) -> bool {
    normalized_keyring_credential(credential_key).as_deref() == Some(expected_value)
}

#[cfg(test)]
fn local_terminal_setting_is_purge_safe(setting_key: &str, raw_value: &str) -> bool {
    let trimmed = raw_value.trim();
    if trimmed.is_empty() {
        return false;
    }

    match setting_key {
        "terminal_id" => {
            if trimmed == "terminal-001" {
                return false;
            }
            keyring_matches_expected_value("terminal_id", trimmed)
        }
        "pos_api_key" => {
            let expected_api_key = api::extract_api_key_from_connection_string(trimmed)
                .unwrap_or_else(|| trimmed.to_string());
            if expected_api_key.trim().is_empty()
                || !keyring_matches_expected_value("pos_api_key", expected_api_key.trim())
            {
                return false;
            }

            if let Some(decoded_tid) = api::extract_terminal_id_from_connection_string(trimmed)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
            {
                if decoded_tid == "terminal-001"
                    || !keyring_matches_expected_value("terminal_id", &decoded_tid)
                {
                    return false;
                }
            }

            if let Some(decoded_url) = api::extract_admin_url_from_connection_string(trimmed)
                .map(|value| api::normalize_admin_url(&value))
                .filter(|value| !value.is_empty())
            {
                if !keyring_matches_expected_value("admin_dashboard_url", &decoded_url) {
                    return false;
                }
            }

            true
        }
        "admin_dashboard_url" | "admin_url" => {
            let normalized = api::normalize_admin_url(trimmed);
            !normalized.is_empty()
                && keyring_matches_expected_value("admin_dashboard_url", &normalized)
        }
        _ => keyring_matches_expected_value(setting_key, trimmed),
    }
}

/// Delete plaintext credential rows from `local_settings` once the OS keyring
/// holds an equivalent value. Runs after `hydrate_terminal_credentials_from_local_settings`
/// to retire the legacy plaintext fallback — the OS keyring (DPAPI-backed on
/// Windows via the `keyring` crate) becomes the sole source of truth.
///
/// Safety: we only delete a row if `storage::get_credential` returns a
/// non-empty value for that key. If a hydration failed (e.g., keyring write
/// error), the plaintext row is preserved so the next boot can retry.
///
/// `terminal_id` has an extra guard: we never purge if the value is the
/// generic placeholder `"terminal-001"` that `hydrate` explicitly ignores,
/// so we match that skip here too.
#[cfg(test)]
pub(crate) fn purge_hydrated_terminal_credentials_from_local_settings(db: &db::DbState) {
    // Credential keys that map 1:1 between `local_settings` (category='terminal')
    // and the OS keyring. Mirrors the `mappings` in
    // `hydrate_terminal_credentials_from_local_settings`.
    const CREDENTIAL_KEYS: &[&str] = &[
        "terminal_id",
        "pos_api_key",
        "admin_dashboard_url",
        "branch_id",
        "organization_id",
        "business_type",
        "supabase_url",
        "supabase_anon_key",
        "ghost_mode_feature_enabled",
        // legacy alias kept in sync by the hydrate function
        "admin_url",
    ];

    let conn = match db.conn.lock() {
        Ok(c) => c,
        Err(_) => return,
    };

    for key in CREDENTIAL_KEYS {
        let local_value = match db::get_setting(&conn, "terminal", key) {
            Some(v) => v,
            None => continue,
        };
        if !local_terminal_setting_is_purge_safe(key, &local_value) {
            continue;
        }
        match db::delete_setting(&conn, "terminal", key) {
            Ok(rows) if rows > 0 => {
                tracing::info!(
                    target: "credentials.purge",
                    key = %key,
                    "Deleted plaintext credential from local_settings (keyring is authoritative)"
                );
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(
                    target: "credentials.purge",
                    key = %key,
                    error = %e,
                    "Failed to delete plaintext credential row"
                );
            }
        }
    }
}

pub(crate) fn hydrate_terminal_credentials_from_local_settings(db: &db::DbState) {
    // Ordinary runtime hydration is intentionally read-only. Legacy plaintext
    // mirrors may inform compatibility reads, but only the canonical checked
    // publisher may adopt them into managed keyring state.
    for setting_key in ["business_type", "ghost_mode_feature_enabled"] {
        let _ = read_local_setting(db, "terminal", setting_key);
    }
}

fn extract_terminal_auth_failure_json(error: &str) -> Option<serde_json::Value> {
    let trimmed = error.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(trimmed) {
            return Some(parsed);
        }
    }

    if let Some(marker_index) = trimmed.find("):") {
        let candidate = trimmed[(marker_index + 2)..].trim_start_matches(':').trim();
        if candidate.starts_with('{') || candidate.starts_with('[') {
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(candidate) {
                return Some(parsed);
            }
        }
    }

    None
}

pub(crate) fn terminal_auth_failure_code(error: &str) -> Option<String> {
    extract_terminal_auth_failure_json(error).and_then(|payload| {
        payload
            .get("code")
            .and_then(|value| value.as_str())
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty())
    })
}

pub(crate) fn terminal_auth_failure_requested_terminal_id(error: &str) -> Option<String> {
    extract_terminal_auth_failure_json(error).and_then(|payload| {
        payload
            .get("terminalId")
            .or_else(|| payload.get("terminal_id"))
            .and_then(|value| value.as_str())
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    })
}

pub(crate) fn terminal_auth_failure_source(error: &str) -> Option<String> {
    extract_terminal_auth_failure_json(error).and_then(|payload| {
        payload
            .get("authSource")
            .or_else(|| payload.get("auth_source"))
            .and_then(|value| value.as_str())
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty())
    })
}

pub(crate) fn terminal_auth_failure_terminal_active(error: &str) -> Option<bool> {
    extract_terminal_auth_failure_json(error).and_then(|payload| {
        payload
            .get("terminalActive")
            .or_else(|| payload.get("terminal_active"))
            .and_then(|value| {
                value
                    .as_bool()
                    .or_else(|| value.as_i64().map(|flag| flag == 1))
                    .or_else(|| {
                        value.as_str().and_then(|flag| {
                            match flag.trim().to_ascii_lowercase().as_str() {
                                "true" | "1" | "yes" | "on" => Some(true),
                                "false" | "0" | "no" | "off" => Some(false),
                                _ => None,
                            }
                        })
                    })
            })
    })
}

pub(crate) fn is_terminal_auth_failure(error: &str) -> bool {
    if let Some(code) = terminal_auth_failure_code(error) {
        return matches!(
            code.as_str(),
            "terminal_not_found"
                | "terminal_inactive"
                | "invalid_terminal_api_key"
                | "terminal_identity_mismatch"
                | "per_terminal_auth_required"
                | "missing_terminal_id"
        );
    }

    let lower = error.to_lowercase();
    lower.contains("invalid api key for terminal")
        || lower.contains("terminal identity mismatch")
        || lower.contains("per-terminal authentication required")
        || lower.contains("missing terminal_id")
        || lower.contains("api key is invalid or expired")
        || lower.contains("terminal not authorized")
        || lower.contains("terminal not found or inactive")
        || lower.contains("terminal is inactive")
}

/// True when an `admin_fetch` error is the admin API's uniform
/// module-acquisition denial (THE-306 gating sweep):
/// `403 {"error":"MODULE_REQUIRED","missingModules":[...]}`.
/// `admin_fetch` folds the JSON `error` field into its message as
/// `"MODULE_REQUIRED (HTTP 403): ..."`, so a marker check is stable across
/// both the message prefix and the echoed body.
pub(crate) fn is_module_required_error(error: &str) -> bool {
    error.contains("MODULE_REQUIRED")
}

pub(crate) fn terminal_access_reset_reason(error: &str) -> &'static str {
    if let Some(code) = terminal_auth_failure_code(error) {
        return match code.as_str() {
            "terminal_not_found" => "terminal_deleted",
            "terminal_inactive" => "terminal_inactive",
            "invalid_terminal_api_key" | "terminal_identity_mismatch" => {
                "invalid_terminal_credentials"
            }
            _ => "invalid_terminal_credentials",
        };
    }

    let lower = error.to_lowercase();
    if lower.contains("terminal is inactive") {
        "terminal_inactive"
    } else {
        "invalid_terminal_credentials"
    }
}

pub(crate) fn handle_invalid_terminal_credentials(
    db: &db::DbState,
    state: &crate::sync::SyncState,
    app: &impl TerminalEventSink,
    source: &str,
    error: &str,
    revision: u64,
) {
    if crate::sync::terminal_auth_failure_requires_reset(error) {
        crate::sync::handle_terminal_auth_failure_from_sync(state, app, source, error, revision);
    } else {
        crate::sync::handle_soft_terminal_auth_failure(db, state, app, source, error, revision);
    }
}

pub(crate) fn emit_terminal_auth_paused(
    app: &impl TerminalEventSink,
    source: &str,
    error: &str,
    requested_terminal_id: Option<&str>,
    canonical_terminal_id: Option<&str>,
) {
    let auth_code = terminal_auth_failure_code(error);
    let reason = match auth_code.as_deref() {
        Some("terminal_identity_mismatch") => "terminal_identity_out_of_sync",
        Some("terminal_not_found") => "terminal_identity_out_of_sync",
        _ => "remote_auth_paused",
    };

    let _ = (requested_terminal_id, canonical_terminal_id);
    let bounded_source = match source {
        "settings_update_terminal_credentials"
        | "settings_refresh_terminal_config"
        | "admin_sync_terminal_config"
        | "startup"
        | "sync" => source,
        _ => "terminal_auth",
    };

    app.emit_json(
        "terminal_auth_paused",
        serde_json::json!({
            "reason": reason,
            "source": bounded_source,
            "errorCode": auth_code.unwrap_or_else(|| "terminal_auth_paused".to_string()),
        }),
    );
}

pub(crate) fn mask_terminal_id(terminal_id: &str) -> String {
    let trimmed = terminal_id.trim();
    if trimmed.is_empty() {
        return "unknown".to_string();
    }
    let suffix: String = trimmed
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<char>>()
        .into_iter()
        .rev()
        .collect();
    format!("***{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use serial_test::serial;
    use std::path::PathBuf;
    use std::sync::Mutex;

    fn test_db() -> db::DbState {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )
        .expect("pragma setup");
        db::run_migrations_for_test(&conn);
        db::DbState {
            conn: Mutex::new(conn),
            db_path: PathBuf::from(":memory:"),
        }
    }

    struct CredentialCleanupGuard {
        _keyring: crate::tests::fake_keyring::Guard,
    }

    fn credential_guard() -> CredentialCleanupGuard {
        CredentialCleanupGuard {
            _keyring: crate::tests::fake_keyring::install_empty(),
        }
    }

    fn set_terminal_setting(db: &db::DbState, key: &str, value: &str) {
        let conn = db.conn.lock().expect("lock db");
        db::set_setting(&conn, "terminal", key, value).expect("store terminal setting");
    }

    #[test]
    fn native_repair_state_keys_are_renderer_sensitive_by_default() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        for key in [
            crate::storage::KEY_REPAIR_QUEUE_AES_KEY_V1,
            crate::storage::KEY_REPAIR_SCOPE_V1,
            crate::storage::KEY_REPAIR_ENTITLEMENT_V1,
        ] {
            assert!(
                is_sensitive_terminal_setting(key),
                "generic renderer settings surfaces must deny {key}"
            );
        }
    }

    #[test]
    fn owner_vat_rate_null_clears_the_cached_rate_and_absent_keeps_it() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let read = |db: &db::DbState| {
            let conn = db.conn.lock().unwrap();
            (
                db::get_setting(&conn, "tax", "default_tax_rate"),
                db::get_setting(&conn, "tax", "vat_default_category_code"),
                db::get_setting(&conn, "tax", "vat_region_profile"),
            )
        };
        // Every till cached the old 8.25 default before 07/10/2026.
        cache_terminal_settings_snapshot(
            &db,
            &serde_json::json!({"settings": {"tax": {
                "default_tax_rate": 8.25, "tax_inclusive": true,
                "vat_default_category_code": "gr_standard_24", "vat_region_profile": "mainland"
            }}}),
        )
        .unwrap();
        assert_eq!(read(&db).0.as_deref(), Some("8.25"));
        // Absent: the server could not tell; the cached values stay.
        cache_terminal_settings_snapshot(
            &db,
            &serde_json::json!({"settings": {"tax": {"tax_inclusive": true}}}),
        )
        .unwrap();
        assert_eq!(read(&db).0.as_deref(), Some("8.25"));
        cache_terminal_settings_snapshot(&db, &serde_json::json!({})).unwrap();
        assert_eq!(read(&db).0.as_deref(), Some("8.25"));
        // An explicit null: no rate is configured anywhere.
        let updated = cache_terminal_settings_snapshot(
            &db,
            &serde_json::json!({"settings": {"tax": {"default_tax_rate": null, "tax_inclusive": true}}}),
        )
        .unwrap();
        assert!(updated.contains(&"tax.default_tax_rate".to_string()));
        let (rate, category, region) = read(&db);
        assert_eq!(rate, None);
        assert_eq!(category.as_deref(), Some("gr_standard_24"));
        assert_eq!(region.as_deref(), Some("mainland"));
        // the shop's 0 is a configured rate and is kept as such.
        cache_terminal_settings_snapshot(
            &db,
            &serde_json::json!({"settings": {"tax": {"default_tax_rate": 0}}}),
        )
        .unwrap();
        assert_eq!(read(&db).0.as_deref(), Some("0"));
    }

    #[test]
    fn till_screen_only_changed_reset_keys_notify_login() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let mut response = serde_json::json!({"settings":{"terminal":{
            "pin_reset_required":true,"pin_reset_requested_at":"2026-12-25T12:00:00Z"
        }}});
        let changed = |payload: &serde_json::Value| {
            cache_terminal_settings_snapshot(&db, payload)
                .unwrap()
                .into_iter()
                .filter(|key| key.starts_with("terminal.pin_reset_"))
                .count()
        };
        assert_eq!(changed(&response), 2);
        assert_eq!(changed(&response), 0);
        response["settings"]["terminal"]["pin_reset_requested_at"] =
            serde_json::json!("2026-12-25T13:00:00Z");
        assert_eq!(changed(&response), 1);
    }

    #[test]
    fn till_screen_undated_reset_does_not_inherit_a_cached_request() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        set_terminal_setting(&db, "pin_set_at", "local");
        set_terminal_setting(&db, "pin_reset_requested_at", "2026-12-25T12:00:00Z");
        cache_terminal_settings_snapshot(
            &db,
            &serde_json::json!({"settings":{"terminal":{"pin_reset_required":true,"pin_set_at":"remote"}}}),
        )
        .unwrap();
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            db::get_setting(&conn, "terminal", "pin_reset_requested_at"),
            None
        );
        assert_eq!(
            db::get_setting(&conn, "terminal", "pin_set_at").as_deref(),
            Some("local")
        );
    }

    #[test]
    fn hotel_timezone_snapshot_comes_only_from_branch_location() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        set_terminal_setting(&db, "branch_id", "hotel-branch");
        cache_terminal_settings_snapshot(
            &db,
            &serde_json::json!({"branch_info":{"timezone":"Europe/Athens"}}),
        )
        .unwrap();
        {
            let conn = db.conn.lock().unwrap();
            assert_eq!(
                db::get_setting(&conn, "terminal", "hotel_timezone").as_deref(),
                Some("Europe/Athens")
            );
            assert_eq!(
                db::get_setting(&conn, "terminal", "hotel_timezone_branch_id").as_deref(),
                Some("hotel-branch")
            );
        }
        cache_terminal_settings_snapshot(
            &db,
            &serde_json::json!({"settings":{"terminal":{"hotel_timezone":"America/New_York"}}}),
        )
        .unwrap();
        {
            let conn = db.conn.lock().unwrap();
            assert_eq!(
                db::get_setting(&conn, "terminal", "hotel_timezone").as_deref(),
                Some("Europe/Athens")
            );
        }
        cache_terminal_settings_snapshot(&db, &serde_json::json!({"branch_info":{}})).unwrap();
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            db::get_setting(&conn, "terminal", "hotel_timezone").as_deref(),
            Some("")
        );
    }

    #[test]
    fn country_currency_snapshot_replaces_stale_aliases_and_persists_unknown() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        set_terminal_setting(&db, "branch_id", "branch-ch");
        let response = serde_json::json!({
            "store_currency_available": true,
            "store_currency": "CHF",
            "store_currency_branch_id": "branch-ch",
            "store_currency_source": "branch_country",
            "store_currency_reason": null,
            "settings": {"organization": {"currency": "EUR"}, "restaurant": {"currency": "USD"}}
        });
        cache_terminal_settings_snapshot(&db, &response).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            assert_eq!(
                crate::fiscal::payload_builder::resolve_store_currency_code(&conn).as_deref(),
                Some("CHF")
            );
            assert_eq!(
                db::get_setting(&conn, "organization", "currency").as_deref(),
                Some("CHF")
            );
        }
        // An ordinary offline/legacy envelope cannot erase a validated same-branch snapshot.
        cache_terminal_settings_snapshot(&db, &serde_json::json!({})).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            assert_eq!(
                crate::fiscal::payload_builder::resolve_store_currency_code(&conn).as_deref(),
                Some("CHF")
            );
        }
        let mut unknown = response;
        unknown["store_currency_available"] = serde_json::json!(false);
        unknown["store_currency"] = serde_json::Value::Null;
        unknown["store_currency_reason"] = serde_json::json!("STORE_COUNTRY_UNRESOLVED");
        cache_terminal_settings_snapshot(&db, &unknown).unwrap();
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            crate::fiscal::payload_builder::resolve_store_currency_code(&conn),
            None
        );
        assert_eq!(
            db::get_setting(&conn, "restaurant", "currency").as_deref(),
            Some("")
        );
        assert_eq!(
            db::get_setting(&conn, "organization", "currency").as_deref(),
            Some("")
        );
    }

    #[test]
    fn receipt_logo_version_tracks_both_settings_and_heartbeat() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let settings =
            serde_json::json!({"organization_branding":{"logo_url":"same.png","logo_version":"1"}});
        cache_terminal_settings_snapshot(&db, &settings).unwrap();
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            db::get_setting(&conn, "organization", "logo_version").as_deref(),
            Some("1")
        );
        heartbeat_logo(
            &conn,
            &serde_json::json!({"organization":{"logo_url":"same.png","logo_version":"2"}}),
        )
        .unwrap();
        assert_eq!(
            db::get_setting(&conn, "organization", "logo_version").as_deref(),
            Some("2")
        );
        heartbeat_logo(
            &conn,
            &serde_json::json!({"organization":{"logo_url":"same.png"}}),
        )
        .unwrap();
        assert_eq!(
            db::get_setting(&conn, "organization", "logo_url").as_deref(),
            Some("same.png")
        );
        assert_eq!(db::get_setting(&conn, "organization", "logo_version"), None);
    }

    #[test]
    fn cache_snapshot_persists_branch_identity_and_receipt_fallbacks() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let payload = serde_json::json!({
            "terminal_name": "Front Counter",
            "terminal_location": "Counter A",
            "organization_branding": {
                "name": "The Small Group",
                "logo_url": "https://example.com/logo.png"
            },
            "branch_info": {
                "name": "Kifisia Branch",
                "address": "Main St 42",
                "city": "Athens",
                "phone": "2101234567",
                "latitude": 38.0742,
                "longitude": 23.8113,
                "tax_id": "123456789",
                "tax_office": "DOY ATHENS"
            },
            "settings": {
                "terminal": {}
            }
        });

        let updated = cache_terminal_settings_snapshot(&db, &payload).expect("cache snapshot");
        assert!(updated.iter().any(|key| key == "restaurant.name"));
        assert!(updated.iter().any(|key| key == "restaurant.subtitle"));

        let conn = db.conn.lock().expect("lock db");
        assert_eq!(
            db::get_setting(&conn, "organization", "name").as_deref(),
            Some("The Small Group")
        );
        assert_eq!(
            db::get_setting(&conn, "restaurant", "name").as_deref(),
            Some("Kifisia Branch")
        );
        assert_eq!(
            db::get_setting(&conn, "restaurant", "subtitle").as_deref(),
            Some("Kifisia Branch")
        );
        assert_eq!(
            db::get_setting(&conn, "terminal", "store_name").as_deref(),
            Some("Kifisia Branch")
        );
        assert_eq!(
            db::get_setting(&conn, "terminal", "name").as_deref(),
            Some("Front Counter")
        );
        assert_eq!(
            db::get_setting(&conn, "terminal", "location").as_deref(),
            Some("Counter A")
        );
        assert_eq!(
            db::get_setting(&conn, "restaurant", "address").as_deref(),
            Some("Main St 42, Athens")
        );
        assert_eq!(
            db::get_setting(&conn, "terminal", "store_address").as_deref(),
            Some("Main St 42, Athens")
        );
        assert_eq!(
            db::get_setting(&conn, "restaurant", "phone").as_deref(),
            Some("2101234567")
        );
        assert_eq!(
            db::get_setting(&conn, "restaurant", "latitude").as_deref(),
            Some("38.0742")
        );
        assert_eq!(
            db::get_setting(&conn, "terminal", "store_latitude").as_deref(),
            Some("38.0742")
        );
        assert_eq!(
            db::get_setting(&conn, "restaurant", "longitude").as_deref(),
            Some("23.8113")
        );
        assert_eq!(
            db::get_setting(&conn, "terminal", "store_longitude").as_deref(),
            Some("23.8113")
        );
        assert_eq!(
            db::get_setting(&conn, "organization", "vat_number").as_deref(),
            Some("123456789")
        );
        assert_eq!(
            db::get_setting(&conn, "organization", "tax_office").as_deref(),
            Some("DOY ATHENS")
        );
    }

    #[test]
    fn cleared_branch_address_phone_and_tax_details_leave_the_receipt_header() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let read = |db: &db::DbState| {
            let conn = db.conn.lock().unwrap();
            [
                ("restaurant", "address"),
                ("terminal", "store_address"),
                ("restaurant", "phone"),
                ("terminal", "store_phone"),
                ("organization", "vat_number"),
                ("organization", "tax_office"),
            ]
            .map(|(category, key)| db::get_setting(&conn, category, key))
        };
        cache_terminal_settings_snapshot(
            &db,
            &serde_json::json!({"branch_info": {
                "name": "Kifisia Branch", "address": "Main St 42", "city": "Athens",
                "phone": "2101234567", "tax_id": "123456789", "tax_office": "DOY ATHENS"
            }}),
        )
        .unwrap();
        assert!(read(&db).iter().all(Option::is_some));

        // Absent fields: an older server, or a branch row read without those
        // columns. Nothing is known, so nothing is removed.
        cache_terminal_settings_snapshot(
            &db,
            &serde_json::json!({"branch_info": {"name": "Kifisia Branch"}}),
        )
        .unwrap();
        assert!(read(&db).iter().all(Option::is_some));

        // The owner cleared all four on the branch card: the server sends nulls.
        let updated = cache_terminal_settings_snapshot(
            &db,
            &serde_json::json!({"branch_info": {
                "name": "Kifisia Branch", "address": null, "city": null,
                "phone": null, "tax_id": null, "tax_office": null
            }}),
        )
        .unwrap();
        assert_eq!(read(&db), [None, None, None, None, None, None]);
        for key in [
            "restaurant.address",
            "terminal.store_address",
            "restaurant.phone",
            "terminal.store_phone",
            "organization.vat_number",
            "organization.tax_office",
        ] {
            assert!(updated.contains(&key.to_string()), "{key} not reported");
        }
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            db::get_setting(&conn, "restaurant", "name").as_deref(),
            Some("Kifisia Branch")
        );
    }

    #[test]
    fn cleared_branch_tax_id_falls_back_to_the_organization_like_a_new_till() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        cache_terminal_settings_snapshot(
            &db,
            &serde_json::json!({"branch_info": {"name": "B", "tax_id": "111111111", "phone": "210"}}),
        )
        .unwrap();
        cache_terminal_settings_snapshot(
            &db,
            &serde_json::json!({
                "organization_branding": {"vat_number": "999999999", "phone": "2310"},
                "branch_info": {"name": "B", "tax_id": null, "phone": ""}
            }),
        )
        .unwrap();
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            db::get_setting(&conn, "organization", "vat_number").as_deref(),
            Some("999999999")
        );
        assert_eq!(
            db::get_setting(&conn, "restaurant", "phone").as_deref(),
            Some("2310")
        );
    }

    #[test]
    fn cache_snapshot_uses_display_name_when_branch_name_is_missing() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let payload = serde_json::json!({
            "branch_info": {
                "display_name": "Downtown Branch",
                "address": "Main St 42",
                "city": "Athens",
                "phone": "2101234567"
            },
            "settings": {
                "terminal": {}
            }
        });

        cache_terminal_settings_snapshot(&db, &payload).expect("cache snapshot");
        let conn = db.conn.lock().expect("lock db");

        assert_eq!(
            db::get_setting(&conn, "restaurant", "name").as_deref(),
            Some("Downtown Branch")
        );
        assert_eq!(
            db::get_setting(&conn, "restaurant", "subtitle").as_deref(),
            Some("Downtown Branch")
        );
        assert_eq!(
            db::get_setting(&conn, "terminal", "store_name").as_deref(),
            Some("Downtown Branch")
        );
    }

    #[test]
    fn cache_snapshot_only_persists_whitelisted_system_settings() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        let payload = serde_json::json!({
            "settings": {
                "system": {
                    "business_day_start_hour": 7,
                    "business_day_start": "07:00",
                    "last_z_report_timestamp": "2026-03-27T22:00:00Z",
                    "random_runtime_value": "skip-me"
                },
                "ui": {
                    "theme": "dark"
                }
            }
        });

        let updated = cache_terminal_settings_snapshot(&db, &payload).expect("cache snapshot");
        let conn = db.conn.lock().expect("lock db");

        assert!(updated
            .iter()
            .any(|key| key == "system.business_day_start_hour"));
        assert!(updated.iter().any(|key| key == "system.business_day_start"));
        assert!(!updated
            .iter()
            .any(|key| key == "system.last_z_report_timestamp"));
        assert_eq!(
            db::get_setting(&conn, "system", "business_day_start_hour").as_deref(),
            Some("7")
        );
        assert_eq!(
            db::get_setting(&conn, "system", "business_day_start").as_deref(),
            Some("07:00")
        );
        assert!(
            db::get_setting(&conn, "system", "last_z_report_timestamp").is_none(),
            "local-only runtime system keys must stay local"
        );
        assert!(
            db::get_setting(&conn, "system", "random_runtime_value").is_none(),
            "unapproved system keys must not be cached"
        );
        assert!(
            db::get_setting(&conn, "ui", "theme").is_none(),
            "ui remains a fully local-only category"
        );
    }

    #[test]
    fn cache_snapshot_does_not_replace_local_admin_connection_settings() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db();
        set_terminal_setting(&db, "admin_dashboard_url", "https://admin.example.com");
        let payload = serde_json::json!({
            "settings": {
                "terminal": {
                    "admin_dashboard_url": "https:",
                    "admin_url": "https:"
                }
            }
        });

        let updated = cache_terminal_settings_snapshot(&db, &payload).expect("cache snapshot");
        let conn = db.conn.lock().expect("lock db");

        assert!(!updated
            .iter()
            .any(|key| key == "terminal.admin_dashboard_url"));
        assert!(!updated.iter().any(|key| key == "terminal.admin_url"));
        assert_eq!(
            db::get_setting(&conn, "terminal", "admin_dashboard_url").as_deref(),
            Some("https://admin.example.com")
        );
        assert!(db::get_setting(&conn, "terminal", "admin_url").is_none());
    }

    #[test]
    fn terminal_access_reset_reason_maps_structured_not_found_to_terminal_deleted() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        assert_eq!(
            terminal_access_reset_reason(
                r#"Terminal not found (HTTP 401): {"success":false,"error":"Terminal not found","code":"terminal_not_found","authSource":"db"}"#
            ),
            "terminal_deleted"
        );
    }

    #[test]
    fn terminal_access_reset_reason_maps_structured_inactive_terminal_to_terminal_inactive() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        assert_eq!(
            terminal_access_reset_reason(
                r#"Terminal is inactive (HTTP 401): {"success":false,"error":"Terminal is inactive","code":"terminal_inactive","authSource":"cache","terminalActive":false}"#
            ),
            "terminal_inactive"
        );
    }

    #[test]
    fn legacy_combined_terminal_message_no_longer_infers_terminal_deleted() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        assert_eq!(
            terminal_access_reset_reason("Terminal not found or inactive (HTTP 401)"),
            "invalid_terminal_credentials"
        );
    }

    #[test]
    fn generic_terminal_lookup_miss_is_not_treated_as_terminal_revocation() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        assert!(
            !is_terminal_auth_failure("Terminal not found (HTTP 404)"),
            "generic lookup misses must not wipe local terminal credentials"
        );
    }

    #[test]
    fn terminal_access_reset_reason_keeps_key_mismatch_non_destructive() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        assert_eq!(
            terminal_access_reset_reason(
                r#"Invalid API key for terminal (HTTP 401): {"success":false,"error":"Invalid API key for terminal","code":"invalid_terminal_api_key","authSource":"db","terminalActive":true}"#
            ),
            "invalid_terminal_credentials"
        );
        assert_eq!(
            terminal_access_reset_reason(
                r#"Terminal identity mismatch (HTTP 403): {"success":false,"error":"Terminal identity mismatch","code":"terminal_identity_mismatch","authSource":"db","terminalActive":true}"#
            ),
            "invalid_terminal_credentials"
        );
    }

    #[test]
    fn terminal_auth_failure_helpers_extract_structured_metadata() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let error = r#"Terminal is inactive (HTTP 401): {"success":false,"error":"Terminal is inactive","code":"terminal_inactive","authSource":"cache","terminalActive":false}"#;

        assert_eq!(
            terminal_auth_failure_code(error).as_deref(),
            Some("terminal_inactive")
        );
        assert_eq!(
            terminal_auth_failure_source(error).as_deref(),
            Some("cache")
        );
        assert_eq!(terminal_auth_failure_terminal_active(error), Some(false));
        assert!(is_terminal_auth_failure(error));
    }

    #[test]
    fn strict_terminal_endpoint_failures_are_actionable_auth_failures() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        for error in [
            r#"Per-terminal authentication required (HTTP 403): {"success":false,"error":"Per-terminal authentication required","code":"per_terminal_auth_required","authSource":"bearer"}"#,
            r#"Missing terminal_id (HTTP 401): {"success":false,"error":"Missing terminal_id","code":"missing_terminal_id"}"#,
        ] {
            assert!(
                is_terminal_auth_failure(error),
                "strict endpoint auth failure should be surfaced to the POS auth recovery UI: {error}"
            );
        }
    }

    #[test]
    #[serial]
    fn legacy_hydration_does_not_publish_connection_string_identity() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let _guard = credential_guard();
        let db = test_db();
        let connection_string =
            r#"{"key":"decoded-api-key","tid":"terminal-9","url":"admin.example.com/api"}"#;

        set_terminal_setting(&db, "pos_api_key", connection_string);
        hydrate_terminal_credentials_from_local_settings(&db);

        assert!(storage::get_credential("pos_api_key").is_none());
        assert!(storage::get_credential("terminal_id").is_none());
        assert!(storage::get_credential("admin_dashboard_url").is_none());
    }

    #[test]
    #[serial]
    fn ordinary_legacy_hydration_is_read_only_for_mapped_terminal_mirrors() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let _guard = credential_guard();
        let db = test_db();
        set_terminal_setting(&db, "business_type", "retail");
        set_terminal_setting(&db, "ghost_mode_feature_enabled", "true");

        hydrate_terminal_credentials_from_local_settings(&db);

        assert!(storage::get_credential("business_type").is_none());
        assert!(storage::get_credential("ghost_mode_feature_enabled").is_none());
        let connection = db.conn.lock().expect("read legacy source rows");
        assert_eq!(
            db::get_setting(&connection, "terminal", "business_type").as_deref(),
            Some("retail")
        );
        assert_eq!(
            db::get_setting(&connection, "terminal", "ghost_mode_feature_enabled").as_deref(),
            Some("true")
        );
    }

    #[test]
    #[serial]
    fn purge_keeps_plaintext_connection_string_until_companion_credentials_exist() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let _guard = credential_guard();
        let db = test_db();
        let connection_string =
            r#"{"key":"decoded-api-key","tid":"terminal-9","url":"admin.example.com/api"}"#;

        set_terminal_setting(&db, "pos_api_key", connection_string);
        storage::seed_terminal_credential_for_test("pos_api_key", "decoded-api-key")
            .expect("seed api key");

        purge_hydrated_terminal_credentials_from_local_settings(&db);

        let conn = db.conn.lock().expect("lock db");
        assert_eq!(
            db::get_setting(&conn, "terminal", "pos_api_key").as_deref(),
            Some(connection_string)
        );
    }

    #[test]
    #[serial]
    fn purge_drops_plaintext_connection_string_after_companion_credentials_exist() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let _guard = credential_guard();
        let db = test_db();
        let connection_string =
            r#"{"key":"decoded-api-key","tid":"terminal-9","url":"admin.example.com/api"}"#;

        set_terminal_setting(&db, "pos_api_key", connection_string);
        storage::seed_terminal_credential_for_test("pos_api_key", "decoded-api-key")
            .expect("seed api key");
        storage::seed_terminal_credential_for_test("terminal_id", "terminal-9")
            .expect("seed terminal id");
        storage::seed_terminal_credential_for_test(
            "admin_dashboard_url",
            "https://admin.example.com",
        )
        .expect("seed admin url");

        purge_hydrated_terminal_credentials_from_local_settings(&db);

        let conn = db.conn.lock().expect("lock db");
        assert!(
            db::get_setting(&conn, "terminal", "pos_api_key").is_none(),
            "plaintext connection-string fallback should be removed once decoded credentials are durable"
        );
    }

    #[test]
    #[serial]
    fn purge_legacy_admin_url_uses_admin_dashboard_alias() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let _guard = credential_guard();
        let db = test_db();

        set_terminal_setting(&db, "admin_url", "admin.example.com/api/");
        storage::seed_terminal_credential_for_test(
            "admin_dashboard_url",
            "https://admin.example.com",
        )
        .expect("seed admin dashboard url");

        purge_hydrated_terminal_credentials_from_local_settings(&db);

        let conn = db.conn.lock().expect("lock db");
        assert!(
            db::get_setting(&conn, "terminal", "admin_url").is_none(),
            "legacy admin_url row should purge once the normalized admin_dashboard_url credential exists"
        );
    }

    #[test]
    #[serial]
    fn purge_keeps_legacy_admin_url_when_dashboard_alias_is_missing() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let _guard = credential_guard();
        let db = test_db();

        set_terminal_setting(&db, "admin_url", "admin.example.com/api/");

        purge_hydrated_terminal_credentials_from_local_settings(&db);

        let conn = db.conn.lock().expect("lock db");
        assert_eq!(
            db::get_setting(&conn, "terminal", "admin_url").as_deref(),
            Some("admin.example.com/api/")
        );
    }

    #[test]
    #[serial]
    fn derive_terminal_identity_is_read_only_until_canonical_publication() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let _guard = credential_guard();
        let db = test_db();

        set_terminal_setting(&db, "terminal_type", "main");
        set_terminal_setting(&db, "pos_operating_mode", "main_isolated");
        set_terminal_setting(&db, "owner_terminal_id", "terminal-efe99d27");
        set_terminal_setting(&db, "source_terminal_id", "terminal-efe99d27");
        set_terminal_setting(&db, "terminal_id", "terminal-manager");
        storage::seed_terminal_credential_for_test("terminal_id", "terminal-manager")
            .expect("seed stale terminal id");

        let reconciled = reconcile_terminal_identity_from_local_sources(&db);

        assert_eq!(reconciled.as_deref(), Some("terminal-efe99d27"));
        assert_eq!(
            storage::get_credential("terminal_id").as_deref(),
            Some("terminal-manager")
        );

        let conn = db.conn.lock().expect("lock db");
        assert_eq!(
            db::get_setting(&conn, "terminal", "terminal_id").as_deref(),
            Some("terminal-manager")
        );
    }

    #[test]
    #[serial]
    fn clear_derived_terminal_context_removes_stale_managed_identity() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let _guard = credential_guard();
        let db = test_db();

        set_terminal_setting(&db, "terminal_type", "main");
        set_terminal_setting(&db, "pos_operating_mode", "main_isolated");
        set_terminal_setting(&db, "owner_terminal_id", "terminal-old");
        set_terminal_setting(&db, "source_terminal_id", "terminal-old");
        set_terminal_setting(&db, "terminal_id", "terminal-new");
        set_terminal_setting(&db, "branch_id", "branch-old");
        storage::seed_terminal_credential_for_test("terminal_id", "terminal-new")
            .expect("seed new terminal id");
        storage::seed_terminal_credential_for_test("branch_id", "branch-old")
            .expect("seed old branch id");

        clear_derived_terminal_context(&db);
        let reconciled = reconcile_terminal_identity_from_local_sources(&db);

        assert_eq!(reconciled.as_deref(), Some("terminal-new"));
        assert_eq!(
            storage::get_credential("terminal_id").as_deref(),
            Some("terminal-new")
        );
        assert_eq!(
            storage::get_credential("branch_id").as_deref(),
            Some("branch-old")
        );

        let conn = db.conn.lock().expect("lock db");
        assert!(db::get_setting(&conn, "terminal", "owner_terminal_id").is_none());
        assert!(db::get_setting(&conn, "terminal", "source_terminal_id").is_none());
        assert!(db::get_setting(&conn, "terminal", "terminal_type").is_none());
        assert!(db::get_setting(&conn, "terminal", "pos_operating_mode").is_none());
        assert_eq!(
            db::get_setting(&conn, "terminal", "branch_id").as_deref(),
            Some("branch-old")
        );
        assert_eq!(
            db::get_setting(&conn, "terminal", "terminal_id").as_deref(),
            Some("terminal-new")
        );
    }

    #[test]
    #[serial]
    fn hard_auth_refusal_emits_only_pause_without_touching_credentials() {
        struct Sink(std::sync::Mutex<Vec<(String, serde_json::Value)>>);
        impl TerminalEventSink for Sink {
            fn emit_json(&self, event: &str, payload: serde_json::Value) {
                self.0
                    .lock()
                    .expect("capture event")
                    .push((event.to_string(), payload));
            }
        }
        let _keyring = crate::tests::fake_keyring::install_seeded([
            ("pos_api_key", "old-key"),
            ("terminal_id", "terminal-old"),
            ("admin_dashboard_url", "https://old.example.com"),
            ("organization_id", "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"),
            ("branch_id", "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"),
        ]);
        let state = crate::sync::SyncState::new();
        crate::tests::fake_keyring::fail_deletes_for("terminal_id", "private delete fault");
        let sink = Sink(std::sync::Mutex::new(Vec::new()));

        crate::sync::handle_terminal_auth_failure_from_sync(
            &state,
            &sink,
            "hostile-source-with-id",
            r#"{"code":"terminal_inactive","error":"private provider body"}"#,
            state.remote_auth_revision(),
        );

        assert!(state.is_remote_auth_paused());
        let events = sink.0.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "terminal_auth_paused");
        assert_eq!(events[0].1["source"], "terminal_auth");
        assert!(!events[0].1.to_string().contains("private provider body"));
        assert_eq!(
            storage::get_credential("pos_api_key").as_deref(),
            Some("old-key")
        );
        assert_eq!(
            storage::get_credential("terminal_id").as_deref(),
            Some("terminal-old")
        );
    }
}

#[cfg(test)]
#[path = "admission_tests/terminal.rs"]
mod admission_regression_tests;
