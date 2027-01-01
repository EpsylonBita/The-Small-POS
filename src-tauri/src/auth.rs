//! PIN-based local authentication with bcrypt.
//!
//! Provides admin and staff login, session management, lockout tracking,
//! and permission checking. The terminal login PIN hashes are stored in the
//! SQLite `local_settings` table (category "staff", keys "admin_pin_hash" /
//! "staff_pin_hash"). The staff directory's per-person PIN hashes live only in
//! the OS credential store (`staff_pin_vault.rs`); the SQLite directory cache
//! keeps everything else. Sessions are kept in-memory; the `staff_sessions`
//! table is used only for audit/persistence across restarts.

use chrono::{DateTime, Duration, Utc};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use tracing::{info, warn};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::staff_pin_vault::{self, DirectoryPinEntry, OfflinePinCheck};
use crate::{api, business_day, db, offline_check_in, storage};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

const MAX_FAILED_ATTEMPTS: u32 = 5;
const LOCKOUT_MINUTES: i64 = 15;
const MAX_FAILED_APPROVALS: u32 = 5;
const APPROVAL_LOCKOUT_MINUTES: i64 = 5;
const APPROVAL_LOCKOUT_ATTEMPTS_KEY: &str = "approval_lockout_attempts";
const APPROVAL_LOCKOUT_LAST_ATTEMPT_KEY: &str = "approval_lockout_last_attempt";
const SESSION_INACTIVITY_MINUTES: i64 = 30;
const SESSION_MAX_DURATION_HOURS: i64 = 2;
pub(crate) const PRIVILEGED_ACTION_TTL_SECONDS: i64 = 300;
const LOCKOUT_ATTEMPTS_KEY: &str = "lockout_attempts";
const LOCKOUT_LAST_ATTEMPT_KEY: &str = "lockout_last_attempt";
const STAFF_AUTH_CACHE_CATEGORY: &str = "staff_auth_cache";

/// Permissions granted to administrators.
const ADMIN_PERMISSIONS: &[&str] = &[
    "view_orders",
    "update_order_status",
    "create_order",
    "delete_order",
    "view_reports",
    "manage_staff",
    "system_settings",
    "force_sync",
    "pos.support.connect",
    "pos.support.connect",
];

/// Permissions granted to regular staff.
const STAFF_PERMISSIONS: &[&str] = &[
    "view_orders",
    "update_order_status",
    "create_order",
    "pos.support.connect",
];

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// An active staff session.
#[derive(Clone, Debug)]
struct StaffSession {
    session_id: String,
    staff_id: String,
    role: String,
    permissions: Vec<String>,
    login_time: DateTime<Utc>,
    last_activity: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

impl StaffSession {
    /// Consult the local shift roster only when the time limits would expire
    /// the sign-in. Fresh action grants have their own separate deadline.
    fn is_expired_at(&self, now: DateTime<Utc>, cashier_on_shift: impl FnOnce() -> bool) -> bool {
        self.past_limits_at(now) && !cashier_on_shift()
    }

    fn past_limits_at(&self, now: DateTime<Utc>) -> bool {
        now >= self.expires_at
            || now - self.last_activity > Duration::minutes(SESSION_INACTIVITY_MINUTES)
    }

    /// Past its own time limits a sign-in lives on only while a cashier or
    /// manager is on shift here, and then with ordinary staff rights: an
    /// administrator's standing rights end at the administrator's own
    /// deadline (review 05/12/2026). A fresh administrator PIN renews them.
    fn effective_at(
        &self,
        now: DateTime<Utc>,
        cashier_on_shift: impl FnOnce() -> bool,
    ) -> Option<StaffSession> {
        if !self.past_limits_at(now) {
            return Some(self.clone());
        }
        if !cashier_on_shift() {
            return None;
        }
        let mut session = self.clone();
        if session.role != "staff" {
            session.role = "staff".to_string();
            session.permissions = STAFF_PERMISSIONS.iter().map(|p| p.to_string()).collect();
        }
        Some(session)
    }

    fn database_staff_id(&self) -> Option<&str> {
        let staff_id = self.staff_id.trim();
        if Uuid::parse_str(staff_id).is_ok() {
            Some(staff_id)
        } else {
            None
        }
    }

    /// Convert to the JSON shape the React frontend expects.
    fn to_user_json(&self) -> Value {
        let branch_id = storage::get_credential("branch_id").unwrap_or_default();
        let terminal_id = storage::get_credential("terminal_id").unwrap_or_default();

        serde_json::json!({
            "staffId": self.staff_id,
            "databaseStaffId": self.database_staff_id(),
            "staffName": if self.role == "admin" { "Administrator" } else { "Staff" },
            "role": {
                "name": self.role,
                "permissions": self.permissions,
            },
            "branchId": branch_id,
            "terminalId": terminal_id,
            "sessionId": self.session_id,
            "expiresAt": self.expires_at.to_rfc3339(),
        })
    }
}

/// Lockout tracking entry.
struct LockoutEntry {
    attempts: u32,
    last_attempt: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize)]
struct StaffCheckInVerifyRequest {
    #[serde(alias = "staffId")]
    staff_id: String,
    #[serde(alias = "branchId")]
    branch_id: String,
    pin: String,
}

#[derive(Debug, Clone, Deserialize)]
struct StaffAuthDirectoryCache {
    #[serde(default, alias = "branchId")]
    branch_id: String,
    #[serde(default)]
    staff: Vec<StaffAuthCacheEntry>,
}

#[derive(Debug, Clone, Deserialize)]
struct StaffAuthCacheEntry {
    id: String,
    #[serde(default, alias = "branchIds")]
    branch_ids: Option<Vec<String>>,
    #[serde(default, alias = "canLoginPos", alias = "canLoginPOS")]
    can_login_pos: Option<bool>,
    #[serde(default, alias = "hasPin")]
    has_pin: Option<bool>,
    #[serde(default, alias = "isActive")]
    is_active: Option<bool>,
    /// Present when this staff has an open shift on any terminal in the
    /// organization. Used to gray-out the staff on the check-in UI of every
    /// *other* terminal with a subtitle like "Checked in at {terminal} as
    /// {role}". The server-side unique partial index on staff_shifts is the
    /// ultimate guarantee; this field drives UX pre-emptively.
    #[serde(default, alias = "currentShift")]
    current_shift: Option<StaffAuthCacheCurrentShift>,
    /// What the staff member may do in this store (THE-448 catalogue names,
    /// from the staff directory); empty when unknown.
    #[serde(default)]
    permissions: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct StaffAuthCacheCurrentShift {
    #[serde(alias = "shiftId")]
    shift_id: String,
    #[serde(default, alias = "terminalId")]
    terminal_id: Option<String>,
    #[serde(default, alias = "terminalName")]
    terminal_name: Option<String>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default, alias = "checkedInAt")]
    checked_in_at: Option<String>,
    #[serde(default)]
    currency: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrivilegedActionScope {
    SystemControl,
    CashDrawerControl,
}

impl PrivilegedActionScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SystemControl => "system_control",
            Self::CashDrawerControl => "cash_drawer_control",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "system_control" => Some(Self::SystemControl),
            "cash_drawer_control" => Some(Self::CashDrawerControl),
            _ => None,
        }
    }
}

/// A money action a manager approves with their own PIN when no cashier or
/// manager is on shift at this terminal (fix review 30/09/2026): the Z needs
/// everyone checked out, so its own fix buttons ("Record cash/card", "Money
/// given back") and the owing-order cancel used to answer "shift required"
/// exactly when they were needed. The same rights Android asks
/// `resolvePrivilegedStaffId` for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MoneyApproval {
    /// Record, give back or void a payment (Android `void_payments`).
    VoidPayments,
    /// Cancel an order (Android `void_orders`).
    VoidOrders,
}

impl MoneyApproval {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::VoidPayments => "void_payments",
            Self::VoidOrders => "void_orders",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "void_payments" => Some(Self::VoidPayments),
            "void_orders" => Some(Self::VoidOrders),
            _ => None,
        }
    }

    /// The store permissions (THE-448 catalogue names, as on Android) that
    /// allow a staff member to approve it.
    fn catalogue_permissions(self) -> &'static [&'static str] {
        match self {
            Self::VoidPayments => &["pos.refunds.process"],
            Self::VoidOrders => &["pos.orders.cancel"],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MoneyOperation {
    Refund,
    VoidPayment,
    CorrectPaymentMethod,
    CloseHeldCorrection,
    SetAsideCheckout,
    RecordMissingPayment,
    SetAsideRefusedRecord,
    RestoreRefusedRecord,
    CancelOrder,
    ClearRefusedTableCancellation,
    CorrectDeliveryDriver,
    RecordPaymentReturned,
    RecordTwintReturn,
    ConfirmShiftCurrency,
    ReleaseCashHandover,
    ClosePhoneShiftWithoutHandover,
}

impl MoneyOperation {
    fn approval(self) -> MoneyApproval {
        match self {
            Self::CancelOrder
            | Self::ClearRefusedTableCancellation
            | Self::ConfirmShiftCurrency
            | Self::ReleaseCashHandover
            | Self::ClosePhoneShiftWithoutHandover => MoneyApproval::VoidOrders,
            Self::Refund
            | Self::VoidPayment
            | Self::CorrectPaymentMethod
            | Self::CloseHeldCorrection
            | Self::SetAsideCheckout
            | Self::RecordMissingPayment
            | Self::SetAsideRefusedRecord
            | Self::RestoreRefusedRecord
            | Self::CorrectDeliveryDriver
            | Self::RecordPaymentReturned
            | Self::RecordTwintReturn => MoneyApproval::VoidPayments,
        }
    }

    fn uses_shift_permission_without_till_pin(self) -> bool {
        matches!(
            self,
            Self::Refund | Self::VoidPayment | Self::CorrectPaymentMethod
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum MoneyActionReason {
    TillPinStale,
    ApproverRequired,
    NoEligibleShift,
    ShiftUnavailable,
    SessionNotSignedIn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
struct MoneyRefusalDetails {
    operation: MoneyOperation,
    #[serde(rename = "reasonCode")]
    reason_code: MoneyActionReason,
}

#[derive(Debug, Serialize, thiserror::Error)]
#[error("{error}")]
pub(crate) struct MoneyActionError {
    #[serde(flatten)]
    error: PrivilegedActionError,
    #[serde(rename = "reasonCode")]
    reason_code: MoneyActionReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation: Option<MoneyOperation>,
}

impl MoneyActionError {
    fn new(error: PrivilegedActionError, reason_code: MoneyActionReason) -> Self {
        Self {
            error,
            reason_code,
            operation: None,
        }
    }

    fn for_operation(mut self, operation: MoneyOperation) -> Self {
        self.operation = Some(operation);
        self
    }

    fn session_required(scope: PrivilegedActionScope) -> Self {
        Self::new(
            PrivilegedActionError::session_required(scope),
            MoneyActionReason::SessionNotSignedIn,
        )
    }

    fn fresh_pin_required(scope: PrivilegedActionScope) -> Self {
        Self::new(
            PrivilegedActionError::reauth_required(scope, "Fresh PIN confirmation required"),
            MoneyActionReason::TillPinStale,
        )
    }
}

/// Why a money action asks for a manager's own PIN.
pub(crate) const MANAGER_APPROVAL_REQUIRED_REASON: &str =
    "No cashier or manager is on shift at this terminal: a manager approves with their own PIN";

#[derive(Debug, Clone, Serialize, thiserror::Error, PartialEq, Eq)]
#[error("{code}: {reason}")]
pub struct PrivilegedActionError {
    pub code: &'static str,
    pub scope: String,
    pub reason: String,
    #[serde(rename = "ttlSeconds", skip_serializing_if = "Option::is_none")]
    pub ttl_seconds: Option<i64>,
    /// Set when a manager's own PIN can give this approval ([`MoneyApproval`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minutes: Option<i64>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    money: Option<MoneyRefusalDetails>,
}

impl PrivilegedActionError {
    fn with_money_reason(
        mut self,
        operation: MoneyOperation,
        reason_code: MoneyActionReason,
    ) -> Self {
        self.money = Some(MoneyRefusalDetails {
            operation,
            reason_code,
        });
        self
    }

    fn refusal(scope: PrivilegedActionScope, code: &'static str, reason: &str) -> Self {
        let mut error = Self::unauthorized(Some(scope), reason);
        error.code = code;
        error
    }

    fn session_required(scope: PrivilegedActionScope) -> Self {
        Self::refusal(scope, "AUTH_SESSION_REQUIRED", "Active session required")
    }

    fn session_expired(scope: PrivilegedActionScope) -> Self {
        let mut error = Self::reauth_required(scope, "Till sign-in expired");
        error.code = "AUTH_SESSION_EXPIRED";
        error
    }

    fn shift_required(scope: PrivilegedActionScope) -> Self {
        Self::refusal(
            scope,
            "AUTH_SHIFT_REQUIRED",
            "Active cashier or manager shift required on this terminal",
        )
    }

    fn unauthorized(scope: Option<PrivilegedActionScope>, reason: impl Into<String>) -> Self {
        Self {
            code: "UNAUTHORIZED",
            scope: scope
                .map(PrivilegedActionScope::as_str)
                .unwrap_or("unknown")
                .to_string(),
            reason: reason.into(),
            ttl_seconds: None,
            approval: None,
            permission: None,
            minutes: None,
            money: None,
        }
    }

    fn reauth_required(scope: PrivilegedActionScope, reason: impl Into<String>) -> Self {
        Self {
            code: "REAUTH_REQUIRED",
            scope: scope.as_str().to_string(),
            reason: reason.into(),
            ttl_seconds: Some(PRIVILEGED_ACTION_TTL_SECONDS),
            approval: None,
            permission: None,
            minutes: None,
            money: None,
        }
    }

    fn manager_approval_required(scope: PrivilegedActionScope, approval: MoneyApproval) -> Self {
        Self {
            code: "REAUTH_REQUIRED",
            scope: scope.as_str().to_string(),
            reason: MANAGER_APPROVAL_REQUIRED_REASON.to_string(),
            ttl_seconds: Some(PRIVILEGED_ACTION_TTL_SECONDS),
            approval: Some(approval.as_str()),
            permission: None,
            minutes: None,
            money: None,
        }
    }

    /// Nobody at this till may do it themselves: a staff member who holds
    /// `approval` in this store approves it with their own PIN.
    pub(crate) fn manager_approval(approval: MoneyApproval, reason: impl Into<String>) -> Self {
        Self {
            code: "REAUTH_REQUIRED",
            scope: PrivilegedActionScope::CashDrawerControl
                .as_str()
                .to_string(),
            reason: reason.into(),
            ttl_seconds: Some(PRIVILEGED_ACTION_TTL_SECONDS),
            approval: Some(approval.as_str()),
            permission: None,
            minutes: None,
            money: None,
        }
    }

    fn manager_failure(
        code: &'static str,
        approval: MoneyApproval,
        reason: &str,
        minutes: Option<i64>,
    ) -> Self {
        Self {
            code,
            scope: PrivilegedActionScope::CashDrawerControl
                .as_str()
                .to_string(),
            reason: reason.to_string(),
            ttl_seconds: None,
            approval: Some(approval.as_str()),
            permission: approval.catalogue_permissions().first().copied(),
            minutes,
            money: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, thiserror::Error)]
#[serde(untagged)]
pub enum GuardedCommandError {
    #[error(transparent)]
    Structured(#[from] PrivilegedActionError),
    #[error("{0}")]
    Message(String),
}

impl From<MoneyActionError> for GuardedCommandError {
    fn from(error: MoneyActionError) -> Self {
        let structured = match error.operation {
            Some(operation) => error.error.with_money_reason(operation, error.reason_code),
            None => error.error,
        };
        Self::Structured(structured)
    }
}

impl From<&str> for GuardedCommandError {
    fn from(value: &str) -> Self {
        Self::Message(value.to_string())
    }
}

impl From<String> for GuardedCommandError {
    fn from(value: String) -> Self {
        Self::Message(value)
    }
}

/// Tauri managed state for authentication.
pub struct AuthState {
    sessions: Mutex<HashMap<String, StaffSession>>,
    current_session_id: Mutex<Option<String>>,
    lockout: Mutex<LockoutEntry>,
    /// Lock order: login lockout -> approval lockout -> db.conn. The two
    /// counters are independent and no current path holds both mutexes.
    approval_lockout: Mutex<LockoutEntry>,
    privileged_grants: Mutex<HashMap<String, DateTime<Utc>>>,
    /// Single-use approvals a manager gave with their own PIN while nobody
    /// was on shift at this terminal, by session, scope and approval.
    manager_grants: Mutex<HashMap<String, ManagerGrant>>,
    /// Keep the decision that asked for a personal PIN until confirmation.
    /// The renderer returns the operation; the reason comes from this till.
    money_prompts: Mutex<HashMap<(String, MoneyOperation), (MoneyApproval, MoneyActionReason)>>,
}

/// A manager's approval, used once within its time to live.
#[derive(Clone, Debug)]
struct ManagerGrant {
    approver_staff_id: String,
    expires_at: DateTime<Utc>,
}

/// Who approved a money action ([`authorize_money_action`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoneyApprover {
    /// The manager whose own PIN approved it, or the staff member on shift
    /// whose store right did (`shift_permission`); `None` when the terminal
    /// session on a cashier or manager shift did (the session names who).
    pub manager_staff_id: Option<String>,
    /// `shift_session`, `shift_permission` or `manager_pin`.
    pub via: &'static str,
}

impl AuthState {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            current_session_id: Mutex::new(None),
            lockout: Mutex::new(LockoutEntry {
                attempts: 0,
                last_attempt: Utc::now(),
            }),
            approval_lockout: Mutex::new(LockoutEntry {
                attempts: 0,
                last_attempt: Utc::now(),
            }),
            privileged_grants: Mutex::new(HashMap::new()),
            manager_grants: Mutex::new(HashMap::new()),
            money_prompts: Mutex::new(HashMap::new()),
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Extract the PIN string from the arg0 value, which may be:
/// - A plain string: `"1234"`
/// - A JSON object: `{"pin":"1234"}`
fn extract_pin(arg: &Value) -> Option<String> {
    if let Some(s) = arg.as_str() {
        return Some(s.to_string());
    }
    if let Some(obj) = arg.as_object() {
        if let Some(p) = obj.get("pin").and_then(Value::as_str) {
            return Some(p.to_string());
        }
    }
    None
}

fn extract_approval(arg: &Value) -> Option<MoneyApproval> {
    arg.as_object()?
        .get("approval")
        .and_then(Value::as_str)
        .and_then(MoneyApproval::parse)
}

fn extract_scope(arg: &Value) -> Option<PrivilegedActionScope> {
    if let Some(scope) = arg.as_str() {
        return PrivilegedActionScope::parse(scope);
    }
    if let Some(obj) = arg.as_object() {
        if let Some(scope) = obj.get("scope").and_then(Value::as_str) {
            return PrivilegedActionScope::parse(scope);
        }
    }
    None
}

fn staff_vault_scope_key(conn: &rusqlite::Connection, branch_id: &str) -> String {
    let scope = crate::group_scope::SharedScope::read(conn);
    if scope.organization.is_empty() {
        branch_id.trim().into()
    } else {
        scope.key()
    }
}

fn staff_assigned_to_branch(entry: &StaffAuthCacheEntry, branch_id: &str) -> bool {
    entry
        .branch_ids
        .as_ref()
        .is_none_or(|ids| ids.iter().any(|id| id == branch_id))
}

fn staff_auth_cache_key(branch_id: &str) -> String {
    format!("branch_{}", branch_id.trim())
}

fn load_staff_auth_cache(
    db: &db::DbState,
    branch_id: &str,
) -> Result<StaffAuthDirectoryCache, String> {
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let setting_key = staff_auth_cache_key(branch_id);
    let Some(raw) = db::get_setting(&conn, STAFF_AUTH_CACHE_CATEGORY, &setting_key) else {
        return Err("missing staff auth cache".to_string());
    };
    let raw = adopt_legacy_pin_hashes(&conn, &setting_key, raw);

    parse_staff_auth_cache(&raw)
}

/// The directory's own branch for a cache row: its payload's, else its key's.
fn staff_auth_cache_row_branch(payload: &Value, setting_key: &str) -> String {
    value_string_alias(payload, &["branch_id", "branchId"])
        .or_else(|| {
            setting_key
                .strip_prefix("branch_")
                .map(str::trim)
                .filter(|branch| !branch.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_default()
}

/// A directory entry (server `/api/pos/staff-directory` or a legacy cache
/// row) as the PIN vault reads it.
fn directory_pin_entry(value: &Value) -> Option<DirectoryPinEntry> {
    let id = value_string_alias(value, &["id"])?;
    let sent = ["pinHash", "pin_hash"]
        .iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str));
    Some(DirectoryPinEntry {
        id,
        hash: sent
            .map(str::trim)
            .filter(|hash| !hash.is_empty())
            .map(str::to_string),
        pin_removed: value_bool_alias(value, &["has_pin", "hasPin"]) == Some(false)
            || sent.is_some_and(|hash| hash.trim().is_empty()),
        active: value_bool_alias(value, &["is_active", "isActive"]) == Some(true),
        can_login_pos: value_bool_alias(value, &["can_login_pos", "canLoginPos", "canLoginPOS"])
            == Some(true),
    })
}

fn directory_pin_entries(staff_entries: &Value) -> Vec<DirectoryPinEntry> {
    staff_entries
        .as_array()
        .map(|entries| entries.iter().filter_map(directory_pin_entry).collect())
        .unwrap_or_default()
}

/// Drop an entry's PIN hash, keeping the fact that it has one.
fn strip_entry_pin_hash(entry_obj: &mut Map<String, Value>) {
    let had_hash = ["pinHash", "pin_hash"].iter().any(|key| {
        entry_obj
            .get(*key)
            .and_then(Value::as_str)
            .is_some_and(|hash| !hash.trim().is_empty())
    });
    if had_hash && !entry_obj.contains_key("hasPin") && !entry_obj.contains_key("has_pin") {
        entry_obj.insert("hasPin".to_string(), Value::Bool(true));
    }
    let mut entry = Value::Object(std::mem::take(entry_obj));
    staff_pin_vault::redact_pin_hashes(&mut entry);
    if let Value::Object(stripped) = entry {
        *entry_obj = stripped;
    }
}

/// This till's branch, as [`resolve_current_branch_id`] reads it, with the
/// database connection already held.
fn current_terminal_branch(conn: &rusqlite::Connection) -> Option<String> {
    let from_settings = || db::get_setting(conn, "terminal", "branch_id");
    #[cfg(test)]
    let branch = if db::get_setting(conn, "terminal", "__ignore_keyring").as_deref() == Some("1") {
        from_settings()
    } else {
        storage::get_credential("branch_id").or_else(from_settings)
    };
    #[cfg(not(test))]
    let branch = storage::get_credential("branch_id").or_else(from_settings);
    branch
        .map(|branch| branch.trim().to_string())
        .filter(|branch| !branch.is_empty())
}

/// A directory row written before the PIN hashes moved to the OS credential
/// store (or by an older renderer): its hashes go to the vault when the row is
/// this till's branch (or the till has none yet), and the row is rewritten
/// without them. A row of another branch only loses its hashes. Answers the
/// row as it now stands.
fn adopt_legacy_pin_hashes(conn: &rusqlite::Connection, setting_key: &str, raw: String) -> String {
    if !staff_pin_vault::text_may_hold_pin_hash(&raw) {
        return raw;
    }
    let Ok(mut payload) = serde_json::from_str::<Value>(&raw) else {
        return raw;
    };
    let row_branch = staff_auth_cache_row_branch(&payload, setting_key);
    let current_branch = current_terminal_branch(conn);
    let active_prefix = format!(
        "shared_v2:{}:",
        crate::group_scope::SharedScope::read(conn).key()
    );
    let active_group =
        !setting_key.starts_with("shared_v2:") || setting_key.starts_with(&active_prefix);
    if active_group
        && !row_branch.is_empty()
        && current_branch
            .as_deref()
            .is_none_or(|current| current == row_branch)
    {
        let entries = payload
            .get("staff")
            .map(directory_pin_entries)
            .unwrap_or_default();
        if let Err(error) = staff_pin_vault::save_directory(
            &staff_vault_scope_key(conn, &row_branch),
            &entries,
            Utc::now(),
        ) {
            warn!(%error, "Legacy staff PIN hashes could not be moved to the credential store");
        }
    }
    if let Some(entries) = payload.get_mut("staff").and_then(Value::as_array_mut) {
        for entry in entries {
            if let Some(entry_obj) = entry.as_object_mut() {
                strip_entry_pin_hash(entry_obj);
            }
        }
    }
    staff_pin_vault::redact_pin_hashes(&mut payload);
    let stripped = payload.to_string();
    if let Err(error) = db::set_setting(conn, STAFF_AUTH_CACHE_CATEGORY, setting_key, &stripped) {
        warn!(%error, "Staff directory row could not be rewritten without its PIN hashes");
    }
    stripped
}

/// What [`migrate_plaintext_staff_pin_hashes`] changed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PinHashMigrationReport {
    /// Staff directory rows whose hashes moved to the credential store.
    pub directory_rows: usize,
    /// Other `local_settings` rows (cached admin responses) wiped of hashes.
    pub settings_rows: usize,
    /// Branch data cache rows (the staff schedule) wiped of hashes.
    pub branch_cache_rows: usize,
}

impl PinHashMigrationReport {
    pub(crate) fn changed(&self) -> bool {
        self.directory_rows + self.settings_rows + self.branch_cache_rows > 0
    }
}

/// Startup: move every staff PIN hash out of SQLite. Directory rows go to the
/// credential store ([`adopt_legacy_pin_hashes`]); the cached copies of the
/// staff directory and schedule responses are wiped of theirs (the next
/// directory refresh brings the hashes back, to the credential store).
pub(crate) fn migrate_plaintext_staff_pin_hashes(
    db: &db::DbState,
) -> Result<PinHashMigrationReport, String> {
    const HOLDS_HASH: &str = "(instr({col}, 'pin_hash') > 0 OR instr({col}, 'pinHash') > 0)";
    let mut report = PinHashMigrationReport::default();
    let conn = db.conn.lock().map_err(|e| e.to_string())?;

    let rows: Vec<(String, String, String)> = {
        let mut statement = conn
            .prepare(&format!(
                "SELECT setting_category, setting_key, setting_value FROM local_settings WHERE {}",
                HOLDS_HASH.replace("{col}", "setting_value")
            ))
            .map_err(|e| format!("find staff PIN hashes in settings: {e}"))?;
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .map_err(|e| format!("find staff PIN hashes in settings: {e}"))?;
        rows.collect::<Result<_, _>>()
            .map_err(|e| format!("find staff PIN hashes in settings: {e}"))?
    };
    for (category, key, value) in rows {
        if category == STAFF_AUTH_CACHE_CATEGORY {
            if adopt_legacy_pin_hashes(&conn, &key, value.clone()) != value {
                report.directory_rows += 1;
            }
        } else if let Some(stripped) = staff_pin_vault::redact_pin_hashes_in_text(&value) {
            db::set_setting(&conn, &category, &key, &stripped)?;
            report.settings_rows += 1;
        }
    }

    // A database without the branch data cache has nothing to wipe there.
    let branch_rows: Vec<(i64, String)> = conn
        .prepare(&format!(
            "SELECT rowid, payload_json FROM branch_ops_cache WHERE {}",
            HOLDS_HASH.replace("{col}", "payload_json")
        ))
        .and_then(|mut statement| {
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<Vec<_>, _>>()
        })
        .unwrap_or_default();
    for (rowid, payload) in branch_rows {
        if let Some(stripped) = staff_pin_vault::redact_pin_hashes_in_text(&payload) {
            conn.execute(
                "UPDATE branch_ops_cache SET payload_json = ?1 WHERE rowid = ?2",
                rusqlite::params![stripped, rowid],
            )
            .map_err(|e| format!("wipe staff PIN hashes from branch cache: {e}"))?;
            report.branch_cache_rows += 1;
        }
    }
    Ok(report)
}

fn value_string_alias(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn value_bool_alias(value: &Value, keys: &[&str]) -> Option<bool> {
    let mut saw_true = false;
    for key in keys {
        let Some(value) = value.get(*key).and_then(Value::as_bool) else {
            continue;
        };
        if !value {
            return Some(false);
        }
        saw_true = true;
    }
    saw_true.then_some(true)
}

fn parse_staff_auth_current_shift(value: &Value) -> Option<StaffAuthCacheCurrentShift> {
    let shift_id = value_string_alias(value, &["shift_id", "shiftId"])?;
    Some(StaffAuthCacheCurrentShift {
        shift_id,
        terminal_id: value_string_alias(value, &["terminal_id", "terminalId"]),
        terminal_name: value_string_alias(value, &["terminal_name", "terminalName"]),
        role: value_string_alias(value, &["role"]),
        checked_in_at: value_string_alias(value, &["checked_in_at", "checkedInAt"]),
        currency: value_string_alias(value, &["currency"])
            .and_then(|value| crate::fiscal::payload_builder::normalize_currency_code(&value)),
    })
}

fn parse_staff_auth_entry(value: &Value) -> Option<StaffAuthCacheEntry> {
    let id = value_string_alias(value, &["id"])?;
    let current_shift = value
        .get("current_shift")
        .or_else(|| value.get("currentShift"))
        .and_then(parse_staff_auth_current_shift);

    let permissions = value
        .get("permissions")
        .and_then(Value::as_array)
        .map(|names| {
            names
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    Some(StaffAuthCacheEntry {
        id,
        branch_ids: value
            .get("branch_ids")
            .or_else(|| value.get("branchIds"))
            .map(|v| serde_json::from_value(v.clone()).unwrap_or_default()),
        can_login_pos: value_bool_alias(value, &["can_login_pos", "canLoginPos", "canLoginPOS"]),
        has_pin: value_bool_alias(value, &["has_pin", "hasPin"]),
        is_active: value_bool_alias(value, &["is_active", "isActive"]),
        current_shift,
        permissions,
    })
}

fn parse_staff_auth_cache(raw: &str) -> Result<StaffAuthDirectoryCache, String> {
    let payload: Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid staff auth cache: {e}"))?;
    let branch_id = value_string_alias(&payload, &["branch_id", "branchId"]).unwrap_or_default();
    let staff = payload
        .get("staff")
        .and_then(Value::as_array)
        .map(|entries| entries.iter().filter_map(parse_staff_auth_entry).collect())
        .unwrap_or_default();

    Ok(StaffAuthDirectoryCache { branch_id, staff })
}

/// Read the identity fields used by shift opening from this store's directory.
pub(crate) fn support_shift_staff_name(
    conn: &rusqlite::Connection,
    branch_id: &str,
    staff_id: &str,
) -> Option<String> {
    let key = staff_auth_cache_key(branch_id);
    let scoped_key = crate::group_scope::setting_key(conn, STAFF_AUTH_CACHE_CATEGORY, &key);
    let read = |key: &str| {
        conn.query_row(
            "SELECT setting_value FROM local_settings WHERE setting_category=?1 AND setting_key=?2",
            rusqlite::params![STAFF_AUTH_CACHE_CATEGORY, key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()
    };
    let raw = match read(&scoped_key)? {
        Some(raw) => raw,
        None if scoped_key != key => read(&key)??,
        None => return None,
    };
    let directory: Value = serde_json::from_str(&raw).ok()?;
    if staff_auth_cache_row_branch(&directory, &key) != branch_id {
        return None;
    }
    let mut matches = directory
        .get("staff")?
        .as_array()?
        .iter()
        .filter(|entry| value_string_alias(entry, &["id"]).as_deref() == Some(staff_id));
    let entry = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let staff = parse_staff_auth_entry(entry)?;
    if staff.is_active != Some(true)
        || staff.can_login_pos != Some(true)
        || !staff_assigned_to_branch(&staff, branch_id)
    {
        return None;
    }
    Some(value_string_alias(entry, &["name"]).unwrap_or_else(|| {
        let first = value_string_alias(entry, &["firstName", "first_name"]).unwrap_or_default();
        let last = value_string_alias(entry, &["lastName", "last_name"]).unwrap_or_default();
        let name = format!("{first} {last}").trim().to_owned();
        if name.is_empty() {
            "Staff".into()
        } else {
            name
        }
    }))
}

fn canonicalize_staff_auth_entry(entry_obj: &mut Map<String, Value>) {
    let entry_value = Value::Object(entry_obj.clone());

    if let Some(value) = value_bool_alias(
        &entry_value,
        &["can_login_pos", "canLoginPos", "canLoginPOS"],
    ) {
        entry_obj.insert("canLoginPos".to_string(), Value::Bool(value));
    }
    if let Some(value) = value_bool_alias(&entry_value, &["has_pin", "hasPin"]) {
        entry_obj.insert("hasPin".to_string(), Value::Bool(value));
    }
    // The hash itself goes to the credential store, never into this row.
    if value_string_alias(&entry_value, &["pin_hash", "pinHash"]).is_some() {
        entry_obj
            .entry("hasPin".to_string())
            .or_insert(Value::Bool(true));
    }
    if let Some(value) = value_bool_alias(&entry_value, &["is_active", "isActive"]) {
        entry_obj.insert("isActive".to_string(), Value::Bool(value));
    }
    if !entry_obj.contains_key("currentShift") {
        if let Some(value) = entry_obj.get("current_shift").cloned() {
            entry_obj.insert("currentShift".to_string(), value);
        }
    }

    entry_obj.remove("can_login_pos");
    entry_obj.remove("has_pin");
    entry_obj.remove("is_active");
    entry_obj.remove("current_shift");
    strip_entry_pin_hash(entry_obj);
}

fn redact_staff_auth_hashes(staff_entries: &Value) -> Value {
    let mut public_entries = staff_entries.clone();
    let Some(entries) = public_entries.as_array_mut() else {
        return public_entries;
    };
    for entry in entries {
        if let Some(obj) = entry.as_object_mut() {
            obj.remove("pin_hash");
            obj.remove("pinHash");
        }
    }
    public_entries
}

/// Persist a staff auth directory payload (as returned by
/// `/api/pos/staff-directory`) into `local_settings.staff_auth_cache`,
/// keyed by organization/group/terminal and eligible store, and its PIN hashes into the OS credential store
/// (`staff_pin_vault.rs`). The SQLite row never holds a hash. The structure
/// is wrapped so the reader's schema-drift tolerance (version + synced_at
/// envelope) is preserved.
#[cfg(test)]
fn persist_staff_auth_cache(
    db: &db::DbState,
    branch_id: &str,
    staff_entries: &Value,
) -> Result<(), String> {
    let scope = crate::group_scope::SharedScope::capture(db)?;
    persist_staff_auth_cache_with_scope(db, branch_id, staff_entries, &scope)
}

fn persist_staff_auth_cache_with_scope(
    db: &db::DbState,
    branch_id: &str,
    staff_entries: &Value,
    scope: &crate::group_scope::SharedScope,
) -> Result<(), String> {
    scope.ensure(db)?;

    // A person listed without a hash keeps the one the vault holds, unless
    // the directory says the PIN is gone.
    let vault_scope = if scope.organization.is_empty() {
        branch_id.trim().to_string()
    } else {
        scope.key()
    };
    let eligible_entries: Value = Value::Array(
        staff_entries
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|entry| {
                parse_staff_auth_entry(entry)
                    .is_some_and(|entry| staff_assigned_to_branch(&entry, branch_id))
            })
            .collect(),
    );
    if let Err(error) = staff_pin_vault::save_directory(
        &vault_scope,
        &directory_pin_entries(&eligible_entries),
        Utc::now(),
    ) {
        warn!(%error, "Staff PIN hashes could not be saved; offline check-in is unavailable");
    }

    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    if *scope != crate::group_scope::SharedScope::read(&conn) {
        return Err("SHARED_GROUP_CHANGED".into());
    }
    let mut merged_staff = eligible_entries.as_array().cloned().unwrap_or_default();
    for entry in &mut merged_staff {
        let Some(entry_obj) = entry.as_object_mut() else {
            continue;
        };
        canonicalize_staff_auth_entry(entry_obj);
    }

    let payload = serde_json::json!({
        "version": 1,
        "branch_id": branch_id,
        "synced_at": Utc::now().to_rfc3339(),
        "staff": merged_staff,
    });
    db::set_setting(
        &conn,
        STAFF_AUTH_CACHE_CATEGORY,
        &crate::group_scope::setting_key(
            &conn,
            STAFF_AUTH_CACHE_CATEGORY,
            &staff_auth_cache_key(branch_id),
        ),
        &payload.to_string(),
    )
    .map_err(|e| format!("persist staff auth cache: {e}"))
}

// The server resolves the branch from the terminal credential. During a move
// that identity can change before the local settings notification arrives.
fn verify_directory_scope(
    response: &Value,
    scope: &crate::group_scope::SharedScope,
    branch_id: &str,
) -> Result<(), String> {
    if response.get("branchId").and_then(Value::as_str) != Some(branch_id) {
        return Err("STAFF_DIRECTORY_STORE_MISMATCH".into());
    }
    let group = match response.get("group_id") {
        Some(Value::String(group)) if !group.is_empty() => group,
        Some(Value::Null) | None => &scope.organization,
        _ => return Err("SHARED_GROUP_CHANGED".into()),
    };
    if group != &scope.group {
        return Err("SHARED_GROUP_CHANGED".into());
    }
    if !response["staff"].is_array() {
        return Err("STAFF_DIRECTORY_UNAVAILABLE".into());
    }
    Ok(())
}

// Only the last successful refresh in this process can establish absence.
// A cached list remains useful for offline sign-in, never for inferring removal.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum GiftCloseAccess {
    Active,
    Closer,
    Removed,
    Unknown,
}

type GiftCloseDirectory = (
    crate::group_scope::SharedScope,
    HashMap<String, GiftCloseAccess>,
);
static GIFT_CLOSE_DIRECTORY: Mutex<(u64, Option<GiftCloseDirectory>)> = Mutex::new((0, None));

pub(crate) fn begin_gift_close_refresh() -> u64 {
    let mut state = GIFT_CLOSE_DIRECTORY
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    state.0 += 1;
    state.1 = None;
    state.0
}

pub(crate) fn publish_gift_close_directory(
    generation: u64,
    scope: &crate::group_scope::SharedScope,
    staff: &Value,
) {
    let Some(entries) = staff.as_array() else {
        return;
    };
    let mut access = HashMap::new();
    for entry in entries {
        let Some(person) = parse_staff_auth_entry(entry) else {
            return;
        };
        let Ok(id) = Uuid::parse_str(&person.id) else {
            return;
        };
        let status = if !staff_assigned_to_branch(&person, &scope.branch)
            || person.can_login_pos == Some(false)
            || person.is_active == Some(false)
        {
            GiftCloseAccess::Removed
        } else if person.can_login_pos != Some(true) || person.is_active != Some(true) {
            GiftCloseAccess::Unknown
        } else if person
            .permissions
            .iter()
            .any(|right| right == "pos.orders.cancel")
        {
            GiftCloseAccess::Closer
        } else {
            GiftCloseAccess::Active
        };
        if access.insert(id.to_string(), status).is_some() {
            return;
        }
    }
    let mut state = GIFT_CLOSE_DIRECTORY
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if state.0 == generation {
        state.1 = Some((scope.clone(), access));
    }
}

pub(crate) fn gift_close_access(conn: &rusqlite::Connection, staff_id: &str) -> GiftCloseAccess {
    if crate::order_notice_recovery::known_offline() {
        begin_gift_close_refresh();
        return GiftCloseAccess::Unknown;
    }
    let scope = crate::group_scope::SharedScope::read(conn);
    let state = GIFT_CLOSE_DIRECTORY
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match &state.1 {
        Some((current, entries))
            if *current == scope
                && !scope.organization.is_empty()
                && !scope.branch.is_empty()
                && !scope.terminal.is_empty() =>
        {
            entries
                .get(&staff_id.to_ascii_lowercase())
                .copied()
                .unwrap_or(GiftCloseAccess::Removed)
        }
        _ => GiftCloseAccess::Unknown,
    }
}

pub(crate) fn gift_close_approvers(conn: &rusqlite::Connection) -> Vec<String> {
    if crate::order_notice_recovery::known_offline() {
        begin_gift_close_refresh();
        return Vec::new();
    }
    let scope = crate::group_scope::SharedScope::read(conn);
    let state = GIFT_CLOSE_DIRECTORY
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some((current, staff)) = &state.1 else {
        return Vec::new();
    };
    if *current != scope {
        return Vec::new();
    }
    let mut ids: Vec<_> = staff
        .iter()
        .filter(|(_, access)| **access == GiftCloseAccess::Closer)
        .map(|(id, _)| id.clone())
        .collect();
    ids.sort_unstable();
    ids
}

// This identifies whose PIN to send for the close. No manager grant is issued.
pub(crate) fn identify_gift_closer(
    db: &db::DbState,
    auth: &AuthState,
    pin: &str,
) -> Option<String> {
    verify_manager_pin_with_lockout(pin, MoneyApproval::VoidOrders, db, auth)
        .ok()
        .flatten()
}

/// Fetch the staff directory (including `currentShift` data for cross-
/// terminal busy state) from the admin dashboard and persist it to the
/// local staff auth cache. Safe to call on any poll interval or event
/// trigger; idempotent.
///
/// The server endpoint is `/api/pos/staff-directory?branchId={id}`, added
/// as part of the cross-terminal staff exclusivity feature. If the
/// credentials aren't configured (fresh install, keyring not yet
/// populated), this returns an error and the caller should fall back to
/// whatever staff auth cache is currently on disk (which may be stale or
/// empty — the verify flow handles both).
pub async fn refresh_staff_auth_directory(
    db: &db::DbState,
    branch_id_override: Option<&str>,
) -> Result<Value, String> {
    let generation = begin_gift_close_refresh();
    let admin_url = storage::get_credential("admin_dashboard_url")
        .or_else(|| storage::get_credential("admin_url"))
        .ok_or_else(|| "admin_url credential not configured".to_string())?;
    let api_key = storage::get_credential("pos_api_key")
        .or_else(|| storage::get_credential("api_key"))
        .ok_or_else(|| "pos_api_key credential not configured".to_string())?;
    let branch_id = branch_id_override
        .map(|s| s.to_string())
        .or_else(|| storage::get_credential("branch_id"))
        .ok_or_else(|| "branch_id unavailable (not in payload or keyring)".to_string())?;
    let branch_id = branch_id.trim().to_string();
    if branch_id.is_empty() {
        return Err("branch_id is empty".into());
    }

    // Wave 9 medium: branch_id is a UUID in practice, but defensive
    // validation here rejects anything that isn't UUID-shaped BEFORE the
    // request fires. Previously a non-UUID value (corrupted keyring, a
    // test fixture that slipped through, an admin response with a new
    // shape) would interpolate raw into the query string and produce a
    // malformed URL that could bypass the admin-side path allowlist.
    // `validate_terminal_id_path_safe` enforces the same 8-4-4-4-12 hex
    // shape used for terminal_id (C2/C3 in W1); reusing it avoids a
    // duplicate validator.
    let branch_id = crate::core_helpers::validate_terminal_id_path_safe(&branch_id)
        .map_err(|e| format!("branch_id: {e}"))?;
    let shared_scope = crate::group_scope::SharedScope::capture(db)?;
    if !shared_scope.branch.is_empty() && shared_scope.branch != branch_id {
        return Err("STAFF_DIRECTORY_STORE_MISMATCH".into());
    }
    let path = format!("/api/pos/staff-directory?branchId={branch_id}");
    let response = api::fetch_from_admin(&admin_url, &api_key, &path, "GET", None).await?;

    shared_scope.ensure(db)?;
    if response.get("success").and_then(Value::as_bool) != Some(true) {
        let reason = response
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("staff directory fetch failed");
        return Err(reason.to_string());
    }

    verify_directory_scope(&response, &shared_scope, branch_id)?;
    let staff_entries = response["staff"].clone();
    let staff_count = staff_entries.as_array().map(|arr| arr.len()).unwrap_or(0);

    persist_staff_auth_cache_with_scope(db, branch_id, &staff_entries, &shared_scope)?;
    publish_gift_close_directory(generation, &shared_scope, &staff_entries);
    let public_staff_entries = redact_staff_auth_hashes(&staff_entries);

    // Surface the set of staff IDs that are busy on some OTHER terminal.
    // This is a convenience for the check-in UI so it doesn't need to know
    // the current terminal id or walk the `currentShift` field itself.
    let current_terminal_id = storage::get_credential("terminal_id")
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    let mut busy_elsewhere_ids: Vec<String> = Vec::new();
    if let Some(arr) = staff_entries.as_array() {
        for entry in arr {
            let Some(staff_id) = entry.get("id").and_then(Value::as_str) else {
                continue;
            };
            let Some(current_shift) = entry.get("currentShift").filter(|v| !v.is_null()) else {
                continue;
            };
            let shift_terminal = current_shift
                .get("terminalId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if shift_terminal.is_empty() {
                continue;
            }
            if current_terminal_id.is_empty() || shift_terminal != current_terminal_id {
                busy_elsewhere_ids.push(staff_id.to_string());
            }
        }
    }

    // The start of the terminal's CURRENT business day (its last Z), so callers
    // can tell a shift that belongs to today from one left open weeks ago. A
    // business day may legitimately run for days, so this is a boundary to
    // compare against — never a wall-clock age limit.
    let business_day_start_at = db
        .conn
        .lock()
        .ok()
        .map(|conn| business_day::resolve_period_start(&conn, branch_id, None));

    Ok(serde_json::json!({
        "success": true,
        "branchId": branch_id,
        "currentTerminalId": current_terminal_id,
        "staff": public_staff_entries,
        "busyElsewhereStaffIds": busy_elsewhere_ids,
        "businessDayStartAt": business_day_start_at,
        "staffCount": staff_count,
        "syncedAt": Utc::now().to_rfc3339(),
    }))
}

fn check_in_verify_failure(code: &str, error: &str) -> Value {
    serde_json::json!({
        "success": false,
        "reasonCode": code,
        "error": error,
    })
}

/// Build the "staff is checked in on another terminal" failure payload. The
/// React layer uses `terminalName` and `role` to render a localized message
/// like "Checked in at {terminal} as {role}"; the `shiftId` is useful for
/// diagnostics but not shown to the operator.
fn check_in_busy_elsewhere_failure(current: &StaffAuthCacheCurrentShift) -> Value {
    let terminal_name = current.terminal_name.as_deref().unwrap_or("").to_string();
    let role = current.role.as_deref().unwrap_or("").to_string();
    serde_json::json!({
        "success": false,
        "reasonCode": "staff_busy_elsewhere",
        "error": "Staff is checked in on another terminal.",
        "busyTerminalId": current.terminal_id,
        "busyTerminalName": terminal_name,
        "busyRole": role,
        "busyShiftId": current.shift_id,
        "busyCheckedInAt": current.checked_in_at,
        "busyShiftCurrency": current.currency,
    })
}

fn grant_key(session_id: &str, scope: PrivilegedActionScope) -> String {
    format!("{session_id}:{}", scope.as_str())
}

fn prune_expired_privileged_grants(auth: &AuthState, now: DateTime<Utc>) {
    if let Ok(mut grants) = auth.privileged_grants.lock() {
        grants.retain(|_, expires_at| *expires_at > now);
    }
}

fn clear_privileged_grants_for_session(auth: &AuthState, session_id: &str) {
    let prefix = format!("{session_id}:");
    if let Ok(mut grants) = auth.privileged_grants.lock() {
        grants.retain(|key, _| !key.starts_with(&prefix));
    }
    if let Ok(mut grants) = auth.manager_grants.lock() {
        grants.retain(|key, _| !key.starts_with(&prefix));
    }
    if let Ok(mut prompts) = auth.money_prompts.lock() {
        prompts.retain(|(owner, _), _| owner != session_id);
    }
}

fn manager_grant_key(session_id: &str, approval: MoneyApproval) -> String {
    format!(
        "{session_id}:{}:{}",
        PrivilegedActionScope::CashDrawerControl.as_str(),
        approval.as_str()
    )
}

fn record_manager_grant_at(
    auth: &AuthState,
    session_id: &str,
    approval: MoneyApproval,
    approver_staff_id: &str,
    now: DateTime<Utc>,
    local_operation: Option<MoneyOperation>,
) -> Result<DateTime<Utc>, String> {
    let expires_at = now + Duration::seconds(PRIVILEGED_ACTION_TTL_SECONDS);
    let mut grants = auth
        .manager_grants
        .lock()
        .map_err(|e| format!("manager grants mutex poisoned: {e}"))?;
    grants.insert(
        local_operation.map_or_else(
            || manager_grant_key(session_id, approval),
            |operation| local_manager_grant_key(session_id, operation),
        ),
        ManagerGrant {
            approver_staff_id: approver_staff_id.to_string(),
            expires_at,
        },
    );
    Ok(expires_at)
}

fn local_manager_grant_key(session_id: &str, operation: MoneyOperation) -> String {
    format!("{session_id}:local_money:{operation:?}")
}

/// Use the manager's approval: once, while fresh.
fn take_manager_grant_at(
    auth: &AuthState,
    session_id: &str,
    approval: MoneyApproval,
    now: DateTime<Utc>,
) -> Option<ManagerGrant> {
    let mut grants = auth.manager_grants.lock().ok()?;
    grants.retain(|_, grant| grant.expires_at > now);
    grants.remove(&manager_grant_key(session_id, approval))
}

/// Where a manager's approval given without a terminal session is kept.
const TERMINAL_GRANT_OWNER: &str = "terminal";

/// A manager's approval belongs to the terminal session it was given in, or to
/// the terminal itself when there is none: a paid cancellation needs no
/// session (07/10/2026, the session had expired while the till stayed open).
fn manager_grant_owner(session: Option<&StaffSession>) -> String {
    session
        .map(|session| session.session_id.clone())
        .unwrap_or_else(|| TERMINAL_GRANT_OWNER.to_string())
}

/// Use a manager's own-PIN approval of `approval` given at this till: once,
/// while fresh. Answers whose PIN approved it.
pub fn take_manager_approval(
    auth: &AuthState,
    conn: &rusqlite::Connection,
    approval: MoneyApproval,
) -> Option<String> {
    let session = get_current_session_in_connection(auth, conn);
    take_manager_grant_at(
        auth,
        &manager_grant_owner(session.as_ref()),
        approval,
        Utc::now(),
    )
    .map(|grant| grant.approver_staff_id)
}

/// The staff who may give `approval` with their own PIN, with their PIN
/// hashes from the credential store: active, allowed to log in to the POS,
/// with a PIN, and holding one of its store permissions. Default-deny, as the
/// check-in.
fn approval_candidates(
    cache: StaffAuthDirectoryCache,
    branch_id: &str,
    approval: MoneyApproval,
    vault_scope: &str,
) -> Vec<(String, String)> {
    let required = approval.catalogue_permissions();
    cache
        .staff
        .into_iter()
        .filter(|entry| entry.is_active == Some(true) && entry.can_login_pos == Some(true))
        .filter(|entry| staff_assigned_to_branch(entry, branch_id))
        .filter(|entry| entry.has_pin == Some(true))
        .filter(|entry| {
            entry
                .permissions
                .iter()
                .any(|name| required.contains(&name.as_str()))
        })
        .filter_map(|entry| {
            let staff_id = entry.id.trim().to_string();
            let hash = staff_pin_vault::hash_for(vault_scope, &staff_id)?;
            Some((staff_id, hash))
        })
        .collect()
}

/// Whether anyone in this branch's staff directory could approve `approval`
/// with their own PIN on this till (false without a readable directory).
pub(crate) fn manager_approval_available(
    conn: &rusqlite::Connection,
    branch_id: &str,
    approval: MoneyApproval,
) -> bool {
    branch_approval_candidates(conn, branch_id, approval)
        .is_some_and(|candidates| !candidates.is_empty())
}

/// For the PIN pad only: true when this branch's directory is known and
/// nobody in it can approve. A directory the till does not have yet is not
/// proof that nobody can (Android parity: managerApprovalKnownUnavailable).
pub(crate) fn manager_approval_known_unavailable(
    conn: &rusqlite::Connection,
    branch_id: &str,
    approval: MoneyApproval,
) -> bool {
    branch_approval_candidates(conn, branch_id, approval)
        .is_some_and(|candidates| candidates.is_empty())
}

/// The staff who could approve with their PIN, or `None` when this till has
/// no readable staff directory for the branch.
fn branch_approval_candidates(
    conn: &rusqlite::Connection,
    branch_id: &str,
    approval: MoneyApproval,
) -> Option<Vec<(String, String)>> {
    let setting_key = staff_auth_cache_key(branch_id);
    let raw = db::get_setting(conn, STAFF_AUTH_CACHE_CATEGORY, &setting_key)?;
    let raw = adopt_legacy_pin_hashes(conn, &setting_key, raw);
    let cache = parse_staff_auth_cache(&raw).ok()?;
    if !cache.branch_id.trim().is_empty() && cache.branch_id.trim() != branch_id.trim() {
        return None;
    }
    Some(approval_candidates(
        cache,
        branch_id.trim(),
        approval,
        &staff_vault_scope_key(conn, branch_id),
    ))
}

pub fn manager_approval_availability(
    arg0: Option<Value>,
    db: &db::DbState,
) -> Result<Value, String> {
    let approval = arg0
        .as_ref()
        .and_then(extract_approval)
        .ok_or("Invalid money approval")?;
    let branch_id = resolve_current_branch_id(db)?;
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    Ok(serde_json::json!({
        "available": !manager_approval_known_unavailable(&conn, &branch_id, approval),
        "permission": approval.catalogue_permissions()[0],
    }))
}

fn record_privileged_grant_at(
    auth: &AuthState,
    session_id: &str,
    scope: PrivilegedActionScope,
    now: DateTime<Utc>,
) -> Result<DateTime<Utc>, String> {
    let expires_at = now + Duration::seconds(PRIVILEGED_ACTION_TTL_SECONDS);
    let mut grants = auth
        .privileged_grants
        .lock()
        .map_err(|e| format!("privileged grants mutex poisoned: {e}"))?;
    grants.insert(grant_key(session_id, scope), expires_at);
    Ok(expires_at)
}

fn has_fresh_privileged_grant_at(
    auth: &AuthState,
    session_id: &str,
    scope: PrivilegedActionScope,
    now: DateTime<Utc>,
) -> bool {
    prune_expired_privileged_grants(auth, now);
    auth.privileged_grants
        .lock()
        .ok()
        .and_then(|grants| grants.get(&grant_key(session_id, scope)).cloned())
        .map(|expires_at| expires_at > now)
        .unwrap_or(false)
}

fn resolve_current_terminal_id(db: &db::DbState) -> Result<String, String> {
    // Keyring-first: the OS credential store is authoritative for terminal_id
    // (DPAPI-backed on Windows via the `keyring` crate). Plaintext
    // `local_settings` is read only as a backward-compat fallback for installs
    // that haven't yet been hydrated to the keyring. The purge step after
    // hydration removes the plaintext row once it's confirmed in the keyring.
    if let Some(terminal_id) = storage::get_credential("terminal_id")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        return Ok(terminal_id);
    }

    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    db::get_setting(&conn, "terminal", "terminal_id")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or("Current terminal is not configured in local storage".to_string())
}

fn resolve_current_branch_id(db: &db::DbState) -> Result<String, String> {
    if let Some(branch_id) = storage::get_credential("branch_id")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        return Ok(branch_id);
    }
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    db::get_setting(&conn, "terminal", "branch_id")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or("Current branch is not configured in local storage".to_string())
}

fn current_terminal_has_cash_drawer_role(db: &db::DbState) -> Result<bool, String> {
    with_current_drawer_roster(db, terminal_has_cash_drawer_role_in_connection)
}

fn current_terminal_has_checked_in_drawer_role(db: &db::DbState) -> Result<bool, String> {
    with_current_drawer_roster(db, terminal_has_checked_in_drawer_role_in_connection)
}

fn with_current_drawer_roster<T>(
    db: &db::DbState,
    read: impl FnOnce(&rusqlite::Connection, &str, &str) -> Result<T, String>,
) -> Result<T, String>
where
    T: Default,
{
    let terminal_id = resolve_current_terminal_id(db)?;
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    // A till with no branch has no shift of this branch: nobody is on shift
    // (not an error), as before the branch scope.
    let Some(branch_id) = terminal_identity_value(&conn, "branch_id") else {
        return Ok(T::default());
    };
    read(&conn, &terminal_id, &branch_id)
}

/// The caller names the till's terminal AND branch, from the source it is
/// allowed to read: support and delivery pass their bound non-secret identity
/// and never reach the keyring here.
fn terminal_has_cash_drawer_role_in_connection(
    conn: &rusqlite::Connection,
    terminal_id: &str,
    branch_id: &str,
) -> Result<bool, String> {
    use crate::order_ownership::ACTIVE_CASHIER_SHIFT;
    // The same terminal id in another branch is another till (review
    // 05/12/2026): only this branch's shifts count.
    let branch_id = branch_id.trim();
    if branch_id.is_empty() {
        return Ok(false);
    }
    conn.query_row(
        &format!(
            // Presence: the drawer belongs to this till even when support opened the shift.
            "SELECT EXISTS(SELECT 1 FROM staff_shifts ss
                  WHERE ss.terminal_id = ?1 AND ss.branch_id = ?2 AND {ACTIVE_CASHIER_SHIFT})"
        ),
        rusqlite::params![terminal_id, branch_id],
        |row| row.get(0),
    )
    .map_err(|error| format!("read active cashier shifts: {error}"))
}

/// Authority: an own-PIN Staff check-in on this till can lend a marked shift's rights.
pub(crate) fn shift_can_lend_authority<
    S: std::borrow::Borrow<crate::hosted_staff_sessions::HostedStaffSession>,
>(
    staff_id: &str,
    terminal_id: &str,
    marked: bool,
    opened_at: &str,
    now: DateTime<Utc>,
    hosted_check_in: impl FnOnce() -> Option<S>,
) -> bool {
    !marked
        || hosted_check_in().is_some_and(|session| {
            let session = session.borrow();
            session.staff_id == staff_id.trim()
                && session.terminal_id == terminal_id
                && session.expires_at > now
                && session.checked_in_at <= now
                && DateTime::parse_from_rfc3339(opened_at)
                    .is_ok_and(|opened_at| session.checked_in_at >= opened_at)
        })
}

#[derive(Default)]
struct DrawerRoster {
    present: bool,
    checked_in: bool,
}

fn drawer_roster_in_connection(
    conn: &rusqlite::Connection,
    terminal_id: &str,
    branch_id: &str,
) -> Result<DrawerRoster, String> {
    use crate::order_ownership::ACTIVE_CASHIER_SHIFT;
    let read_error = |error| format!("read active cashier shifts: {error}");
    let branch_id = branch_id.trim();
    let mut roster = DrawerRoster::default();
    if branch_id.is_empty() {
        return Ok(roster);
    }
    let mut stmt = conn.prepare(&format!(
        "SELECT ss.staff_id, instr(COALESCE(ss.notes,''), '[OPENED_BY_SUPPORT]') != 0, ss.check_in_time
         FROM staff_shifts ss
         WHERE ss.terminal_id = ?1 AND ss.branch_id = ?2 AND {ACTIVE_CASHIER_SHIFT}
         ORDER BY 2"
    )).map_err(read_error)?;
    let mut rows = stmt.query([terminal_id, branch_id]).map_err(read_error)?;
    let now = Utc::now();
    while let Some(row) = rows.next().map_err(read_error)? {
        roster.present = true;
        let staff_id: String = row.get(0).map_err(read_error)?;
        let marked: bool = row.get(1).map_err(read_error)?;
        if shift_can_lend_authority(
            &staff_id,
            terminal_id,
            marked,
            &row.get::<_, String>(2).map_err(read_error)?,
            now,
            || crate::hosted_staff_sessions::usable(&staff_id, now),
        ) {
            roster.checked_in = true;
            break;
        }
    }
    Ok(roster)
}

fn terminal_has_checked_in_drawer_role_in_connection(
    conn: &rusqlite::Connection,
    terminal_id: &str,
    branch_id: &str,
) -> Result<bool, String> {
    drawer_roster_in_connection(conn, terminal_id, branch_id).map(|roster| roster.checked_in)
}

pub(crate) fn terminal_identity_value(conn: &rusqlite::Connection, key: &str) -> Option<String> {
    storage::get_credential(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            db::get_setting(conn, "terminal", key)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
}

fn verify_privileged_pin_with_lockout(
    pin: &str,
    role: &str,
    db: &db::DbState,
    auth: &AuthState,
) -> Result<bool, String> {
    let mut lockout = auth
        .lockout
        .lock()
        .map_err(|e| format!("mutex poisoned: {e}"))?;
    let key = if role == "admin" {
        "admin_pin_hash"
    } else {
        "staff_pin_hash"
    };

    let hash = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| format!("begin privileged lockout check: {e}"))?;
        let persisted_lockout = load_lockout_from_db(&conn);
        if let Err(e) = check_lockout(&persisted_lockout) {
            let _ = conn.execute_batch("ROLLBACK");
            *lockout = persisted_lockout;
            return Err(e);
        }
        let hash = db::get_setting(&conn, "staff", key);
        conn.execute_batch("COMMIT").map_err(|e| {
            let _ = conn.execute_batch("ROLLBACK");
            format!("commit privileged lockout check: {e}")
        })?;
        *lockout = persisted_lockout;
        hash
    };

    let pin_ok = match hash.as_deref() {
        Some(hash) => {
            bcrypt::verify(pin, hash).map_err(|e| format!("Failed to verify PIN: {e}"))?
        }
        None => false,
    };

    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| format!("begin privileged lockout persist: {e}"))?;
    if pin_ok {
        reset_lockout(&mut lockout);
    } else {
        record_failure(&mut lockout);
    }
    persist_lockout_to_db(&conn, &lockout);
    conn.execute_batch("COMMIT").map_err(|e| {
        let _ = conn.execute_batch("ROLLBACK");
        format!("commit privileged lockout persist: {e}")
    })?;

    Ok(pin_ok)
}

/// The staff member whose own PIN this is, among this branch's staff who may
/// log in to the POS and whose store permissions allow `approval` (fix review
/// 30/09/2026). The PIN is checked on this till against the PIN hashes of the
/// staff directory, the same data the shift check-in trusts; it never checks
/// anyone in. Wrong PINs pause only manager approvals, never terminal login.
/// `Ok(None)`: no such staff member has this PIN.
fn verify_manager_pin_with_lockout(
    pin: &str,
    approval: MoneyApproval,
    db: &db::DbState,
    auth: &AuthState,
) -> Result<Option<String>, PrivilegedActionError> {
    let failure = |error: String| {
        PrivilegedActionError::unauthorized(Some(PrivilegedActionScope::CashDrawerControl), error)
    };
    // Lock order: auth.lockout -> auth.approval_lockout -> db.conn.
    // This path needs only approval_lockout; never acquire login's mutex here.
    let mut lockout = auth
        .approval_lockout
        .lock()
        .map_err(|e| failure(format!("mutex poisoned: {e}")))?;
    let branch_id = resolve_current_branch_id(db).map_err(failure)?;
    let candidates: Vec<(String, String)> = {
        let conn = db.conn.lock().map_err(|e| failure(e.to_string()))?;
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| failure(format!("begin manager approval lockout check: {e}")))?;
        let mut persisted_lockout = load_approval_lockout_from_db(&conn);
        let Some(candidates) = branch_approval_candidates(&conn, &branch_id, approval) else {
            // No directory yet is not "nobody": ask for a staff sync, as before,
            // and count nothing.
            let _ = conn.execute_batch("ROLLBACK");
            return Err(failure(
                "Staff data unavailable offline. Please sync staff while online.".to_string(),
            ));
        };
        if candidates.is_empty() {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(PrivilegedActionError::manager_failure(
                "NO_APPROVER_IN_STORE",
                approval,
                "Nobody in this store can approve this action",
                None,
            ));
        }
        if let Some(minutes) = approval_pause_minutes(&persisted_lockout, Utc::now()) {
            let _ = conn.execute_batch("ROLLBACK");
            *lockout = persisted_lockout;
            return Err(PrivilegedActionError::manager_failure(
                "APPROVALS_PAUSED",
                approval,
                "Too many wrong manager PINs",
                Some(minutes),
            ));
        }
        // A finished pause starts a new five-attempt window, like Android.
        if persisted_lockout.attempts >= MAX_FAILED_APPROVALS {
            reset_lockout(&mut persisted_lockout);
        }
        conn.execute_batch("COMMIT").map_err(|e| {
            let _ = conn.execute_batch("ROLLBACK");
            failure(format!("commit manager approval lockout check: {e}"))
        })?;
        *lockout = persisted_lockout;
        candidates
    };

    // bcrypt without the database lock (see `login`).
    let approver = candidates
        .into_iter()
        .find(|(_, hash)| bcrypt::verify(pin, hash).unwrap_or(false))
        .map(|(staff_id, _)| staff_id);

    let conn = db.conn.lock().map_err(|e| failure(e.to_string()))?;
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| failure(format!("begin manager approval lockout persist: {e}")))?;
    if approver.is_some() {
        reset_lockout(&mut lockout);
    } else {
        lockout.attempts += 1;
        lockout.last_attempt = Utc::now();
        warn!(
            attempts = lockout.attempts,
            "failed manager approval attempt"
        );
    }
    if let Err(error) = persist_approval_lockout_to_db(&conn, &lockout) {
        let _ = conn.execute_batch("ROLLBACK");
        return Err(failure(error));
    }
    conn.execute_batch("COMMIT").map_err(|e| {
        let _ = conn.execute_batch("ROLLBACK");
        failure(format!("commit manager approval lockout persist: {e}"))
    })?;
    if let Some(minutes) = approval_pause_minutes(&lockout, Utc::now()) {
        return Err(PrivilegedActionError::manager_failure(
            "APPROVALS_PAUSED",
            approval,
            "Too many wrong manager PINs",
            Some(minutes),
        ));
    }
    Ok(approver)
}

fn approval_pause_minutes(lockout: &LockoutEntry, now: DateTime<Utc>) -> Option<i64> {
    if lockout.attempts < MAX_FAILED_APPROVALS {
        return None;
    }
    let remaining = Duration::minutes(APPROVAL_LOCKOUT_MINUTES) - (now - lockout.last_attempt);
    (remaining > Duration::zero()).then(|| (remaining.num_milliseconds() + 59_999) / 60_000)
}

fn load_approval_lockout_from_db(conn: &rusqlite::Connection) -> LockoutEntry {
    LockoutEntry {
        attempts: db::get_setting(conn, "staff", APPROVAL_LOCKOUT_ATTEMPTS_KEY)
            .and_then(|value| value.parse().ok())
            .unwrap_or(0),
        last_attempt: db::get_setting(conn, "staff", APPROVAL_LOCKOUT_LAST_ATTEMPT_KEY)
            .and_then(|value| DateTime::parse_from_rfc3339(&value).ok())
            .map(|time| time.with_timezone(&Utc))
            .unwrap_or_else(|| DateTime::from_timestamp(0, 0).expect("valid epoch")),
    }
}

fn persist_approval_lockout_to_db(
    conn: &rusqlite::Connection,
    lockout: &LockoutEntry,
) -> Result<(), String> {
    db::set_setting(
        conn,
        "staff",
        APPROVAL_LOCKOUT_ATTEMPTS_KEY,
        &lockout.attempts.to_string(),
    )?;
    db::set_setting(
        conn,
        "staff",
        APPROVAL_LOCKOUT_LAST_ATTEMPT_KEY,
        &lockout.last_attempt.to_rfc3339(),
    )
}

#[derive(Clone, Copy)]
enum MoneyApprovalAudit {
    Prompt(MoneyOperation),
    Explicit(MoneyOperation),
}

/// The audit entry of a manager's approval given with their own PIN: who,
/// when, which approval, on which terminal session (none when it had
/// expired). Written before the grant can be used; an approval that cannot be
/// audited is not given.
fn record_manager_approval_audit(
    db: &db::DbState,
    auth: &AuthState,
    session: Option<&StaffSession>,
    approval: MoneyApproval,
    approver_staff_id: &str,
    now: DateTime<Utc>,
    money: Option<MoneyApprovalAudit>,
) -> Result<(), String> {
    let prompt_key = money.map(|money| {
        let operation = match money {
            MoneyApprovalAudit::Prompt(operation) | MoneyApprovalAudit::Explicit(operation) => {
                operation
            }
        };
        (manager_grant_owner(session), operation)
    });
    let prompted = prompt_key.as_ref().and_then(|key| {
        let prompts = auth.money_prompts.lock().ok()?;
        let &(asked_approval, reason) = prompts.get(key)?;
        (asked_approval == approval).then_some((key.1, reason))
    });
    let decision = prompted.or_else(|| match money {
        Some(MoneyApprovalAudit::Explicit(operation)) => {
            Some((operation, MoneyActionReason::ApproverRequired))
        }
        _ => None,
    });
    let mut payload = serde_json::json!({
        "approval": approval.as_str(),
        "scope": PrivilegedActionScope::CashDrawerControl.as_str(),
        "via": "manager_pin",
        "approvedBy": approver_staff_id,
        "sessionStaffId": session.and_then(StaffSession::database_staff_id),
        "approvedAt": now.to_rfc3339(),
    });
    if let Some((operation, reason)) = decision {
        payload["operation"] = serde_json::json!(operation);
        payload["reasonCode"] = serde_json::json!(reason);
    } else {
        payload["reason"] = serde_json::json!(match approval {
            MoneyApproval::VoidOrders => "the order cancellation needs an approver's own PIN",
            MoneyApproval::VoidPayments => "a staff member approved with their own PIN",
        });
    }
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let actor = if Uuid::parse_str(approver_staff_id).is_ok() {
        crate::order_ownership::resolve_audit_actor(&conn, Some(approver_staff_id))
    } else {
        crate::order_ownership::AuditActor::default()
    };
    conn.execute(
        "INSERT INTO recovery_action_log (
             id, action_id, issue_code, entity_type, entity_id,
             success, message, actor_staff_id, actor_staff_name, payload_json, created_at
         ) VALUES (?1, 'manager_approval', ?2, 'approval', ?2, 1, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![
            Uuid::new_v4().to_string(),
            approval.as_str(),
            format!("Approved with a manager PIN ({})", approval.as_str()),
            actor.staff_id,
            actor.staff_name,
            payload.to_string(),
            now.to_rfc3339(),
        ],
    )
    .map_err(|e| format!("write the manager approval audit entry: {e}"))?;
    drop(conn);
    if let Some(key) = prompt_key.filter(|_| prompted.is_some()) {
        if let Ok(mut prompts) = auth.money_prompts.lock() {
            prompts.remove(&key);
        }
    }
    Ok(())
}

/// Check whether the terminal is currently locked out.
fn check_lockout(lockout: &LockoutEntry) -> Result<(), String> {
    if lockout.attempts >= MAX_FAILED_ATTEMPTS {
        let elapsed = Utc::now() - lockout.last_attempt;
        if elapsed < Duration::minutes(LOCKOUT_MINUTES) {
            let remaining = LOCKOUT_MINUTES - elapsed.num_minutes();
            // Preserve the String error ABI and human reason for existing callers.
            return Err(serde_json::json!({
                "code": "AUTH_LOCKED_OUT",
                "minutes": remaining,
                "reason": format!("Too many failed attempts. Try again in {remaining} minute(s)."),
            })
            .to_string());
        }
        // Lockout period has elapsed — will be reset on next successful login
    }
    Ok(())
}

/// Record a failed login attempt.
fn record_failure(lockout: &mut LockoutEntry) {
    lockout.attempts += 1;
    lockout.last_attempt = Utc::now();
    warn!(attempts = lockout.attempts, "failed login attempt");
}

/// Reset the lockout counter (on successful login).
fn reset_lockout(lockout: &mut LockoutEntry) {
    lockout.attempts = 0;
    lockout.last_attempt = Utc::now();
}

/// Load persisted lockout state from local_settings.
///
/// When no persisted `last_attempt` row exists (fresh install, factory reset,
/// or corrupted value), we default to UNIX_EPOCH rather than `Utc::now()`.
/// `Utc::now()` would cause a fresh terminal to appear to have "just had a
/// failed attempt", which is semantically wrong (check_lockout then treats
/// the terminal as recently attempted) and could interact badly with any
/// future logic that gates behavior on attempt recency.
fn load_lockout_from_db(conn: &rusqlite::Connection) -> LockoutEntry {
    let attempts = db::get_setting(conn, "staff", LOCKOUT_ATTEMPTS_KEY)
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);
    let last_attempt = db::get_setting(conn, "staff", LOCKOUT_LAST_ATTEMPT_KEY)
        .and_then(|v| chrono::DateTime::parse_from_rfc3339(&v).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|| {
            chrono::DateTime::<Utc>::from_timestamp(0, 0).expect("UNIX_EPOCH is a valid timestamp")
        });

    LockoutEntry {
        attempts,
        last_attempt,
    }
}

/// Persist lockout state in local_settings.
///
/// Wave 6: previously used `let _ = db::set_setting(...)` which
/// silently discarded any write failure. A persist failure here means
/// the in-memory lockout state (attempts count, last-attempt time)
/// will NOT survive a process restart — a malicious user could evade
/// lockout by forcing the process to restart between attempts. We now
/// log write failures at `warn!` so the issue is at least visible in
/// the audit trail.
fn persist_lockout_to_db(conn: &rusqlite::Connection, lockout: &LockoutEntry) {
    if let Err(e) = db::set_setting(
        conn,
        "staff",
        LOCKOUT_ATTEMPTS_KEY,
        &lockout.attempts.to_string(),
    ) {
        warn!(
            attempts = lockout.attempts,
            error = %e,
            "Failed to persist lockout attempts to DB; lockout will not survive restart"
        );
    }
    if let Err(e) = db::set_setting(
        conn,
        "staff",
        LOCKOUT_LAST_ATTEMPT_KEY,
        &lockout.last_attempt.to_rfc3339(),
    ) {
        warn!(
            error = %e,
            "Failed to persist lockout last_attempt to DB; lockout will not survive restart"
        );
    }
}

/// Create a new session and register it in the auth state.
fn create_session(auth: &AuthState, role: &str, staff_id: &str) -> Value {
    let now = Utc::now();
    let permissions: Vec<String> = if role == "admin" {
        ADMIN_PERMISSIONS.iter().map(|s| s.to_string()).collect()
    } else {
        STAFF_PERMISSIONS.iter().map(|s| s.to_string()).collect()
    };

    let session = StaffSession {
        session_id: Uuid::new_v4().to_string(),
        staff_id: staff_id.to_string(),
        role: role.to_string(),
        permissions,
        login_time: now,
        last_activity: now,
        expires_at: now + Duration::hours(SESSION_MAX_DURATION_HOURS),
    };

    let user_json = session.to_user_json();
    let sid = session.session_id.clone();

    if let Ok(mut sessions) = auth.sessions.lock() {
        sessions.insert(sid.clone(), session);
    }
    if let Ok(mut current) = auth.current_session_id.lock() {
        *current = Some(sid);
    }

    serde_json::json!({
        "success": true,
        "user": user_json,
    })
}

/// Get the current active session (if it exists and is not expired).
fn get_current_session(auth: &AuthState, db: &db::DbState) -> Option<StaffSession> {
    current_session_for_pin(auth)?.effective_at(Utc::now(), || {
        current_terminal_has_checked_in_drawer_role(db).unwrap_or(false)
    })
}

fn get_current_session_in_connection(
    auth: &AuthState,
    conn: &rusqlite::Connection,
) -> Option<StaffSession> {
    current_session_for_pin(auth)?.effective_at(Utc::now(), || {
        terminal_identity_value(conn, "terminal_id")
            .zip(terminal_identity_value(conn, "branch_id"))
            .is_some_and(|(terminal_id, branch_id)| {
                terminal_has_checked_in_drawer_role_in_connection(conn, &terminal_id, &branch_id)
                    .unwrap_or(false)
            })
    })
}

/// Expired sessions are proof of the previous identity only. The terminal
/// role PIN must be verified before one can be made active again.
fn current_session_for_pin(auth: &AuthState) -> Option<StaffSession> {
    let current_id = auth.current_session_id.lock().ok()?.clone()?;
    let sessions = auth.sessions.lock().ok()?;
    sessions.get(&current_id).cloned()
}

// ---------------------------------------------------------------------------
// Public command implementations
// ---------------------------------------------------------------------------

/// Handle auth:login — verify PIN against stored hashes, create a session.
pub fn login(arg0: Option<Value>, db: &db::DbState, auth: &AuthState) -> Result<Value, String> {
    // Extract PIN
    let pin_val = arg0.ok_or("Missing login argument")?;
    let pin = extract_pin(&pin_val).ok_or("Invalid login payload: expected a PIN string")?;

    if pin.is_empty() {
        return Err("PIN is required".into());
    }

    // Read PIN hashes and synchronize lockout state from durable storage.
    // The entire lockout load→check→verify→record→persist flow is wrapped in
    // a single DB transaction + mutex critical section to prevent TOCTOU races
    // if two login attempts arrive simultaneously.
    //
    // ======================================================================
    // LOCK ORDERING INVARIANT — DO NOT VIOLATE
    // ======================================================================
    // Order: `auth.lockout` MUST be acquired BEFORE `db.conn`.
    //
    // Why not "release lockout before acquiring conn" (the naïve safer
    // refactor)? Between the release and the re-acquire, another login
    // thread could acquire `auth.lockout`, read stale lockout state from
    // the DB (our write has not yet committed), and make an authorization
    // decision on it. Holding both across the DB write is what makes the
    // lockout state + DB state consistent under concurrent logins.
    //
    // Terminal-PIN reauthentication also takes auth.lockout. Manager PINs
    // use auth.approval_lockout; if all three are needed, the order is
    // auth.lockout -> auth.approval_lockout -> db.conn. New callers take the same
    // order or you will deadlock. Grep for `lockout.lock()` before adding
    // any new critical section that also touches `db.conn`.
    // ======================================================================
    let mut lockout = auth
        .lockout
        .lock()
        .map_err(|e| format!("mutex poisoned: {e}"))?;

    // Phase 1 — under db.conn: load lockout, check it, read PIN hashes.
    // We release db.conn BEFORE running bcrypt so the ~300 ms per-hash CPU
    // work does not hold the DB write lock (previously it did, blocking
    // every other DB op for ~600 ms on every login attempt). `auth.lockout`
    // stays held across all three phases so concurrent login attempts
    // remain serialized and TOCTOU-safe.
    let (admin_hash, staff_hash) = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| format!("begin auth phase-1 transaction: {e}"))?;

        // Wave 9 H3: `*lockout` is mutated ONLY after Phase-1 COMMIT
        // succeeds. Previously the assignment happened before COMMIT —
        // a rare COMMIT failure (disk full, SQLITE_BUSY) left the
        // in-memory guard out of sync with the aborted DB transaction.
        // The lockout-check failure path still mutates `*lockout` because
        // the check itself is authoritative and the rollback doesn't
        // change what was persisted.
        let persisted_lockout = load_lockout_from_db(&conn);
        if let Err(e) = check_lockout(&persisted_lockout) {
            let _ = conn.execute_batch("ROLLBACK");
            *lockout = persisted_lockout;
            return Err(e);
        }

        let admin_hash = db::get_setting(&conn, "staff", "admin_pin_hash");
        let staff_hash = db::get_setting(&conn, "staff", "staff_pin_hash");

        if let Err(e) = conn.execute_batch("COMMIT") {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(format!("commit auth phase-1 transaction: {e}"));
        }
        *lockout = persisted_lockout;
        (admin_hash, staff_hash)
        // MutexGuard dropped here — DB is free for other operations during bcrypt.
    };

    // Dummy hash used when no PIN is configured, so bcrypt::verify still runs
    // and the total timing remains constant regardless of which hashes exist.
    const DUMMY_HASH: &str = "$2b$12$000000000000000000000uKYMKnMSMFxOuTQFqzfB/F6JcvrFvlq";

    // Phase 2 — CPU-bound bcrypt verification, no DB lock held. We still
    // always verify against BOTH hashes to prevent timing side-channels:
    // an attacker must not be able to distinguish admin/staff/no-PIN by
    // measuring response time (each path runs exactly 2 bcrypt verifications).
    //
    // A bcrypt::verify error (corrupt hash, format mismatch) is logged but
    // still treated as "no match" — logging makes the operational issue
    // visible while keeping the response indistinguishable from a wrong PIN
    // so the attacker cannot learn which hash is corrupt.
    let admin_ok = match bcrypt::verify(&pin, admin_hash.as_deref().unwrap_or(DUMMY_HASH)) {
        Ok(matched) => matched,
        Err(err) => {
            warn!(error = %err, "bcrypt verify failed against admin hash — treating as no-match");
            false
        }
    };
    let staff_ok = match bcrypt::verify(&pin, staff_hash.as_deref().unwrap_or(DUMMY_HASH)) {
        Ok(matched) => matched,
        Err(err) => {
            warn!(error = %err, "bcrypt verify failed against staff hash — treating as no-match");
            false
        }
    };

    // Phase 3 — re-acquire db.conn and persist the outcome (reset or
    // record-failure + persist lockout). Short critical section.
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| format!("begin auth phase-3 transaction: {e}"))?;

    let result = if admin_ok && admin_hash.is_some() {
        reset_lockout(&mut lockout);
        persist_lockout_to_db(&conn, &lockout);
        info!("admin login successful");
        Ok(("admin", "admin-user"))
    } else if staff_ok && staff_hash.is_some() {
        reset_lockout(&mut lockout);
        persist_lockout_to_db(&conn, &lockout);
        info!("staff login successful");
        Ok(("staff", "staff-user"))
    } else {
        record_failure(&mut lockout);
        persist_lockout_to_db(&conn, &lockout);
        Err("Invalid PIN".to_string())
    };

    // Wave 1 C1: if COMMIT fails, the Phase-3 transaction has to be explicitly
    // ROLLBACK'd so SQLite doesn't leave the connection in a half-open
    // transactional state (SQLITE_BUSY on COMMIT does NOT auto-rollback).
    // `reset_lockout` / `record_failure` already mutated `*lockout` in memory
    // at this point; that divergence is repaired on the next login's Phase-1
    // because Phase-1 always re-reads `persisted_lockout` from the DB, so
    // there is no extra work to undo here — only the SQL transaction. The
    // `let _ =` on ROLLBACK mirrors the Phase-1 lockout-check path at
    // line 751.
    conn.execute_batch("COMMIT").map_err(|e| {
        let _ = conn.execute_batch("ROLLBACK");
        format!("commit auth phase-3 transaction: {e}")
    })?;
    // Release the lockout mutex before creating the session
    drop(lockout);

    match result {
        Ok((role, user_id)) => Ok(create_session(auth, role, user_id)),
        Err(e) => Err(e),
    }
}

/// The server's staff check-in: it checks the PIN, the person's POS rights,
/// the branch and the person's open shift elsewhere (Android:
/// `verifyStaffPinForCheckIn`).
const STAFF_CHECK_IN_PATH: &str = "/api/pos/staff-auth/check-in";
/// A check-in waits at most this long for the server before the till checks
/// the PIN itself.
const STAFF_CHECK_IN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const STAFF_CHECK_IN_SESSION_HOURS: u32 = 8;

fn parse_check_in_request(arg0: Option<Value>) -> Result<StaffCheckInVerifyRequest, String> {
    let payload = arg0.ok_or("Missing staff check-in payload")?;
    serde_json::from_value(payload).map_err(|_| "Invalid staff check-in payload".to_string())
}

/// Verify a selected staff member's POS PIN for a shift check-in (founder
/// decision 13/10/2026, desktop parity with Android PR #356). The server
/// decides whenever it answers; only on a transport failure (no answer, 502,
/// 503 or 504) does this till check the PIN against the hash it holds, with
/// the wrong-PIN lockout; every role checks in that way (founder, 15/10/2026).
/// This never mutates the global app-login auth session.
pub async fn verify_staff_check_in_pin(
    arg0: Option<Value>,
    db: &db::DbState,
) -> Result<Value, String> {
    verify_staff_check_in_pin_with(arg0, db, |body| async move {
        let (admin_url, api_key) = crate::resolve_admin_endpoint(Some(db)).await?;
        api::fetch_from_admin_detailed_with_timeout(
            &admin_url,
            &api_key,
            STAFF_CHECK_IN_PATH,
            "POST",
            Some(body),
            STAFF_CHECK_IN_TIMEOUT,
        )
        .await
    })
    .await
}

/// [`verify_staff_check_in_pin`] with the server request supplied (tests).
pub(crate) async fn verify_staff_check_in_pin_with<F, Fut>(
    arg0: Option<Value>,
    db: &db::DbState,
    ask_server: F,
) -> Result<Value, String>
where
    F: FnOnce(Value) -> Fut,
    Fut: std::future::Future<Output = Result<Value, api::AdminFetchError>>,
{
    let request = parse_check_in_request(arg0)?;
    let staff_id = request.staff_id.trim().to_string();
    let branch_id = request.branch_id.trim().to_string();
    let pin = Zeroizing::new(request.pin.trim().to_string());
    if staff_id.is_empty() || branch_id.is_empty() || pin.is_empty() {
        return Ok(check_in_verify_failure(
            "staff_auth_unavailable",
            "Staff auth data unavailable offline. Please sync staff while online.",
        ));
    }

    let answer = ask_server(serde_json::json!({
        "staffId": staff_id,
        "pin": pin.as_str(),
        "sessionHours": STAFF_CHECK_IN_SESSION_HOURS,
    }))
    .await;
    match answer {
        Ok(body) => Ok(server_check_in_answer(&body, &staff_id, &branch_id)),
        Err(error) if offline_check_in::is_transport_failure(&error) => {
            warn!(
                staff_id = %staff_id,
                "Staff check-in: the server could not be reached; this till checks the PIN"
            );
            Ok(verify_check_in_pin_on_till(
                &staff_id,
                &branch_id,
                &pin,
                db,
                Utc::now(),
            ))
        }
        Err(error) => Ok(server_check_in_refusal(&error)),
    }
}

fn with_source(mut failure: Value, source: &str) -> Value {
    failure["source"] = Value::String(source.to_string());
    failure
}

/// A 2xx answer of the server's check-in: it accepted this person's PIN, or
/// (an answer this till cannot read as an acceptance) it did not.
fn server_check_in_answer(body: &Value, staff_id: &str, branch_id: &str) -> Value {
    let accepted = body.get("success").and_then(Value::as_bool) == Some(true)
        && body
            .get("staff_id")
            .and_then(Value::as_str)
            .is_some_and(|answered| answered.trim().eq_ignore_ascii_case(staff_id));
    if !accepted {
        let error = body
            .get("error")
            .and_then(Value::as_str)
            .filter(|error| !error.trim().is_empty())
            .unwrap_or("The server did not accept this check-in.");
        return with_source(check_in_verify_failure("server_refused", error), "server");
    }
    offline_check_in::record_server_check_in(staff_id);
    // Remote support acts for this person with this hosted session (1.4.143).
    crate::hosted_staff_sessions::record_check_in(body, staff_id, Utc::now());
    serde_json::json!({
        "success": true,
        "staffId": staff_id,
        "branchId": branch_id,
        "source": "server",
    })
}

/// A refusal the server answered (or a check-in this till could not even
/// send): it stands, and the till never checks the PIN itself.
fn server_check_in_refusal(error: &api::AdminFetchError) -> Value {
    let Some(status) = error.status() else {
        // Not sent: this till's connection settings are incomplete. Not a
        // transport failure, so the till does not check the PIN itself.
        return check_in_verify_failure(
            "check_in_unavailable",
            "Staff check-in could not reach the server: this till's connection settings are incomplete.",
        );
    };
    let server_error = error
        .app_error_field("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| error.to_string());
    // The display detail can omit the server's code. Prefer the structured refusal.
    let terminal_refused = match error.code() {
        Some(code) => matches!(
            code,
            "invalid_terminal_api_key"
                | "terminal_inactive"
                | "terminal_not_found"
                | "terminal_identity_mismatch"
                | "per_terminal_auth_required"
                | "missing_terminal_id"
        ),
        None => crate::is_terminal_auth_failure(&server_error),
    };
    let failure = match status {
        401 | 403 if terminal_refused => check_in_verify_failure(
            "terminal_auth_invalid",
            "Terminal authentication is invalid",
        ),
        401 if server_error.eq_ignore_ascii_case("Invalid PIN")
            || error
                .code()
                .is_some_and(|code| code.eq_ignore_ascii_case("invalid_pin")) =>
        {
            check_in_verify_failure("invalid_pin", "Invalid PIN")
        }
        403 if server_error.contains("PIN is not set") => check_in_verify_failure(
            "pin_not_configured",
            "No POS PIN is configured for this staff member.",
        ),
        403 if server_error.contains("cannot log in") => check_in_verify_failure(
            "pos_login_disabled",
            "This staff member is not allowed to log in on POS.",
        ),
        404 => check_in_verify_failure("staff_not_found", &server_error),
        409 => match error
            .app_error_field("currentShift")
            .and_then(parse_staff_auth_current_shift)
        {
            Some(current) => check_in_busy_elsewhere_failure(&current),
            None => check_in_verify_failure("server_refused", &server_error),
        },
        423 => check_in_verify_failure("pin_locked", &server_error),
        429 => check_in_verify_failure("rate_limited", &server_error),
        _ => check_in_verify_failure("server_refused", &server_error),
    };
    with_source(failure, "server")
}

/// Check a check-in PIN on this till: the server cannot be reached. The
/// directory cache gives the person and their open shift elsewhere; the PIN
/// hash and the POS rights come from the OS credential store, with the
/// five-wrong-PINs lockout. Every role checks in this way (founder,
/// 15/10/2026), never on a waiter phone. A success leaves the grant the shift
/// opening reads (`offline_check_in.rs`).
fn verify_check_in_pin_on_till(
    staff_id: &str,
    branch_id: &str,
    pin: &str,
    db: &db::DbState,
    now: DateTime<Utc>,
) -> Value {
    let offline =
        |code: &str, error: &str| with_source(check_in_verify_failure(code, error), "offline");

    let waiter = db
        .conn
        .lock()
        .map(|conn| offline_check_in::waiter_terminal(&conn))
        .unwrap_or(true);
    if waiter {
        return offline(
            "offline_waiter_terminal",
            "A waiter phone checks staff in through the server. Try again once the connection is back.",
        );
    }

    let cache = match load_staff_auth_cache(db, branch_id) {
        Ok(cache) => cache,
        Err(_) => {
            return offline(
                "staff_auth_unavailable",
                "Staff auth data unavailable offline. Please sync staff while online.",
            )
        }
    };

    if !cache.branch_id.trim().is_empty() && cache.branch_id.trim() != branch_id {
        return offline(
            "staff_auth_unavailable",
            "Staff auth data unavailable offline. Please sync staff while online.",
        );
    }

    // UUID comparison is case-sensitive by spec (RFC 4122 §3): canonical
    // form uses lowercase hex. Accepting mixed-case matches would hide
    // upstream bugs where staff_id is not normalised and could conceivably
    // be exploited if an attacker controls the input casing in a system
    // that treats the two forms differently elsewhere.
    let maybe_staff = cache.staff.iter().find(|entry| entry.id.trim() == staff_id);

    let Some(staff) = maybe_staff else {
        return offline(
            "staff_not_available_offline",
            "Selected staff member is not available in the local POS staff cache.",
        );
    };

    // Wave 9 H6: default-deny for missing / `None` fields.
    //
    // The previous checks were `is_active == Some(false) || can_login_pos
    // == Some(false)` — which permits login when either field is `None`.
    // If an older admin-server cache entry omits `can_login_pos` (a newer
    // field not yet populated on that release), a deactivated staff row
    // with a missing flag would pass the guard.
    //
    // New semantics: both flags must be explicitly `Some(true)` to allow
    // login. A missing or `None` flag counts as "deny" so a schema drift
    // fails closed instead of open.
    let is_active = staff.is_active.unwrap_or(false);
    let can_login_pos = staff.can_login_pos.unwrap_or(false);
    if !is_active || !can_login_pos {
        return offline(
            "pos_login_disabled",
            "This staff member is not allowed to log in on POS.",
        );
    }

    // Wave 9 H6 continued: `has_pin != Some(true)` means "PIN not
    // confirmed present" rather than "PIN confirmed absent". Same
    // default-deny rationale — an older cache without this field must
    // not permit login through a stale hash lookup.
    if staff.has_pin != Some(true) {
        return offline(
            "pin_not_configured",
            "No POS PIN is configured for this staff member.",
        );
    }

    // Busy-elsewhere check: if this staff has an open shift on any
    // terminal OTHER than the one running this check, refuse the check-in
    // before burning ~300ms on bcrypt. The UI should already gate this,
    // but a stale cache can let it slip through. The Supabase unique
    // partial index `staff_shifts_one_open_per_staff` is the ultimate
    // guarantee — if this check misses, the admin-side INSERT still
    // fails with SQLSTATE 23505.
    if let Some(current_shift) = staff.current_shift.as_ref() {
        let current_terminal = storage::get_credential("terminal_id")
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        let busy_terminal = current_shift
            .terminal_id
            .as_deref()
            .map(str::trim)
            .unwrap_or("");
        // Block when the busy terminal is known and differs from ours.
        // If our own terminal_id is not yet resolvable (fresh install,
        // keyring not populated), err on the side of blocking — letting
        // it through could let a race produce duplicate open shifts that
        // the server rejects anyway.
        if !busy_terminal.is_empty()
            && (current_terminal.is_empty() || current_terminal != busy_terminal)
        {
            return with_source(check_in_busy_elsewhere_failure(current_shift), "offline");
        }
    }

    if !staff_assigned_to_branch(staff, branch_id) {
        return offline(
            "staff_not_assigned",
            "This person is not assigned to this store.",
        );
    }
    let vault_scope = match db.conn.lock() {
        Ok(conn) => staff_vault_scope_key(&conn, branch_id),
        Err(_) => {
            return offline(
                "staff_auth_unavailable",
                "Staff auth data unavailable offline.",
            )
        }
    };
    match staff_pin_vault::verify_offline(&vault_scope, staff_id, pin, now) {
        // Every role checks in (founder, 15/10/2026): anyone whose PIN this
        // till holds. The shift open applies the local rules.
        OfflinePinCheck::Accepted => {
            offline_check_in::record_offline_check_in(staff_id, now);
            warn!(
                staff_id = %staff_id,
                "Staff PIN checked on this till: the shift opens with the offline_check_in marker"
            );
            serde_json::json!({
                "success": true,
                "staffId": staff_id,
                "branchId": branch_id,
                "source": "offline",
                "offlineCheckIn": true,
            })
        }
        OfflinePinCheck::Unavailable => offline(
            "staff_not_available_offline",
            "This till holds no PIN for this person, so they can't check in without a connection.",
        ),
        OfflinePinCheck::NotAllowed => offline(
            "pos_login_disabled",
            "This staff member is not allowed to log in on POS.",
        ),
        OfflinePinCheck::Locked { until } => {
            let mut failure = offline(
                "offline_pin_locked",
                "Too many wrong PINs. Try again in 15 minutes, or once the connection is back.",
            );
            failure["lockedUntil"] = Value::String(until.to_rfc3339());
            failure
        }
        OfflinePinCheck::Mismatch { locked_until } => {
            let mut failure = offline("invalid_pin", "Invalid PIN");
            if let Some(until) = locked_until {
                failure["lockedUntil"] = Value::String(until.to_rfc3339());
            }
            failure
        }
    }
}

/// The on-till check of [`verify_staff_check_in_pin`] alone (tests).
#[cfg(test)]
fn verify_staff_check_in_pin_offline(
    arg0: Option<Value>,
    db: &db::DbState,
    now: DateTime<Utc>,
) -> Result<Value, String> {
    let request = parse_check_in_request(arg0)?;
    Ok(verify_check_in_pin_on_till(
        request.staff_id.trim(),
        request.branch_id.trim(),
        request.pin.trim(),
        db,
        now,
    ))
}

/// Handle auth:logout — invalidate the current session.
pub fn logout(auth: &AuthState) {
    let Ok(mut current) = auth.current_session_id.lock() else {
        tracing::warn!("logout: current_session_id mutex poisoned");
        return;
    };
    if let Some(sid) = current.take() {
        let Ok(mut sessions) = auth.sessions.lock() else {
            tracing::warn!("logout: sessions mutex poisoned");
            return;
        };
        sessions.remove(&sid);
        drop(sessions);
        clear_privileged_grants_for_session(auth, &sid);
        info!(session_id = %sid, "session logged out");
    }
}

/// Handle auth:get-current-session — return the current session or null.
pub fn get_session_json(auth: &AuthState, db: &db::DbState) -> Value {
    match get_current_session(auth, db) {
        Some(s) => s.to_user_json(),
        None => Value::Null,
    }
}

pub(crate) fn get_session_json_in_connection(
    auth: &AuthState,
    conn: &rusqlite::Connection,
) -> Value {
    get_current_session_in_connection(auth, conn).map_or(Value::Null, |s| s.to_user_json())
}

/// Handle auth:validate-session.
pub fn validate_session(auth: &AuthState, db: &db::DbState) -> Value {
    match get_current_session(auth, db) {
        Some(_) => serde_json::json!({ "valid": true }),
        None => serde_json::json!({ "valid": false, "reason": "Session expired or not found" }),
    }
}

/// Handle auth:has-permission.
pub fn has_permission(auth: &AuthState, db: &db::DbState, permission: Option<&str>) -> bool {
    let perm = match permission {
        Some(p) => p,
        None => return false,
    };
    match get_current_session(auth, db) {
        Some(s) => s.permissions.iter().any(|p| p == perm),
        None => false,
    }
}

/// Local support permission uses the identity mirror. Its callers may run while
/// checkout holds the connection, so the shift roster (read only past the
/// sign-in's own limits) waits a bounded time for it instead of blocking: a
/// short write no longer refuses an authorized person (review 05/12/2026).
pub(crate) fn has_support_permission(auth: &AuthState, db: &db::DbState, permission: &str) -> bool {
    const ROSTER_WAIT_ATTEMPTS: u32 = 40;
    const ROSTER_WAIT_STEP: std::time::Duration = std::time::Duration::from_millis(25);
    let Some(session) = current_session_for_pin(auth) else {
        return false;
    };
    session
        .effective_at(Utc::now(), || {
            for attempt in 0..ROSTER_WAIT_ATTEMPTS {
                if let Ok(conn) = db.conn.try_lock() {
                    return db::get_setting(&conn, "terminal", "terminal_id")
                        .zip(db::get_setting(&conn, "terminal", "branch_id"))
                        .is_some_and(|(terminal_id, branch_id)| {
                            terminal_has_checked_in_drawer_role_in_connection(
                                &conn,
                                &terminal_id,
                                &branch_id,
                            )
                            .unwrap_or(false)
                        });
                }
                if attempt + 1 < ROSTER_WAIT_ATTEMPTS {
                    std::thread::sleep(ROSTER_WAIT_STEP);
                }
            }
            false
        })
        .is_some_and(|session| session.permissions.iter().any(|value| value == permission))
}

/// Handle staff-auth:has-any-permission.
pub fn has_any_permission(
    auth: &AuthState,
    db: &db::DbState,
    permissions: Option<&[String]>,
) -> bool {
    let perms = match permissions {
        Some(p) => p,
        None => return false,
    };
    match get_current_session(auth, db) {
        Some(s) => perms.iter().any(|p| s.permissions.contains(p)),
        None => false,
    }
}

/// Handle auth:get-session-stats.
pub fn get_session_stats(auth: &AuthState, db: &db::DbState) -> Value {
    match get_current_session(auth, db) {
        Some(s) => serde_json::json!({
            "sessionId": s.session_id,
            "role": s.role,
            "loginTime": s.login_time.to_rfc3339(),
            "lastActivity": s.last_activity.to_rfc3339(),
            "expiresAt": s.expires_at.to_rfc3339(),
        }),
        None => serde_json::json!({}),
    }
}

/// Handle auth:setup-pin — validate, hash, and store admin/staff PINs.
pub fn setup_pin(arg0: Option<Value>, db: &db::DbState) -> Result<Value, String> {
    let payload = arg0.ok_or("Missing PIN setup payload")?;

    let admin_pin = payload.get("adminPin").and_then(Value::as_str);
    let staff_pin = payload.get("staffPin").and_then(Value::as_str);

    if admin_pin.is_none() && staff_pin.is_none() {
        return Err("At least one PIN (adminPin or staffPin) is required".into());
    }

    // Validate: numeric, 4–32 digits
    fn validate_pin(pin: &str, label: &str) -> Result<(), String> {
        if pin.len() < 4 {
            return Err(format!("{label} must be at least 4 digits"));
        }
        if pin.len() > 32 {
            return Err(format!("{label} must be 32 characters or fewer"));
        }
        if !pin.chars().all(|c| c.is_ascii_digit()) {
            return Err(format!("{label} must contain only digits"));
        }
        Ok(())
    }

    let hash = |pin: &str, role: &str| {
        validate_pin(pin, role)?;
        bcrypt::hash(pin, bcrypt::DEFAULT_COST).map_err(|e| format!("Failed to hash PIN: {e}"))
    };
    let admin = admin_pin.map(|pin| hash(pin, "Admin PIN")).transpose()?;
    let staff = staff_pin.map(|pin| hash(pin, "Staff PIN")).transpose()?;
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    let tx = db::immediate_transaction(&conn).map_err(|e| e.to_string())?;
    let reset_completed = admin.is_some()
        && db::read_setting_strict(&tx, "terminal", "pin_reset_required")?.as_deref()
            == Some("true");
    if let Some(hash) = admin {
        db::set_setting(&tx, "staff", "admin_pin_hash", &hash)?;
        db::set_setting(&tx, "terminal", "pin_set_at", &Utc::now().to_rfc3339())?;
        let request = db::read_setting_strict(&tx, "terminal", "pin_reset_requested_at")?;
        db::set_setting(
            &tx,
            "terminal",
            "pin_reset_handled_at",
            request.as_deref().unwrap_or(""),
        )?;
        // The verifier and its request change together, so no second hash is stored.
        let scope = crate::group_scope::SharedScope::read(&tx);
        let pending = serde_json::json!({
            "terminal": scope.terminal, "branch": scope.branch, "organization": scope.organization,
            "request": request,
        });
        db::set_setting(&tx, "local", "pin_upload_pending", &pending.to_string())?;
        if reset_completed {
            db::set_setting(&tx, "terminal", "pin_reset_required", "false")?;
        }
    }
    if let Some(hash) = staff {
        db::set_setting(&tx, "staff", "staff_pin_hash", &hash)?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "success": true, "resetCompleted": reset_completed }))
}

fn pending_pin(conn: &rusqlite::Connection) -> Option<(String, Value)> {
    let raw = db::get_setting(conn, "local", "pin_upload_pending")?;
    let pending: Value = serde_json::from_str(&raw).ok()?;
    let scope = crate::group_scope::SharedScope::read(conn);
    if scope.terminal.is_empty()
        || scope.branch.is_empty()
        || scope.organization.is_empty()
        || pending["terminal"] != scope.terminal
        || pending["branch"] != scope.branch
        || pending["organization"] != scope.organization
    {
        return None;
    }
    let hash = db::get_setting(conn, "staff", "admin_pin_hash")?;
    Some((
        scope.terminal,
        serde_json::json!({
            "admin_pin_hash": hash, "handled_pin_reset_requested_at": pending["request"],
        }),
    ))
}

fn finish_pin_upload(
    conn: &rusqlite::Connection,
    terminal: &str,
    body: &Value,
    data: &Value,
) -> Result<bool, String> {
    let tx = db::immediate_transaction(conn).map_err(|e| e.to_string())?;
    if !pending_pin(&tx).is_some_and(|(id, current)| id == terminal && current == *body) {
        return Ok(false);
    }
    let local = db::read_setting_strict(&tx, "terminal", "pin_reset_requested_at")?;
    let open =
        db::read_setting_strict(&tx, "terminal", "pin_reset_required")?.as_deref() == Some("true");
    let handled = body["handled_pin_reset_requested_at"].as_str();
    let incoming = data["pin_reset_requested_at"].as_str();
    let newer_local = open && local.is_some() && local.as_deref() != handled;
    let later = |a: &str, b: &str| {
        DateTime::parse_from_rfc3339(a)
            .ok()
            .zip(DateTime::parse_from_rfc3339(b).ok())
            .is_some_and(|(a, b)| a > b)
    };
    let requested = data["pin_reset_required"] == true;
    if !newer_local
        || (requested
            && incoming
                .zip(local.as_deref())
                .is_some_and(|(a, b)| later(a, b)))
    {
        if let Some(at) = incoming.filter(|_| requested) {
            db::set_setting(&tx, "terminal", "pin_reset_requested_at", at)?;
        } else {
            db::delete_setting(&tx, "terminal", "pin_reset_requested_at")?;
        }
        db::set_setting(
            &tx,
            "terminal",
            "pin_reset_required",
            if requested { "true" } else { "false" },
        )?;
    }
    db::delete_setting(&tx, "local", "pin_upload_pending")?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(requested || newer_local)
}

pub(crate) async fn upload_pending_pin(db: &db::DbState) {
    static UPLOAD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = UPLOAD.lock().await;
    let Some((terminal_id, body)) = db.conn.lock().ok().and_then(|conn| pending_pin(&conn)) else {
        return;
    };
    if storage::get_credential("terminal_id").as_deref() != Some(terminal_id.as_str())
        || !terminal_id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        return;
    }
    let path = format!("/api/pos/terminals/{terminal_id}/pin");
    let Ok(reply) = crate::admin_fetch_detailed(Some(db), &path, "PUT", Some(body.clone())).await
    else {
        return;
    };
    if reply["success"] != true {
        return;
    }
    if db
        .conn
        .lock()
        .ok()
        .and_then(|conn| finish_pin_upload(&conn, &terminal_id, &body, &reply["data"]).ok())
        == Some(true)
    {
        let _ = crate::main_thread::emit("settings_update", serde_json::json!({"type":"terminal"}));
    }
}

/// Handle staff-auth:track-activity — refresh the inactivity timer.
pub fn track_activity(auth: &AuthState, db: &db::DbState) {
    let Some(current) = get_current_session(auth, db) else {
        return;
    };
    if let Ok(mut sessions) = auth.sessions.lock() {
        if let Some(session) = sessions.get_mut(&current.session_id) {
            let now = Utc::now();
            // Activity never restores an administrator's rights to a sign-in
            // that only a shift keeps: a fresh administrator PIN does
            // (review 05/12/2026).
            if session.role == "staff" || !session.past_limits_at(now) {
                session.last_activity = now;
            }
        }
    }
}

/// Handle staff-auth:get-current — return current user info or null.
pub fn get_current_user(auth: &AuthState, db: &db::DbState) -> Value {
    get_session_json(auth, db)
}

fn authorize_privileged_action_at(
    scope: PrivilegedActionScope,
    db: &db::DbState,
    auth: &AuthState,
    now: DateTime<Utc>,
) -> Result<StaffSession, PrivilegedActionError> {
    authorize_privileged_action_with_role_at(
        scope,
        auth,
        now,
        || current_terminal_has_cash_drawer_role(db),
        || current_terminal_has_checked_in_drawer_role(db),
    )
}

/// Preserve the staff-facing distinction between a first confirmation and an
/// expired confirmation while enforcing the same drawer authorization.
pub(crate) fn authorize_health_drawer_action(
    db: &db::DbState,
    auth: &AuthState,
) -> Result<(), PrivilegedActionError> {
    let scope = PrivilegedActionScope::CashDrawerControl;
    let now = Utc::now();
    let expired = current_session_for_pin(auth).is_some_and(|session| {
        auth.privileged_grants.lock().ok().is_some_and(|grants| {
            grants
                .get(&grant_key(&session.session_id, scope))
                .is_some_and(|expiry| *expiry <= now)
        })
    });
    authorize_privileged_action_at(scope, db, auth, now)
        .map(|_| ())
        .map_err(|error| {
            if error.code == "REAUTH_REQUIRED" && expired {
                PrivilegedActionError::refusal(
                    scope,
                    "AUTH_GRANT_EXPIRED",
                    "Fresh PIN confirmation required",
                )
            } else {
                error
            }
        })
}

/// Support has already bound this non-secret identity to its live session.
/// Reuse the manual role/shift and fresh-grant policy with that terminal identity.
pub(crate) fn authorize_support_cash_drawer(
    db: &db::DbState,
    auth: &AuthState,
    terminal_id: &str,
    branch_id: &str,
) -> Result<(), PrivilegedActionError> {
    authorize_privileged_action_with_role_at(
        PrivilegedActionScope::CashDrawerControl,
        auth,
        Utc::now(),
        || {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            terminal_has_cash_drawer_role_in_connection(&conn, terminal_id, branch_id)
        },
        || {
            let conn = db.conn.lock().map_err(|e| e.to_string())?;
            terminal_has_checked_in_drawer_role_in_connection(&conn, terminal_id, branch_id)
        },
    )
    .map(|_| ())
}

fn authorize_privileged_action_with_role_at(
    scope: PrivilegedActionScope,
    auth: &AuthState,
    now: DateTime<Utc>,
    drawer_present: impl FnOnce() -> Result<bool, String>,
    checked_in_drawer_role: impl FnOnce() -> Result<bool, String>,
) -> Result<StaffSession, PrivilegedActionError> {
    let Some(session) = current_session_for_pin(auth) else {
        return Err(PrivilegedActionError::session_required(scope));
    };

    if scope == PrivilegedActionScope::SystemControl && session.role != "admin" {
        return Err(PrivilegedActionError::unauthorized(
            Some(scope),
            "Active admin session required",
        ));
    }

    // Drawer control needs somebody on shift and the fresh till PIN below.
    if scope == PrivilegedActionScope::CashDrawerControl {
        match drawer_present() {
            Ok(true) => {}
            Ok(false) => {
                return Err(PrivilegedActionError::shift_required(scope));
            }
            Err(error) => {
                return Err(PrivilegedActionError::unauthorized(Some(scope), error));
            }
        }
    }

    // Keeping a sign-in alive lends authority and requires a checked-in shift.
    if session.is_expired_at(now, || checked_in_drawer_role().unwrap_or(false)) {
        return Err(PrivilegedActionError::session_expired(scope));
    }
    if !has_fresh_privileged_grant_at(auth, &session.session_id, scope, now) {
        return Err(PrivilegedActionError::reauth_required(
            scope,
            "Fresh PIN confirmation required",
        ));
    }

    Ok(session)
}

pub fn authorize_privileged_action(
    scope: PrivilegedActionScope,
    db: &db::DbState,
    auth: &AuthState,
) -> Result<(), PrivilegedActionError> {
    authorize_privileged_action_at(scope, db, auth, Utc::now()).map(|_| ())
}

/// Use a holder's own-PIN approval to cancel an order: once, while fresh, with
/// or without a terminal session.
fn take_void_orders_grant_at(
    db: &db::DbState,
    auth: &AuthState,
    now: DateTime<Utc>,
) -> Option<MoneyApprover> {
    let session = get_current_session(auth, db);
    take_manager_grant_at(
        auth,
        &manager_grant_owner(session.as_ref()),
        MoneyApproval::VoidOrders,
        now,
    )
    .map(|grant| MoneyApprover {
        manager_staff_id: Some(grant.approver_staff_id),
        via: "manager_pin",
    })
}

fn authorize_money_action_at(
    approval: MoneyApproval,
    db: &db::DbState,
    auth: &AuthState,
    now: DateTime<Utc>,
    operation: Option<MoneyOperation>,
) -> Result<MoneyApprover, MoneyActionError> {
    let scope = PrivilegedActionScope::CashDrawerControl;
    // Canonical table cancellation needs a real staff identity. An explicit
    // own-PIN approval remains single-use even while a cashier is on shift,
    // and names its approver without a terminal session (07/10/2026).
    if approval == MoneyApproval::VoidOrders {
        if let Some(approver) = take_void_orders_grant_at(db, auth, now) {
            return Ok(approver);
        }
    }
    let session =
        current_session_for_pin(auth).ok_or_else(|| MoneyActionError::session_required(scope))?;
    let cashier_on_shift = with_current_drawer_roster(db, drawer_roster_in_connection);
    if session.is_expired_at(now, || {
        cashier_on_shift
            .as_ref()
            .is_ok_and(|roster| roster.checked_in)
    }) {
        return Err(money_session_expired(scope, cashier_on_shift.is_err()));
    }
    match cashier_on_shift {
        // The shift lends authority to use the session and a fresh till PIN.
        Ok(roster) if roster.checked_in => {
            if !has_fresh_privileged_grant_at(auth, &session.session_id, scope, now) {
                return Err(MoneyActionError::fresh_pin_required(scope));
            }
            Ok(MoneyApprover {
                manager_staff_id: None,
                via: "shift_session",
            })
        }
        // An own-PIN approval can be used once when no shift can lend its authority.
        Ok(roster) => match take_manager_grant_at(auth, &session.session_id, approval, now) {
            Some(grant) => Ok(MoneyApprover {
                manager_staff_id: Some(grant.approver_staff_id),
                via: "manager_pin",
            }),
            None => Err(money_approval_prompt(
                auth,
                &session.session_id,
                operation,
                approval,
                PrivilegedActionError::manager_approval_required(scope, approval),
                if roster.present {
                    MoneyActionReason::ApproverRequired
                } else {
                    MoneyActionReason::NoEligibleShift
                },
            )),
        },
        Err(error) => Err(MoneyActionError::new(
            PrivilegedActionError::unauthorized(Some(scope), error),
            MoneyActionReason::ShiftUnavailable,
        )),
    }
}

/// The desktop's approval for a money action (`CashDrawerControl`): with a
/// cashier or manager on shift at this terminal, the session and a fresh PIN;
/// with nobody on shift, a manager's own PIN whose store permissions allow
/// `approval` (fix review 30/09/2026). Answers who approved it.
#[cfg(test)]
pub fn authorize_money_action(
    approval: MoneyApproval,
    db: &db::DbState,
    auth: &AuthState,
) -> Result<MoneyApprover, PrivilegedActionError> {
    authorize_money_action_at(approval, db, auth, Utc::now(), None).map_err(|error| error.error)
}

/// Why setting money work aside asks for an approver's own PIN.
const PERMITTED_APPROVAL_REASON: &str =
    "Nobody on shift at this terminal holds this right: a staff member who holds it approves with their own PIN";

#[derive(Debug, PartialEq, Eq)]
enum OnShiftApproval {
    NoEligibleShift,
    NoPermissionHolder,
    Permitted(String),
}

/// The staff member checked in as cashier or manager at this terminal, when
/// this branch's staff directory grants them `approval` (Android: the staff on
/// shift whose store permissions include it). Default-deny.
fn on_shift_staff_holding(
    db: &db::DbState,
    approval: MoneyApproval,
    distinguish_empty_roster: bool,
) -> Result<OnShiftApproval, String> {
    let terminal_id = resolve_current_terminal_id(db)?;
    let branch_id = resolve_current_branch_id(db)?;
    let conn = db.conn.lock().map_err(|e| e.to_string())?;
    on_shift_staff_holding_in_connection(
        &conn,
        &terminal_id,
        &branch_id,
        approval,
        distinguish_empty_roster,
    )
}

fn on_shift_staff_holding_in_connection(
    conn: &rusqlite::Connection,
    terminal_id: &str,
    branch_id: &str,
    approval: MoneyApproval,
    distinguish_empty_roster: bool,
) -> Result<OnShiftApproval, String> {
    let cache = db::get_setting(
        conn,
        STAFF_AUTH_CACHE_CATEGORY,
        &staff_auth_cache_key(branch_id),
    )
    .and_then(|raw| parse_staff_auth_cache(&raw).ok())
    .filter(|cache| {
        cache.branch_id.trim().is_empty() || cache.branch_id.trim() == branch_id.trim()
    });
    if cache.is_none() && !distinguish_empty_roster {
        return Ok(OnShiftApproval::NoPermissionHolder);
    }
    let required = approval.catalogue_permissions();
    use crate::order_ownership::{ACTIVE_CASHIER_SHIFT, CASHIER_DRAWER_FIRST};
    let mut stmt = conn
        .prepare(&format!(
            // A shift supplies presence immediately, and authority through the hosted check-in.
            "SELECT ss.staff_id, instr(COALESCE(ss.notes,''), '[OPENED_BY_SUPPORT]') != 0, ss.check_in_time
         FROM staff_shifts ss
         WHERE ss.terminal_id = ?1 AND ss.branch_id = ?2 AND {ACTIVE_CASHIER_SHIFT}
         ORDER BY {CASHIER_DRAWER_FIRST}",
        ))
        .map_err(|error| error.to_string())?;
    let staff = stmt
        .query_map([terminal_id, branch_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, bool>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|error| error.to_string())?;
    let mut has_eligible_shift = false;
    let now = Utc::now();
    for staff_shift in staff {
        let (staff_id, marked, opened_at) = staff_shift.map_err(|error| error.to_string())?;
        has_eligible_shift = true;
        if shift_can_lend_authority(&staff_id, terminal_id, marked, &opened_at, now, || {
            crate::hosted_staff_sessions::usable(&staff_id, now)
        }) && cache.as_ref().is_some_and(|cache| {
            cache.staff.iter().any(|entry| {
                entry.id.trim() == staff_id.trim()
                    && entry.is_active == Some(true)
                    && entry.can_login_pos == Some(true)
                    && entry
                        .permissions
                        .iter()
                        .any(|name| required.contains(&name.as_str()))
            })
        }) {
            return Ok(OnShiftApproval::Permitted(staff_id.trim().to_owned()));
        }
    }
    Ok(if has_eligible_shift {
        OnShiftApproval::NoPermissionHolder
    } else {
        OnShiftApproval::NoEligibleShift
    })
}

fn authorize_permitted_money_action_at(
    approval: MoneyApproval,
    db: &db::DbState,
    auth: &AuthState,
    now: DateTime<Utc>,
    operation: Option<MoneyOperation>,
) -> Result<MoneyApprover, MoneyActionError> {
    let distinguish_empty_roster = matches!(
        operation,
        Some(MoneyOperation::Refund | MoneyOperation::SetAsideCheckout)
    );
    authorize_money_action_for_shift_permission_at(
        approval,
        auth,
        now,
        operation,
        true,
        || current_terminal_has_checked_in_drawer_role(db),
        || on_shift_staff_holding(db, approval, distinguish_empty_roster),
    )
}

fn authorize_money_action_without_till_pin_at(
    operation: MoneyOperation,
    db: &db::DbState,
    auth: &AuthState,
    now: DateTime<Utc>,
) -> Result<MoneyApprover, MoneyActionError> {
    let approval = operation.approval();
    authorize_money_action_for_shift_permission_at(
        approval,
        auth,
        now,
        Some(operation),
        false,
        || current_terminal_has_checked_in_drawer_role(db),
        || on_shift_staff_holding(db, approval, true),
    )
}

/// Whose right decides the cancellation of an order at this till.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ShiftCancelRight {
    /// This cashier or manager on shift here may cancel.
    Holder(String),
    /// Nobody on shift here may, and somebody can approve it with their PIN.
    Missing,
    /// Nobody is on shift here, or nobody could approve it on this till.
    Unknown,
}

/// The right of whoever is on shift at this till decides (founder,
/// 07/12/2026): a till signed in as administrator lends it to nobody.
pub(crate) fn shift_cancel_right(
    conn: &rusqlite::Connection,
    terminal_id: &str,
    branch_id: &str,
) -> Result<ShiftCancelRight, String> {
    let approval = MoneyApproval::VoidOrders;
    Ok(
        match on_shift_staff_holding_in_connection(conn, terminal_id, branch_id, approval, true)? {
            OnShiftApproval::Permitted(staff_id) => ShiftCancelRight::Holder(staff_id),
            OnShiftApproval::NoPermissionHolder
                if manager_approval_available(conn, branch_id, approval) =>
            {
                ShiftCancelRight::Missing
            }
            _ => ShiftCancelRight::Unknown,
        },
    )
}

/// The cashier or manager on shift at this till who may cancel an order without
/// a PIN, or nobody. Uses up no PIN approval.
pub(crate) fn on_shift_cancel_approver(
    db: &db::DbState,
    auth: &AuthState,
) -> Option<MoneyApprover> {
    let session = current_session_for_pin(auth)?;
    if session.past_limits_at(Utc::now())
        && current_terminal_has_checked_in_drawer_role(db) != Ok(true)
    {
        return None;
    }
    match on_shift_staff_holding(db, MoneyApproval::VoidOrders, true) {
        Ok(OnShiftApproval::Permitted(staff_id)) => Some(MoneyApprover {
            manager_staff_id: Some(staff_id),
            via: "shift_permission",
        }),
        _ => None,
    }
}

/// The paid-edit command already holds the connection across its money
/// decision and journal write. Use the same local guard within that snapshot.
pub(crate) fn authorize_edit_refund_in_connection(
    conn: &rusqlite::Connection,
    auth: &AuthState,
) -> Result<MoneyApprover, MoneyActionError> {
    let operation = MoneyOperation::Refund;
    let approval = operation.approval();
    let terminal = || {
        terminal_identity_value(conn, "terminal_id")
            .ok_or_else(|| "Current terminal is not configured in local storage".to_string())
    };
    let branch = || terminal_identity_value(conn, "branch_id");
    authorize_money_action_for_shift_permission_at(
        approval,
        auth,
        Utc::now(),
        Some(operation),
        false,
        || {
            let terminal = terminal()?;
            match branch() {
                Some(branch) => {
                    terminal_has_checked_in_drawer_role_in_connection(conn, &terminal, &branch)
                }
                None => Ok(false),
            }
        },
        || {
            let terminal = terminal()?;
            let branch = branch().ok_or("Current branch is not configured in local storage")?;
            on_shift_staff_holding_in_connection(conn, &terminal, &branch, approval, true)
        },
    )
    .map_err(|error| error.for_operation(operation))
}

fn authorize_money_action_for_shift_permission_at(
    approval: MoneyApproval,
    auth: &AuthState,
    now: DateTime<Utc>,
    operation: Option<MoneyOperation>,
    require_fresh_pin: bool,
    has_drawer_shift: impl FnOnce() -> Result<bool, String>,
    shift_permission: impl FnOnce() -> Result<OnShiftApproval, String>,
) -> Result<MoneyApprover, MoneyActionError> {
    let scope = PrivilegedActionScope::CashDrawerControl;
    let session =
        current_session_for_pin(auth).ok_or_else(|| MoneyActionError::session_required(scope))?;
    if session.past_limits_at(now) {
        match has_drawer_shift() {
            Ok(true) => {}
            Ok(false) => return Err(money_session_expired(scope, false)),
            Err(_) => return Err(money_session_expired(scope, true)),
        }
    }
    let local_grant = operation
        .filter(|op| op.uses_shift_permission_without_till_pin())
        .and_then(|op| {
            let mut grants = auth.manager_grants.lock().ok()?;
            grants.retain(|_, grant| grant.expires_at > now);
            grants.remove(&local_manager_grant_key(&session.session_id, op))
        });
    if let Some(grant) =
        local_grant.or_else(|| take_manager_grant_at(auth, &session.session_id, approval, now))
    {
        return Ok(MoneyApprover {
            manager_staff_id: Some(grant.approver_staff_id),
            via: "manager_pin",
        });
    }
    match shift_permission() {
        Ok(OnShiftApproval::Permitted(staff_id)) => {
            if require_fresh_pin
                && !has_fresh_privileged_grant_at(auth, &session.session_id, scope, now)
            {
                return Err(MoneyActionError::fresh_pin_required(scope));
            }
            Ok(MoneyApprover {
                manager_staff_id: Some(staff_id),
                via: "shift_permission",
            })
        }
        Ok(shift) => Err(money_approval_prompt(
            auth,
            &session.session_id,
            operation,
            approval,
            PrivilegedActionError::manager_approval(approval, PERMITTED_APPROVAL_REASON),
            if shift == OnShiftApproval::NoEligibleShift {
                MoneyActionReason::NoEligibleShift
            } else {
                MoneyActionReason::ApproverRequired
            },
        )),
        Err(error) => Err(MoneyActionError::new(
            PrivilegedActionError::unauthorized(Some(scope), error),
            MoneyActionReason::ShiftUnavailable,
        )),
    }
}

pub(crate) fn authorize_money_operation(
    operation: MoneyOperation,
    db: &db::DbState,
    auth: &AuthState,
) -> Result<MoneyApprover, MoneyActionError> {
    authorize_money_operation_at(operation, db, auth, Utc::now())
}

fn money_session_expired(
    scope: PrivilegedActionScope,
    shift_unavailable: bool,
) -> MoneyActionError {
    MoneyActionError::new(
        PrivilegedActionError::session_expired(scope),
        if shift_unavailable {
            MoneyActionReason::ShiftUnavailable
        } else {
            MoneyActionReason::SessionNotSignedIn
        },
    )
}

fn authorize_money_operation_at(
    operation: MoneyOperation,
    db: &db::DbState,
    auth: &AuthState,
    now: DateTime<Utc>,
) -> Result<MoneyApprover, MoneyActionError> {
    let approval = operation.approval();
    match operation {
        // Managing the till's own orders (founder, 07/12/2026): the cashier or
        // manager on shift here who holds the right needs no second PIN, as on
        // Android. Anyone else needs a holder's own PIN.
        MoneyOperation::Refund
        | MoneyOperation::VoidPayment
        | MoneyOperation::CorrectPaymentMethod
        | MoneyOperation::CloseHeldCorrection
        | MoneyOperation::RecordPaymentReturned
        | MoneyOperation::CorrectDeliveryDriver => {
            authorize_money_action_without_till_pin_at(operation, db, auth, now)
        }
        // An approver's PIN given for this cancellation comes first: it names
        // who approved it, and needs no terminal session.
        MoneyOperation::CancelOrder => match take_void_orders_grant_at(db, auth, now) {
            Some(approver) => Ok(approver),
            None => authorize_money_action_without_till_pin_at(operation, db, auth, now),
        },
        MoneyOperation::SetAsideCheckout
        | MoneyOperation::SetAsideRefusedRecord
        | MoneyOperation::RestoreRefusedRecord => {
            authorize_permitted_money_action_at(approval, db, auth, now, Some(operation))
        }
        MoneyOperation::RecordMissingPayment
        | MoneyOperation::ClearRefusedTableCancellation
        | MoneyOperation::RecordTwintReturn
        | MoneyOperation::ConfirmShiftCurrency
        | MoneyOperation::ReleaseCashHandover
        | MoneyOperation::ClosePhoneShiftWithoutHandover => {
            authorize_money_action_at(approval, db, auth, now, Some(operation))
        }
    }
    .map_err(|error| error.for_operation(operation))
}

/// TWINT return recording keeps the existing choice of right on and off shift.
pub(crate) fn authorize_twint_return(
    approval: MoneyApproval,
    db: &db::DbState,
    auth: &AuthState,
) -> Result<MoneyApprover, MoneyActionError> {
    let operation = MoneyOperation::RecordTwintReturn;
    authorize_money_action_at(approval, db, auth, Utc::now(), Some(operation))
        .map_err(|error| error.for_operation(operation))
}

/// The currency form also has an existing till-PIN route that uses the
/// drawer guard. Keep its refusals and attach the approval wording.
pub(crate) fn authorize_shift_currency_drawer(
    db: &db::DbState,
    auth: &AuthState,
) -> Result<(), PrivilegedActionError> {
    // The legacy currency form lends authority here and has its own manager-PIN field.
    authorize_privileged_action_with_role_at(
        PrivilegedActionScope::CashDrawerControl,
        auth,
        Utc::now(),
        || current_terminal_has_checked_in_drawer_role(db),
        || current_terminal_has_checked_in_drawer_role(db),
    )
    .map(|_| ())
    .map_err(|error| {
        let reason = match error.code {
            "REAUTH_REQUIRED" => MoneyActionReason::TillPinStale,
            "AUTH_SESSION_REQUIRED" | "AUTH_SESSION_EXPIRED" => {
                MoneyActionReason::SessionNotSignedIn
            }
            "AUTH_SHIFT_REQUIRED" if current_terminal_has_cash_drawer_role(db) == Ok(true) => {
                MoneyActionReason::ApproverRequired
            }
            "AUTH_SHIFT_REQUIRED" => MoneyActionReason::NoEligibleShift,
            _ => MoneyActionReason::ShiftUnavailable,
        };
        error.with_money_reason(MoneyOperation::ConfirmShiftCurrency, reason)
    })
}

/// Some cancellations ask for a named approver before entering the shift
/// guard, even when the shared till PIN is fresh.
pub(crate) fn require_order_money_approver(
    operation: MoneyOperation,
    reason: &str,
    db: &db::DbState,
    auth: &AuthState,
) -> PrivilegedActionError {
    let approval = operation.approval();
    let mut error = PrivilegedActionError::manager_approval(approval, reason);
    error.ttl_seconds = None;
    let owner = manager_grant_owner(get_current_session(auth, db).as_ref());
    remember_money_prompt(
        auth,
        &owner,
        operation,
        approval,
        MoneyActionReason::ApproverRequired,
    );
    error.with_money_reason(operation, MoneyActionReason::ApproverRequired)
}

fn money_approval_prompt(
    auth: &AuthState,
    owner: &str,
    operation: Option<MoneyOperation>,
    approval: MoneyApproval,
    error: PrivilegedActionError,
    reason: MoneyActionReason,
) -> MoneyActionError {
    if let Some(operation) = operation {
        remember_money_prompt(auth, owner, operation, approval, reason);
    }
    MoneyActionError::new(error, reason)
}

fn remember_money_prompt(
    auth: &AuthState,
    owner: &str,
    operation: MoneyOperation,
    approval: MoneyApproval,
    reason: MoneyActionReason,
) {
    if let Ok(mut prompts) = auth.money_prompts.lock() {
        prompts.retain(|(existing_owner, _), _| existing_owner == owner);
        prompts.insert((owner.to_owned(), operation), (approval, reason));
    }
}

fn confirm_privileged_action_at(
    arg0: Option<Value>,
    db: &db::DbState,
    auth: &AuthState,
    now: DateTime<Utc>,
) -> Result<Value, PrivilegedActionError> {
    confirm_privileged_action_with_money_at(arg0, db, auth, now, None)
}

fn confirm_privileged_action_with_money_at(
    arg0: Option<Value>,
    db: &db::DbState,
    auth: &AuthState,
    now: DateTime<Utc>,
    explicit_operation: Option<MoneyOperation>,
) -> Result<Value, PrivilegedActionError> {
    let payload = arg0.ok_or_else(|| {
        PrivilegedActionError::unauthorized(None, "Missing privileged action confirmation payload")
    })?;
    let pin = extract_pin(&payload).ok_or_else(|| {
        PrivilegedActionError::unauthorized(None, "PIN is required for privileged confirmation")
    })?;
    let scope = extract_scope(&payload)
        .ok_or_else(|| PrivilegedActionError::unauthorized(None, "Invalid privileged scope"))?;

    let session = match scope {
        PrivilegedActionScope::SystemControl => match current_session_for_pin(auth) {
            Some(session) if session.role == "admin" => session,
            Some(_) => {
                return Err(PrivilegedActionError::unauthorized(
                    Some(scope),
                    "Active admin session required",
                ));
            }
            None => return Err(PrivilegedActionError::session_required(scope)),
        },
        PrivilegedActionScope::CashDrawerControl => {
            let money = explicit_operation
                .map(MoneyApprovalAudit::Explicit)
                .or_else(|| {
                    serde_json::from_value(payload["operation"].clone())
                        .ok()
                        .map(MoneyApprovalAudit::Prompt)
                });
            // The approver of a cancellation is whoever's own PIN this is, so
            // it needs no terminal session (07/10/2026: the session had
            // expired and a paid order could not be cancelled at all).
            if extract_approval(&payload) == Some(MoneyApproval::VoidOrders) {
                return confirm_manager_approval_at(
                    &pin,
                    MoneyApproval::VoidOrders,
                    money,
                    get_current_session(auth, db).as_ref(),
                    db,
                    auth,
                    now,
                );
            }
            let approval = extract_approval(&payload);
            let Some(session) = current_session_for_pin(auth) else {
                return Err(PrivilegedActionError::session_required(scope));
            };
            if approval.is_some()
                && session.is_expired_at(now, || {
                    current_terminal_has_checked_in_drawer_role(db).unwrap_or(false)
                })
            {
                return Err(PrivilegedActionError::session_required(scope));
            }
            // The till-PIN prompt needs presence. The PIN verified below supplies the proof.
            match (current_terminal_has_cash_drawer_role(db), approval) {
                (Ok(true), None) => session,
                (Ok(false), None) => {
                    return Err(PrivilegedActionError::shift_required(scope));
                }
                (Ok(_), Some(approval)) => {
                    return confirm_manager_approval_at(
                        &pin,
                        approval,
                        money,
                        Some(&session),
                        db,
                        auth,
                        now,
                    );
                }
                (Err(error), _) => {
                    return Err(PrivilegedActionError::unauthorized(Some(scope), error));
                }
            }
        }
    };

    let pin_ok =
        verify_privileged_pin_with_lockout(&pin, &session.role, db, auth).map_err(|error| {
            if let Ok(lockout) = serde_json::from_str::<Value>(&error) {
                if lockout["code"] == "AUTH_LOCKED_OUT" {
                    let mut error = PrivilegedActionError::refusal(
                        scope,
                        "AUTH_LOCKED_OUT",
                        "Too many failed PIN attempts",
                    );
                    error.minutes = lockout["minutes"].as_i64();
                    return error;
                }
            }
            PrivilegedActionError::unauthorized(Some(scope), error)
        })?;
    if !pin_ok {
        return Err(PrivilegedActionError::refusal(
            scope,
            "AUTH_PIN_WRONG",
            "Invalid PIN",
        ));
    }

    // Read the shift before taking auth locks. Checkout can hold db.conn
    // while reading the current sign-in.
    let expired = session.is_expired_at(now, || {
        current_terminal_has_checked_in_drawer_role(db).unwrap_or(false)
    });
    // A logout or new login during bcrypt must win. Hold the current-session
    // lock through renewal and grant publication, in logout's lock order.
    let current = auth
        .current_session_id
        .lock()
        .map_err(|_| PrivilegedActionError::session_required(scope))?;
    if current.as_deref() != Some(session.session_id.as_str()) {
        return Err(PrivilegedActionError::session_required(scope));
    }
    let mut sessions = auth
        .sessions
        .lock()
        .map_err(|_| PrivilegedActionError::session_required(scope))?;
    let session = sessions
        .get_mut(&session.session_id)
        .ok_or_else(|| PrivilegedActionError::session_required(scope))?;
    let renewed_until = if expired {
        clear_privileged_grants_for_session(auth, &session.session_id);
        session.login_time = now;
        session.last_activity = now;
        session.expires_at = now + Duration::hours(SESSION_MAX_DURATION_HOURS);
        Some(session.expires_at.to_rfc3339())
    } else {
        None
    };
    let expires_at = record_privileged_grant_at(auth, &session.session_id, scope, now)
        .map_err(|error| PrivilegedActionError::unauthorized(Some(scope), error))?;

    Ok(serde_json::json!({
        "success": true,
        "scope": scope.as_str(),
        "sessionId": session.session_id,
        "ttlSeconds": PRIVILEGED_ACTION_TTL_SECONDS,
        "expiresAt": expires_at.to_rfc3339(),
        "sessionRenewedUntil": renewed_until,
    }))
}

/// A manager's own PIN approves `approval` (a payment fix while nobody is on
/// shift at this terminal, an order cancellation at any time): verified
/// against the staff directory, audited, then granted once to the session, or
/// to the terminal when there is no session.
fn confirm_manager_approval_at(
    pin: &str,
    approval: MoneyApproval,
    money: Option<MoneyApprovalAudit>,
    session: Option<&StaffSession>,
    db: &db::DbState,
    auth: &AuthState,
    now: DateTime<Utc>,
) -> Result<Value, PrivilegedActionError> {
    let scope = PrivilegedActionScope::CashDrawerControl;
    let approver = verify_manager_pin_with_lockout(pin, approval, db, auth)?;
    let Some(approver_staff_id) = approver else {
        // A PIN of no one who may approve it: the same answer as a wrong PIN.
        return Err(PrivilegedActionError::unauthorized(
            Some(scope),
            "Invalid PIN",
        ));
    };
    record_manager_approval_audit(db, auth, session, approval, &approver_staff_id, now, money)
        .map_err(|error| PrivilegedActionError::unauthorized(Some(scope), error))?;
    let owner = session
        .map(|session| session.session_id.clone())
        .unwrap_or_else(|| TERMINAL_GRANT_OWNER.to_string());
    // An approval checked against the local roster must not be consumed by
    // a different operation whose confirmation refreshes that roster.
    let local_operation = match money {
        Some(MoneyApprovalAudit::Prompt(operation))
            if operation.uses_shift_permission_without_till_pin()
                && operation.approval() == approval =>
        {
            Some(operation)
        }
        _ => None,
    };
    let expires_at = record_manager_grant_at(
        auth,
        &owner,
        approval,
        &approver_staff_id,
        now,
        local_operation,
    )
    .map_err(|error| PrivilegedActionError::unauthorized(Some(scope), error))?;
    Ok(serde_json::json!({
        "success": true,
        "scope": scope.as_str(),
        "approval": approval.as_str(),
        "approvedBy": approver_staff_id,
        "via": "manager_pin",
        "sessionId": session.map(|session| session.session_id.as_str()),
        "ttlSeconds": PRIVILEGED_ACTION_TTL_SECONDS,
        "expiresAt": expires_at.to_rfc3339(),
    }))
}

pub fn confirm_privileged_action(
    arg0: Option<Value>,
    db: &db::DbState,
    auth: &AuthState,
) -> Result<Value, PrivilegedActionError> {
    confirm_privileged_action_at(arg0, db, auth, Utc::now())
}

/// Commands with an existing personal-PIN form already know why it asks.
/// Carry that native decision through the same confirmation and grant path.
pub(crate) fn confirm_money_approval(
    pin: &str,
    approval: MoneyApproval,
    operation: MoneyOperation,
    db: &db::DbState,
    auth: &AuthState,
) -> Result<Value, PrivilegedActionError> {
    confirm_privileged_action_with_money_at(
        Some(serde_json::json!({
            "pin": pin,
            "scope": "cash_drawer_control",
            "approval": approval.as_str(),
        })),
        db,
        auth,
        Utc::now(),
        Some(operation),
    )
    .map_err(|error| {
        let reason = if error.code == "AUTH_SESSION_REQUIRED" {
            MoneyActionReason::SessionNotSignedIn
        } else {
            MoneyActionReason::ApproverRequired
        };
        error.with_money_reason(operation, reason)
    })
}

/// Whether a confirmation needs the existing foreground directory refresh.
/// The refund, void and method-correction approvals use the local roster.
pub fn confirmation_asks_manager_approval(arg0: Option<&Value>) -> bool {
    arg0.is_some_and(|payload| {
        extract_approval(payload).is_some_and(|approval| {
            !serde_json::from_value::<MoneyOperation>(payload["operation"].clone()).is_ok_and(
                |operation| {
                    operation.uses_shift_permission_without_till_pin()
                        && operation.approval() == approval
                },
            )
        })
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::path::PathBuf;
    use std::sync::Mutex;

    const WIN3_OPERATIONS: [&str; 3] = ["refund", "close_held_correction", "set_aside_checkout"];

    fn win3_authorize(
        operation: &str,
        db: &db::DbState,
        auth: &AuthState,
        now: DateTime<Utc>,
    ) -> Result<MoneyApprover, Value> {
        let operation = serde_json::from_value(serde_json::json!(operation)).unwrap();
        authorize_money_operation_at(operation, db, auth, now)
            .map_err(|error| serde_json::to_value(error).unwrap())
    }

    fn win3_write_audit(operation: &str, db: &db::DbState, auth: &AuthState, now: DateTime<Utc>) {
        let operation = serde_json::from_value(serde_json::json!(operation)).unwrap();
        record_manager_approval_audit(
            db,
            auth,
            current_session_for_pin(auth).as_ref(),
            MoneyApproval::VoidPayments,
            "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
            now,
            Some(MoneyApprovalAudit::Prompt(operation)),
        )
        .unwrap();
    }

    fn win3_till() -> db::DbState {
        let db = test_db_state();
        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(&conn, "terminal", "terminal_id", "win3-test-till").unwrap();
            db::set_setting(&conn, "terminal", "branch_id", "branch-1").unwrap();
        }
        db
    }

    pub(crate) fn win3_staff_session(auth: &AuthState, now: DateTime<Utc>) {
        let session = StaffSession {
            session_id: "win3-test-session".into(),
            staff_id: "staff-cashier".into(),
            role: "staff".into(),
            permissions: Vec::new(),
            login_time: now,
            last_activity: now,
            expires_at: now + Duration::hours(2),
        };
        *auth.current_session_id.lock().unwrap() = Some(session.session_id.clone());
        auth.sessions
            .lock()
            .unwrap()
            .insert(session.session_id.clone(), session);
    }

    fn win3_cashier_permission(db: &db::DbState, allowed: bool) {
        set_staff_auth_cache(
            db,
            "branch-1",
            serde_json::json!([{
                "id": "staff-cashier",
                "is_active": true,
                "can_login_pos": true,
                "permissions": if allowed { vec!["pos.refunds.process"] } else { vec![] },
            }]),
        );
    }

    fn win5_approval_directory(db: &db::DbState) -> (String, String) {
        let fixture_number = Uuid::new_v4().as_u128() % 99_999_999;
        let approver_pin = format!("{fixture_number:08}");
        let other_pin = format!("{:08}", fixture_number + 1);
        set_staff_auth_cache(
            db,
            "branch-1",
            serde_json::json!([
                {
                    "id": "test-approver",
                    "is_active": true,
                    "can_login_pos": true,
                    "has_pin": true,
                    "pin_hash": bcrypt::hash(approver_pin.as_str(), 4).unwrap(),
                    "permissions": ["pos.refunds.process", "pos.orders.cancel"],
                },
                {
                    "id": "test-without-right",
                    "is_active": true,
                    "can_login_pos": true,
                    "has_pin": true,
                    "pin_hash": bcrypt::hash(other_pin.as_str(), 4).unwrap(),
                    "permissions": [],
                },
            ]),
        );
        (approver_pin, other_pin)
    }

    fn win5_latest_money_audit(db: &db::DbState) -> Value {
        let conn = db.conn.lock().unwrap();
        let payload: String = conn
            .query_row(
                "SELECT payload_json FROM recovery_action_log
                 WHERE action_id = 'manager_approval'
                 ORDER BY rowid DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        serde_json::from_str(&payload).unwrap()
    }

    fn win5_assert_refusal_and_audit(
        refusal: Value,
        audit: Value,
        operation: &str,
        reason: &str,
        right: &str,
    ) {
        assert_eq!(refusal["code"], "REAUTH_REQUIRED");
        assert_eq!(refusal["approval"], right);
        assert_eq!(audit["approval"], right);
        assert_eq!(audit["approvedBy"], "test-approver");
        assert_eq!(
            [
                &refusal["operation"],
                &refusal["reasonCode"],
                &audit["operation"],
                &audit["reasonCode"],
            ],
            [operation, reason, operation, reason]
                .map(Value::from)
                .each_ref()
        );
        assert!(audit.get("reason").is_none());
    }

    #[test]
    #[serial_test::serial]
    fn removed_gift_cashier_pin_identifies_a_closer_without_granting_an_order_action() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = win3_till();
        let auth = AuthState::new();
        let (approver_pin, other_pin) = win5_approval_directory(&db);
        assert!(identify_gift_closer(&db, &auth, &other_pin).is_none());
        assert_eq!(
            identify_gift_closer(&db, &auth, &approver_pin).as_deref(),
            Some("test-approver")
        );
        assert!(auth.manager_grants.lock().unwrap().is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn win5_recording_a_missing_payment_names_what_was_approved() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = win3_till();
        let auth = AuthState::new();
        let now = Utc::now();
        win3_staff_session(&auth, now);
        let (approver_pin, _) = win5_approval_directory(&db);
        let refusal = crate::commands::analytics::record_payment_blocker_guarded(
            &db,
            &auth,
            Some(serde_json::json!({
                "orderId": "test-order",
                "method": "cash",
                "amountCents": 1300,
            })),
        )
        .unwrap_err();

        confirm_privileged_action_at(
            Some(serde_json::json!({
                "pin": approver_pin,
                "scope": "cash_drawer_control",
                "approval": "void_payments",
                "operation": "record_missing_payment",
                "reasonCode": "approver_required",
            })),
            &db,
            &auth,
            now,
        )
        .unwrap();
        win5_assert_refusal_and_audit(
            serde_json::to_value(refusal).unwrap(),
            win5_latest_money_audit(&db),
            "record_missing_payment",
            "no_eligible_shift",
            "void_payments",
        );
    }

    #[test]
    #[serial_test::serial]
    fn win5_order_cancellation_names_why_the_personal_pin_was_needed() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = win3_till();
        let auth = AuthState::new();
        let now = Utc::now();
        win3_staff_session(&auth, now);
        let (approver_pin, _) = win5_approval_directory(&db);
        db.conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO orders (id, order_number, items, total_amount, total_amount_cents,
                    status, order_type, payment_status, sync_status, branch_id, terminal_id,
                    created_at, updated_at)
                 VALUES ('test-order', 'A1', '[]', 13.0, 1300, 'pending', 'dine-in', 'pending',
                         'synced', 'branch-1', 'win3-test-till', ?1, ?1)",
                [now.to_rfc3339()],
            )
            .unwrap();

        for (table_session, reason) in [
            (None, "no_eligible_shift"),
            (Some("test-table"), "approver_required"),
        ] {
            let refusal = crate::commands::orders::authorize_owing_order_cancel(
                &db,
                &auth,
                Some(serde_json::json!({
                    "orderId": "test-order",
                    "reason": "Customer cancelled",
                    "tableSessionId": table_session,
                })),
            )
            .unwrap_err();
            confirm_privileged_action_at(
                Some(serde_json::json!({
                    "pin": approver_pin,
                    "scope": "cash_drawer_control",
                    "approval": "void_orders",
                    "operation": "cancel_order",
                })),
                &db,
                &auth,
                now,
            )
            .unwrap();
            win5_assert_refusal_and_audit(
                serde_json::to_value(refusal).unwrap(),
                win5_latest_money_audit(&db),
                "cancel_order",
                reason,
                "void_orders",
            );
            assert!(take_manager_grant_at(
                &auth,
                &current_session_id(&auth),
                MoneyApproval::VoidOrders,
                now
            )
            .is_some());
        }
    }

    #[test]
    #[serial_test::serial]
    fn win5_currency_form_names_the_personal_pin_approval_in_its_audit() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = win3_till();
        let auth = AuthState::new();
        let now = Utc::now();
        win3_staff_session(&auth, now);
        let (approver_pin, other_pin) = win5_approval_directory(&db);
        let submit = |pin: &str| {
            crate::legacy_shift_currency::confirm(
                &db,
                &auth,
                serde_json::json!({
                    "confirmed": true,
                    "shiftId": "missing-test-shift",
                    "currency": "EUR",
                    "managerPin": pin,
                }),
            )
            .unwrap_err()
        };

        let refused = serde_json::to_value(submit(&other_pin)).unwrap();
        assert_eq!(refused["code"], "UNAUTHORIZED");
        // Approval is audited before the deliberately missing shift can stop the repair.
        assert!(submit(&approver_pin)
            .to_string()
            .starts_with("LEGACY_SHIFT_"));
        let audit = win5_latest_money_audit(&db);
        assert_eq!(audit["approvedBy"], "test-approver");
        assert_eq!(audit["approval"], "void_orders");
        assert_eq!(
            [
                &refused["operation"],
                &refused["reasonCode"],
                &audit["operation"],
                &audit["reasonCode"],
            ],
            [
                "confirm_shift_currency",
                "approver_required",
                "confirm_shift_currency",
                "approver_required",
            ]
            .map(Value::from)
            .each_ref()
        );
        assert!(audit.get("reason").is_none());
    }

    #[test]
    #[serial_test::serial]
    fn win5_holder_of_the_right_refusal_and_audit_name_the_operation() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = win3_till();
        let auth = AuthState::new();
        let now = Utc::now();
        win3_staff_session(&auth, now);
        insert_active_shift(&db, "win3-test-till", "cashier");
        let (approver_pin, _) = win5_approval_directory(&db);

        for name in [
            "set_aside_refused_record",
            "restore_refused_record",
            "correct_delivery_driver",
        ] {
            // Before the command had a typed operation it used the same
            // holder-of-the-right guard with no operation.
            let refusal = match serde_json::from_value(serde_json::json!(name)) {
                Ok(operation) => authorize_money_operation_at(operation, &db, &auth, now),
                Err(_) => authorize_permitted_money_action_at(
                    MoneyApproval::VoidPayments,
                    &db,
                    &auth,
                    now,
                    None,
                ),
            }
            .unwrap_err();
            confirm_privileged_action_at(
                Some(serde_json::json!({
                    "pin": approver_pin,
                    "scope": "cash_drawer_control",
                    "approval": "void_payments",
                    "operation": name,
                })),
                &db,
                &auth,
                now,
            )
            .unwrap();
            win5_assert_refusal_and_audit(
                serde_json::to_value(refusal).unwrap(),
                win5_latest_money_audit(&db),
                name,
                "approver_required",
                "void_payments",
            );
            assert!(take_manager_grant_at(
                &auth,
                &current_session_id(&auth),
                MoneyApproval::VoidPayments,
                now
            )
            .is_some());
        }
    }

    #[test]
    #[serial_test::serial]
    fn win5_guard_decisions_and_approver_are_the_same_with_typed_wording() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let now = Utc::now();
        let scope = PrivilegedActionScope::CashDrawerControl;
        for (operation, approval, needs_right) in [
            ("record_missing_payment", MoneyApproval::VoidPayments, false),
            (
                "clear_refused_table_cancellation",
                MoneyApproval::VoidOrders,
                false,
            ),
            (
                "set_aside_refused_record",
                MoneyApproval::VoidPayments,
                true,
            ),
        ] {
            let db = win3_till();
            let auth = AuthState::new();
            win3_staff_session(&auth, now);
            let session = current_session_id(&auth);
            insert_active_shift(&db, "win3-test-till", "cashier");
            win3_cashier_permission(&db, true);
            let authorize = || match serde_json::from_value(serde_json::json!(operation)) {
                Ok(operation) => authorize_money_operation_at(operation, &db, &auth, now),
                Err(_) if needs_right => {
                    authorize_permitted_money_action_at(approval, &db, &auth, now, None)
                }
                Err(_) => authorize_money_action_at(approval, &db, &auth, now, None),
            };

            let stale = authorize().unwrap_err();
            assert_eq!(stale.error.code, "REAUTH_REQUIRED", "{operation}");
            assert_eq!(stale.error.approval, None, "{operation}");
            record_privileged_grant_at(&auth, &session, scope, now - Duration::seconds(300))
                .unwrap();
            let stale = authorize().unwrap_err();
            assert_eq!(stale.error.code, "REAUTH_REQUIRED", "{operation}");
            assert_eq!(stale.error.approval, None, "{operation}");
            record_privileged_grant_at(&auth, &session, scope, now - Duration::seconds(299))
                .unwrap();
            let fresh = authorize().unwrap();
            if needs_right {
                assert_eq!(fresh.via, "shift_permission");
                assert_eq!(fresh.manager_staff_id.as_deref(), Some("staff-cashier"));
            } else {
                assert_eq!(fresh.via, "shift_session");
                assert_eq!(fresh.manager_staff_id, None);
            }

            win3_cashier_permission(&db, false);
            if needs_right {
                let refused = authorize().unwrap_err().error;
                assert_eq!(refused.code, "REAUTH_REQUIRED");
                assert_eq!(refused.approval, Some(approval.as_str()));
            } else {
                assert_eq!(authorize().unwrap().via, "shift_session");
            }

            db.conn
                .lock()
                .unwrap()
                .execute("DELETE FROM staff_shifts", [])
                .unwrap();
            let (approver_pin, other_pin) = win5_approval_directory(&db);
            let confirm = |pin: &str| {
                confirm_privileged_action_at(
                    Some(serde_json::json!({
                        "scope": "cash_drawer_control",
                        "approval": approval.as_str(),
                        "pin": pin,
                    })),
                    &db,
                    &auth,
                    now,
                )
            };
            assert_eq!(
                authorize().unwrap_err().error.approval,
                Some(approval.as_str())
            );
            assert_eq!(confirm(&other_pin).unwrap_err().code, "UNAUTHORIZED");
            assert_eq!(
                authorize().unwrap_err().error.approval,
                Some(approval.as_str())
            );
            confirm(&approver_pin).unwrap();
            let approved = authorize().unwrap();
            assert_eq!(approved.via, "manager_pin");
            assert_eq!(approved.manager_staff_id.as_deref(), Some("test-approver"));
            assert_eq!(
                authorize().unwrap_err().error.approval,
                Some(approval.as_str())
            );

            db.conn
                .lock()
                .unwrap()
                .execute_batch("DROP TABLE staff_shifts")
                .unwrap();
            assert_eq!(authorize().unwrap_err().error.code, "UNAUTHORIZED");

            // With no directory the legacy holder-of-right guard asks for
            // personal approval before it tries to read the shift roster.
            db::set_setting(
                &db.conn.lock().unwrap(),
                STAFF_AUTH_CACHE_CATEGORY,
                &staff_auth_cache_key("branch-1"),
                "",
            )
            .unwrap();
            let refusal = authorize().unwrap_err().error;
            if needs_right {
                assert_eq!(refusal.code, "REAUTH_REQUIRED");
                assert_eq!(refusal.approval, Some(approval.as_str()));
            } else {
                assert_eq!(refusal.code, "UNAUTHORIZED");
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn win5_explicit_phone_shift_approvals_keep_the_order_right_and_name_the_action() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = win3_till();
        let auth = AuthState::new();
        let (approver_pin, other_pin) = win5_approval_directory(&db);
        for operation in [
            MoneyOperation::ReleaseCashHandover,
            MoneyOperation::ClosePhoneShiftWithoutHandover,
        ] {
            let approval = MoneyApproval::VoidOrders;
            let refused =
                confirm_money_approval(&other_pin, approval, operation, &db, &auth).unwrap_err();
            assert_eq!(refused.code, "UNAUTHORIZED");
            let refusal = serde_json::to_value(refused).unwrap();
            assert_eq!(refusal["operation"], serde_json::json!(operation));
            assert_eq!(refusal["reasonCode"], "approver_required");

            confirm_money_approval(&approver_pin, approval, operation, &db, &auth).unwrap();
            let audit = win5_latest_money_audit(&db);
            assert_eq!(audit["operation"], serde_json::json!(operation));
            assert_eq!(audit["reasonCode"], "approver_required");
            assert_eq!(audit["approval"], "void_orders");
            assert!(audit["sessionStaffId"].is_null());
            let approver = authorize_money_operation_at(operation, &db, &auth, Utc::now()).unwrap();
            assert_eq!(approver.via, "manager_pin");
            assert_eq!(approver.manager_staff_id.as_deref(), Some("test-approver"));
        }
    }

    #[test]
    #[serial_test::serial]
    fn win5_twint_return_keeps_the_right_selected_by_the_caller() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = win3_till();
        let auth = AuthState::new();
        win3_staff_session(&auth, Utc::now());
        let (approver_pin, _) = win5_approval_directory(&db);
        let operation = MoneyOperation::RecordTwintReturn;
        for approval in [MoneyApproval::VoidPayments, MoneyApproval::VoidOrders] {
            if approval == MoneyApproval::VoidOrders {
                insert_active_shift(&db, "win3-test-till", "cashier");
            }
            confirm_money_approval(&approver_pin, approval, operation, &db, &auth).unwrap();
            let audit = win5_latest_money_audit(&db);
            assert_eq!(audit["approval"], approval.as_str());
            assert_eq!(audit["operation"], "record_twint_return");
            assert_eq!(audit["reasonCode"], "approver_required");
            let approver = authorize_twint_return(approval, &db, &auth).unwrap();
            assert_eq!(approver.via, "manager_pin");
            assert_eq!(approver.manager_staff_id.as_deref(), Some("test-approver"));
        }
    }

    #[test]
    #[serial_test::serial]
    fn win3_each_operation_names_its_sign_in_and_stale_pin_decisions() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = win3_till();
        let auth = AuthState::new();
        let now = Utc::now();

        for operation in WIN3_OPERATIONS {
            let error = win3_authorize(operation, &db, &auth, now).unwrap_err();
            assert_eq!(error["code"], "AUTH_SESSION_REQUIRED", "{operation}");
            assert_eq!(error["reasonCode"], "session_not_signed_in", "{operation}");
            assert_eq!(error["operation"], operation);
        }

        win3_staff_session(&auth, now);
        insert_active_shift(&db, "win3-test-till", "cashier");
        win3_cashier_permission(&db, true);
        // Each authorization prunes its expired grant, so seed it per operation.
        for operation in WIN3_OPERATIONS {
            record_privileged_grant_at(
                &auth,
                &current_session_id(&auth),
                PrivilegedActionScope::CashDrawerControl,
                now - Duration::seconds(300),
            )
            .unwrap();
            if operation != "set_aside_checkout" {
                // Founder decisions (06 and 07/12/2026): an on-shift holder
                // refunds and corrects as on Android, without a till PIN.
                assert_eq!(
                    win3_authorize(operation, &db, &auth, now).unwrap().via,
                    "shift_permission"
                );
                continue;
            }
            let error = win3_authorize(operation, &db, &auth, now).unwrap_err();
            assert_eq!(error["code"], "REAUTH_REQUIRED", "{operation}");
            assert_eq!(error["ttlSeconds"], 300);
            assert!(error["approval"].is_null(), "{operation}");
            assert_eq!(error["reasonCode"], "till_pin_stale", "{operation}");
            assert_eq!(error["operation"], operation);
        }
    }

    mod win6_tests {
        use super::*;

        // Characterization of the 06/12 decision (Refund's old stale-PIN
        // expectation deliberately changes, and the other two uses are new).
        #[test]
        #[serial_test::serial]
        fn on_shift_right_passes_without_a_till_pin_grant() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = win3_till();
            let auth = AuthState::new();
            let now = Utc::now();
            win3_staff_session(&auth, now);
            insert_active_shift(&db, "win3-test-till", "cashier");
            win3_cashier_permission(&db, true);
            for operation in [
                MoneyOperation::Refund,
                MoneyOperation::VoidPayment,
                MoneyOperation::CorrectPaymentMethod,
            ] {
                let approver = authorize_money_operation_at(operation, &db, &auth, now).unwrap();
                assert_eq!(approver.via, "shift_permission");
                assert_eq!(approver.manager_staff_id.as_deref(), Some("staff-cashier"));
            }
        }

        // Characterization: the allowed personal-PIN grant wins before the
        // roster decision and is used only once. Scope local grants to the action.
        #[test]
        #[serial_test::serial]
        fn manager_grant_passes_first_and_is_only_used_for_its_operation() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = win3_till();
            let auth = AuthState::new();
            let now = Utc::now();
            win3_staff_session(&auth, now);
            win3_cashier_permission(&db, false);
            insert_active_shift(&db, "win3-test-till", "cashier");
            let operation = MoneyOperation::Refund;
            record_manager_grant_at(
                &auth,
                &current_session_id(&auth),
                MoneyApproval::VoidPayments,
                "approving-staff",
                now,
                Some(operation),
            )
            .unwrap();
            assert!(
                authorize_money_operation_at(MoneyOperation::VoidPayment, &db, &auth, now).is_err()
            );
            let approver = authorize_money_operation_at(operation, &db, &auth, now).unwrap();
            assert_eq!(approver.via, "manager_pin");
            assert_eq!(
                approver.manager_staff_id.as_deref(),
                Some("approving-staff")
            );
            assert!(authorize_money_operation_at(operation, &db, &auth, now).is_err());
        }

        // Characterization: every other money operation keeps its fresh-PIN
        // decision with a signed-in till, a cashier on shift and no fresh grant.
        #[test]
        #[serial_test::serial]
        fn other_operations_keep_the_fresh_till_pin_decision() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let db = win3_till();
            let auth = AuthState::new();
            let now = Utc::now();
            win3_staff_session(&auth, now);
            win3_cashier_permission(&db, true);
            insert_active_shift(&db, "win3-test-till", "cashier");
            for operation in [
                MoneyOperation::SetAsideCheckout,
                MoneyOperation::RecordMissingPayment,
                MoneyOperation::SetAsideRefusedRecord,
                MoneyOperation::RestoreRefusedRecord,
                MoneyOperation::ClearRefusedTableCancellation,
                MoneyOperation::RecordTwintReturn,
                MoneyOperation::ConfirmShiftCurrency,
                MoneyOperation::ReleaseCashHandover,
                MoneyOperation::ClosePhoneShiftWithoutHandover,
            ] {
                let refusal = authorize_money_operation_at(operation, &db, &auth, now).unwrap_err();
                assert_eq!(
                    refusal.reason_code,
                    MoneyActionReason::TillPinStale,
                    "{operation:?}"
                );
            }
        }
    }

    /// Founder, 07/12/2026: the cashier on shift manages the orders of their
    /// own till; nobody else does without a holder's own PIN.
    mod cashier_order_rights {
        use super::*;

        const ORDER_MANAGEMENT: [MoneyOperation; 7] = [
            MoneyOperation::Refund,
            MoneyOperation::VoidPayment,
            MoneyOperation::CorrectPaymentMethod,
            MoneyOperation::CloseHeldCorrection,
            MoneyOperation::RecordPaymentReturned,
            MoneyOperation::CorrectDeliveryDriver,
            MoneyOperation::CancelOrder,
        ];

        /// What a store's Cashier role holds (production, read 07/12/2026).
        const CASHIER: &[&str] = &[
            "pos.orders.update",
            "pos.orders.cancel",
            "pos.refunds.process",
            "pos.cash_drawer.access",
        ];

        fn till() -> (db::DbState, AuthState) {
            let db = win3_till();
            let auth = AuthState::new();
            win3_staff_session(&auth, Utc::now());
            (db, auth)
        }

        fn roster(db: &db::DbState, staff: &[(&str, &[&str])]) {
            let staff: Vec<Value> = staff
                .iter()
                .map(|(id, permissions)| {
                    serde_json::json!({
                        "id": id, "is_active": true, "can_login_pos": true,
                        "permissions": permissions,
                    })
                })
                .collect();
            set_staff_auth_cache(db, "branch-1", Value::Array(staff));
        }

        fn open_shift(db: &db::DbState, id: &str, staff: &str, terminal: &str, role: &str) {
            db.conn
                .lock()
                .unwrap()
                .execute(
                    "INSERT INTO staff_shifts (id, staff_id, staff_name, branch_id, terminal_id,
                        role_type, check_in_time, status, sync_status, created_at, updated_at)
                     VALUES (?1, ?2, ?2, 'branch-1', ?3, ?4, '2026-12-07T06:00:00Z', 'active',
                        'pending', '2026-12-07T06:00:00Z', '2026-12-07T06:00:00Z')",
                    rusqlite::params![id, staff, terminal, role],
                )
                .unwrap();
        }

        fn close_shift(db: &db::DbState, id: &str) {
            db.conn
                .lock()
                .unwrap()
                .execute(
                    "UPDATE staff_shifts SET status = 'closed',
                        check_out_time = '2026-12-07T12:00:00Z' WHERE id = ?1",
                    [id],
                )
                .unwrap();
        }

        fn allowed(db: &db::DbState, auth: &AuthState, by: &str, operations: &[MoneyOperation]) {
            for operation in operations {
                let approver =
                    authorize_money_operation_at(*operation, db, auth, Utc::now()).unwrap();
                assert_eq!(approver.via, "shift_permission", "{operation:?}");
                assert_eq!(
                    approver.manager_staff_id.as_deref(),
                    Some(by),
                    "{operation:?}"
                );
            }
        }

        /// Asks for a named holder's own PIN, never the till's shared one.
        fn refused(
            db: &db::DbState,
            auth: &AuthState,
            reason: &str,
            operations: &[MoneyOperation],
        ) {
            for operation in operations {
                let error =
                    authorize_money_operation_at(*operation, db, auth, Utc::now()).unwrap_err();
                let error = serde_json::to_value(error).unwrap();
                assert_eq!(error["code"], "REAUTH_REQUIRED", "{operation:?}");
                assert_eq!(
                    error["approval"],
                    operation.approval().as_str(),
                    "{operation:?}"
                );
                assert_eq!(error["reasonCode"], reason, "{operation:?}");
            }
        }

        #[test]
        #[serial_test::serial]
        fn the_cashier_on_shift_manages_orders_without_a_second_pin_and_is_named() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let (db, auth) = till();
            roster(&db, &[("maria", CASHIER)]);
            open_shift(&db, "s1", "maria", "win3-test-till", "cashier");
            allowed(&db, &auth, "maria", &ORDER_MANAGEMENT);
            let approver = on_shift_cancel_approver(&db, &auth).unwrap();
            assert_eq!(approver.manager_staff_id.as_deref(), Some("maria"));
        }

        #[test]
        #[serial_test::serial]
        fn support_opened_shift_requires_an_approvers_pin() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let (db, auth) = till();
            roster(&db, &[("maria", CASHIER)]);
            open_shift(&db, "s1", "maria", "win3-test-till", "cashier");
            allowed(&db, &auth, "maria", &ORDER_MANAGEMENT);
            db.conn
                .lock()
                .unwrap()
                .execute(
                    "UPDATE staff_shifts SET notes=?1 WHERE id='s1'",
                    [crate::shifts::SUPPORT_OPENING_NOTE],
                )
                .unwrap();
            refused(&db, &auth, "approver_required", &ORDER_MANAGEMENT);
            assert!(on_shift_cancel_approver(&db, &auth).is_none());
            let conn = db.conn.lock().unwrap();
            assert!(authorize_edit_refund_in_connection(&conn, &auth).is_err());
        }

        #[test]
        #[serial_test::serial]
        fn support_opened_shift_lends_order_approval_after_hosted_check_in() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let (db, auth) = till();
            roster(&db, &[(DRAWER_STAFF, CASHIER)]);
            open_shift(&db, "s1", DRAWER_STAFF, DRAWER_TERMINAL, "cashier");
            let opened = Utc::now() - Duration::minutes(1);
            db.conn
                .lock()
                .unwrap()
                .execute(
                    "UPDATE staff_shifts SET notes=?1, check_in_time=?2 WHERE id='s1'",
                    rusqlite::params![crate::shifts::SUPPORT_OPENING_NOTE, opened.to_rfc3339()],
                )
                .unwrap();

            check_in_drawer_staff(DRAWER_TERMINAL, opened - Duration::minutes(1));
            assert_eq!(
                on_shift_staff_holding(&db, MoneyApproval::VoidOrders, true).unwrap(),
                OnShiftApproval::NoPermissionHolder,
            );
            check_in_drawer_staff(DRAWER_TERMINAL, opened);
            assert_eq!(
                on_shift_staff_holding(&db, MoneyApproval::VoidOrders, true).unwrap(),
                OnShiftApproval::Permitted(DRAWER_STAFF.into()),
            );
            allowed(&db, &auth, DRAWER_STAFF, &ORDER_MANAGEMENT);
        }

        #[test]
        #[serial_test::serial]
        fn support_opened_shift_accepts_the_holders_own_pin_for_order_management() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let (db, auth) = till();
            let (pin, _) = win5_approval_directory(&db);
            open_shift(&db, "s1", "test-approver", "win3-test-till", "cashier");
            db.conn
                .lock()
                .unwrap()
                .execute(
                    "UPDATE staff_shifts SET notes=?1",
                    [crate::shifts::SUPPORT_OPENING_NOTE],
                )
                .unwrap();
            for operation in ORDER_MANAGEMENT {
                refused(&db, &auth, "approver_required", &[operation]);
                let now = Utc::now();
                confirm_privileged_action_at(Some(serde_json::json!({
                    "pin": pin, "scope": "cash_drawer_control", "approval": operation.approval().as_str(),
                    "operation": operation,
                })), &db, &auth, now).unwrap();
                let approved = authorize_money_operation_at(operation, &db, &auth, now).unwrap();
                assert_eq!(approved.via, "manager_pin", "{operation:?}");
                assert_eq!(approved.manager_staff_id.as_deref(), Some("test-approver"));
            }
        }

        #[test]
        #[serial_test::serial]
        fn someone_without_the_right_needs_a_holders_pin_even_after_the_till_pin() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let (db, auth) = till();
            record_privileged_grant_at(
                &auth,
                &current_session_id(&auth),
                PrivilegedActionScope::CashDrawerControl,
                Utc::now(),
            )
            .unwrap();
            // The cashier here lost the right; a waiter here and a cashier of
            // another till hold it.
            roster(
                &db,
                &[
                    ("maria", &["pos.orders.update"]),
                    ("nikos", CASHIER),
                    ("eleni", CASHIER),
                ],
            );
            open_shift(&db, "s1", "maria", "win3-test-till", "cashier");
            open_shift(&db, "s2", "nikos", "win3-test-till", "server");
            open_shift(&db, "s3", "eleni", "another-till", "cashier");
            refused(&db, &auth, "approver_required", &ORDER_MANAGEMENT);
            assert!(on_shift_cancel_approver(&db, &auth).is_none());
        }

        #[test]
        #[serial_test::serial]
        fn each_right_covers_only_its_own_acts() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let (db, auth) = till();
            open_shift(&db, "s1", "maria", "win3-test-till", "cashier");
            for (right, approval) in [
                ("pos.orders.cancel", MoneyApproval::VoidOrders),
                ("pos.refunds.process", MoneyApproval::VoidPayments),
            ] {
                roster(&db, &[("maria", &[right])]);
                let (own, others): (Vec<_>, Vec<_>) = ORDER_MANAGEMENT
                    .into_iter()
                    .partition(|operation| operation.approval() == approval);
                allowed(&db, &auth, "maria", &own);
                refused(&db, &auth, "approver_required", &others);
            }
        }

        #[test]
        #[serial_test::serial]
        fn a_shift_change_hands_the_rights_over_and_the_last_check_out_ends_them() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let (db, auth) = till();
            roster(
                &db,
                &[
                    ("maria", CASHIER),
                    ("giorgos", &["pos.orders.update"]),
                    ("eleni", CASHIER),
                ],
            );
            open_shift(&db, "s1", "maria", "win3-test-till", "cashier");
            allowed(&db, &auth, "maria", &ORDER_MANAGEMENT);

            // Maria checks out: the same till sign-in cancels nothing.
            close_shift(&db, "s1");
            refused(&db, &auth, "no_eligible_shift", &ORDER_MANAGEMENT);
            assert!(on_shift_cancel_approver(&db, &auth).is_none());

            // The next cashier without the right does not inherit Maria's.
            open_shift(&db, "s2", "giorgos", "win3-test-till", "cashier");
            refused(&db, &auth, "approver_required", &ORDER_MANAGEMENT);
            close_shift(&db, "s2");
            open_shift(&db, "s3", "eleni", "win3-test-till", "cashier");
            allowed(&db, &auth, "eleni", &ORDER_MANAGEMENT);
        }

        #[test]
        #[serial_test::serial]
        fn the_cashier_is_no_administrator() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let (db, auth) = till();
            roster(&db, &[("maria", CASHIER)]);
            open_shift(&db, "s1", "maria", "win3-test-till", "cashier");
            allowed(&db, &auth, "maria", &ORDER_MANAGEMENT);
            // Settings, users and remote support stay the administrator's, and
            // no approval of them was left behind.
            assert!(authorize_privileged_action_at(
                PrivilegedActionScope::SystemControl,
                &db,
                &auth,
                Utc::now(),
            )
            .is_err());
            assert!(auth.privileged_grants.lock().unwrap().is_empty());
            assert!(auth.manager_grants.lock().unwrap().is_empty());
        }

        #[test]
        #[serial_test::serial]
        fn the_saved_staff_list_decides_offline_and_a_missing_one_allows_nothing() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let (db, auth) = till();
            open_shift(&db, "s1", "maria", "win3-test-till", "cashier");
            refused(&db, &auth, "approver_required", &ORDER_MANAGEMENT);
            roster(&db, &[("maria", CASHIER)]);
            allowed(&db, &auth, "maria", &ORDER_MANAGEMENT);
        }

        #[test]
        #[serial_test::serial]
        fn an_approvers_pin_names_them_even_with_the_cashier_on_shift() {
            let _keyring = crate::tests::fake_keyring::install_empty();
            let (db, auth) = till();
            let now = Utc::now();
            roster(&db, &[("maria", CASHIER)]);
            open_shift(&db, "s1", "maria", "win3-test-till", "cashier");
            record_manager_grant_at(
                &auth,
                &current_session_id(&auth),
                MoneyApproval::VoidOrders,
                "eleni",
                now,
                None,
            )
            .unwrap();
            // Asking who is on shift does not use the PIN up.
            assert!(on_shift_cancel_approver(&db, &auth).is_some());
            let approver =
                authorize_money_operation_at(MoneyOperation::CancelOrder, &db, &auth, now).unwrap();
            assert_eq!(approver.via, "manager_pin");
            assert_eq!(approver.manager_staff_id.as_deref(), Some("eleni"));
            allowed(&db, &auth, "maria", &[MoneyOperation::CancelOrder]);
        }
    }

    #[test]
    #[serial_test::serial]
    fn win3_each_operation_names_the_empty_shift_and_permission_guard_decisions() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = win3_till();
        let auth = AuthState::new();
        let now = Utc::now();
        win3_staff_session(&auth, now);
        win3_cashier_permission(&db, false);
        record_privileged_grant_at(
            &auth,
            &current_session_id(&auth),
            PrivilegedActionScope::CashDrawerControl,
            now,
        )
        .unwrap();

        for operation in WIN3_OPERATIONS {
            let error = win3_authorize(operation, &db, &auth, now).unwrap_err();
            assert_eq!(error["code"], "REAUTH_REQUIRED", "{operation}");
            assert_eq!(error["approval"], "void_payments");
            assert_eq!(error["reasonCode"], "no_eligible_shift", "{operation}");
            assert_eq!(error["operation"], operation);
        }

        insert_active_shift(&db, "win3-test-till", "cashier");
        for operation in WIN3_OPERATIONS {
            let error = win3_authorize(operation, &db, &auth, now).unwrap_err();
            assert_eq!(error["code"], "REAUTH_REQUIRED", "{operation}");
            assert_eq!(error["approval"], "void_payments");
            assert_eq!(error["reasonCode"], "approver_required", "{operation}");
            assert_eq!(error["operation"], operation);
        }
    }

    #[test]
    #[serial_test::serial]
    fn win3_fresh_cashier_with_the_right_passes_even_after_a_waiter_checks_in() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = win3_till();
        let auth = AuthState::new();
        let now = Utc::now();
        win3_staff_session(&auth, now);
        win3_cashier_permission(&db, true);
        insert_active_shift(&db, "win3-test-till", "cashier");
        insert_active_shift(&db, "win3-test-till", "server");
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE staff_shifts SET check_in_time = CASE role_type
                    WHEN 'cashier' THEN '2026-12-05T15:03:00Z'
                    ELSE '2026-12-05T16:38:00Z' END",
                [],
            )
            .unwrap();
        record_privileged_grant_at(
            &auth,
            &current_session_id(&auth),
            PrivilegedActionScope::CashDrawerControl,
            now - Duration::seconds(299),
        )
        .unwrap();

        for operation in WIN3_OPERATIONS {
            let approver = win3_authorize(operation, &db, &auth, now).unwrap();
            assert_eq!(approver.via, "shift_permission");
            assert_eq!(approver.manager_staff_id.as_deref(), Some("staff-cashier"));
        }
    }

    #[test]
    #[serial_test::serial]
    fn win3_unreadable_roster_is_unavailable_even_with_a_fresh_till_grant() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = win3_till();
        let auth = AuthState::new();
        let now = Utc::now();
        win3_staff_session(&auth, now);
        record_privileged_grant_at(
            &auth,
            &current_session_id(&auth),
            PrivilegedActionScope::CashDrawerControl,
            now,
        )
        .unwrap();
        db.conn
            .lock()
            .unwrap()
            .execute_batch("DROP TABLE staff_shifts")
            .unwrap();

        // Check the same failed roster read before and after loading a directory.
        for directory_loaded in [false, true] {
            if directory_loaded {
                win3_cashier_permission(&db, true);
            }
            for operation in WIN3_OPERATIONS {
                let error = win3_authorize(operation, &db, &auth, now).unwrap_err();
                assert_eq!(error["code"], "UNAUTHORIZED", "{operation}");
                assert!(error["approval"].is_null(), "{operation}");
                assert_eq!(error["reasonCode"], "shift_unavailable", "{operation}");
                assert_eq!(error["operation"], operation);
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn win3_manager_audit_uses_the_original_decision_for_each_operation() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = win3_till();
        let auth = AuthState::new();
        let now = Utc::now();
        win3_staff_session(&auth, now);
        win3_cashier_permission(&db, false);
        win3_authorize("close_held_correction", &db, &auth, now).unwrap_err();
        insert_active_shift(&db, "win3-test-till", "cashier");
        win3_authorize("refund", &db, &auth, now).unwrap_err();
        win3_authorize("set_aside_checkout", &db, &auth, now).unwrap_err();

        for operation in WIN3_OPERATIONS {
            win3_write_audit(operation, &db, &auth, now);
            let conn = db.conn.lock().unwrap();
            let payload: String = conn
                .query_row(
                    "SELECT payload_json FROM recovery_action_log
                     WHERE action_id = 'manager_approval'
                     ORDER BY rowid DESC LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let payload: Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(
                payload["approvedBy"],
                "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"
            );
            assert_eq!(payload["operation"], operation);
            let reason = if operation == "close_held_correction" {
                "no_eligible_shift"
            } else {
                "approver_required"
            };
            assert_eq!(payload["reasonCode"], reason);
            assert!(payload.as_object().unwrap().keys().all(|key| matches!(
                key.as_str(),
                "approval"
                    | "scope"
                    | "via"
                    | "approvedBy"
                    | "sessionStaffId"
                    | "approvedAt"
                    | "operation"
                    | "reasonCode"
            )));
        }
    }

    /// The renderer sends back only the operation with the approver's PIN; the
    /// reason comes from this till's own refusal (orchestrator, 9.3 seam).
    #[test]
    #[serial_test::serial]
    fn win3_confirming_the_prompt_records_the_tills_reason_not_the_renderers() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = win3_till();
        let auth = AuthState::new();
        let now = Utc::now();
        win3_staff_session(&auth, now);
        seed_approval_staff(&db, &["pos.refunds.process"]);
        let latest_approval = || -> Value {
            let conn = db.conn.lock().unwrap();
            let payload: String = conn
                .query_row(
                    "SELECT payload_json FROM recovery_action_log
                     WHERE action_id = 'manager_approval'
                     ORDER BY rowid DESC LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            serde_json::from_str(&payload).unwrap()
        };
        let confirm = |operation: &str| {
            confirm_privileged_action_at(
                Some(serde_json::json!({
                    "pin": "9876",
                    "scope": "cash_drawer_control",
                    "approval": "void_payments",
                    "operation": operation,
                })),
                &db,
                &auth,
                now,
            )
            .unwrap();
        };

        // Nobody is on shift: the held close asks for an approver's own PIN.
        let error = win3_authorize("close_held_correction", &db, &auth, now).unwrap_err();
        assert_eq!(error["reasonCode"], "no_eligible_shift");
        confirm("close_held_correction");
        let payload = latest_approval();
        assert_eq!(payload["approvedBy"], "approver-1");
        assert_eq!(payload["operation"], "close_held_correction");
        assert_eq!(payload["reasonCode"], "no_eligible_shift");
        assert!(payload.get("reason").is_none());
        // The single-use approval lets the held close through once.
        assert_eq!(
            win3_authorize("close_held_correction", &db, &auth, now)
                .unwrap()
                .via,
            "manager_pin"
        );

        // An operation this till never asked about gets no reason from the
        // renderer: the row keeps the legacy wording.
        confirm("refund");
        let payload = latest_approval();
        assert_eq!(payload["approvedBy"], "approver-1");
        assert!(payload.get("operation").is_none());
        assert!(payload.get("reasonCode").is_none());
        assert_eq!(
            payload["reason"],
            "a staff member approved with their own PIN"
        );
    }

    pub(super) fn test_db_state() -> db::DbState {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        db::run_migrations_for_test(&conn);
        db::DbState {
            conn: Mutex::new(conn),
            db_path: PathBuf::from(":memory:"),
        }
    }

    #[test]
    fn till_screen_pin_upload_is_atomic_and_preserves_a_later_reset() {
        let db = test_db_state();
        let old = "2026-12-26T10:00:00.000001Z";
        let new = "2026-12-26T10:00:00.000002Z";
        {
            let conn = db.conn.lock().unwrap();
            for (key, value) in [
                ("organization_id", "org"),
                ("branch_id", "branch"),
                ("terminal_id", "till"),
                ("pin_reset_required", "true"),
                ("pin_reset_requested_at", old),
            ] {
                db::set_setting(&conn, "terminal", key, value).unwrap();
            }
            conn.execute_batch(
                "CREATE TRIGGER fail_marker BEFORE INSERT ON local_settings
                WHEN NEW.setting_key='pin_upload_pending' BEGIN SELECT RAISE(ABORT,'busy'); END;",
            )
            .unwrap();
        }
        let save = || setup_pin(Some(serde_json::json!({"adminPin":"123456"})), &db);
        assert!(save().is_err());
        {
            let conn = db.conn.lock().unwrap();
            assert!(db::get_setting(&conn, "staff", "admin_pin_hash").is_none());
            conn.execute_batch("DROP TRIGGER fail_marker").unwrap();
        }
        for legacy in [false, true] {
            save().unwrap();
            let conn = db.conn.lock().unwrap();
            let (terminal, body) = pending_pin(&conn).unwrap();
            assert_eq!(terminal, "till");
            assert_eq!(body["handled_pin_reset_requested_at"], old);
            assert!(bcrypt::verify("123456", body["admin_pin_hash"].as_str().unwrap()).unwrap());
            let reply = if legacy {
                db::set_setting(&conn, "terminal", "pin_reset_required", "true").unwrap();
                db::set_setting(&conn, "terminal", "pin_reset_requested_at", new).unwrap();
                serde_json::json!({})
            } else {
                serde_json::json!({"pin_reset_required":true, "pin_reset_requested_at":new})
            };
            finish_pin_upload(&conn, &terminal, &body, &reply).unwrap();
            assert!(pending_pin(&conn).is_none());
            assert_eq!(
                db::get_setting(&conn, "terminal", "pin_reset_required").as_deref(),
                Some("true")
            );
            assert_eq!(
                db::get_setting(&conn, "terminal", "pin_reset_requested_at").as_deref(),
                Some(new)
            );
            db::set_setting(&conn, "terminal", "pin_reset_requested_at", old).unwrap();
        }
    }

    #[test]
    fn till_screen_staff_change_keeps_admin_reset_pending() {
        let db = test_db_state();
        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(&conn, "terminal", "pin_reset_required", "true").unwrap();
        }
        let result = setup_pin(Some(serde_json::json!({"staffPin":"123456"})), &db).unwrap();
        assert_eq!(result["resetCompleted"], false);
        let conn = db.conn.lock().unwrap();
        assert_eq!(
            db::get_setting(&conn, "terminal", "pin_reset_required").as_deref(),
            Some("true")
        );
        assert!(db::get_setting(&conn, "terminal", "pin_set_at").is_none());
    }

    #[test]
    fn till_screen_pin_setup_remembers_the_request_even_with_clock_skew() {
        let db = test_db_state();
        let requested = Utc::now() + chrono::Duration::minutes(2);
        {
            let conn = db.conn.lock().unwrap();
            db::set_setting(&conn, "terminal", "pin_reset_required", "true").unwrap();
            db::set_setting(
                &conn,
                "terminal",
                "pin_reset_requested_at",
                &requested.to_rfc3339(),
            )
            .unwrap();
        }
        let result = setup_pin(Some(serde_json::json!({"adminPin": "123456"})), &db).unwrap();
        assert_eq!(result["resetCompleted"], true);
        let conn = db.conn.lock().unwrap();
        let set_at = db::get_setting(&conn, "terminal", "pin_set_at").unwrap();
        assert!(chrono::DateTime::parse_from_rfc3339(&set_at).unwrap() < requested);
        assert_eq!(
            db::get_setting(&conn, "terminal", "pin_reset_handled_at"),
            Some(requested.to_rfc3339())
        );
        assert_eq!(
            db::get_setting(&conn, "terminal", "pin_reset_required").as_deref(),
            Some("false")
        );
    }

    fn lockout_attempts(db_state: &db::DbState) -> u32 {
        let conn = db_state.conn.lock().expect("db lock");
        db::get_setting(&conn, "staff", LOCKOUT_ATTEMPTS_KEY)
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0)
    }

    fn seed_approval_staff(db_state: &db::DbState, permissions: &[&str]) {
        {
            let conn = db_state.conn.lock().unwrap();
            db::set_setting(&conn, "terminal", "branch_id", "branch-1").unwrap();
        }
        set_staff_auth_cache(
            db_state,
            "branch-1",
            serde_json::json!([{
                "id": "approver-1", "is_active": true, "can_login_pos": true,
                "has_pin": true, "pin_hash": bcrypt::hash("9876", 4).unwrap(),
                "permissions": permissions
            }]),
        );
    }

    #[test]
    fn an_archived_group_directory_never_installs_its_pin_in_the_active_vault() {
        let database = crate::tests::harness::TestDb::open();
        let conn = database.state.conn.lock().unwrap();
        for (key, value) in [
            ("organization_id", "org"),
            ("branch_id", "store"),
            ("terminal_id", "till"),
            ("group_organization_id", "org"),
            ("group_branch_id", "store"),
            ("group_terminal_id", "till"),
            ("group_id", "active"),
            ("__ignore_keyring", "1"),
        ] {
            crate::db::set_setting(&conn, "terminal", key, value).unwrap();
        }
        let hash = bcrypt::hash("1234", 4).unwrap();
        let payload=serde_json::json!({"branch_id":"store","staff":[{"id":"archived-person","pinHash":hash,"hasPin":true,"isActive":true,"canLoginPos":true}]}).to_string();
        let redacted = adopt_legacy_pin_hashes(
            &conn,
            "shared_v2:[\"org\",\"archived\",\"till\"]:branch_store",
            payload,
        );
        assert!(!redacted.contains(&hash));
        assert!(staff_pin_vault::hash_for(
            &crate::group_scope::SharedScope::read(&conn).key(),
            "archived-person"
        )
        .is_none());
    }

    #[test]
    fn staff_store_assignments_are_explicit_and_legacy_directory_still_works() {
        for (branches, allowed) in [
            (serde_json::json!(["store", "other"]), true),
            (serde_json::json!(["other"]), false),
            (serde_json::json!([]), false),
            (serde_json::json!("malformed"), false),
        ] {
            let entry =
                parse_staff_auth_entry(&serde_json::json!({"id":"person","branch_ids":branches}))
                    .unwrap();
            assert_eq!(staff_assigned_to_branch(&entry, "store"), allowed);
        }
        let legacy = parse_staff_auth_entry(&serde_json::json!({"id":"person"})).unwrap();
        assert!(staff_assigned_to_branch(&legacy, "store"));
    }

    #[test]
    #[serial_test::serial]
    fn manager_pin_failures_never_lock_terminal_login() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        let auth = AuthState::new();
        set_pin_hash(&db_state, "admin_pin_hash", "123456");
        seed_approval_staff(&db_state, &["pos.refunds.process"]);
        for _ in 0..5 {
            let _ = verify_manager_pin_with_lockout(
                "123456",
                MoneyApproval::VoidPayments,
                &db_state,
                &auth,
            );
        }
        assert_eq!(
            lockout_attempts(&db_state),
            0,
            "approval failures never count as login failures"
        );
        assert!(
            login(
                Some(serde_json::json!("123456")),
                &db_state,
                &AuthState::new()
            )
            .is_ok(),
            "a restart must not turn approval failures into a login lockout"
        );
    }

    #[test]
    #[serial_test::serial]
    fn no_approver_counts_no_failure() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        let auth = AuthState::new();
        seed_approval_staff(&db_state, &["pos.orders.cancel"]);
        let error = confirm_manager_approval_at(
            "123456",
            MoneyApproval::VoidPayments,
            None,
            None,
            &db_state,
            &auth,
            Utc::now(),
        )
        .unwrap_err();
        assert_eq!(error.code, "NO_APPROVER_IN_STORE");
        assert_eq!(
            serde_json::to_value(error).unwrap()["permission"],
            "pos.refunds.process"
        );
        assert_eq!(lockout_attempts(&db_state), 0);
        let conn = db_state.conn.lock().unwrap();
        assert!(db::get_setting(&conn, "staff", "approval_lockout_attempts").is_none());
    }

    #[test]
    #[serial_test::serial]
    fn a_missing_staff_directory_is_not_nobody() {
        // No directory synced yet: the PIN pad stays offered and the PIN asks
        // for a staff sync, never "nobody in this store", counting nothing.
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        let auth = AuthState::new();
        {
            let conn = db_state.conn.lock().unwrap();
            db::set_setting(&conn, "terminal", "branch_id", "branch-1").unwrap();
        }
        let branch = resolve_current_branch_id(&db_state).unwrap();
        {
            let conn = db_state.conn.lock().unwrap();
            assert!(!manager_approval_known_unavailable(
                &conn,
                &branch,
                MoneyApproval::VoidPayments
            ));
            assert!(!manager_approval_available(
                &conn,
                &branch,
                MoneyApproval::VoidPayments
            ));
        }
        let error = confirm_manager_approval_at(
            "123456",
            MoneyApproval::VoidPayments,
            None,
            None,
            &db_state,
            &auth,
            Utc::now(),
        )
        .unwrap_err();
        assert_ne!(error.code, "NO_APPROVER_IN_STORE");
        assert!(serde_json::to_string(&error)
            .unwrap()
            .contains("Staff data unavailable offline"));
        assert_eq!(lockout_attempts(&db_state), 0);
        let conn = db_state.conn.lock().unwrap();
        assert!(db::get_setting(&conn, "staff", "approval_lockout_attempts").is_none());
        // A known directory without a holder is "nobody".
        drop(conn);
        seed_approval_staff(&db_state, &["pos.orders.cancel"]);
        let conn = db_state.conn.lock().unwrap();
        assert!(manager_approval_known_unavailable(
            &conn,
            &branch,
            MoneyApproval::VoidPayments
        ));
    }

    #[test]
    #[serial_test::serial]
    fn approvals_pause_after_five_and_recover_after_five_minutes() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        let auth = AuthState::new();
        seed_approval_staff(&db_state, &["pos.refunds.process"]);
        for _ in 0..4 {
            assert_eq!(
                verify_manager_pin_with_lockout(
                    "000000",
                    MoneyApproval::VoidPayments,
                    &db_state,
                    &auth
                )
                .unwrap(),
                None
            );
        }
        let error = verify_manager_pin_with_lockout(
            "000000",
            MoneyApproval::VoidPayments,
            &db_state,
            &auth,
        )
        .unwrap_err();
        assert_eq!(error.code, "APPROVALS_PAUSED");
        assert_eq!(error.minutes, Some(5));
        assert_eq!(error.permission, Some("pos.refunds.process"));
        let restarted = AuthState::new();
        assert_eq!(
            verify_manager_pin_with_lockout(
                "9876",
                MoneyApproval::VoidPayments,
                &db_state,
                &restarted
            )
            .unwrap_err()
            .code,
            "APPROVALS_PAUSED"
        );
        let entry = {
            let conn = db_state.conn.lock().unwrap();
            let entry = load_approval_lockout_from_db(&conn);
            assert_eq!(entry.attempts, 5, "blocked attempts do not count");
            entry
        };
        assert_eq!(
            approval_pause_minutes(
                &entry,
                entry.last_attempt + Duration::minutes(5) - Duration::milliseconds(1)
            ),
            Some(1)
        );
        assert_eq!(
            approval_pause_minutes(&entry, entry.last_attempt + Duration::minutes(5)),
            None
        );
        {
            let conn = db_state.conn.lock().unwrap();
            db::set_setting(
                &conn,
                "staff",
                APPROVAL_LOCKOUT_LAST_ATTEMPT_KEY,
                &(Utc::now() - Duration::minutes(5)).to_rfc3339(),
            )
            .unwrap();
        }
        assert_eq!(
            verify_manager_pin_with_lockout(
                "000000",
                MoneyApproval::VoidPayments,
                &db_state,
                &restarted
            )
            .unwrap(),
            None
        );
        assert_eq!(
            load_approval_lockout_from_db(&db_state.conn.lock().unwrap()).attempts,
            1,
            "a completed pause gives five fresh attempts"
        );
        assert_eq!(
            verify_manager_pin_with_lockout(
                "9876",
                MoneyApproval::VoidPayments,
                &db_state,
                &restarted
            )
            .unwrap()
            .as_deref(),
            Some("approver-1")
        );
    }

    #[test]
    #[serial_test::serial]
    fn successful_approvals_and_logins_reset_only_their_own_counters() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        let auth = AuthState::new();
        set_pin_hash(&db_state, "admin_pin_hash", "123456");
        seed_approval_staff(&db_state, &["pos.refunds.process"]);
        assert!(login(Some(serde_json::json!("000000")), &db_state, &auth).is_err());
        verify_manager_pin_with_lockout("000000", MoneyApproval::VoidPayments, &db_state, &auth)
            .unwrap();
        verify_manager_pin_with_lockout("9876", MoneyApproval::VoidPayments, &db_state, &auth)
            .unwrap();
        assert_eq!(
            lockout_attempts(&db_state),
            1,
            "approval must not reset login failures"
        );
        assert_eq!(
            load_approval_lockout_from_db(&db_state.conn.lock().unwrap()).attempts,
            0
        );
        verify_manager_pin_with_lockout("000000", MoneyApproval::VoidPayments, &db_state, &auth)
            .unwrap();
        login(Some(serde_json::json!("123456")), &db_state, &auth).unwrap();
        assert_eq!(lockout_attempts(&db_state), 0);
        assert_eq!(
            load_approval_lockout_from_db(&db_state.conn.lock().unwrap()).attempts,
            1,
            "login must not reset approval failures"
        );
    }

    #[test]
    fn login_lockout_has_machine_code_and_remaining_minutes() {
        let db_state = test_db_state();
        let auth = AuthState::new();
        set_pin_hash(&db_state, "admin_pin_hash", "123456");
        for _ in 0..5 {
            assert!(login(Some(serde_json::json!("000000")), &db_state, &auth).is_err());
        }
        let raw = login(
            Some(serde_json::json!("123456")),
            &db_state,
            &AuthState::new(),
        )
        .unwrap_err();
        let error: Value =
            serde_json::from_str(&raw).expect("structured JSON in the existing String ABI");
        assert_eq!(error["code"], "AUTH_LOCKED_OUT");
        assert_eq!(error["minutes"], 15);
        assert!(error["reason"]
            .as_str()
            .unwrap()
            .contains("Too many failed attempts"));
    }

    #[test]
    #[serial_test::serial]
    fn approval_availability_uses_the_branch_directory_and_eligible_staff_only() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        seed_approval_staff(&db_state, &["pos.orders.cancel"]);
        let request = |approval| {
            manager_approval_availability(
                Some(serde_json::json!({"approval": approval})),
                &db_state,
            )
            .unwrap()
        };
        assert_eq!(
            request("void_orders"),
            serde_json::json!({"available":true, "permission":"pos.orders.cancel"})
        );
        assert_eq!(
            request("void_payments"),
            serde_json::json!({"available":false, "permission":"pos.refunds.process"})
        );
        for (active, can_login, has_pin) in [
            (false, true, true),
            (true, false, true),
            (true, true, false),
        ] {
            set_staff_auth_cache(
                &db_state,
                "branch-1",
                serde_json::json!([{
                    "id":"approver-1", "is_active":active, "can_login_pos":can_login, "has_pin":has_pin,
                    "permissions":["pos.refunds.process"]
                }]),
            );
            assert_eq!(request("void_payments")["available"], false);
            let error = verify_manager_pin_with_lockout(
                "9876",
                MoneyApproval::VoidPayments,
                &db_state,
                &AuthState::new(),
            )
            .unwrap_err();
            assert_eq!(error.code, "NO_APPROVER_IN_STORE");
        }
        assert_eq!(lockout_attempts(&db_state), 0);
        assert_eq!(
            load_approval_lockout_from_db(&db_state.conn.lock().unwrap()).attempts,
            0
        );
    }

    fn set_pin_hash(db_state: &db::DbState, key: &str, pin: &str) {
        let conn = db_state.conn.lock().expect("db lock");
        let hash = bcrypt::hash(pin, 4).expect("hash test pin");
        db::set_setting(&conn, "staff", key, &hash).expect("store pin hash");
    }

    fn set_staff_auth_cache(
        db_state: &db::DbState,
        branch_id: &str,
        staff_entries: serde_json::Value,
    ) {
        let conn = db_state.conn.lock().expect("db lock");
        let payload = serde_json::json!({
            "version": 1,
            "branch_id": branch_id,
            "synced_at": Utc::now().to_rfc3339(),
            "staff": staff_entries,
        });
        db::set_setting(
            &conn,
            STAFF_AUTH_CACHE_CATEGORY,
            &staff_auth_cache_key(branch_id),
            &payload.to_string(),
        )
        .expect("store staff auth cache");
    }

    fn set_terminal_id(db_state: &db::DbState, terminal_id: &str) {
        let conn = db_state.conn.lock().expect("db lock");
        db::set_setting(&conn, "terminal", "terminal_id", terminal_id).expect("store terminal id");
        // The shift fixtures belong to branch-1: only this branch's shifts count.
        if db::get_setting(&conn, "terminal", "branch_id").is_none() {
            db::set_setting(&conn, "terminal", "branch_id", "branch-1").expect("store branch id");
        }
        // Also seed the OS keyring so `resolve_current_terminal_id` (which is
        // keyring-first in production) returns the expected value. Tests that
        // call this helper must be `#[serial_test::serial]` because the
        // keyring is a process-global resource.
        storage::seed_terminal_credential_for_test("terminal_id", terminal_id)
            .expect("seed strict terminal identity");
    }

    pub(crate) fn insert_active_shift(db_state: &db::DbState, terminal_id: &str, role_type: &str) {
        let now = Utc::now().to_rfc3339();
        let conn = db_state.conn.lock().expect("db lock");
        conn.execute(
            "INSERT INTO staff_shifts (
                id, staff_id, staff_name, branch_id, terminal_id, role_type,
                check_in_time, status, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'active', ?7, ?7)",
            rusqlite::params![
                format!("shift-{role_type}"),
                format!("staff-{role_type}"),
                format!("{role_type} staff"),
                "branch-1",
                terminal_id,
                role_type,
                now,
            ],
        )
        .expect("insert active shift");
    }

    /// An active shift on this till as its local settings name it: the
    /// fixture's own branch, not the `branch-1` default above.
    pub(crate) fn insert_active_shift_on_till(
        db_state: &db::DbState,
        terminal_id: &str,
        role_type: &str,
    ) {
        let branch_id = {
            let conn = db_state.conn.lock().expect("db lock");
            db::get_setting(&conn, "terminal", "branch_id").expect("fixture branch id")
        };
        insert_active_shift(db_state, terminal_id, role_type);
        db_state
            .conn
            .lock()
            .expect("db lock")
            .execute(
                "UPDATE staff_shifts SET branch_id = ?1 WHERE id = ?2",
                rusqlite::params![branch_id, format!("shift-{role_type}")],
            )
            .expect("move the shift to the till's branch");
    }

    fn current_session_id(auth: &AuthState) -> String {
        auth.current_session_id
            .lock()
            .expect("session lock")
            .clone()
            .expect("current session id")
    }

    pub(crate) fn login_as_admin(db_state: &db::DbState, auth: &AuthState) {
        set_pin_hash(db_state, "admin_pin_hash", "1234");
        login(Some(serde_json::json!({ "pin": "1234" })), db_state, auth).expect("admin login");
    }

    pub(crate) fn login_as_staff(db_state: &db::DbState, auth: &AuthState) {
        set_pin_hash(db_state, "staff_pin_hash", "4321");
        login(Some(serde_json::json!({ "pin": "4321" })), db_state, auth).expect("staff login");
    }

    pub(crate) fn grant_cash_drawer_for_test(auth: &AuthState) {
        record_privileged_grant_at(
            auth,
            &current_session_id(auth),
            PrivilegedActionScope::CashDrawerControl,
            Utc::now(),
        )
        .unwrap();
    }

    pub(crate) fn clear_grants_for_test(auth: &AuthState) {
        clear_privileged_grants_for_session(auth, &current_session_id(auth));
    }

    #[test]
    fn lockout_persists_across_auth_state_restart() {
        let db_state = test_db_state();
        let auth_before_restart = AuthState::new();

        for _ in 0..MAX_FAILED_ATTEMPTS {
            let err = login(
                Some(serde_json::json!({ "pin": "9999" })),
                &db_state,
                &auth_before_restart,
            )
            .expect_err("invalid login should fail");
            assert_eq!(err, "Invalid PIN");
        }

        assert_eq!(lockout_attempts(&db_state), MAX_FAILED_ATTEMPTS);

        let auth_after_restart = AuthState::new();
        let err = login(
            Some(serde_json::json!({ "pin": "9999" })),
            &db_state,
            &auth_after_restart,
        )
        .expect_err("lockout should remain active after restart");

        assert!(
            err.contains("Too many failed attempts"),
            "unexpected lockout error message: {err}"
        );
        assert_eq!(
            lockout_attempts(&db_state),
            MAX_FAILED_ATTEMPTS,
            "blocked attempt should not increment counter while lockout is active"
        );
    }

    #[test]
    fn successful_login_resets_persisted_lockout_after_restart() {
        let db_state = test_db_state();
        {
            let conn = db_state.conn.lock().expect("db lock");
            let admin_hash = bcrypt::hash("1234", 4).expect("hash test pin");
            db::set_setting(&conn, "staff", "admin_pin_hash", &admin_hash)
                .expect("store admin hash");
        }

        let auth_before_restart = AuthState::new();
        for _ in 0..2 {
            let err = login(
                Some(serde_json::json!({ "pin": "9999" })),
                &db_state,
                &auth_before_restart,
            )
            .expect_err("invalid login should fail");
            assert_eq!(err, "Invalid PIN");
        }
        assert_eq!(lockout_attempts(&db_state), 2);

        let auth_after_restart = AuthState::new();
        let result = login(
            Some(serde_json::json!({ "pin": "1234" })),
            &db_state,
            &auth_after_restart,
        )
        .expect("valid login should succeed");
        assert_eq!(result.get("success").and_then(Value::as_bool), Some(true));
        assert_eq!(
            lockout_attempts(&db_state),
            0,
            "successful login should persist reset lockout counter"
        );

        let auth_after_second_restart = AuthState::new();
        let err = login(
            Some(serde_json::json!({ "pin": "9999" })),
            &db_state,
            &auth_after_second_restart,
        )
        .expect_err("invalid login should fail after reset");
        assert_eq!(err, "Invalid PIN");
        assert_eq!(lockout_attempts(&db_state), 1);
    }

    // --- Staff check-in: the server first, this till only without it -------
    //
    // Founder decision 13/10/2026 (desktop parity with Android PR #356): the
    // server decides whenever it answers; the till checks the PIN against the
    // hash it holds in the OS credential store only on a transport failure,
    // with a five-wrong-PINs lockout, for every role (founder, 15/10/2026).

    fn staff_entry(id: &str, pin: &str, roles: &[&str]) -> Value {
        serde_json::json!({
            "id": id,
            "canLoginPos": true,
            "isActive": true,
            "hasPin": true,
            "pinHash": bcrypt::hash(pin, 4).expect("hash test pin"),
            "roles": roles.iter().map(|name| serde_json::json!({ "name": name })).collect::<Vec<_>>(),
        })
    }

    fn insert_staff_shift(
        db_state: &db::DbState,
        staff_id: &str,
        name: &str,
        terminal_id: &str,
        role_type: &str,
        minutes_ago: i64,
    ) {
        let at = (Utc::now() - chrono::Duration::minutes(minutes_ago)).to_rfc3339();
        db_state.conn.lock().expect("db lock").execute(
            "INSERT INTO staff_shifts (id, staff_id, staff_name, branch_id, terminal_id, role_type, check_in_time, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'branch-1', ?4, ?5, ?6, 'active', ?6, ?6)",
            rusqlite::params![format!("shift-{staff_id}"), staff_id, name, terminal_id, role_type, at],
        ).expect("insert staff shift");
    }

    fn assert_support_actor(marked: bool, checked_in: bool) {
        use crate::hosted_staff_sessions::{check_in_reply, record_check_in, SUPPORT_CONNECT};
        let _keys = crate::tests::fake_keyring::install_empty();
        let db = test_db_state();
        let staff = "44444444-4444-4444-8444-444444444444";
        let session = "55555555-5555-4555-8555-555555555555";
        let now = Utc::now();
        let hosted = check_in_reply(
            staff,
            session,
            "terminal-1",
            "Cashier",
            &[SUPPORT_CONNECT],
            now + Duration::hours(1),
        );
        insert_staff_shift(&db, staff, "Maria", "terminal-1", "cashier", 5);
        if marked {
            db.conn
                .lock()
                .unwrap()
                .execute(
                    "UPDATE staff_shifts SET notes=?1 WHERE staff_id=?2",
                    rusqlite::params![crate::shifts::SUPPORT_OPENING_NOTE, staff],
                )
                .unwrap();
        }
        record_check_in(
            &hosted,
            staff,
            if checked_in {
                now
            } else {
                now - Duration::minutes(30)
            },
        );
        let roster =
            crate::support::session::actors_on_shift(&db.conn.lock().unwrap(), "terminal-1", now)
                .unwrap();
        if marked && !checked_in {
            assert_eq!(roster.actor(None).unwrap_err(), "SUPPORT_SIGN_IN_AGAIN");
        } else {
            assert_eq!(roster.actor(None).unwrap().staff_id, staff);
        }
    }

    #[test]
    fn support_opened_shift_cannot_reuse_a_previous_support_actor_session() {
        assert_support_actor(true, false);
    }

    #[test]
    fn support_actor_accepts_the_marked_staff_members_new_hosted_check_in() {
        assert_support_actor(true, true);
    }

    #[test]
    fn support_actor_keeps_the_unmarked_staff_members_existing_hosted_check_in() {
        assert_support_actor(false, false);
    }

    /// 1.4.142: the till's own login is the PIN pseudo user, so support refused on
    /// every desktop till. Support now acts for the checked-in staff member with
    /// the hosted session of their own server check-in (1.4.143).
    #[tokio::test]
    async fn support_acts_for_the_checked_in_staff_never_the_pin_login() {
        use crate::hosted_staff_sessions::{check_in_reply, SUPPORT_CONNECT};
        use crate::support::session::actors_on_shift;
        let _keys = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        let auth = AuthState::new();
        login_as_admin(&db_state, &auth);
        // A production login names nobody: this is what support had to work with.
        assert_eq!(get_session_json(&auth, &db_state)["staffId"], "admin-user");
        assert!(get_session_json(&auth, &db_state)["databaseStaffId"].is_null());
        let roster =
            || actors_on_shift(&db_state.conn.lock().unwrap(), "terminal-1", Utc::now()).unwrap();
        assert_eq!(roster().state, "staff_required");
        assert_eq!(roster().actor(None).unwrap_err(), "SUPPORT_STAFF_REQUIRED");

        let cashier = "44444444-4444-4444-8444-444444444444";
        let session = "55555555-5555-4555-8555-555555555555";
        insert_staff_shift(&db_state, cashier, "Μαρία", "terminal-1", "cashier", 30);
        // On shift, but without a server check-in this till kept: sign in again.
        assert_eq!(roster().actor(None).unwrap_err(), "SUPPORT_SIGN_IN_AGAIN");

        let reply = check_in_reply(
            cashier,
            session,
            "terminal-1",
            "Cashier",
            &[SUPPORT_CONNECT],
            Utc::now() + chrono::Duration::hours(8),
        );
        let answer = verify_staff_check_in_pin_with(
            check_in_request(cashier, "1111"),
            &db_state,
            |_| async move { Ok(reply) },
        )
        .await
        .expect("check-in answer");
        assert_eq!(answer["success"], true);
        assert!(
            !answer.to_string().contains(session),
            "the renderer never sees the hosted session"
        );
        let actor = roster().actor(None).expect("the checked-in cashier acts");
        assert_eq!(
            (
                actor.staff_id.as_str(),
                actor.name.as_str(),
                actor.base_role.as_str()
            ),
            (cashier, "Μαρία", "cashier")
        );
        assert_eq!(actor.base_roles, ["cashier"]);
        assert_eq!(
            actor.persisted(),
            serde_json::json!({"staffId": cashier, "sessionId": session})
        );
        assert_eq!(
            actor.staff(),
            serde_json::json!({"databaseStaffId": cashier})
        );

        // A session for another till, or without the support permission, never acts.
        let waiter = "66666666-6666-4666-8666-666666666666";
        insert_staff_shift(&db_state, waiter, "Νίκος", "terminal-1", "server", 5);
        let reply = check_in_reply(
            waiter,
            "77777777-7777-4777-8777-777777777777",
            "terminal-1",
            "waiter",
            &["pos.orders.create"],
            Utc::now() + chrono::Duration::hours(8),
        );
        verify_staff_check_in_pin_with(
            check_in_request(waiter, "2222"),
            &db_state,
            |_| async move { Ok(reply) },
        )
        .await
        .unwrap();
        assert_eq!(roster().actors.len(), 1);

        // Two eligible people on shift: the till asks who, newest check-in first.
        let manager = "88888888-8888-4888-8888-888888888888";
        insert_staff_shift(&db_state, manager, "Ελένη", "terminal-1", "manager", 1);
        let reply = check_in_reply(
            manager,
            "99999999-9999-4999-8999-999999999999",
            "terminal-1",
            "manager",
            &[SUPPORT_CONNECT],
            Utc::now() + chrono::Duration::hours(8),
        );
        verify_staff_check_in_pin_with(
            check_in_request(manager, "3333"),
            &db_state,
            |_| async move { Ok(reply) },
        )
        .await
        .unwrap();
        let both = roster();
        assert_eq!(
            both.actors
                .iter()
                .map(|actor| actor.name.as_str())
                .collect::<Vec<_>>(),
            ["Ελένη", "Μαρία"]
        );
        assert_eq!(
            both.actor(None).unwrap_err(),
            "SUPPORT_STAFF_CHOICE_REQUIRED"
        );
        assert_eq!(roster().actor(Some(cashier)).unwrap().staff_id, cashier);
        assert_eq!(
            roster().actor(Some(waiter)).unwrap_err(),
            "SUPPORT_STAFF_REQUIRED"
        );
        assert_eq!(
            roster().actor(Some("admin-user")).unwrap_err(),
            "SUPPORT_STAFF_REQUIRED"
        );

        // Check-out and the till's logout forget the hosted sessions.
        crate::hosted_staff_sessions::forget(manager);
        assert_eq!(roster().actor(None).unwrap().staff_id, cashier);
        crate::hosted_staff_sessions::forget_on_shift(&db_state.conn.lock().unwrap());
        assert_eq!(roster().actor(None).unwrap_err(), "SUPPORT_SIGN_IN_AGAIN");
    }

    /// Codex review of #411: someone on shift whose hosted session expired (or
    /// was forgotten at the till's logout) had no way back short of closing
    /// their shift. They renew it with their PIN: the server check-in alone,
    /// with no shift, checkout or sale involved.
    #[tokio::test]
    async fn support_renews_a_session_for_someone_still_on_shift() {
        use crate::hosted_staff_sessions::{check_in_reply, SUPPORT_CONNECT};
        use crate::support::guards::Scope;
        use crate::support::session::{
            actors_on_shift, renew_outcome, renewal_branch, RenewableStaff,
        };
        let _keys = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        let roster =
            || actors_on_shift(&db_state.conn.lock().unwrap(), "terminal-1", Utc::now()).unwrap();
        let scope = || Scope {
            organization_id: "org-1".into(),
            branch_id: "branch-1".into(),
            terminal_id: "terminal-1".into(),
        };
        let cashier = "44444444-4444-4444-8444-444444444444";
        let waiter = "66666666-6666-4666-8666-666666666666";
        let elsewhere = "77777777-7777-4777-8777-777777777777";
        let session = "55555555-5555-4555-8555-555555555555";
        let later = Utc::now() + chrono::Duration::hours(8);
        insert_staff_shift(&db_state, cashier, "Μαρία", "terminal-1", "cashier", 30);
        insert_staff_shift(&db_state, waiter, "Νίκος", "terminal-1", "server", 20);
        insert_staff_shift(&db_state, elsewhere, "Ελένη", "terminal-1", "cashier", 10);
        // The waiter has a current session without the permission: renewing
        // it would change nothing. Ελένη's session belongs to another till.
        crate::hosted_staff_sessions::record_check_in(
            &check_in_reply(waiter, session, "terminal-1", "waiter", &[], later),
            waiter,
            Utc::now(),
        );
        crate::hosted_staff_sessions::record_check_in(
            &check_in_reply(
                elsewhere,
                session,
                "terminal-2",
                "cashier",
                &[SUPPORT_CONNECT],
                later,
            ),
            elsewhere,
            Utc::now(),
        );
        let before = roster();
        assert_eq!(before.state, "sign_in_again");
        assert_eq!(
            before.renewable,
            [
                RenewableStaff {
                    staff_id: elsewhere.into(),
                    name: "Ελένη".into()
                },
                RenewableStaff {
                    staff_id: cashier.into(),
                    name: "Μαρία".into()
                },
            ]
        );
        assert_eq!(
            renewal_branch(&before, scope(), cashier).unwrap(),
            "branch-1"
        );
        for refused in [waiter, "admin-user", "88888888-8888-4888-8888-888888888888"] {
            assert_eq!(
                renewal_branch(&before, scope(), refused).unwrap_err(),
                "SUPPORT_STAFF_REQUIRED"
            );
        }

        // The renewal is the server check-in: it records the new session.
        let reply = check_in_reply(
            cashier,
            session,
            "terminal-1",
            "Cashier",
            &[SUPPORT_CONNECT],
            later,
        );
        let answer = verify_staff_check_in_pin_with(
            check_in_request(cashier, "1111"),
            &db_state,
            |_| async move { Ok(reply) },
        )
        .await
        .expect("check-in answer");
        assert_eq!(
            renew_outcome(&answer),
            serde_json::json!({"outcome": "renewed"})
        );
        assert!(!renew_outcome(&answer).to_string().contains(session));
        let after = roster();
        assert_eq!(after.state, "ready");
        assert_eq!(after.actor(None).unwrap().staff_id, cashier);
        assert_eq!(
            roster().renewable,
            [RenewableStaff {
                staff_id: elsewhere.into(),
                name: "Ελένη".into()
            }]
        );
        let open: i64 = db_state
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM staff_shifts WHERE status = 'active'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(open, 3, "no shift was opened or closed");

        for (answer, outcome) in [
            (
                serde_json::json!({"success": true, "source": "offline"}),
                "offline",
            ),
            (
                serde_json::json!({"success": false, "reasonCode": "check_in_unavailable"}),
                "offline",
            ),
            (
                serde_json::json!({"success": false, "reasonCode": "server_refused", "source": "server"}),
                "refused",
            ),
            (
                serde_json::json!({"success": false, "reasonCode": "invalid_pin", "source": "offline"}),
                "refused",
            ),
        ] {
            assert_eq!(
                renew_outcome(&answer),
                serde_json::json!({"outcome": outcome})
            );
        }
    }

    fn check_in_request(staff_id: &str, pin: &str) -> Option<Value> {
        Some(serde_json::json!({ "staffId": staff_id, "branchId": "branch-1", "pin": pin }))
    }

    fn no_answer() -> api::AdminFetchError {
        api::AdminFetchError::transport("Cannot reach admin dashboard at https://admin.test")
    }

    fn reason(result: &Value) -> (&str, &str) {
        (
            result
                .get("reasonCode")
                .and_then(Value::as_str)
                .unwrap_or(""),
            result.get("source").and_then(Value::as_str).unwrap_or(""),
        )
    }

    fn raw_directory_row(db_state: &db::DbState, branch_id: &str) -> String {
        let conn = db_state.conn.lock().expect("db lock");
        db::get_setting(
            &conn,
            STAFF_AUTH_CACHE_CATEGORY,
            &staff_auth_cache_key(branch_id),
        )
        .expect("directory row")
    }

    #[tokio::test]
    async fn check_in_asks_the_server_first_and_its_refusal_stands() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        // The till holds this person's right PIN: the server's answer still stands.
        set_staff_auth_cache(
            &db_state,
            "branch-1",
            serde_json::json!([staff_entry("staff-answer", "4321", &["cashier"])]),
        );
        let cases = [
            (401, r#"{"error":"Unauthorized"}"#, "server_refused"),
            (
                401,
                r#"{"code":"invalid_terminal_api_key","error":"Private server detail","details":{}}"#,
                "terminal_auth_invalid",
            ),
            (
                403,
                r#"{"code":"terminal_inactive"}"#,
                "terminal_auth_invalid",
            ),
            (
                401,
                r#"{"success":false,"error":"Invalid PIN"}"#,
                "invalid_pin",
            ),
            (
                403,
                r#"{"success":false,"error":"Staff member cannot log in to POS"}"#,
                "pos_login_disabled",
            ),
            (
                403,
                r#"{"success":false,"error":"POS PIN is not set for this staff member"}"#,
                "pin_not_configured",
            ),
            (
                403,
                r#"{"success":false,"error":"Staff member is not assigned to this branch"}"#,
                "server_refused",
            ),
            (
                404,
                r#"{"success":false,"error":"Staff member not found"}"#,
                "staff_not_found",
            ),
            (
                409,
                r#"{"success":false,"error":"No active cashier shift on the main terminal.","code":"NO_ACTIVE_BRANCH_CASHIER"}"#,
                "server_refused",
            ),
            (
                423,
                r#"{"success":false,"error":"Staff PIN is temporarily locked"}"#,
                "pin_locked",
            ),
            (
                429,
                r#"{"success":false,"error":"Too many requests"}"#,
                "rate_limited",
            ),
            (
                500,
                r#"{"success":false,"error":"PIN verification failed"}"#,
                "server_refused",
            ),
        ];
        for (status, body, code) in cases {
            let mut sent = None;
            let result = verify_staff_check_in_pin_with(
                check_in_request("staff-answer", "4321"),
                &db_state,
                |request| {
                    sent = Some(request);
                    async move {
                        Err(api::AdminFetchError::from_http_response_for_test(
                            status, body,
                        ))
                    }
                },
            )
            .await
            .expect("structured answer");
            assert_eq!(result["success"], false, "{status}: {result}");
            assert_eq!(reason(&result), (code, "server"), "{status}: {result}");
            assert_eq!(
                sent,
                Some(
                    serde_json::json!({ "staffId": "staff-answer", "pin": "4321", "sessionHours": 8 })
                )
            );
            assert_eq!(
                offline_check_in::admission_for("staff-answer", Utc::now()),
                offline_check_in::CheckInAdmission::Ordinary,
                "a refusal never admits an offline opening"
            );
        }

        // Checked in elsewhere: the server's open shift names the terminal.
        let result = verify_staff_check_in_pin_with(
            check_in_request("staff-answer", "4321"),
            &db_state,
            |_| async {
                Err(api::AdminFetchError::from_http_response_for_test(
                    409,
                    r#"{"success":false,"error":"Staff member is already checked in on another terminal","currentShift":{"shiftId":"shift-9","terminalId":"terminal-9","terminalName":"Bar","role":"cashier","checkedInAt":"2026-10-14T07:00:00Z"}}"#,
                ))
            },
        )
        .await
        .unwrap();
        assert_eq!(reason(&result), ("staff_busy_elsewhere", "server"));
        assert_eq!(result["busyTerminalName"], "Bar");
        assert_eq!(result["busyShiftId"], "shift-9");
    }

    #[tokio::test]
    async fn the_server_accepting_the_pin_checks_in_without_the_till_check() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        // No directory at all on this till: the server decides.
        let db_state = test_db_state();
        offline_check_in::record_offline_check_in("staff-online", Utc::now());

        let result = verify_staff_check_in_pin_with(
            check_in_request("staff-online", "4321"),
            &db_state,
            |_| async {
                Ok(serde_json::json!({ "success": true, "session_id": "s-1", "staff_id": "staff-online" }))
            },
        )
        .await
        .unwrap();
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(result["source"], "server");
        assert!(result.get("offlineCheckIn").is_none());
        // A server check replaces an earlier offline one: an ordinary opening.
        assert_eq!(
            offline_check_in::admission_for("staff-online", Utc::now()),
            offline_check_in::CheckInAdmission::Ordinary
        );

        // A 2xx this till cannot read as the person's acceptance is a refusal.
        let result = verify_staff_check_in_pin_with(
            check_in_request("staff-online", "4321"),
            &db_state,
            |_| async { Ok(serde_json::json!({ "success": true, "staff_id": "someone-else" })) },
        )
        .await
        .unwrap();
        assert_eq!(reason(&result), ("server_refused", "server"));
    }

    #[tokio::test]
    async fn without_an_answer_the_till_checks_the_pin_and_admits_an_offline_opening() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        set_staff_auth_cache(
            &db_state,
            "branch-1",
            serde_json::json!([staff_entry("staff-no-answer", "4321", &["Cashier"])]),
        );
        let transport_failures = [
            no_answer(),
            api::AdminFetchError::from_http_response_for_test(502, "<html>Bad gateway</html>"),
            api::AdminFetchError::from_http_response_for_test(503, ""),
            api::AdminFetchError::from_http_response_for_test(504, "Gateway timeout"),
        ];
        for failure in transport_failures {
            let result = verify_staff_check_in_pin_with(
                check_in_request("staff-no-answer", "4321"),
                &db_state,
                |_| {
                    let failure = failure.clone();
                    async move { Err(failure) }
                },
            )
            .await
            .unwrap();
            assert_eq!(result["success"], true, "{failure}: {result}");
            assert_eq!(result["source"], "offline");
            assert_eq!(result["offlineCheckIn"], true);
        }
        assert_eq!(
            offline_check_in::admission_for("staff-no-answer", Utc::now()),
            offline_check_in::CheckInAdmission::Offline
        );
        offline_check_in::complete("staff-no-answer");
    }

    #[tokio::test]
    async fn five_wrong_pins_lock_that_persons_offline_check_in_for_fifteen_minutes() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        set_staff_auth_cache(
            &db_state,
            "branch-1",
            serde_json::json!([
                staff_entry("staff-locked", "4321", &["cashier"]),
                staff_entry("staff-other", "1111", &["manager"]),
            ]),
        );
        let offline_try = |staff: &'static str, pin: &'static str| {
            verify_staff_check_in_pin_with(check_in_request(staff, pin), &db_state, |_| async {
                Err(no_answer())
            })
        };

        for attempt in 1..staff_pin_vault::OFFLINE_PIN_MAX_FAILURES {
            let result = offline_try("staff-locked", "0000").await.unwrap();
            assert_eq!(
                reason(&result),
                ("invalid_pin", "offline"),
                "attempt {attempt}"
            );
            assert!(result.get("lockedUntil").is_none());
        }
        let fifth = offline_try("staff-locked", "0000").await.unwrap();
        assert_eq!(reason(&fifth), ("invalid_pin", "offline"));
        assert!(fifth["lockedUntil"].is_string());

        // The right PIN does not open the lock, and the lock is kept with the
        // hashes in the credential store (what a restart keeps), not in memory.
        let locked = offline_try("staff-locked", "4321").await.unwrap();
        assert_eq!(reason(&locked), ("offline_pin_locked", "offline"));
        let vault = staff_pin_vault::load().unwrap().expect("vault");
        assert!(vault.failures["staff-locked"].locked_until.is_some());

        // Only that person is locked, and only offline: the server decides online.
        let other = offline_try("staff-other", "1111").await.unwrap();
        assert_eq!(other["success"], true, "{other}");
        let online = verify_staff_check_in_pin_with(
            check_in_request("staff-locked", "4321"),
            &db_state,
            |_| async { Ok(serde_json::json!({ "success": true, "staff_id": "staff-locked" })) },
        )
        .await
        .unwrap();
        assert_eq!(online["success"], true);
        offline_check_in::complete("staff-other");
    }

    /// Founder, 15/10/2026: anyone whose PIN this till holds checks in
    /// offline, whatever their role. POS login switched off in admin still
    /// refuses.
    #[tokio::test]
    async fn every_role_checks_in_offline_with_a_pin_this_till_holds() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        let mut login_off = staff_entry("staff-login-off", "5555", &["cashier"]);
        login_off["canLoginPos"] = Value::Bool(false);
        set_staff_auth_cache(
            &db_state,
            "branch-1",
            serde_json::json!([
                staff_entry("staff-kitchen", "1111", &["kitchen", "server"]),
                staff_entry("staff-driver", "2222", &["driver"]),
                staff_entry("staff-manager", "3333", &["manager"]),
                login_off,
            ]),
        );
        let offline_try = |staff: &'static str, pin: &'static str| {
            verify_staff_check_in_pin_with(check_in_request(staff, pin), &db_state, |_| async {
                Err(no_answer())
            })
        };

        for (staff, pin) in [
            ("staff-kitchen", "1111"),
            ("staff-driver", "2222"),
            ("staff-manager", "3333"),
        ] {
            let result = offline_try(staff, pin).await.unwrap();
            assert_eq!(result["success"], true, "{staff}: {result}");
            assert_eq!(result["source"], "offline", "{staff}");
            assert_eq!(
                offline_check_in::admission_for(staff, Utc::now()),
                offline_check_in::CheckInAdmission::Offline,
                "{staff}"
            );
            offline_check_in::complete(staff);
        }

        let refused = offline_try("staff-login-off", "5555").await.unwrap();
        assert_eq!(reason(&refused), ("pos_login_disabled", "offline"));
        assert_eq!(
            offline_check_in::admission_for("staff-login-off", Utc::now()),
            offline_check_in::CheckInAdmission::Ordinary
        );
    }

    #[tokio::test]
    async fn a_waiter_phone_never_checks_staff_in_without_the_server() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        set_staff_auth_cache(
            &db_state,
            "branch-1",
            serde_json::json!([staff_entry("staff-waiter-phone", "4321", &["cashier"])]),
        );
        {
            let conn = db_state.conn.lock().unwrap();
            db::set_setting(&conn, "terminal", "terminal_type", "mobile_waiter").unwrap();
        }
        let result = verify_staff_check_in_pin_with(
            check_in_request("staff-waiter-phone", "4321"),
            &db_state,
            |_| async { Err(no_answer()) },
        )
        .await
        .unwrap();
        assert_eq!(reason(&result), ("offline_waiter_terminal", "offline"));
    }

    #[test]
    fn the_staff_directory_keeps_pin_hashes_out_of_sqlite() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        persist_staff_auth_cache(
            &db_state,
            "branch-1",
            &serde_json::json!([staff_entry("staff-1", "4321", &["cashier"])]),
        )
        .expect("persist");
        let raw = raw_directory_row(&db_state, "branch-1");
        assert!(
            !raw.contains("pinHash") && !raw.contains("pin_hash"),
            "{raw}"
        );
        assert!(raw.contains(r#""hasPin":true"#), "{raw}");
        assert!(staff_pin_vault::hash_for("branch-1", "staff-1").is_some());

        // A refresh that omits the hash keeps the one the credential store holds.
        persist_staff_auth_cache(
            &db_state,
            "branch-1",
            &serde_json::json!([{
                "id": "staff-1", "canLoginPos": true, "isActive": true, "hasPin": true,
                "roles": [{ "name": "cashier" }]
            }]),
        )
        .expect("refresh");
        let result = verify_staff_check_in_pin_offline(
            check_in_request("staff-1", "4321"),
            &db_state,
            Utc::now(),
        )
        .unwrap();
        assert_eq!(result["success"], true, "{result}");
        offline_check_in::complete("staff-1");

        // A refresh that says the PIN is gone drops it.
        persist_staff_auth_cache(
            &db_state,
            "branch-1",
            &serde_json::json!([{
                "id": "staff-1", "canLoginPos": true, "isActive": true, "hasPin": false,
                "pinHash": null, "roles": [{ "name": "cashier" }]
            }]),
        )
        .expect("refresh");
        assert!(staff_pin_vault::hash_for("branch-1", "staff-1").is_none());
    }

    #[test]
    fn legacy_pin_hashes_move_to_the_credential_store_and_every_sqlite_copy_is_wiped() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        // As an older build stored them: in the directory row, in the cached
        // staff-directory response and in the branch data cache.
        set_staff_auth_cache(
            &db_state,
            "branch-1",
            serde_json::json!([{
                "id": "staff-1", "can_login_pos": true, "is_active": true,
                "pin_hash": bcrypt::hash("4321", 4).unwrap(), "roles": [{ "name": "cashier" }]
            }]),
        );
        {
            let conn = db_state.conn.lock().unwrap();
            db::set_setting(
                &conn,
                "local",
                "admin_api_get::/api/pos/staff-directory?branchId=branch-1",
                r#"{"path":"/api/pos/staff-directory","data":{"staff":[{"id":"staff-1","pinHash":"$2b$04$abc","hasPin":true}]}}"#,
            )
            .unwrap();
            conn.execute(
                "INSERT INTO branch_ops_cache (branch_id, cache_key, scope_key, version, synced_at, payload_json)
                 VALUES ('branch-1', 'staff_schedule', 'today', NULL, '2026-10-14T07:00:00Z',
                         '{\"staff\":[{\"id\":\"staff-1\",\"pin_hash\":\"$2b$04$abc\",\"has_pin\":true}]}')",
                [],
            )
            .unwrap();
        }

        let report = migrate_plaintext_staff_pin_hashes(&db_state).expect("migrate");
        assert_eq!(
            report,
            PinHashMigrationReport {
                directory_rows: 1,
                settings_rows: 1,
                branch_cache_rows: 1
            }
        );
        {
            let conn = db_state.conn.lock().unwrap();
            let left: i64 = conn
                .query_row(
                    "SELECT (SELECT COUNT(*) FROM local_settings
                              WHERE instr(setting_value, 'pin_hash') > 0 OR instr(setting_value, 'pinHash') > 0)
                          + (SELECT COUNT(*) FROM branch_ops_cache
                              WHERE instr(payload_json, 'pin_hash') > 0 OR instr(payload_json, 'pinHash') > 0)",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(left, 0, "no SQLite copy of a PIN hash is left");
        }
        // The hash itself now lives in the credential store, and the row says
        // the person has a PIN.
        assert!(raw_directory_row(&db_state, "branch-1").contains(r#""hasPin":true"#));
        let result = verify_staff_check_in_pin_offline(
            check_in_request("staff-1", "4321"),
            &db_state,
            Utc::now(),
        )
        .unwrap();
        assert_eq!(result["success"], true, "{result}");
        offline_check_in::complete("staff-1");

        assert!(!migrate_plaintext_staff_pin_hashes(&db_state)
            .unwrap()
            .changed());
    }

    #[test]
    fn a_legacy_row_of_another_branch_loses_its_hashes_without_replacing_this_tills() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        {
            let conn = db_state.conn.lock().unwrap();
            db::set_setting(&conn, "terminal", "branch_id", "branch-1").unwrap();
        }
        persist_staff_auth_cache(
            &db_state,
            "branch-1",
            &serde_json::json!([staff_entry("staff-1", "4321", &["cashier"])]),
        )
        .unwrap();
        set_staff_auth_cache(
            &db_state,
            "branch-old",
            serde_json::json!([staff_entry("staff-old", "9999", &["cashier"])]),
        );

        migrate_plaintext_staff_pin_hashes(&db_state).unwrap();
        assert!(!raw_directory_row(&db_state, "branch-old").contains("pinHash"));
        let vault = staff_pin_vault::load().unwrap().expect("vault");
        assert_eq!(vault.branch_id, "branch-1");
        assert!(vault.staff.contains_key("staff-1"));
        assert!(!vault.staff.contains_key("staff-old"));
    }

    #[test]
    fn verify_staff_check_in_pin_accepts_valid_cached_staff_pin() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        let hash = bcrypt::hash("4321", 4).expect("hash test pin");
        set_staff_auth_cache(
            &db_state,
            "branch-1",
            serde_json::json!([
                {
                    "id": "staff-valid-1",
                    "can_login_pos": true,
                    "has_pin": true,
                    "pin_hash": hash,
                    "is_active": true,
                    "role_name": "cashier"
                }
            ]),
        );

        let result = verify_staff_check_in_pin_offline(
            Some(serde_json::json!({
                "staffId": "staff-valid-1",
                "branchId": "branch-1",
                "pin": "4321"
            })),
            &db_state,
            Utc::now(),
        )
        .expect("verification should succeed");

        assert_eq!(result.get("success").and_then(Value::as_bool), Some(true));
        assert_eq!(
            result.get("staffId").and_then(Value::as_str),
            Some("staff-valid-1")
        );
        offline_check_in::complete("staff-valid-1");
    }

    #[test]
    fn verify_staff_check_in_pin_accepts_camel_case_staff_directory_cache() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        let hash = bcrypt::hash("4321", 4).expect("hash test pin");
        set_staff_auth_cache(
            &db_state,
            "branch-1",
            serde_json::json!([
                {
                    "id": "staff-camel-1",
                    "canLoginPos": true,
                    "hasPin": true,
                    "pinHash": hash,
                    "isActive": true,
                    "roleName": "manager"
                }
            ]),
        );

        let result = verify_staff_check_in_pin_offline(
            Some(serde_json::json!({
                "staffId": "staff-camel-1",
                "branchId": "branch-1",
                "pin": "4321"
            })),
            &db_state,
            Utc::now(),
        )
        .expect("verification should succeed");

        assert_eq!(
            result.get("success").and_then(Value::as_bool),
            Some(true),
            "result={result:?}"
        );
        offline_check_in::complete("staff-camel-1");
    }

    #[test]
    fn directory_rejects_stale_branch_group_and_incomplete_success() {
        let scope = crate::group_scope::SharedScope {
            organization: "org".into(),
            group: "group".into(),
            branch: "branch".into(),
            terminal: "main".into(),
        };
        let mut data = serde_json::json!({"branchId":"branch","group_id":"group","staff":[]});
        assert!(super::verify_directory_scope(&data, &scope, "branch").is_ok());
        assert!(super::verify_directory_scope(&data, &scope, "other").is_err());
        data["group_id"] = serde_json::json!("other");
        assert!(super::verify_directory_scope(&data, &scope, "branch").is_err());
        data["group_id"] = serde_json::json!("group");
        data["staff"] = serde_json::Value::Null;
        assert!(super::verify_directory_scope(&data, &scope, "branch").is_err());
    }

    #[test]
    fn staff_auth_refresh_response_redacts_pin_hashes() {
        let redacted = redact_staff_auth_hashes(&serde_json::json!([
            {
                "id": "staff-1",
                "pinHash": "secret-hash",
                "pin_hash": "legacy-secret-hash",
                "hasPin": true,
                "currentShift": {
                    "shiftId": "shift-1",
                    "terminalId": "terminal-1"
                }
            }
        ]));

        let entry = redacted
            .as_array()
            .and_then(|entries| entries.first())
            .and_then(Value::as_object)
            .expect("redacted staff entry");
        assert!(!entry.contains_key("pinHash"));
        assert!(!entry.contains_key("pin_hash"));
        assert_eq!(entry.get("hasPin").and_then(Value::as_bool), Some(true));
        assert!(entry.contains_key("currentShift"));
    }

    #[test]
    fn verify_staff_check_in_pin_rejects_wrong_pin() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        let hash = bcrypt::hash("4321", 4).expect("hash test pin");
        // Wave 9 H6: fixture now sets both `is_active` and `can_login_pos`
        // explicitly. Under default-deny semantics, either field being
        // absent / `None` means the staff member cannot log in, so a
        // test that wants the PIN-verification branch to run must seed
        // both flags as `true` (matching what a live admin cache payload
        // looks like).
        set_staff_auth_cache(
            &db_state,
            "branch-1",
            serde_json::json!([
                {
                    "id": "staff-1",
                    "is_active": true,
                    "can_login_pos": true,
                    "has_pin": true,
                    "pin_hash": hash,
                    "role_name": "cashier"
                }
            ]),
        );

        let result = verify_staff_check_in_pin_offline(
            Some(serde_json::json!({
                "staffId": "staff-1",
                "branchId": "branch-1",
                "pin": "9999"
            })),
            &db_state,
            Utc::now(),
        )
        .expect("verification should return structured failure");

        assert_eq!(result.get("success").and_then(Value::as_bool), Some(false));
        assert_eq!(
            result.get("reasonCode").and_then(Value::as_str),
            Some("invalid_pin")
        );
    }

    #[test]
    fn verify_staff_check_in_pin_rejects_missing_pin_configuration() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        // Wave 9 H6: see the pin-wrong test above for the rationale on
        // seeding `is_active` explicitly.
        set_staff_auth_cache(
            &db_state,
            "branch-1",
            serde_json::json!([
                {
                    "id": "staff-1",
                    "is_active": true,
                    "can_login_pos": true,
                    "has_pin": false,
                    "pin_hash": null
                }
            ]),
        );

        let result = verify_staff_check_in_pin_offline(
            Some(serde_json::json!({
                "staffId": "staff-1",
                "branchId": "branch-1",
                "pin": "4321"
            })),
            &db_state,
            Utc::now(),
        )
        .expect("verification should return structured failure");

        assert_eq!(result.get("success").and_then(Value::as_bool), Some(false));
        assert_eq!(
            result.get("reasonCode").and_then(Value::as_str),
            Some("pin_not_configured")
        );
    }

    #[test]
    fn verify_staff_check_in_pin_rejects_pos_disabled_staff() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        let hash = bcrypt::hash("4321", 4).expect("hash test pin");
        set_staff_auth_cache(
            &db_state,
            "branch-1",
            serde_json::json!([
                {
                    "id": "staff-1",
                    "can_login_pos": false,
                    "has_pin": true,
                    "pin_hash": hash
                }
            ]),
        );

        let result = verify_staff_check_in_pin_offline(
            Some(serde_json::json!({
                "staffId": "staff-1",
                "branchId": "branch-1",
                "pin": "4321"
            })),
            &db_state,
            Utc::now(),
        )
        .expect("verification should return structured failure");

        assert_eq!(result.get("success").and_then(Value::as_bool), Some(false));
        assert_eq!(
            result.get("reasonCode").and_then(Value::as_str),
            Some("pos_login_disabled")
        );
    }

    #[test]
    fn verify_staff_check_in_pin_rejects_when_cache_is_missing() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();

        let result = verify_staff_check_in_pin_offline(
            Some(serde_json::json!({
                "staffId": "staff-1",
                "branchId": "branch-1",
                "pin": "4321"
            })),
            &db_state,
            Utc::now(),
        )
        .expect("verification should return structured failure");

        assert_eq!(result.get("success").and_then(Value::as_bool), Some(false));
        assert_eq!(
            result.get("reasonCode").and_then(Value::as_str),
            Some("staff_auth_unavailable")
        );
    }

    #[test]
    fn remote_test_print_and_sync_now_admission_are_keyring_free() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let _gate = crate::support::critical_op::install_test_gate();
        let db = test_db_state();
        let auth = AuthState::new();
        login_as_admin(&db, &auth);
        {
            let conn = db.conn.lock().unwrap();
            for (key, value) in [
                ("terminal_id", "your-terminal"),
                ("organization_id", "your-org"),
                ("branch_id", "your-branch"),
            ] {
                crate::db::set_setting(&conn, "terminal", key, value).unwrap();
            }
        }
        insert_active_shift_on_till(&db, "your-terminal", "manager");
        record_privileged_grant_at(
            &auth,
            &current_session_id(&auth),
            PrivilegedActionScope::CashDrawerControl,
            Utc::now(),
        )
        .unwrap();
        crate::tests::fake_keyring::before_each_read(|key| {
            panic!("unexpected keyring read: {key}")
        });
        crate::support::remedy_run::tests::assert_remote_remedy_admission(&db, &auth);
    }

    #[test]
    fn support_cash_drawer_preserves_shift_and_fresh_scope_grants_without_keyring() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let _gate = crate::support::critical_op::install_test_gate();
        let db = test_db_state();
        let auth = AuthState::new();
        login_as_admin(&db, &auth);
        insert_active_shift(&db, "your-terminal", "manager");
        let now = Utc::now();
        let sid = get_current_session(&auth, &db).unwrap().session_id;
        crate::tests::fake_keyring::before_each_read(|key| {
            panic!("unexpected keyring read: {key}")
        });
        assert_eq!(
            authorize_support_cash_drawer(&db, &auth, "your-terminal", "branch-1")
                .unwrap_err()
                .code,
            "REAUTH_REQUIRED"
        );
        record_privileged_grant_at(&auth, &sid, PrivilegedActionScope::SystemControl, now).unwrap();
        assert_eq!(
            authorize_support_cash_drawer(&db, &auth, "your-terminal", "branch-1")
                .unwrap_err()
                .code,
            "REAUTH_REQUIRED"
        );
        record_privileged_grant_at(&auth, &sid, PrivilegedActionScope::CashDrawerControl, now)
            .unwrap();
        authorize_support_cash_drawer(&db, &auth, "your-terminal", "branch-1").unwrap();
        assert_eq!(
            authorize_support_cash_drawer(&db, &auth, "your-other-terminal", "branch-1")
                .unwrap_err()
                .code,
            "AUTH_SHIFT_REQUIRED"
        );
        // The same terminal id in another branch is another till.
        assert_eq!(
            authorize_support_cash_drawer(&db, &auth, "your-terminal", "branch-2")
                .unwrap_err()
                .code,
            "AUTH_SHIFT_REQUIRED"
        );
        record_privileged_grant_at(
            &auth,
            &sid,
            PrivilegedActionScope::CashDrawerControl,
            now - Duration::seconds(PRIVILEGED_ACTION_TTL_SECONDS + 1),
        )
        .unwrap();
        assert_eq!(
            authorize_support_cash_drawer(&db, &auth, "your-terminal", "branch-1")
                .unwrap_err()
                .code,
            "REAUTH_REQUIRED"
        );
        db.conn
            .lock()
            .unwrap()
            .execute("UPDATE staff_shifts SET role_type='server'", [])
            .unwrap();
        assert_eq!(
            authorize_support_cash_drawer(&db, &auth, "your-terminal", "branch-1")
                .unwrap_err()
                .code,
            "AUTH_SHIFT_REQUIRED"
        );
    }

    #[test]
    fn confirm_privileged_action_accepts_admin_system_control_pin() {
        let db_state = test_db_state();
        let auth = AuthState::new();
        login_as_admin(&db_state, &auth);

        let result = confirm_privileged_action(
            Some(serde_json::json!({
                "pin": "1234",
                "scope": "system_control"
            })),
            &db_state,
            &auth,
        )
        .expect("system control confirmation should succeed");

        assert_eq!(result.get("success").and_then(Value::as_bool), Some(true));
        assert_eq!(
            authorize_privileged_action(PrivilegedActionScope::SystemControl, &db_state, &auth),
            Ok(())
        );
    }

    #[test]
    fn confirm_privileged_action_rejects_wrong_pin() {
        let db_state = test_db_state();
        let auth = AuthState::new();
        login_as_admin(&db_state, &auth);

        let error = confirm_privileged_action(
            Some(serde_json::json!({
                "pin": "9999",
                "scope": "system_control"
            })),
            &db_state,
            &auth,
        )
        .expect_err("wrong pin should fail");

        assert_eq!(error.code, "AUTH_PIN_WRONG");
        assert_eq!(error.scope, "system_control");
        assert_eq!(error.reason, "Invalid PIN");
    }

    #[test]
    #[serial_test::serial]
    fn privileged_grants_are_scope_isolated() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        let auth = AuthState::new();
        login_as_admin(&db_state, &auth);
        set_terminal_id(&db_state, "terminal-1");
        insert_active_shift(&db_state, "terminal-1", "manager");

        confirm_privileged_action(
            Some(serde_json::json!({
                "pin": "1234",
                "scope": "system_control"
            })),
            &db_state,
            &auth,
        )
        .expect("system control confirmation should succeed");

        let error = authorize_privileged_action_at(
            PrivilegedActionScope::CashDrawerControl,
            &db_state,
            &auth,
            Utc::now(),
        )
        .expect_err("system_control grant must not satisfy cash_drawer_control");

        assert_eq!(error.code, "REAUTH_REQUIRED");
        assert_eq!(error.scope, "cash_drawer_control");
        assert_eq!(error.ttl_seconds, Some(PRIVILEGED_ACTION_TTL_SECONDS));
    }

    #[test]
    fn privileged_grants_expire_after_ttl() {
        let db_state = test_db_state();
        let auth = AuthState::new();
        login_as_admin(&db_state, &auth);

        let granted_at = Utc::now();
        confirm_privileged_action_at(
            Some(serde_json::json!({
                "pin": "1234",
                "scope": "system_control"
            })),
            &db_state,
            &auth,
            granted_at,
        )
        .expect("system control confirmation should succeed");

        let error = authorize_privileged_action_at(
            PrivilegedActionScope::SystemControl,
            &db_state,
            &auth,
            granted_at + Duration::seconds(PRIVILEGED_ACTION_TTL_SECONDS + 1),
        )
        .expect_err("expired grant should require re-auth");

        assert_eq!(error.code, "REAUTH_REQUIRED");
        assert_eq!(error.scope, "system_control");
    }

    #[test]
    fn system_control_requires_admin_session() {
        let db_state = test_db_state();
        let auth = AuthState::new();
        login_as_staff(&db_state, &auth);

        let error = confirm_privileged_action(
            Some(serde_json::json!({
                "pin": "4321",
                "scope": "system_control"
            })),
            &db_state,
            &auth,
        )
        .expect_err("staff session must not confirm system control");

        assert_eq!(error.code, "UNAUTHORIZED");
        assert_eq!(error.scope, "system_control");
        assert!(error.reason.contains("admin"));
    }

    #[test]
    #[serial_test::serial]
    fn cash_drawer_control_accepts_cashier_shift() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        let auth = AuthState::new();
        login_as_staff(&db_state, &auth);
        set_terminal_id(&db_state, "terminal-cashier");
        insert_active_shift(&db_state, "terminal-cashier", "cashier");

        confirm_privileged_action(
            Some(serde_json::json!({
                "pin": "4321",
                "scope": "cash_drawer_control"
            })),
            &db_state,
            &auth,
        )
        .expect("cashier shift should allow drawer control confirmation");

        assert_eq!(
            authorize_privileged_action(PrivilegedActionScope::CashDrawerControl, &db_state, &auth),
            Ok(())
        );
    }

    #[test]
    #[serial_test::serial]
    fn explicit_order_cancel_uses_staff_pin_once_even_with_active_cashier() {
        // The real OS keyring can hold a branch from an earlier run; the
        // identity here must come from this test's database alone.
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        let auth = AuthState::new();
        login_as_admin(&db_state, &auth);
        // Exercise the documented local identity fallback without requiring
        // an OS secret-service daemon in this native behavioral test.
        {
            let conn = db_state.conn.lock().unwrap();
            db::set_setting(&conn, "terminal", "terminal_id", "terminal-cashier").unwrap();
        }
        insert_active_shift(&db_state, "terminal-cashier", "cashier");
        {
            let conn = db_state.conn.lock().unwrap();
            db::set_setting(&conn, "terminal", "branch_id", "branch-1").unwrap();
        }
        let manager_id = "11111111-1111-4111-8111-111111111111";
        set_staff_auth_cache(
            &db_state,
            "branch-1",
            serde_json::json!([{
                "id":manager_id,"is_active":true,"can_login_pos":true,"has_pin":true,
                "pin_hash":bcrypt::hash("9876",4).unwrap(),"permissions":["pos.orders.cancel"]
            }]),
        );
        let refused = confirm_privileged_action(
            Some(serde_json::json!({
                "pin":"1234","scope":"cash_drawer_control","approval":"void_orders"
            })),
            &db_state,
            &auth,
        )
        .expect_err("terminal shared PIN is not staff cancellation proof");
        assert_eq!(refused.reason, "Invalid PIN");
        let approved = confirm_privileged_action(
            Some(serde_json::json!({
                "pin":"9876","scope":"cash_drawer_control","approval":"void_orders"
            })),
            &db_state,
            &auth,
        )
        .unwrap();
        assert_eq!(approved["approvedBy"], serde_json::json!(manager_id));
        assert_eq!(
            authorize_money_action(MoneyApproval::VoidOrders, &db_state, &auth)
                .unwrap()
                .manager_staff_id
                .as_deref(),
            Some(manager_id)
        );
        assert!(authorize_money_action(MoneyApproval::VoidOrders, &db_state, &auth).is_err());
    }

    #[test]
    #[serial_test::serial]
    fn order_cancel_approval_needs_no_session_and_is_used_once() {
        // 07/10/2026: the terminal session expired after two hours while the
        // till stayed open. A cancellation's approver is whoever's own PIN it
        // is; a payment fix still needs the session.
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        let auth = AuthState::new();
        {
            let conn = db_state.conn.lock().unwrap();
            db::set_setting(&conn, "terminal", "terminal_id", "terminal-cashier").unwrap();
            db::set_setting(&conn, "terminal", "branch_id", "branch-1").unwrap();
        }
        let manager_id = "11111111-1111-4111-8111-111111111111";
        set_staff_auth_cache(
            &db_state,
            "branch-1",
            serde_json::json!([{
                "id":manager_id,"is_active":true,"can_login_pos":true,"has_pin":true,
                "pin_hash":bcrypt::hash("9876",4).unwrap(),
                "permissions":["pos.orders.cancel","pos.refunds.process"]
            }]),
        );
        let confirm = |approval: &str| {
            confirm_privileged_action(
                Some(serde_json::json!({
                    "pin":"9876","scope":"cash_drawer_control","approval":approval
                })),
                &db_state,
                &auth,
            )
        };
        assert_eq!(
            confirm("void_payments").unwrap_err().reason,
            "Active session required"
        );
        let approved = confirm("void_orders").unwrap();
        assert_eq!(approved["approvedBy"], serde_json::json!(manager_id));
        assert_eq!(approved["sessionId"], serde_json::Value::Null);
        assert_eq!(
            authorize_money_action(MoneyApproval::VoidOrders, &db_state, &auth)
                .unwrap()
                .manager_staff_id
                .as_deref(),
            Some(manager_id)
        );
        assert!(authorize_money_action(MoneyApproval::VoidOrders, &db_state, &auth).is_err());
        assert!(take_manager_approval(
            &auth,
            &db_state.conn.lock().unwrap(),
            MoneyApproval::VoidOrders
        )
        .is_none());
    }

    #[test]
    #[serial_test::serial]
    fn cash_drawer_control_accepts_manager_shift() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        let auth = AuthState::new();
        login_as_staff(&db_state, &auth);
        set_terminal_id(&db_state, "terminal-manager");
        insert_active_shift(&db_state, "terminal-manager", "manager");

        let result = confirm_privileged_action(
            Some(serde_json::json!({
                "pin": "4321",
                "scope": "cash_drawer_control"
            })),
            &db_state,
            &auth,
        )
        .expect("manager shift should allow drawer control confirmation");

        assert_eq!(
            result.get("scope").and_then(Value::as_str),
            Some("cash_drawer_control")
        );
    }

    #[test]
    #[serial_test::serial]
    fn cash_drawer_control_rejects_non_cashier_shift() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db_state = test_db_state();
        let auth = AuthState::new();
        login_as_staff(&db_state, &auth);
        set_terminal_id(&db_state, "terminal-driver");
        insert_active_shift(&db_state, "terminal-driver", "driver");

        let error = confirm_privileged_action(
            Some(serde_json::json!({
                "pin": "4321",
                "scope": "cash_drawer_control"
            })),
            &db_state,
            &auth,
        )
        .expect_err("driver shift must not allow drawer control");

        assert_eq!(error.code, "AUTH_SHIFT_REQUIRED");
        assert_eq!(error.scope, "cash_drawer_control");
        assert!(error.reason.contains("cashier or manager"));
    }

    #[test]
    fn a_later_driver_does_not_hide_the_cashier_from_money_actions() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let db = test_db_state();
        let auth = AuthState::new();
        set_terminal_id(&db, "terminal-cashier");
        db::set_setting(
            &db.conn.lock().unwrap(),
            "terminal",
            "branch_id",
            "branch-1",
        )
        .unwrap();
        login_as_staff(&db, &auth);
        insert_active_shift(&db, "terminal-cashier", "cashier");
        insert_active_shift(&db, "terminal-cashier", "manager");
        insert_active_shift(&db, "terminal-cashier", "driver");
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE staff_shifts SET check_in_time = CASE role_type
               WHEN 'cashier' THEN '2026-12-05T15:03:00Z'
               WHEN 'manager' THEN '2026-12-05T16:00:00Z'
               ELSE '2026-12-05T16:38:00Z' END",
                [],
            )
            .unwrap();
        set_staff_auth_cache(
            &db,
            "branch-1",
            serde_json::json!([{
                "id":"staff-cashier", "is_active":true, "can_login_pos":true,
                "permissions":["pos.refunds.process"]
            }]),
        );

        let error = authorize_money_action(MoneyApproval::VoidPayments, &db, &auth).unwrap_err();
        assert_eq!(error.code, "REAUTH_REQUIRED");
        assert_eq!(error.approval, None);
        assert_eq!(
            on_shift_staff_holding(&db, MoneyApproval::VoidPayments, true).unwrap(),
            OnShiftApproval::Permitted("staff-cashier".to_string())
        );
    }

    #[test]
    #[serial_test::serial]
    fn support_opened_drawer_does_not_extend_an_expired_till_session() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let db = test_db_state();
        let auth = AuthState::new();
        set_terminal_id(&db, "terminal-cashier");
        login_as_staff(&db, &auth);
        insert_active_shift(&db, "terminal-cashier", "cashier");
        let session = get_current_session(&auth, &db).unwrap();
        auth.sessions
            .lock()
            .unwrap()
            .get_mut(&session.session_id)
            .unwrap()
            .expires_at = Utc::now() - Duration::minutes(1);
        assert_eq!(validate_session(&auth, &db)["valid"], true);

        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE staff_shifts SET notes=?1 WHERE role_type='cashier'",
                [crate::shifts::SUPPORT_OPENING_NOTE],
            )
            .unwrap();
        assert_eq!(validate_session(&auth, &db)["valid"], false);
    }

    const DRAWER_STAFF: &str = "413f955a-54e2-421d-839c-3c27498be212";
    const DRAWER_TERMINAL: &str = "win3-test-till";

    fn support_drawer_fixture(marked: bool) -> (db::DbState, AuthState) {
        let db = win3_till();
        let auth = AuthState::new();
        login_as_staff(&db, &auth);
        insert_staff_shift(&db, DRAWER_STAFF, "Maria", DRAWER_TERMINAL, "cashier", 5);
        if marked {
            db.conn
                .lock()
                .unwrap()
                .execute(
                    "UPDATE staff_shifts SET notes=?1",
                    [crate::shifts::SUPPORT_OPENING_NOTE],
                )
                .unwrap();
        }
        (db, auth)
    }

    fn check_in_drawer_staff(terminal: &str, at: DateTime<Utc>) {
        let reply = crate::hosted_staff_sessions::check_in_reply(
            DRAWER_STAFF,
            "8ed78e78-2c67-4fbc-bae8-b3a50f482955",
            terminal,
            "cashier",
            &[],
            Utc::now() + Duration::hours(1),
        );
        crate::hosted_staff_sessions::record_check_in(&reply, DRAWER_STAFF, at);
    }

    fn assert_till_pin_controls_drawer(marked: bool, checked_in: bool) {
        let _keys = crate::tests::fake_keyring::install_empty();
        let (db, auth) = support_drawer_fixture(marked);
        if checked_in {
            check_in_drawer_staff(DRAWER_TERMINAL, Utc::now());
        }
        let scope = PrivilegedActionScope::CashDrawerControl;
        let now = Utc::now();
        assert_eq!(
            authorize_privileged_action_at(scope, &db, &auth, now)
                .unwrap_err()
                .code,
            "REAUTH_REQUIRED"
        );
        let confirmation = confirm_privileged_action_at(
            Some(serde_json::json!({
                "pin": "4321", "scope": "cash_drawer_control",
            })),
            &db,
            &auth,
            now,
        )
        .unwrap();
        assert_eq!(confirmation["success"], true);
        assert!(authorize_privileged_action_at(scope, &db, &auth, now).is_ok());
        assert!(authorize_support_cash_drawer(&db, &auth, DRAWER_TERMINAL, "branch-1").is_ok());
        assert!(authorize_health_drawer_action(&db, &auth).is_ok());
        assert_eq!(
            authorize_shift_currency_drawer(&db, &auth).is_ok(),
            !marked || checked_in
        );
    }

    #[test]
    fn marked_drawer_accepts_fresh_till_pin_without_a_staff_check_in() {
        assert_till_pin_controls_drawer(true, false);
    }

    #[test]
    fn checked_in_marked_drawer_accepts_fresh_till_pin() {
        assert_till_pin_controls_drawer(true, true);
    }

    #[test]
    fn unmarked_drawer_keeps_its_fresh_till_pin_requirement() {
        assert_till_pin_controls_drawer(false, false);
    }

    fn record_missing_payment_approval(
        db: &db::DbState,
        auth: &AuthState,
    ) -> Result<MoneyApprover, MoneyActionError> {
        authorize_money_action_at(
            MoneyApproval::VoidPayments,
            db,
            auth,
            Utc::now(),
            Some(MoneyOperation::RecordMissingPayment),
        )
    }

    #[test]
    fn marked_drawer_requests_an_approver_and_accepts_their_own_pin() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let (db, auth) = support_drawer_fixture(true);
        grant_cash_drawer_for_test(&auth);
        let refusal = serde_json::to_value(
            record_missing_payment_approval(&db, &auth)
                .unwrap_err()
                .for_operation(MoneyOperation::RecordMissingPayment),
        )
        .unwrap();
        assert_eq!(refusal["reasonCode"], "approver_required");
        let (pin, _) = win5_approval_directory(&db);
        confirm_money_approval(
            &pin,
            MoneyApproval::VoidPayments,
            MoneyOperation::RecordMissingPayment,
            &db,
            &auth,
        )
        .unwrap();
        let approver = record_missing_payment_approval(&db, &auth).unwrap();
        assert_eq!(approver.via, "manager_pin");
        assert_eq!(approver.manager_staff_id.as_deref(), Some("test-approver"));
    }

    #[test]
    fn marked_drawer_lends_the_money_route_only_after_check_in_on_this_till() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let (db, auth) = support_drawer_fixture(true);
        grant_cash_drawer_for_test(&auth);
        check_in_drawer_staff(DRAWER_TERMINAL, Utc::now() - Duration::minutes(10));
        assert!(record_missing_payment_approval(&db, &auth).is_err());
        check_in_drawer_staff("another-till", Utc::now());
        assert!(record_missing_payment_approval(&db, &auth).is_err());
        check_in_drawer_staff(DRAWER_TERMINAL, Utc::now());
        assert_eq!(
            record_missing_payment_approval(&db, &auth).unwrap().via,
            "shift_session"
        );
    }

    #[test]
    fn marked_drawer_does_not_lend_authority_after_an_offline_pin() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let (db, auth) = support_drawer_fixture(true);
        grant_cash_drawer_for_test(&auth);
        let now = Utc::now();
        offline_check_in::record_offline_check_in(DRAWER_STAFF, now);
        assert_eq!(
            offline_check_in::admission_for(DRAWER_STAFF, now),
            offline_check_in::CheckInAdmission::Offline,
        );
        assert!(record_missing_payment_approval(&db, &auth).is_err());
        offline_check_in::complete(DRAWER_STAFF);
        check_in_drawer_staff(DRAWER_TERMINAL, Utc::now());
        assert_eq!(
            record_missing_payment_approval(&db, &auth).unwrap().via,
            "shift_session"
        );
    }

    #[test]
    fn unmarked_drawer_keeps_the_shift_session_money_route() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let (db, auth) = support_drawer_fixture(false);
        grant_cash_drawer_for_test(&auth);
        assert_eq!(
            record_missing_payment_approval(&db, &auth).unwrap().via,
            "shift_session"
        );
    }

    #[test]
    fn staff_check_in_on_the_marked_drawer_extends_an_expired_till_session() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let (db, auth) = support_drawer_fixture(true);
        let session_id = current_session_id(&auth);
        {
            let mut sessions = auth.sessions.lock().unwrap();
            let staff = sessions.get_mut(&session_id).unwrap();
            staff.expires_at = Utc::now() - Duration::minutes(1);
            staff.permissions.push("test.scope".into());
        }
        assert_eq!(validate_session(&auth, &db)["valid"], false);
        assert!(get_current_session_in_connection(&auth, &db.conn.lock().unwrap()).is_none());
        assert!(!has_support_permission(&auth, &db, "test.scope"));
        check_in_drawer_staff(DRAWER_TERMINAL, Utc::now());
        assert_eq!(validate_session(&auth, &db)["valid"], true);
        assert!(get_current_session_in_connection(&auth, &db.conn.lock().unwrap()).is_some());
        assert!(has_support_permission(&auth, &db, "test.scope"));
    }

    #[test]
    fn local_session_time_limits_apply_only_without_a_cashier_or_manager() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let db = test_db_state();
        let auth = AuthState::new();
        set_terminal_id(&db, "terminal-cashier");
        login_as_staff(&db, &auth);
        insert_active_shift(&db, "terminal-cashier", "cashier");
        let now = Utc::now();
        let original = get_current_session(&auth, &db).unwrap();
        for (last_activity, expires_at) in [
            (now - Duration::minutes(31), now + Duration::hours(1)),
            (now, now - Duration::minutes(1)),
        ] {
            {
                let mut sessions = auth.sessions.lock().unwrap();
                let session = sessions.get_mut(&original.session_id).unwrap();
                session.login_time = expires_at - Duration::hours(2);
                session.last_activity = last_activity;
                session.expires_at = expires_at;
            }
            let error =
                authorize_money_action_at(MoneyApproval::VoidPayments, &db, &auth, now, None)
                    .unwrap_err();
            assert_eq!(error.error.code, "REAUTH_REQUIRED");
            assert_eq!(error.error.approval, None);
            assert_eq!(validate_session(&auth, &db)["valid"], true);

            db.conn
                .lock()
                .unwrap()
                .execute("UPDATE staff_shifts SET role_type = 'driver'", [])
                .unwrap();
            let error =
                authorize_money_action_at(MoneyApproval::VoidPayments, &db, &auth, now, None)
                    .unwrap_err();
            assert_eq!(error.error.code, "AUTH_SESSION_EXPIRED");
            assert_eq!(validate_session(&auth, &db)["valid"], false);
            db.conn
                .lock()
                .unwrap()
                .execute("UPDATE staff_shifts SET role_type = 'cashier'", [])
                .unwrap();
        }
        logout(&auth);
        assert_eq!(validate_session(&auth, &db)["valid"], false);
    }

    /// Review 05/12/2026: a shift keeps the till signed in, never an
    /// administrator's standing rights past the administrator's own deadline.
    #[test]
    fn a_shift_keeps_an_administrator_signed_in_with_staff_rights_only() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let db = test_db_state();
        let auth = AuthState::new();
        set_terminal_id(&db, "terminal-cashier");
        login_as_admin(&db, &auth);
        insert_active_shift(&db, "terminal-cashier", "cashier");
        let admin = get_current_session(&auth, &db).unwrap();
        assert_eq!(admin.role, "admin");
        assert!(has_permission(&auth, &db, Some("delete_order")));
        auth.sessions
            .lock()
            .unwrap()
            .get_mut(&admin.session_id)
            .unwrap()
            .expires_at = Utc::now() - Duration::minutes(1);

        let kept = get_current_session(&auth, &db).unwrap();
        assert_eq!(kept.session_id, admin.session_id);
        assert_eq!(kept.role, "staff");
        let staff: Vec<String> = STAFF_PERMISSIONS.iter().map(|p| p.to_string()).collect();
        assert_eq!(kept.permissions, staff);
        assert_eq!(validate_session(&auth, &db)["valid"], true);
        assert!(!has_permission(&auth, &db, Some("delete_order")));
        assert!(!has_permission(&auth, &db, Some("system_settings")));
        let json = get_session_json_in_connection(&auth, &db.conn.lock().unwrap());
        assert_eq!(json["role"]["name"], "staff");
        assert!(has_support_permission(&auth, &db, "pos.support.connect"));

        // An inactivity lapse ends standing administrator rights too, and
        // touching the till afterwards does not bring them back.
        {
            let mut sessions = auth.sessions.lock().unwrap();
            let session = sessions.get_mut(&admin.session_id).unwrap();
            session.expires_at = Utc::now() + Duration::hours(1);
            session.last_activity = Utc::now() - Duration::minutes(SESSION_INACTIVITY_MINUTES + 1);
        }
        assert_eq!(get_current_session(&auth, &db).unwrap().role, "staff");
        track_activity(&auth, &db);
        assert_eq!(get_current_session(&auth, &db).unwrap().role, "staff");
        assert!(!has_permission(&auth, &db, Some("delete_order")));
    }

    /// Review 05/12/2026: the same terminal id in another branch is another
    /// till, and its shifts keep no sign-in here alive.
    #[test]
    fn a_shift_in_another_branch_keeps_no_sign_in_alive() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let db = test_db_state();
        let auth = AuthState::new();
        set_terminal_id(&db, "terminal-cashier");
        db::set_setting(
            &db.conn.lock().unwrap(),
            "terminal",
            "branch_id",
            "branch-2",
        )
        .unwrap();
        login_as_staff(&db, &auth);
        insert_active_shift(&db, "terminal-cashier", "cashier");
        let session = get_current_session(&auth, &db).unwrap();
        auth.sessions
            .lock()
            .unwrap()
            .get_mut(&session.session_id)
            .unwrap()
            .expires_at = Utc::now() - Duration::minutes(1);
        assert!(get_current_session(&auth, &db).is_none());
        assert_eq!(validate_session(&auth, &db)["valid"], false);
        assert!(!has_support_permission(&auth, &db, "pos.support.connect"));

        db::set_setting(
            &db.conn.lock().unwrap(),
            "terminal",
            "branch_id",
            "branch-1",
        )
        .unwrap();
        assert_eq!(validate_session(&auth, &db)["valid"], true);
    }

    #[test]
    fn expired_privileged_session_without_a_shift_renews_in_place_after_the_same_role_pin() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let db = test_db_state();
        let auth = AuthState::new();
        let scope = PrivilegedActionScope::SystemControl;
        let confirm = |pin| {
            confirm_privileged_action(
                Some(serde_json::json!({"pin":pin,"scope":scope.as_str()})),
                &db,
                &auth,
            )
        };
        assert_eq!(confirm("1234").unwrap_err().code, "AUTH_SESSION_REQUIRED");
        login_as_admin(&db, &auth);
        let original = get_current_session(&auth, &db).unwrap();
        auth.sessions
            .lock()
            .unwrap()
            .get_mut(&original.session_id)
            .unwrap()
            .expires_at = Utc::now() - Duration::seconds(1);
        track_activity(&auth, &db);
        assert_eq!(validate_session(&auth, &db)["valid"], false);
        assert_eq!(
            authorize_privileged_action(scope, &db, &auth)
                .unwrap_err()
                .code,
            "AUTH_SESSION_EXPIRED"
        );
        assert_eq!(confirm("9999").unwrap_err().code, "AUTH_PIN_WRONG");
        assert!(get_current_session(&auth, &db).is_none());
        assert_eq!(load_lockout_from_db(&db.conn.lock().unwrap()).attempts, 1);
        let renewed = confirm("1234").unwrap();
        assert!(renewed["sessionRenewedUntil"].is_string());
        let active = get_current_session(&auth, &db).unwrap();
        assert_eq!(active.session_id, original.session_id);
        assert_eq!(active.staff_id, original.staff_id);
        assert_eq!(active.role, original.role);
        assert_eq!(active.permissions, original.permissions);
        assert_eq!(load_lockout_from_db(&db.conn.lock().unwrap()).attempts, 0);
        assert_eq!(authorize_privileged_action(scope, &db, &auth), Ok(()));
        logout(&auth);
        assert_eq!(confirm("1234").unwrap_err().code, "AUTH_SESSION_REQUIRED");
    }

    #[test]
    fn privileged_lockout_is_a_code_and_cannot_renew_the_session() {
        let db = test_db_state();
        let auth = AuthState::new();
        login_as_admin(&db, &auth);
        let sid = current_session_id(&auth);
        auth.sessions
            .lock()
            .unwrap()
            .get_mut(&sid)
            .unwrap()
            .expires_at = Utc::now();
        let confirm = |pin| {
            confirm_privileged_action(
                Some(serde_json::json!({"pin":pin,"scope":"system_control"})),
                &db,
                &auth,
            )
        };
        for _ in 0..MAX_FAILED_ATTEMPTS {
            assert_eq!(confirm("9999").unwrap_err().code, "AUTH_PIN_WRONG");
        }
        let locked = confirm("1234").unwrap_err();
        assert_eq!(locked.code, "AUTH_LOCKED_OUT");
        assert!(locked.minutes.unwrap() > 0);
        assert!(get_current_session(&auth, &db).is_none());
        assert_eq!(
            load_lockout_from_db(&db.conn.lock().unwrap()).attempts,
            MAX_FAILED_ATTEMPTS
        );
    }

    #[test]
    fn logout_clears_privileged_grants_for_session() {
        let db_state = test_db_state();
        let auth = AuthState::new();
        login_as_admin(&db_state, &auth);
        let session_id = current_session_id(&auth);
        confirm_privileged_action(
            Some(serde_json::json!({
                "pin": "1234",
                "scope": "system_control"
            })),
            &db_state,
            &auth,
        )
        .expect("system control confirmation should succeed");
        assert!(has_fresh_privileged_grant_at(
            &auth,
            &session_id,
            PrivilegedActionScope::SystemControl,
            Utc::now()
        ));

        logout(&auth);

        assert!(!has_fresh_privileged_grant_at(
            &auth,
            &session_id,
            PrivilegedActionScope::SystemControl,
            Utc::now()
        ));
    }

    #[test]
    fn to_user_json_exposes_database_staff_id_only_for_real_uuids() {
        let now = Utc::now();
        let valid_staff_id = "11111111-1111-4111-8111-111111111111";

        let db_backed_session = StaffSession {
            session_id: Uuid::new_v4().to_string(),
            staff_id: valid_staff_id.to_string(),
            role: "staff".to_string(),
            permissions: vec![],
            login_time: now,
            last_activity: now,
            expires_at: now,
        };
        assert_eq!(
            db_backed_session.to_user_json()["databaseStaffId"].as_str(),
            Some(valid_staff_id)
        );

        let placeholder_session = StaffSession {
            session_id: Uuid::new_v4().to_string(),
            staff_id: "admin-user".to_string(),
            role: "admin".to_string(),
            permissions: vec![],
            login_time: now,
            last_activity: now,
            expires_at: now,
        };
        assert!(placeholder_session.to_user_json()["databaseStaffId"].is_null());
    }
}

#[cfg(test)]
mod support_permissions_tests {
    use super::*;
    #[test]
    fn native_admin_and_staff_fallback_sessions_can_request_support() {
        for role in ["admin", "staff"] {
            let auth = AuthState::new();
            let _session = create_session(&auth, role, "your-test-staff");
            let db = super::tests::test_db_state();
            assert!(get_current_session(&auth, &db)
                .unwrap()
                .permissions
                .iter()
                .any(|p| p == "pos.support.connect"));
        }
    }
}
