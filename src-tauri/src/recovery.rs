use chrono::{DateTime, Duration, TimeZone, Utc};
use rusqlite::{
    types::{Value as SqlValue, ValueRef},
    Connection, OpenFlags, OptionalExtension, TransactionBehavior,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{info, warn};
use uuid::Uuid;

use crate::{db, storage};

const RECOVERY_DIR_NAME: &str = "recovery";
const RECOVERY_POINTS_DIR: &str = "points";
const RECOVERY_EXPORTS_DIR: &str = "exports";
const RECOVERY_QUARANTINE_DIR: &str = "quarantine";
const RECOVERY_PENDING_DIR: &str = "pending_restore";
const SNAPSHOT_FILE_NAME: &str = "snapshot.db";
const SNAPSHOT_WAL_FILE_NAME: &str = "snapshot.db-wal";
const SNAPSHOT_SHM_FILE_NAME: &str = "snapshot.db-shm";
const METADATA_FILE_NAME: &str = "metadata.json";
const RESTORE_FILE_NAME: &str = "restore.json";
const APPLIED_RESTORE_FILE_NAME: &str = "restore.applied.json";

#[cfg(test)]
#[path = "support/tests/startup_restore_tests.rs"]
mod support_restore_tests;
const DENSE_RETENTION_HOURS: i64 = 24;
const TOTAL_RETENTION_DAYS: i64 = 7;
const DEFAULT_SNAPSHOT_INTERVAL_SECS: u64 = 15 * 60;
const RESTORED_ATTEMPT_UNKNOWN_OUTCOME_ERROR: &str =
    "Recovery cancelled an orphaned attempt; previous print outcome is unknown";
// Older tills can still have work exclusively in the legacy outbox.
const POINT_TABLES: &[&str] = &[
    "orders",
    "staff_shifts",
    "cash_drawer_sessions",
    "order_payments",
    "payment_adjustments",
    "shift_expenses",
    "driver_earnings",
    "z_reports",
    "sync_queue",
    "parity_sync_queue",
    "conflict_audit_log",
    "repair_cache",
    "repair_attachment_staging",
];
const FINGERPRINT_TABLES: &[(&str, &[&str])] = &[
    ("orders", &["updated_at", "created_at"]),
    (
        "staff_shifts",
        &["updated_at", "check_out_time", "check_in_time"],
    ),
    (
        "cash_drawer_sessions",
        &["updated_at", "closed_at", "opened_at"],
    ),
    ("order_payments", &["updated_at", "created_at"]),
    ("payment_adjustments", &["updated_at", "created_at"]),
    ("shift_expenses", &["updated_at", "created_at"]),
    ("driver_earnings", &["updated_at", "created_at"]),
    ("z_reports", &["updated_at", "generated_at", "created_at"]),
    ("sync_queue", &["updated_at", "created_at"]),
    ("parity_sync_queue", &["updated_at", "created_at"]),
    ("conflict_audit_log", &["created_at"]),
    ("repair_cache", &["updated_at", "created_at"]),
    ("repair_alias_cache", &["updated_at", "created_at"]),
    ("repair_attachment_staging", &["updated_at", "created_at"]),
    ("repair_conflicts", &["updated_at", "created_at"]),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryPointKind {
    Scheduled,
    Manual,
    PreRecoveryAction,
    PreFactoryReset,
    PreEmergencyReset,
    PreClearOperationalData,
    PreRestore,
    PreMigration,
    QuarantinedOpenFailure,
}

impl RecoveryPointKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::Manual => "manual",
            Self::PreRecoveryAction => "pre_recovery_action",
            Self::PreFactoryReset => "pre_factory_reset",
            Self::PreEmergencyReset => "pre_emergency_reset",
            Self::PreClearOperationalData => "pre_clear_operational_data",
            Self::PreRestore => "pre_restore",
            Self::PreMigration => "pre_migration",
            Self::QuarantinedOpenFailure => "quarantined_open_failure",
        }
    }

    fn is_destructive(self) -> bool {
        matches!(
            self,
            Self::PreRecoveryAction
                | Self::PreFactoryReset
                | Self::PreEmergencyReset
                | Self::PreClearOperationalData
                | Self::PreRestore
                | Self::PreMigration
                | Self::QuarantinedOpenFailure
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryPointMetadata {
    pub id: String,
    pub kind: RecoveryPointKind,
    pub created_at: String,
    pub path: String,
    pub snapshot_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wal_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shm_path: Option<String>,
    pub schema_version: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub organization_id: Option<String>,
    pub db_size_bytes: u64,
    pub snapshot_size_bytes: u64,
    pub fingerprint: String,
    pub table_counts: BTreeMap<String, i64>,
    pub sync_backlog: BTreeMap<String, BTreeMap<String, i64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_period_start_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_report_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_z_report_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_z_report_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_z_report_generated_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_z_report_sync_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_z_report_timestamp: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Only the separate emergency recovery flow may skip native repair state.
#[derive(Debug, Clone)]
pub(crate) enum DestructiveSnapshotDecision {
    Created,
    SkippedNativeRepairState,
    SkippedNoDatabase,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryListResponse {
    pub success: bool,
    pub points: Vec<RecoveryPointMetadata>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryExportResponse {
    pub success: bool,
    pub path: String,
    pub export_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub point_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryRestoreResponse {
    pub success: bool,
    pub staged: bool,
    pub restart_required: bool,
    pub point_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_restore_point_id: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingRestoreMetadata {
    point_id: String,
    #[serde(default)]
    private_repairs: bool,
    created_at: String,
    staged_snapshot_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    staged_wal_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    staged_shm_path: Option<String>,
    metadata: RecoveryPointMetadata,
}

struct SnapshotLayout {
    temp_dir: PathBuf,
    final_dir: PathBuf,
    temp_snapshot_path: PathBuf,
    final_snapshot_path: PathBuf,
}

struct RecoveryExportArtifacts {
    recovery_root: PathBuf,
    exports_root: PathBuf,
    temp_dir: PathBuf,
    final_zip: PathBuf,
    recovery_root_existed: bool,
    exports_root_existed: bool,
    keep_final_zip: bool,
}

impl RecoveryExportArtifacts {
    fn new(
        recovery_root: PathBuf,
        exports_root: PathBuf,
        temp_dir: PathBuf,
        final_zip: PathBuf,
    ) -> Self {
        let recovery_root_existed = recovery_root.exists();
        let exports_root_existed = exports_root.exists();
        Self {
            recovery_root,
            exports_root,
            temp_dir,
            final_zip,
            recovery_root_existed,
            exports_root_existed,
            keep_final_zip: false,
        }
    }

    fn keep_final_zip(&mut self) {
        self.keep_final_zip = true;
    }
}

impl Drop for RecoveryExportArtifacts {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.temp_dir);
        if !self.keep_final_zip {
            let _ = fs::remove_file(&self.final_zip);
        }
        if !self.exports_root_existed {
            let _ = fs::remove_dir(&self.exports_root);
        }
        if !self.recovery_root_existed {
            let _ = fs::remove_dir(&self.recovery_root);
        }
    }
}

struct PendingRestoreStagingArtifacts {
    pending_dir: PathBuf,
    pre_restore_point_dir: PathBuf,
    owns_pending_dir: bool,
    keep: bool,
}

impl PendingRestoreStagingArtifacts {
    fn new(pending_dir: PathBuf, pre_restore_point_dir: PathBuf) -> Self {
        Self {
            pending_dir,
            pre_restore_point_dir,
            owns_pending_dir: false,
            keep: false,
        }
    }

    fn mark_pending_dir_owned(&mut self) {
        self.owns_pending_dir = true;
    }

    fn keep(&mut self) {
        self.keep = true;
    }
}

impl Drop for PendingRestoreStagingArtifacts {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        if self.owns_pending_dir {
            let _ = fs::remove_dir_all(&self.pending_dir);
        }
        let _ = fs::remove_dir_all(&self.pre_restore_point_dir);
    }
}

pub(crate) fn recovery_root_for_db(db: &db::DbState) -> PathBuf {
    db.db_path
        .parent()
        .map(recovery_root_for_app_data)
        .unwrap_or_else(|| PathBuf::from(RECOVERY_DIR_NAME))
}

pub(crate) fn recovery_root_for_app_data(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join(RECOVERY_DIR_NAME)
}

fn points_dir(root: &Path) -> PathBuf {
    root.join(RECOVERY_POINTS_DIR)
}

fn exports_dir(root: &Path) -> PathBuf {
    root.join(RECOVERY_EXPORTS_DIR)
}

fn quarantine_dir(root: &Path) -> PathBuf {
    root.join(RECOVERY_QUARANTINE_DIR)
}

fn pending_restore_dir(root: &Path) -> PathBuf {
    root.join(RECOVERY_PENDING_DIR)
}

fn validate_exact_pending_restore_file(
    pending_dir: &Path,
    configured_path: &str,
    expected_file_name: &str,
    label: &str,
) -> Result<PathBuf, String> {
    let expected_path = pending_dir.join(expected_file_name);
    if Path::new(configured_path) != expected_path {
        return Err(format!(
            "RECOVERY_RESTORE_INVALID_STAGED_PATH: {label} must be exactly {}",
            expected_path.display()
        ));
    }

    let metadata = fs::symlink_metadata(&expected_path)
        .map_err(|e| format!("RECOVERY_RESTORE_INVALID_STAGED_PATH: inspect {label}: {e}"))?;
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return Err(format!(
            "RECOVERY_RESTORE_INVALID_STAGED_PATH: {label} is not a regular staged file"
        ));
    }

    let canonical_pending = fs::canonicalize(pending_dir).map_err(|e| {
        format!("RECOVERY_RESTORE_INVALID_STAGED_PATH: resolve pending restore directory: {e}")
    })?;
    let canonical_file = fs::canonicalize(&expected_path).map_err(|e| {
        format!("RECOVERY_RESTORE_INVALID_STAGED_PATH: resolve staged {label}: {e}")
    })?;
    if canonical_file.parent() != Some(canonical_pending.as_path())
        || canonical_file.file_name() != expected_path.file_name()
    {
        return Err(format!(
            "RECOVERY_RESTORE_INVALID_STAGED_PATH: {label} resolves outside the pending restore directory"
        ));
    }

    Ok(expected_path)
}

fn validate_optional_pending_restore_file(
    pending_dir: &Path,
    configured_path: Option<&str>,
    expected_file_name: &str,
    label: &str,
) -> Result<Option<PathBuf>, String> {
    configured_path
        .map(|path| {
            validate_exact_pending_restore_file(pending_dir, path, expected_file_name, label)
        })
        .transpose()
}

trait PendingRestoreApplyHooks {
    fn after_staged_validation(&mut self, _staged_snapshot: &Path) -> Result<(), String> {
        Ok(())
    }

    fn before_live_file_move(
        &mut self,
        _move_index: usize,
        _original: &Path,
        _backup: &Path,
    ) -> Result<(), String> {
        Ok(())
    }

    fn before_marker_commit(&mut self, _restore_file: &Path) -> Result<(), String> {
        Ok(())
    }

    fn before_rollback_restore(&mut self, _backup: &Path, _original: &Path) -> Result<(), String> {
        Ok(())
    }

    fn before_committed_cleanup(&mut self, _pending_dir: &Path) -> Result<(), String> {
        Ok(())
    }
}

struct NoopPendingRestoreApplyHooks;

impl PendingRestoreApplyHooks for NoopPendingRestoreApplyHooks {}

fn rollback_pending_restore_file_swap<H: PendingRestoreApplyHooks>(
    written_targets: &[PathBuf],
    moved_files: &[(PathBuf, PathBuf)],
    rollback_dir: &Path,
    hooks: &mut H,
) -> Result<(), String> {
    let mut errors = Vec::new();

    for target in written_targets.iter().rev() {
        if target.exists() {
            if let Err(error) = fs::remove_file(target) {
                errors.push(format!(
                    "remove partially applied restore file {}: {error}",
                    target.display()
                ));
            }
        }
    }

    for (backup, original) in moved_files.iter().rev() {
        if let Err(error) = hooks.before_rollback_restore(backup, original) {
            errors.push(error);
            continue;
        }
        if !backup.exists() {
            errors.push(format!(
                "restore backup is missing for {}",
                original.display()
            ));
            continue;
        }
        if let Err(error) = fs::rename(backup, original) {
            errors.push(format!(
                "restore original database file {}: {error}",
                original.display()
            ));
        }
    }

    if errors.is_empty() && rollback_dir.exists() {
        if let Err(error) = fs::remove_dir_all(rollback_dir) {
            errors.push(format!(
                "remove completed restore rollback directory {}: {error}",
                rollback_dir.display()
            ));
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join(" | "))
    }
}

fn restore_failure_with_rollback<H: PendingRestoreApplyHooks>(
    apply_error: String,
    written_targets: &[PathBuf],
    moved_files: &[(PathBuf, PathBuf)],
    rollback_dir: &Path,
    hooks: &mut H,
) -> String {
    match rollback_pending_restore_file_swap(written_targets, moved_files, rollback_dir, hooks) {
        Ok(()) => apply_error,
        Err(rollback_error) => {
            format!("{apply_error}; RECOVERY_RESTORE_ROLLBACK_FAILED: {rollback_error}")
        }
    }
}

fn parse_restored_attempt_target(value: &str, tag: &str) -> Option<(String, u64)> {
    let rest = value.strip_prefix(&format!("{tag}:"))?;
    let (length, rest) = rest.split_once(':')?;
    let length = length.parse::<usize>().ok()?;
    if rest.len() <= length || !rest.is_char_boundary(length) || rest.as_bytes()[length] != b':' {
        return None;
    }
    let component = rest[..length].to_owned();
    let suffix = rest[length + 1..].parse::<u64>().ok()?;
    Some((component, suffix))
}

fn restored_attempt_target_key(transport: &str, resolved_target: &str) -> Option<String> {
    let target = match transport {
        "windows" => {
            crate::print_dispatch::PrinterTargetKey::WindowsQueue(resolved_target.to_owned())
        }
        "raw_tcp" => {
            let (host, port) = parse_restored_attempt_target(resolved_target, "host")?;
            crate::print_dispatch::PrinterTargetKey::RawTcp {
                host,
                port: u16::try_from(port).ok()?,
            }
        }
        "serial" => {
            let (port_name, baud_rate) = parse_restored_attempt_target(resolved_target, "port")?;
            crate::print_dispatch::PrinterTargetKey::Serial {
                port_name,
                baud_rate: u32::try_from(baud_rate).ok()?,
            }
        }
        _ => return None,
    };
    crate::print_dispatch::normalize_target(&target).ok()
}

struct RestoredAttemptCandidate {
    row_id: i64,
    attempt_id: String,
    print_job_id: String,
    transport: String,
    resolved_target: String,
    document_name: String,
    spool_job_id: SqlValue,
    state: String,
}

fn restored_attempt_matches_windows_reconciliation_contract(
    attempt: &RestoredAttemptCandidate,
) -> bool {
    if attempt.transport != "windows"
        || !matches!(
            attempt.state.as_str(),
            "windows_queued"
                | "windows_printing"
                | "paused"
                | "cancel_requested"
                | "unknown"
                | "cancel_failed"
                | "spool_error"
        )
        || restored_attempt_target_key(&attempt.transport, &attempt.resolved_target).is_none()
    {
        return false;
    }

    let SqlValue::Integer(spool_job_id) = &attempt.spool_job_id else {
        return false;
    };
    let Ok(spool_job_id) = u32::try_from(*spool_job_id) else {
        return false;
    };
    if spool_job_id == 0 {
        return false;
    }

    let Ok(attempt_id) = Uuid::parse_str(&attempt.attempt_id) else {
        return false;
    };
    let Ok(print_job_id) = Uuid::parse_str(&attempt.print_job_id) else {
        return false;
    };
    let Ok(marker) = crate::windows_spooler::parse_document_marker(&attempt.document_name) else {
        return false;
    };
    marker.attempt_id == attempt_id && marker.local_job_id == print_job_id
}

fn cancel_replayable_restored_print_jobs(db_path: &Path) -> Result<usize, String> {
    let mut conn = Connection::open(db_path)
        .map_err(|e| format!("open restored database to cancel print replay: {e}"))?;
    let columns = read_table_columns(&conn, "print_jobs")?;
    let has_completed_at = columns.iter().any(|column| column == "completed_at");
    let has_history_expires_at = columns.iter().any(|column| column == "history_expires_at");
    let has_attempts = table_exists(&conn, "print_job_attempts")?;
    let has_target_state = table_exists(&conn, "print_target_state")?;
    let update = match (has_completed_at, has_history_expires_at) {
        (true, true) => {
            "UPDATE print_jobs
             SET status = 'cancelled',
                 warning_code = 'restored_cancelled',
                 warning_message = 'Print job cancelled during recovery restore',
                 updated_at = ?1,
                 completed_at = ?1,
                 history_expires_at = datetime(?1, '+30 days')
             WHERE status IN ('pending', 'printing')"
        }
        (true, false) => {
            "UPDATE print_jobs
             SET status = 'cancelled',
                 warning_code = 'restored_cancelled',
                 warning_message = 'Print job cancelled during recovery restore',
                 updated_at = ?1,
                 completed_at = ?1
             WHERE status IN ('pending', 'printing')"
        }
        (false, true) => {
            "UPDATE print_jobs
             SET status = 'cancelled',
                 warning_code = 'restored_cancelled',
                 warning_message = 'Print job cancelled during recovery restore',
                 updated_at = ?1,
                 history_expires_at = datetime(?1, '+30 days')
             WHERE status IN ('pending', 'printing')"
        }
        (false, false) => {
            "UPDATE print_jobs
             SET status = 'cancelled',
                 warning_code = 'restored_cancelled',
                 warning_message = 'Print job cancelled during recovery restore',
                 updated_at = ?1
             WHERE status IN ('pending', 'printing')"
        }
    };
    let now = Utc::now().to_rfc3339();
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("begin restored print cancellation transaction: {e}"))?;

    if has_attempts {
        let orphan_attempts = {
            let restoration_candidates = format!(
                "({} OR attempt.state = 'spool_error')",
                crate::print_dispatch::shared_attempt_blocker_predicate_sql("attempt"),
            );
            let mut statement = tx
                .prepare(&format!(
                    "SELECT attempt.rowid, attempt.id, attempt.print_job_id,
                            attempt.transport, attempt.resolved_target, attempt.document_name,
                            attempt.spool_job_id, attempt.state
                     FROM print_job_attempts attempt
                     JOIN print_jobs job ON job.id = attempt.print_job_id
                     WHERE job.status IN ('pending', 'printing')
                       AND {restoration_candidates}",
                ))
                .map_err(|e| format!("prepare restored active print attempts: {e}"))?;
            let rows = statement
                .query_map([], |row| {
                    Ok(RestoredAttemptCandidate {
                        row_id: row.get(0)?,
                        attempt_id: row.get(1)?,
                        print_job_id: row.get(2)?,
                        transport: row.get(3)?,
                        resolved_target: row.get(4)?,
                        document_name: row.get(5)?,
                        spool_job_id: row.get(6)?,
                        state: row.get(7)?,
                    })
                })
                .map_err(|e| format!("query restored active print attempts: {e}"))?;
            let mut attempts = Vec::new();
            for row in rows {
                let attempt =
                    row.map_err(|e| format!("read restored active print attempt: {e}"))?;
                if !restored_attempt_matches_windows_reconciliation_contract(&attempt) {
                    attempts.push(attempt);
                }
            }
            attempts
        };

        let terminalized_target_keys = orphan_attempts
            .iter()
            .filter_map(|attempt| {
                restored_attempt_target_key(&attempt.transport, &attempt.resolved_target)
            })
            .collect::<HashSet<_>>();
        for attempt in orphan_attempts {
            tx.execute(
                "UPDATE print_job_attempts
                 SET state = 'cancelled',
                     last_seen_at = ?1,
                     completed_at = ?1,
                     cancel_confirmed_at = ?1,
                     last_error = ?2
                 WHERE rowid = ?3",
                rusqlite::params![now, RESTORED_ATTEMPT_UNKNOWN_OUTCOME_ERROR, attempt.row_id],
            )
            .map_err(|e| format!("terminalize restored orphan print attempt: {e}"))?;
        }

        if has_target_state && !terminalized_target_keys.is_empty() {
            let remaining_blocker_keys = {
                let shared_blocker = crate::print_dispatch::shared_attempt_blocker_predicate_sql(
                    "print_job_attempts",
                );
                let mut statement = tx
                    .prepare(&format!(
                        "SELECT transport, resolved_target
                         FROM print_job_attempts
                         WHERE {shared_blocker}",
                    ))
                    .map_err(|e| format!("prepare remaining restored attempt blockers: {e}"))?;
                let rows = statement
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|e| format!("query remaining restored attempt blockers: {e}"))?;
                let mut keys = HashSet::new();
                for row in rows {
                    let (transport, resolved_target) =
                        row.map_err(|e| format!("read remaining restored attempt blocker: {e}"))?;
                    if let Some(key) = restored_attempt_target_key(&transport, &resolved_target) {
                        keys.insert(key);
                    }
                }
                keys
            };

            for target_key in terminalized_target_keys {
                if remaining_blocker_keys.contains(&target_key) {
                    continue;
                }
                tx.execute(
                    "UPDATE print_target_state
                     SET circuit_state = 'closed',
                         blocked_reason = NULL,
                         blocked_at = NULL,
                         updated_at = ?1
                     WHERE target_key = ?2 AND circuit_state = 'open'",
                    rusqlite::params![now, target_key],
                )
                .map_err(|e| format!("reset restored orphan print target circuit: {e}"))?;
            }
        }
    }

    let cancelled = tx
        .execute(update, rusqlite::params![now])
        .map_err(|e| format!("cancel replayable restored print jobs: {e}"))?;
    tx.commit()
        .map_err(|e| format!("commit restored print cancellation transaction: {e}"))?;
    Ok(cancelled)
}

pub(crate) fn ensure_recovery_dirs(app_data_dir: &Path) -> Result<(), String> {
    let root = recovery_root_for_app_data(app_data_dir);
    fs::create_dir_all(points_dir(&root))
        .map_err(|e| format!("create recovery points dir: {e}"))?;
    fs::create_dir_all(exports_dir(&root))
        .map_err(|e| format!("create recovery exports dir: {e}"))?;
    fs::create_dir_all(quarantine_dir(&root))
        .map_err(|e| format!("create recovery quarantine dir: {e}"))?;
    Ok(())
}

pub(crate) fn start_snapshot_monitor(
    db: Arc<db::DbState>,
    interval_secs: u64,
    cancel: tokio_util::sync::CancellationToken,
) {
    let cadence = std::time::Duration::from_secs(interval_secs.max(DEFAULT_SNAPSHOT_INTERVAL_SECS));
    tauri::async_runtime::spawn(async move {
        info!(
            interval_secs = cadence.as_secs(),
            "Recovery snapshot monitor started"
        );
        loop {
            if let Err(error) = maybe_create_scheduled_snapshot(db.as_ref()) {
                warn!(error = %error, "Scheduled recovery snapshot failed");
            }

            tokio::select! {
                _ = tokio::time::sleep(cadence) => {}
                _ = cancel.cancelled() => {
                    info!("Recovery snapshot monitor cancelled");
                    break;
                }
            }
        }
    });
}

const SUPPORT_RESTORE_FILE: &str = "support-restore.json";
const SUPPORT_APPLIED_FILE: &str = "support-restore.applied.json";
const SUPPORT_SWAP_FILE: &str = "support-restore-swap.json";

#[derive(Serialize, Deserialize)]
pub(crate) struct SupportRestoreClock {
    server_ms: i64,
    ticks_ms: u64,
    boot_id: [u8; 16],
}
impl SupportRestoreClock {
    pub(crate) fn capture(server_ms: i64) -> Result<Self, String> {
        let (boot_id, ticks_ms) = support_boot_clock()?;
        Ok(Self {
            server_ms,
            ticks_ms,
            boot_id,
        })
    }
    fn now(&self) -> Result<i64, String> {
        let (boot_id, ticks_ms) = support_boot_clock()?;
        if boot_id != self.boot_id {
            return Err("SESSION_ENDED".into());
        }
        let elapsed: i64 = ticks_ms
            .checked_sub(self.ticks_ms)
            .ok_or("SESSION_ENDED")?
            .try_into()
            .map_err(|_| "SESSION_ENDED")?;
        self.server_ms
            .checked_add(elapsed)
            .ok_or_else(|| "SESSION_ENDED".into())
    }
}
#[cfg(windows)]
fn support_boot_clock() -> Result<([u8; 16], u64), String> {
    // SystemBootEnvironmentInformation supplies a different identifier on each
    // Windows boot. No file, keyring, device or network access is involved.
    #[repr(C)]
    struct BootEnvironment {
        boot_id: [u8; 16],
        _firmware_type: u32,
        _boot_flags: u64,
    }
    #[link(name = "ntdll")]
    extern "system" {
        fn NtQuerySystemInformation(
            class: u32,
            output: *mut BootEnvironment,
            length: u32,
            returned: *mut u32,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetTickCount64() -> u64;
    }
    let mut boot = BootEnvironment {
        boot_id: [0; 16],
        _firmware_type: 0,
        _boot_flags: 0,
    };
    let mut returned = 0;
    let status = unsafe {
        NtQuerySystemInformation(
            90,
            &mut boot,
            std::mem::size_of::<BootEnvironment>() as u32,
            &mut returned,
        )
    };
    if status < 0 || returned < 16 || boot.boot_id == [0; 16] {
        return Err("SESSION_ENDED".into());
    }
    Ok((boot.boot_id, unsafe { GetTickCount64() }))
}
#[cfg(not(windows))]
fn support_boot_clock() -> Result<([u8; 16], u64), String> {
    Err("UNSUPPORTED_ON_PLATFORM".into())
}

#[derive(Serialize, Deserialize)]
struct SupportPendingRestore {
    snapshot: crate::support::snapshot::Snapshot,
    pre_restore: crate::support::snapshot::Snapshot,
    post_change_watermark: Value,
    session_id: String,
    command_id: Option<String>,
    max_expires_at: String,
    absolute_cap_at: String,
    clock: SupportRestoreClock,
}

/// Called under the support restore lease, after the live watermark is checked.
/// This only stages private files. Existing business connections keep selling.
pub(crate) fn stage_verified_support_snapshot(
    store: &Connection,
    live: &Path,
    snapshot: &crate::support::snapshot::Snapshot,
    pre_restore: &crate::support::snapshot::Snapshot,
    session: &str,
    command: Option<&str>,
    clock: SupportRestoreClock,
) -> Result<(), String> {
    use crate::support::{clock, guards};
    let app_data = live.parent().ok_or("SNAPSHOT_FAILED")?;
    let (max, absolute): (String, String) = store.query_row(
        "SELECT max_expires_at,absolute_cap_at FROM support_session_state WHERE session_id=?1 AND status='active'",
        [session], |r| Ok((r.get(0)?, r.get(1)?)),
    ).map_err(|_| "SESSION_ENDED")?;
    let now = clock.now()?;
    if clock::parse(&max).map_err(str::to_string)? <= now
        || clock::parse(&absolute).map_err(str::to_string)? <= now
    {
        return Err("SESSION_ENDED".into());
    }
    ensure_recovery_dirs(app_data)?;
    let pending = pending_restore_dir(&recovery_root_for_app_data(app_data));
    // Never overwrite another manual or support restore intent.
    fs::create_dir(&pending).map_err(|_| "CONCURRENT_OPERATION")?;
    let work = (|| {
        let mut staged = snapshot.clone();
        staged.folder = pending.clone();
        for name in std::iter::once("pos.db").chain(snapshot.files.keys().map(String::as_str)) {
            fs::copy(snapshot.folder.join(name), pending.join(name))
                .map_err(|_| "SNAPSHOT_FAILED")?;
        }
        crate::support::snapshot::verify(&staged)?;
        let intent = SupportPendingRestore {
            snapshot: staged,
            pre_restore: pre_restore.clone(),
            post_change_watermark: pre_restore.full.clone(),
            session_id: session.into(),
            command_id: command.map(str::to_string),
            max_expires_at: max,
            absolute_cap_at: absolute,
            clock,
        };
        if let Some(command) = command {
            let raw: String = store.query_row("SELECT envelope_json FROM support_accepted_commands WHERE command_id=?1 AND session_id=?2 AND started_at IS NOT NULL AND finished_at IS NULL",
                rusqlite::params![command,session], |r| r.get(0)).map_err(guards::error)?;
            let c: crate::support::contracts::Command =
                serde_json::from_str(&raw).map_err(|_| "INVALID_INPUT")?;
            let legacy = c.kind == "breakglass_propose_restore"
                && c.payload["step"] == "execute"
                && c.payload["target"]["snapshot_id"] == snapshot.id;
            let confirmed = c.kind == crate::support::confirmed::KIND
                && c.payload["step"] == "action"
                && c.payload["action"]["action_id"] == "recovery.undo_snapshot.v1"
                && c.payload["action"]["inputs"]["snapshot_id"] == snapshot.id
                && c.payload["founder_confirmed"] == true
                && c.approval.is_none();
            if !legacy && !confirmed {
                return Err("INVALID_INPUT".into());
            }
            let mut result = json!({"command_id":command,"session_id":session,"status":"pending","outcome":"pending",
                "data":{"snapshot":crate::support::snapshot::metadata(store, &pre_restore.id)?,"restore":{"staged":true,"restart_required":true,"restarted":false,"notice_key":"support.restore.notices.staged"}},
                "timings":{"accepted_at":c.server_time,"finished_at":clock::iso(now),"ms":0}});
            if confirmed {
                result["data"] = crate::support::confirmed_restore::data(
                    store,
                    &c,
                    &pre_restore.id,
                    "staged_restart",
                    "pending",
                    true,
                )?;
            }
            result["result_sha256"] = json!(crate::support::contracts::payload_hash(&result));
            let tx = crate::support::db::transaction(store).map_err(guards::error)?;
            crate::support::restore::resume_token(&tx, session, command)?;
            tx.execute("UPDATE support_accepted_commands SET state='restore_staged' WHERE command_id=?1 AND finished_at IS NULL", [command]).map_err(guards::error)?;
            tx.execute("INSERT INTO support_result_outbox VALUES(?1,?2,?3,?4,0) ON CONFLICT(command_id) DO UPDATE SET result_json=excluded.result_json,created_ms=excluded.created_ms,delivered=0", rusqlite::params![command,session,result.to_string(),now]).map_err(guards::error)?;
            tx.commit().map_err(guards::error)?;
        }
        write_support_restore_json(&pending.join(SUPPORT_RESTORE_FILE), &intent)?;
        support_restore_notice(app_data, "staged", None, command)?;
        Ok(())
    })();
    if work.is_err() {
        let _ = fs::remove_dir_all(&pending);
        if let Some(command) = command {
            let _ = store.execute("UPDATE support_session_state SET resume_token=NULL WHERE session_id=?1 AND resume_token=?2", rusqlite::params![session, command]);
        }
    }
    work
}

fn write_support_restore_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let temporary = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)
            .map_err(|_| "SNAPSHOT_FAILED")?;
        file.write_all(&serde_json::to_vec(value).map_err(|_| "SNAPSHOT_FAILED")?)
            .map_err(|_| "SNAPSHOT_FAILED")?;
        file.sync_all().map_err(|_| "SNAPSHOT_FAILED")?;
        drop(file);
        fs::rename(&temporary, path).map_err(|_| "SNAPSHOT_FAILED".to_string())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

fn support_restore_notice(
    app_data: &Path,
    status: &str,
    code: Option<&str>,
    command: Option<&str>,
) -> Result<Value, String> {
    let notice = json!({"id":Uuid::new_v4().to_string(),"status":status,"error_code":code,"command_id":command});
    write_support_restore_json(&app_data.join("support-restore-notice.json"), &notice)?;
    Ok(notice)
}

fn finish_support_restore(
    app_data: &Path,
    pending: &Path,
    intent: &SupportPendingRestore,
    store: &Connection,
    status: &str,
    code: Option<&str>,
) -> Result<Option<Value>, String> {
    use crate::support::{audit_local, guards};
    let mut notice = support_restore_notice(app_data, status, code, intent.command_id.as_deref())?;
    notice["snapshot"] = crate::support::snapshot::metadata(store, &intent.pre_restore.id)?;
    write_support_restore_json(&app_data.join("support-restore-notice.json"), &notice)?;
    let tx = crate::support::db::transaction(store).map_err(guards::error)?;
    if let Some(command) = &intent.command_id {
        tx.execute("UPDATE support_accepted_commands SET state=?1 WHERE command_id=?2 AND finished_at IS NULL", rusqlite::params![if status == "applied" { "restore_swapped" } else { "restore_rolled_back" },command]).map_err(guards::error)?;
    }
    audit_local::append(
        &tx,
        &audit_local::AuditEntry {
            terminal_seq: 0,
            session_id: Some(intent.session_id.clone()),
            command_id: intent.command_id.clone(),
            phase: if status == "applied" {
                "finished"
            } else {
                "refused"
            }
            .into(),
            status: code.map(str::to_string),
            outcome: Some(
                if status == "applied" {
                    "succeeded"
                } else {
                    "rolled_back"
                }
                .into(),
            ),
            input_sha256: None,
            result_sha256: None,
            created_at: Utc::now().to_rfc3339(),
        },
    )
    .map_err(guards::error)?;
    tx.commit().map_err(guards::error)?;
    fs::remove_dir_all(pending).map_err(|_| "SNAPSHOT_FAILED")?;
    Ok(Some(notice))
}

/// Support-only startup branch. No business owner has opened a connection yet.
fn maybe_apply_support_restore<H: PendingRestoreApplyHooks>(
    app_data: &Path,
    pending: &Path,
    hooks: &mut H,
) -> Result<Option<Value>, String> {
    use crate::support::{clock, guards, snapshot};
    let committed = pending.join(SUPPORT_APPLIED_FILE).exists();
    let intent_path = pending.join(if committed {
        SUPPORT_APPLIED_FILE
    } else {
        SUPPORT_RESTORE_FILE
    });
    let raw = fs::read(&intent_path).map_err(|_| "SNAPSHOT_FAILED")?;
    let intent: SupportPendingRestore =
        serde_json::from_slice(&raw).map_err(|_| "SNAPSHOT_FAILED")?;
    if intent.snapshot.folder != pending
        || intent
            .snapshot
            .files
            .keys()
            .any(|name| !["settings.json", "config.json"].contains(&name.as_str()))
    {
        return Err("POLICY_REFUSED".into());
    }
    // support.db is never a swap target, and is opened without running migrations.
    let store = Connection::open_with_flags(
        app_data.join("support.db"),
        OpenFlags::SQLITE_OPEN_READ_WRITE,
    )
    .map_err(guards::error)?;
    let live_path = app_data.join("pos.db");
    if committed {
        return finish_support_restore(app_data, pending, &intent, &store, "applied", None);
    }
    let rollback = pending.join("rollback");
    let names: Vec<&str> = ["pos.db", "pos.db-wal", "pos.db-shm", "pos.db-journal"]
        .into_iter()
        .chain(["settings.json", "config.json"])
        .collect();
    // Recover a process kill during the swap. Only names from the native target
    // set are accepted; never follow paths from a journal or intent.
    if pending.join(SUPPORT_SWAP_FILE).exists() {
        let originals: Vec<String> = serde_json::from_slice(
            &fs::read(pending.join(SUPPORT_SWAP_FILE)).map_err(|_| "SNAPSHOT_FAILED")?,
        )
        .map_err(|_| "SNAPSHOT_FAILED")?;
        if originals.iter().any(|name| !names.contains(&name.as_str()))
            || originals.iter().collect::<HashSet<_>>().len() != originals.len()
        {
            return Err("POLICY_REFUSED".into());
        }
        let moved: Vec<_> = originals
            .iter()
            .filter(|name| rollback.join(name).exists())
            .map(|name| (rollback.join(name), app_data.join(name)))
            .collect();
        let written: Vec<_> = names
            .iter()
            .filter(|name| {
                !originals.iter().any(|original| original == **name) || rollback.join(name).exists()
            })
            .map(|name| app_data.join(name))
            .collect();
        rollback_pending_restore_file_swap(&written, &moved, &rollback, hooks)?;
        return finish_support_restore(
            app_data,
            pending,
            &intent,
            &store,
            "rolled_back",
            Some("SNAPSHOT_FAILED"),
        );
    }
    let checks = (|| -> Result<(), String> {
        let (status, max, absolute): (String,String,String) = store.query_row("SELECT status,max_expires_at,absolute_cap_at FROM support_session_state WHERE session_id=?1", [&intent.session_id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).map_err(|_| "SESSION_ENDED")?;
        let now = intent.clock.now()?;
        for cap in [
            &max,
            &absolute,
            &intent.max_expires_at,
            &intent.absolute_cap_at,
        ] {
            if clock::parse(cap).map_err(str::to_string)? <= now {
                return Err("SESSION_ENDED".into());
            }
        }
        if status != "active" {
            return Err("SESSION_ENDED".into());
        }
        if intent.snapshot.folder != pending
            || snapshot::newest(&store)?.as_deref() != Some(&intent.pre_restore.id)
            || intent.snapshot.version != env!("CARGO_PKG_VERSION")
        {
            return Err("POLICY_REFUSED".into());
        }
        let live = Connection::open_with_flags(&live_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(guards::error)?;
        if intent.snapshot.versions != json!({"main":snapshot::schema_version(&live)?}) {
            return Err("POLICY_REFUSED".into());
        }
        if snapshot::watermarks(&live)?.0 != intent.post_change_watermark {
            return Err("RESTORE_WOULD_LOSE_SALES".into());
        }
        let mut files = BTreeMap::new();
        for name in ["settings.json", "config.json"] {
            if app_data.join(name).exists() {
                files.insert(
                    name.to_string(),
                    crate::support::contracts::sha256(
                        &fs::read(app_data.join(name)).map_err(|_| "SNAPSHOT_FAILED")?,
                    ),
                );
            }
        }
        if files != intent.pre_restore.files {
            return Err("RESTORE_WOULD_LOSE_SALES".into());
        }
        snapshot::verify(&intent.snapshot)?;
        // The support action itself can record a payment or close a drawer.
        // Its post-change watermark already includes that unsent work.
        let before = &intent.snapshot.full;
        let after = &intent.post_change_watermark;
        if before["orders"]["count"] != after["orders"]["count"]
            || [
                "staff_shifts",
                "cash_drawer_sessions",
                "order_payments",
                "payment_adjustments",
                "staff_payments",
                "shift_expenses",
                "driver_earnings",
                "staff_order_cash_returns",
                "z_reports",
            ]
            .iter()
            .any(|&table| before[table] != after[table])
        {
            crate::core_helpers::ensure_no_unsent_money(&live)
                .map_err(|_| "RESTORE_WOULD_LOSE_SALES")?;
        }
        hooks.after_staged_validation(&pending.join("pos.db"))?;
        Ok(())
    })();
    if let Err(code) = checks {
        return finish_support_restore(
            app_data,
            pending,
            &intent,
            &store,
            if code == "SESSION_ENDED" {
                "expired"
            } else {
                "refused"
            },
            Some(&code),
        );
    }
    fs::create_dir(&rollback).map_err(|_| "SNAPSHOT_FAILED")?;
    let originals: Vec<_> = names
        .iter()
        .filter(|name| app_data.join(name).exists())
        .collect();
    write_support_restore_json(&pending.join(SUPPORT_SWAP_FILE), &originals)?;
    let mut moved = Vec::new();
    let mut written = Vec::new();
    let swap = (|| -> Result<(), String> {
        for (index, name) in names.iter().enumerate() {
            let target = app_data.join(name);
            if target.exists() {
                let backup = rollback.join(name);
                hooks.before_live_file_move(index, &target, &backup)?;
                fs::rename(&target, &backup).map_err(|_| "SNAPSHOT_FAILED")?;
                moved.push((backup, target));
            }
        }
        written.extend(names.iter().map(|name| app_data.join(name)));
        for name in
            std::iter::once("pos.db").chain(intent.snapshot.files.keys().map(String::as_str))
        {
            fs::copy(pending.join(name), app_data.join(name)).map_err(|_| "SNAPSHOT_FAILED")?;
        }
        let mut final_snapshot = intent.snapshot.clone();
        final_snapshot.folder = app_data.to_path_buf();
        snapshot::verify(&final_snapshot)?;
        hooks.before_marker_commit(&pending.join(SUPPORT_RESTORE_FILE))?;
        // Reconcile only support-owned copies; no replay or financial mutation.
        let live = Connection::open_with_flags(&live_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(guards::error)?;
        crate::support::quarantine::recover(&store, &live)?;
        fs::rename(
            pending.join(SUPPORT_RESTORE_FILE),
            pending.join(SUPPORT_APPLIED_FILE),
        )
        .map_err(|_| "SNAPSHOT_FAILED")?;
        Ok(())
    })();
    if swap.is_err() {
        rollback_pending_restore_file_swap(&written, &moved, &rollback, hooks)?;
        return finish_support_restore(
            app_data,
            pending,
            &intent,
            &store,
            "rolled_back",
            Some("SNAPSHOT_FAILED"),
        );
    }
    store
        .execute(
            "UPDATE support_snapshots SET post_change_watermark_json=?1 WHERE id=?2",
            rusqlite::params![intent.snapshot.full.to_string(), intent.pre_restore.id],
        )
        .map_err(guards::error)?;
    finish_support_restore(app_data, pending, &intent, &store, "applied", None)
}

pub(crate) fn maybe_apply_pending_restore(app_data_dir: &Path) -> Result<Option<Value>, String> {
    let mut hooks = NoopPendingRestoreApplyHooks;
    maybe_apply_pending_restore_with_hooks(app_data_dir, &mut hooks)
}

fn verify_restore_material(
    conn: &Connection,
    path: &Path,
    point_id: &str,
    subject: &str,
) -> Result<Option<crate::repairs::RepairRecoveryMaterial>, String> {
    if !connection_contains_native_repair_data(conn)?
        && !path
            .with_file_name(crate::repairs::RECOVERY_MATERIAL_FILE)
            .is_file()
    {
        return Ok(None);
    }
    crate::repairs::verify_recovery_material(path, point_id)
        .map(Some)
        .map_err(|_| format!("REPAIR_RECOVERY_RESTORE_BLOCKED: {subject}"))
}

fn protect_live_data(
    conn: &Connection,
    material: Option<&crate::repairs::RepairRecoveryMaterial>,
) -> Result<(), String> {
    if connection_contains_native_repair_data(conn)? {
        // A reconnected till can have a fresh clean cache under a new key.
        // It gets its own protected pre-restore copy before replacement.
        if material.is_none()
            || !crate::repairs::recovery_material_available()?
            || crate::repairs::has_quarantined_repair_work(conn)?
        {
            return Err("REPAIR_RECOVERY_RESTORE_BLOCKED: current database".into());
        }
    }
    if crate::commands::settings::read_terminal_connection_rebind_markers(conn)?
        || crate::storage::read_repair_transition_journal()?.is_some()
        || crate::repairs::operational_clear_transition_pending()?
    {
        return Err("TERMINAL_TRANSITION_CONFLICT".into());
    }
    crate::core_helpers::ensure_no_unsent_money(conn)
        .map_err(|_| "RESTORE_WOULD_LOSE_SALES".to_string())
}

fn verify_snapshot_binding(conn: &Connection, point: &RecoveryPointMetadata) -> Result<(), String> {
    if crate::commands::settings::read_terminal_connection_rebind_markers(conn)? {
        return crate::commands::settings::validate_restored_clear(conn);
    }
    let ids = [
        ("organization_id", point.organization_id.as_deref()),
        ("branch_id", point.branch_id.as_deref()),
        ("terminal_id", point.terminal_id.as_deref()),
    ];
    if point.kind == RecoveryPointKind::PreClearOperationalData
        || ids.iter().all(|(_, value)| value.is_some())
        || db::read_setting_strict(conn, "terminal", "organization_id")?.is_some()
        || db::read_setting_strict(conn, "terminal", "branch_id")?.is_some()
    {
        if crate::commands::settings::current_access_binding_digest()?.is_none() {
            return Err("TERMINAL_MANAGED_TUPLE_MISSING".into());
        }
        for (key, recorded) in ids {
            let current =
                storage::get_credential_strict(key)?.ok_or("TERMINAL_MANAGED_TUPLE_MISSING")?;
            let mirror = db::read_setting_strict(conn, "terminal", key)?;
            if current.trim().is_empty()
                || recorded != Some(current.trim())
                || mirror
                    .as_deref()
                    .is_some_and(|value| value.trim() != current.trim())
            {
                return Err("TERMINAL_TRANSITION_CONFLICT".into());
            }
        }
        if let Some(url) = db::read_setting_strict(conn, "terminal", "admin_dashboard_url")? {
            let current = storage::get_credential_strict("admin_dashboard_url")?
                .ok_or("TERMINAL_MANAGED_TUPLE_MISSING")?;
            if crate::api::normalize_admin_url(&url) != crate::api::normalize_admin_url(&current) {
                return Err("TERMINAL_TRANSITION_CONFLICT".into());
            }
        }
    }
    Ok(())
}

// The database swap is already committed. A keyring failure must retry only
// publication of the protected material, never replacement of newer sales.
fn finish_private_restore(
    pending_dir: &Path,
    app_data_dir: &Path,
    pending: &PendingRestoreMetadata,
) -> Result<(), String> {
    let path = validate_exact_pending_restore_file(
        pending_dir,
        &pending.staged_snapshot_path,
        SNAPSHOT_FILE_NAME,
        "snapshot",
    )?;
    crate::repairs::verify_recovery_material(&path, &pending.point_id)?
        .install(pending_dir, app_data_dir)?;
    fs::remove_file(pending_dir.join(APPLIED_RESTORE_FILE_NAME))
        .map_err(|e| format!("finish private restore: {e}"))
}

fn maybe_apply_pending_restore_with_hooks<H: PendingRestoreApplyHooks>(
    app_data_dir: &Path,
    hooks: &mut H,
) -> Result<Option<Value>, String> {
    let _support_critical = crate::support::critical_op::begin_critical(
        crate::support::critical_op::CriticalKind::Restore,
    );
    ensure_recovery_dirs(app_data_dir)?;
    let root = recovery_root_for_app_data(app_data_dir);
    let pending_dir = pending_restore_dir(&root);
    if pending_dir.join(SUPPORT_RESTORE_FILE).exists()
        || pending_dir.join(SUPPORT_APPLIED_FILE).exists()
    {
        return maybe_apply_support_restore(app_data_dir, &pending_dir, hooks);
    }
    let restore_file = pending_dir.join(RESTORE_FILE_NAME);
    if !restore_file.exists() {
        let applied = pending_dir.join(APPLIED_RESTORE_FILE_NAME);
        if applied.is_file() {
            let raw = fs::read(&applied).map_err(|e| format!("read applied restore: {e}"))?;
            let pending: PendingRestoreMetadata =
                serde_json::from_slice(&raw).map_err(|e| format!("parse applied restore: {e}"))?;
            if pending.private_repairs {
                finish_private_restore(&pending_dir, app_data_dir, &pending).inspect_err(|_| {
                    crate::repairs::latch_startup_repair_maintenance_failure();
                })?;
                fs::remove_dir_all(&pending_dir)
                    .map_err(|e| format!("clean applied restore: {e}"))?;
            }
        }
        return Ok(None);
    }

    let raw =
        fs::read_to_string(&restore_file).map_err(|e| format!("read pending restore: {e}"))?;
    let staged: PendingRestoreMetadata =
        serde_json::from_str(&raw).map_err(|e| format!("parse pending restore: {e}"))?;

    let staged_snapshot = validate_exact_pending_restore_file(
        &pending_dir,
        &staged.staged_snapshot_path,
        SNAPSHOT_FILE_NAME,
        "snapshot",
    )?;
    let staged_wal = validate_optional_pending_restore_file(
        &pending_dir,
        staged.staged_wal_path.as_deref(),
        SNAPSHOT_WAL_FILE_NAME,
        "wal",
    )?;
    let staged_shm = validate_optional_pending_restore_file(
        &pending_dir,
        staged.staged_shm_path.as_deref(),
        SNAPSHOT_SHM_FILE_NAME,
        "shm",
    )?;

    let db_path = app_data_dir.join("pos.db");
    let wal_path = app_data_dir.join("pos.db-wal");
    let shm_path = app_data_dir.join("pos.db-shm");
    let rollback_dir = pending_dir.join("rollback");

    let staged_conn = open_snapshot_connection(&staged_snapshot)
        .map_err(|_| "REPAIR_RECOVERY_RESTORE_BLOCKED: staged database".to_string())?;
    let material = verify_restore_material(
        &staged_conn,
        &staged_snapshot,
        &staged.point_id,
        "staged database",
    )?;
    if material.is_some() != staged.private_repairs {
        return Err("REPAIR_RECOVERY_RESTORE_BLOCKED: staged database".into());
    }
    verify_snapshot_binding(&staged_conn, &staged.metadata)?;
    drop(staged_conn);
    if db_path.exists() {
        let current_conn = open_snapshot_connection(&db_path).map_err(|error| {
            format!(
                "REPAIR_RECOVERY_RESTORE_BLOCKED: could not open current database for native repair verification: {error}"
            )
        })?;
        if let Err(error) = protect_live_data(&current_conn, material.as_ref()) {
            // A later sync must never silently re-authorize a refused replacement.
            fs::rename(&restore_file, pending_dir.join("restore.cancelled.json"))
                .map_err(|e| format!("cancel refused restore: {e}"))?;
            return Err(error);
        }
    }
    hooks.after_staged_validation(&staged_snapshot)?;

    if rollback_dir.exists() {
        return Err(format!(
            "RECOVERY_RESTORE_ROLLBACK_PENDING: unresolved rollback artifacts exist at {}",
            rollback_dir.display()
        ));
    }
    fs::create_dir_all(&rollback_dir).map_err(|e| format!("create restore rollback dir: {e}"))?;

    let mut moved_files: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut written_targets = Vec::new();
    let apply_result = (|| -> Result<(), String> {
        for (move_index, path) in [&db_path, &wal_path, &shm_path].into_iter().enumerate() {
            if path.exists() {
                let file_name = path
                    .file_name()
                    .map(PathBuf::from)
                    .ok_or_else(|| format!("invalid database path: {}", path.display()))?;
                let backup_path = rollback_dir.join(file_name);
                hooks.before_live_file_move(move_index, path, &backup_path)?;
                fs::rename(path, &backup_path)
                    .map_err(|e| format!("move existing database file {}: {e}", path.display()))?;
                moved_files.push((backup_path, path.to_path_buf()));
            }
        }

        // SQLite may create sidecars while the restored database is opened for
        // verification or print-job cancellation, even when none were staged.
        // Treat the entire target set as apply-owned once all original moves
        // have completed so rollback never mixes restored sidecars with the
        // original database.
        written_targets.extend([db_path.clone(), wal_path.clone(), shm_path.clone()]);
        fs::copy(&staged_snapshot, &db_path)
            .map_err(|e| format!("restore snapshot database file: {e}"))?;
        if let Some(source) = staged_wal.as_deref() {
            fs::copy(source, &wal_path).map_err(|e| format!("restore snapshot wal file: {e}"))?;
        }
        if let Some(source) = staged_shm.as_deref() {
            fs::copy(source, &shm_path).map_err(|e| format!("restore snapshot shm file: {e}"))?;
        }

        let final_conn = open_snapshot_connection(&db_path).map_err(|error| {
            format!(
                "REPAIR_RECOVERY_RESTORE_BLOCKED: could not open final restored database for native repair verification: {error}"
            )
        })?;
        if let Some(saved) = material.as_ref() {
            saved.verify_database(&db_path)?;
        } else {
            ensure_no_native_repair_data(
                &final_conn,
                "REPAIR_RECOVERY_RESTORE_BLOCKED",
                "final restored database",
            )?;
        }
        verify_snapshot_binding(&final_conn, &staged.metadata)?;
        let historical_clear =
            crate::commands::settings::read_terminal_connection_rebind_markers(&final_conn)?;
        drop(final_conn);
        if historical_clear {
            let restored = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
                .map_err(|e| format!("open restored database: {e}"))?;
            crate::commands::settings::reconcile_restored_clear(&restored)?;
        }

        let cancelled_jobs = cancel_replayable_restored_print_jobs(&db_path)?;
        if cancelled_jobs > 0 {
            info!(
                cancelled_jobs,
                point_id = %staged.point_id,
                "Cancelled replayable print jobs on restored snapshot"
            );
        }
        hooks.before_marker_commit(&restore_file)?;
        let applied_marker = pending_dir.join(APPLIED_RESTORE_FILE_NAME);
        if applied_marker.exists() {
            return Err(format!(
                "RECOVERY_RESTORE_MARKER_COMMIT_FAILED: applied marker already exists at {}",
                applied_marker.display()
            ));
        }
        fs::rename(&restore_file, &applied_marker)
            .map_err(|e| format!("RECOVERY_RESTORE_MARKER_COMMIT_FAILED: {e}"))?;
        Ok(())
    })();

    if let Err(error) = apply_result {
        return Err(restore_failure_with_rollback(
            error,
            &written_targets,
            &moved_files,
            &rollback_dir,
            hooks,
        ));
    }

    if staged.private_repairs {
        finish_private_restore(&pending_dir, app_data_dir, &staged).inspect_err(|_| {
            crate::repairs::latch_startup_repair_maintenance_failure();
        })?;
    }
    hooks
        .before_committed_cleanup(&pending_dir)
        .map_err(|error| format!("RECOVERY_RESTORE_APPLIED_CLEANUP_FAILED: {error}"))?;
    fs::remove_dir_all(&pending_dir)
        .map_err(|error| format!("RECOVERY_RESTORE_APPLIED_CLEANUP_FAILED: {error}"))?;

    Ok(Some(json!({
        "success": true,
        "pointId": staged.point_id,
        "createdAt": staged.created_at,
        "cancelledPrintReplayJobs": true,
    })))
}

pub(crate) fn create_manual_snapshot(db: &db::DbState) -> Result<RecoveryPointMetadata, String> {
    create_snapshot_for_db(db, RecoveryPointKind::Manual)
}

pub(crate) fn create_pre_recovery_action_snapshot(
    db: &db::DbState,
) -> Result<RecoveryPointMetadata, String> {
    create_snapshot_for_db(db, RecoveryPointKind::PreRecoveryAction)
}

/// Copy the WAL through its own read connection so a whole-database snapshot
/// does not hold the payment and checkout writer mutex.
pub(crate) fn create_health_pre_action_snapshot(
    db: &db::DbState,
) -> Result<RecoveryPointMetadata, String> {
    let permit = crate::support::critical_op::global()
        .try_begin_support_attributed(false, None)
        .map_err(crate::support::critical_op::attributed_refusal)?;
    let conn = crate::order_notice_recovery::observer_connection(&db.db_path, false)
        .map_err(|_| "SNAPSHOT_FAILED")?;
    permit.guard_connection(
        &conn,
        std::time::Instant::now() + std::time::Duration::from_secs(30),
    )?;
    let isolated = db::DbState {
        conn: std::sync::Mutex::new(conn),
        db_path: db.db_path.clone(),
    };
    let snapshot = create_pre_recovery_action_snapshot(&isolated);
    if let Some(kind) = permit.preempted_by() {
        return Err(kind.preemption_error());
    }
    if permit.is_cancelled() {
        return Err("PREEMPTED_BY_CRITICAL_OPERATION".into());
    }
    snapshot
}

pub(crate) fn snapshot_before_destructive_action(
    db: &db::DbState,
    kind: RecoveryPointKind,
) -> Result<RecoveryPointMetadata, String> {
    if kind == RecoveryPointKind::PreClearOperationalData {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        crate::core_helpers::ensure_no_unsent_money(&conn)?;
    }
    create_snapshot_for_db(db, kind)
}

pub(crate) fn preflight_snapshot_before_destructive_action(
    db: &db::DbState,
    kind: RecoveryPointKind,
) -> Result<DestructiveSnapshotDecision, String> {
    if kind == RecoveryPointKind::PreEmergencyReset {
        let conn = db.conn.lock().map_err(|error| {
            format!("REPAIR_RECOVERY_PREFLIGHT_FAILED: could not lock current database: {error}")
        })?;
        if connection_contains_native_repair_data(&conn).map_err(|error| {
            format!(
                "REPAIR_RECOVERY_PREFLIGHT_FAILED: could not verify native repair data in current database: {error}"
            )
        })? {
            return Ok(DestructiveSnapshotDecision::SkippedNativeRepairState);
        }
    }

    snapshot_before_destructive_action(db, kind).map(|_| DestructiveSnapshotDecision::Created)
}

pub(crate) fn maybe_create_scheduled_snapshot(
    db: &db::DbState,
) -> Result<Option<RecoveryPointMetadata>, String> {
    let reader = open_snapshot_connection(&db.db_path)?;
    let current_fingerprint = compute_operational_fingerprint(&reader)?;

    let points = list_recovery_points(db)?;
    if let Some(latest) = points.first() {
        if latest.fingerprint == current_fingerprint {
            return Ok(None);
        }
    }

    let point = create_snapshot_for_db(db, RecoveryPointKind::Scheduled)?;
    Ok(Some(point))
}

pub(crate) fn create_pre_migration_snapshot(
    db_path: &Path,
    conn: &Connection,
) -> Result<Option<RecoveryPointMetadata>, String> {
    if !db_path.exists() {
        return Ok(None);
    }

    let app_data_dir = db_path
        .parent()
        .ok_or_else(|| "database path does not have a parent directory".to_string())?;
    let root = recovery_root_for_app_data(app_data_dir);

    let point = create_snapshot_from_connection(
        conn,
        db_path,
        RecoveryPointKind::PreMigration,
        points_dir(&root),
        None,
    )?;

    prune_recovery_points(&root)?;
    Ok(Some(point))
}

pub(crate) fn quarantine_database_files(
    app_data_dir: &Path,
    db_path: &Path,
    reason: &str,
) -> Result<Option<RecoveryPointMetadata>, String> {
    let wal_path = app_data_dir.join("pos.db-wal");
    let shm_path = app_data_dir.join("pos.db-shm");
    let has_wal = wal_path
        .try_exists()
        .map_err(|e| format!("inspect database WAL: {e}"))?;
    let has_shm = shm_path
        .try_exists()
        .map_err(|e| format!("inspect database SHM: {e}"))?;
    if !db_path.try_exists().map_err(|e| e.to_string())? && !has_wal && !has_shm {
        return Ok(None);
    }

    ensure_recovery_dirs(app_data_dir)?;
    let root = recovery_root_for_app_data(app_data_dir);
    let id = Uuid::new_v4().to_string();
    let created_at = Utc::now().to_rfc3339();
    let dir_name = format!(
        "{}-{}-{}",
        Utc::now().format("%Y%m%d_%H%M%S"),
        RecoveryPointKind::QuarantinedOpenFailure.as_str(),
        &id
    );
    // A corrupt database cannot prove that all its receipts were sent.
    let final_dir = quarantine_dir(&root).join(dir_name);
    fs::create_dir(&final_dir).map_err(|e| format!("create quarantine directory: {e}"))?;
    let snapshot = final_dir.join(SNAPSHOT_FILE_NAME);
    let wal = final_dir.join(SNAPSHOT_WAL_FILE_NAME);
    let shm = final_dir.join(SNAPSHOT_SHM_FILE_NAME);
    let metadata = build_storage_only_metadata(
        db_path,
        RecoveryPointKind::QuarantinedOpenFailure,
        &id,
        &created_at,
        &final_dir,
        &snapshot,
        has_wal.then_some(wal.as_path()),
        has_shm.then_some(shm.as_path()),
        Some(reason.to_string()),
        fs::metadata(db_path).map(|m| m.len()).unwrap_or(0),
    );
    let manifest = final_dir.join(METADATA_FILE_NAME);
    write_json_file(&manifest, &metadata)?;
    fs::OpenOptions::new()
        .write(true)
        .open(&manifest)
        .and_then(|file| file.sync_all())
        .map_err(|e| format!("save quarantine metadata: {e}"))?;
    // Move the primary last, so an inaccessible sidecar cannot leave an empty till.
    let mut moved = Vec::new();
    for (source, target, present) in [
        (wal_path.as_path(), &wal, has_wal),
        (shm_path.as_path(), &shm, has_shm),
        (db_path, &snapshot, true),
    ] {
        if !present {
            continue;
        }
        if let Err(error) = fs::rename(source, target) {
            for (original, saved) in moved.into_iter().rev() {
                fs::rename(saved, original)
                    .map_err(|e| format!("restore quarantine sidecar: {e}"))?;
            }
            return Err(format!("move database into quarantine: {error}"));
        }
        moved.push((source, target));
    }

    Ok(Some(metadata))
}

pub(crate) fn list_recovery_points(db: &db::DbState) -> Result<Vec<RecoveryPointMetadata>, String> {
    let root = recovery_root_for_db(db);
    load_recovery_points(&root)
}

pub(crate) fn export_current_bundle(db: &db::DbState) -> Result<RecoveryExportResponse, String> {
    {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        ensure_no_native_repair_data(&conn, "REPAIR_RECOVERY_EXPORT_BLOCKED", "current database")?;
    }

    let root = recovery_root_for_db(db);
    let exports_root = exports_dir(&root);
    let temp_export_dir = exports_root.join(format!(".tmp-current-{}", Uuid::new_v4()));
    let temp_snapshot_path = temp_export_dir.join(SNAPSHOT_FILE_NAME);
    let final_zip = exports_root.join(format!(
        "thesmall-pos-recovery-current-{}.zip",
        Utc::now().format("%Y%m%d_%H%M%S")
    ));
    let mut artifacts = RecoveryExportArtifacts::new(
        root,
        exports_root.clone(),
        temp_export_dir.clone(),
        final_zip.clone(),
    );
    fs::create_dir_all(&exports_root).map_err(|e| format!("create recovery exports dir: {e}"))?;
    fs::create_dir_all(&temp_export_dir)
        .map_err(|e| format!("create temporary export dir: {e}"))?;

    {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        vacuum_into_snapshot(&conn, &temp_snapshot_path)?;
    }

    let snapshot_conn = open_snapshot_connection(&temp_snapshot_path)?;
    ensure_no_native_repair_data(
        &snapshot_conn,
        "REPAIR_RECOVERY_EXPORT_BLOCKED",
        "export snapshot",
    )?;
    let metadata = build_metadata_from_connection(
        &snapshot_conn,
        &db.db_path,
        RecoveryPointKind::Manual,
        "current-export",
        &temp_export_dir,
        &temp_snapshot_path,
        None,
        None,
        None,
        fs::metadata(&temp_snapshot_path)
            .map(|meta| meta.len())
            .unwrap_or(0),
    )?;
    write_export_bundle(&snapshot_conn, &metadata, &temp_snapshot_path, &final_zip)?;
    artifacts.keep_final_zip();

    Ok(RecoveryExportResponse {
        success: true,
        path: final_zip.to_string_lossy().to_string(),
        export_kind: "current".to_string(),
        point_id: None,
    })
}

pub(crate) fn export_recovery_point(
    db: &db::DbState,
    point_id: &str,
) -> Result<RecoveryExportResponse, String> {
    let root = recovery_root_for_db(db);
    let point = load_recovery_point_by_id(&root, point_id)?
        .ok_or_else(|| format!("Recovery point not found: {point_id}"))?;
    let exports_root = exports_dir(&root);
    fs::create_dir_all(&exports_root).map_err(|e| format!("create recovery exports dir: {e}"))?;

    let snapshot_path = PathBuf::from(&point.snapshot_path);
    if snapshot_path
        .with_file_name(crate::repairs::RECOVERY_MATERIAL_FILE)
        .is_file()
    {
        return Err("REPAIR_RECOVERY_EXPORT_BLOCKED".into());
    }
    let snapshot_conn = open_snapshot_connection(&snapshot_path)?;
    match connection_contains_native_repair_data(&snapshot_conn) {
        Ok(false) => {}
        Ok(true) => {
            return Err(
                "REPAIR_RECOVERY_EXPORT_BLOCKED: native repair data requires the repair-safe recovery flow"
                    .to_string(),
            );
        }
        Err(error) => {
            return Err(format!(
                "REPAIR_RECOVERY_EXPORT_BLOCKED: could not verify native repair data: {error}"
            ));
        }
    }
    let final_zip = exports_root.join(format!(
        "thesmall-pos-recovery-{}-{}.zip",
        point.id,
        Utc::now().format("%Y%m%d_%H%M%S")
    ));
    write_export_bundle(&snapshot_conn, &point, &snapshot_path, &final_zip)?;

    Ok(RecoveryExportResponse {
        success: true,
        path: final_zip.to_string_lossy().to_string(),
        export_kind: "point".to_string(),
        point_id: Some(point.id),
    })
}

pub(crate) fn stage_restore_from_point(
    db: &db::DbState,
    point_id: &str,
) -> Result<RecoveryRestoreResponse, String> {
    let _support_critical = crate::support::critical_op::begin_critical(
        crate::support::critical_op::CriticalKind::Restore,
    );
    stage_restore_from_point_with_target_validated_hook(db, point_id, || {})
}

fn stage_restore_from_point_with_target_validated_hook<F>(
    db: &db::DbState,
    point_id: &str,
    after_target_validation: F,
) -> Result<RecoveryRestoreResponse, String>
where
    F: FnOnce(),
{
    let root = recovery_root_for_db(db);
    let point = load_recovery_point_by_id(&root, point_id)?
        .ok_or_else(|| format!("Recovery point not found: {point_id}"))?;

    let target_snapshot_path = PathBuf::from(&point.snapshot_path);
    let target_snapshot_conn = open_snapshot_connection(&target_snapshot_path)?;
    let material = verify_restore_material(
        &target_snapshot_conn,
        &target_snapshot_path,
        &point.id,
        "target database",
    )?;
    verify_snapshot_binding(&target_snapshot_conn, &point)?;
    drop(target_snapshot_conn);
    validate_restore_point(db, &point)?;

    // Keep file copies and attachment verification off the checkout connection.
    let pre_restore = {
        let conn = open_snapshot_connection(&db.db_path)?;
        protect_live_data(&conn, material.as_ref())?;

        let app_data_dir = db
            .db_path
            .parent()
            .ok_or_else(|| "database path does not have a parent directory".to_string())?;
        ensure_recovery_dirs(app_data_dir)?;
        let pre_restore = create_snapshot_from_connection(
            &conn,
            &db.db_path,
            RecoveryPointKind::PreRestore,
            points_dir(&root),
            None,
        )?;

        drop(conn);
        let destination = pending_restore_dir(&root);
        let pending_dir = points_dir(&root).join(format!(".tmp-restore-{}", Uuid::new_v4()));
        let mut artifacts = PendingRestoreStagingArtifacts::new(
            pending_dir.clone(),
            PathBuf::from(&pre_restore.path),
        );
        after_target_validation();
        fs::create_dir(&pending_dir).map_err(|e| format!("create pending restore dir: {e}"))?;
        artifacts.mark_pending_dir_owned();

        let staged_snapshot_path = pending_dir.join(SNAPSHOT_FILE_NAME);
        fs::copy(PathBuf::from(&point.snapshot_path), &staged_snapshot_path)
            .map_err(|e| format!("stage restore snapshot: {e}"))?;

        let staged_wal_path = if let Some(path) = point.wal_path.as_deref() {
            let source = PathBuf::from(path);
            if source.exists() {
                let staged = pending_dir.join(SNAPSHOT_WAL_FILE_NAME);
                fs::copy(&source, &staged).map_err(|e| format!("stage restore wal: {e}"))?;
                Some(
                    destination
                        .join(SNAPSHOT_WAL_FILE_NAME)
                        .to_string_lossy()
                        .to_string(),
                )
            } else {
                None
            }
        } else {
            None
        };

        let staged_shm_path = if let Some(path) = point.shm_path.as_deref() {
            let source = PathBuf::from(path);
            if source.exists() {
                let staged = pending_dir.join(SNAPSHOT_SHM_FILE_NAME);
                fs::copy(&source, &staged).map_err(|e| format!("stage restore shm: {e}"))?;
                Some(
                    destination
                        .join(SNAPSHOT_SHM_FILE_NAME)
                        .to_string_lossy()
                        .to_string(),
                )
            } else {
                None
            }
        } else {
            None
        };

        let staged_snapshot_conn = open_snapshot_connection(&staged_snapshot_path).map_err(|error| {
            format!(
                "REPAIR_RECOVERY_RESTORE_BLOCKED: could not open exact staged database for native repair verification: {error}"
            )
        })?;
        if let Some(saved) = material.as_ref() {
            saved.stage(
                target_snapshot_path
                    .parent()
                    .ok_or("Invalid recovery path")?,
                &pending_dir,
            )?;
            saved.verify_database(&staged_snapshot_path)?;
            crate::repairs::verify_recovery_material(&staged_snapshot_path, &point.id)?;
        } else {
            ensure_no_native_repair_data(
                &staged_snapshot_conn,
                "REPAIR_RECOVERY_RESTORE_BLOCKED",
                "exact staged database",
            )?;
        }
        verify_snapshot_binding(&staged_snapshot_conn, &point)?;
        drop(staged_snapshot_conn);

        let pending = PendingRestoreMetadata {
            point_id: point.id.clone(),
            private_repairs: material.is_some(),
            created_at: Utc::now().to_rfc3339(),
            staged_snapshot_path: destination
                .join(SNAPSHOT_FILE_NAME)
                .to_string_lossy()
                .to_string(),
            staged_wal_path,
            staged_shm_path,
            metadata: point.clone(),
        };
        write_json_file(&pending_dir.join(RESTORE_FILE_NAME), &pending)?;
        prune_recovery_points(&root)?;

        // Serialize only the final live check and publication. A later sale is
        // checked again at startup before any live file moves.
        let live = db.conn.lock().map_err(|e| e.to_string())?;
        protect_live_data(&live, material.as_ref())?;
        if destination.exists() {
            if destination.join(APPLIED_RESTORE_FILE_NAME).exists()
                || destination.join(SUPPORT_RESTORE_FILE).exists()
                || destination.join(SUPPORT_APPLIED_FILE).exists()
                || destination.join("rollback").exists()
                || !(destination.join(RESTORE_FILE_NAME).is_file()
                    || destination.join("restore.cancelled.json").is_file())
            {
                return Err("RECOVERY_RESTORE_ROLLBACK_PENDING".into());
            }
            fs::remove_dir_all(&destination)
                .map_err(|e| format!("remove existing pending restore dir: {e}"))?;
        }
        fs::rename(&pending_dir, &destination)
            .map_err(|e| format!("publish pending restore: {e}"))?;
        artifacts.keep();
        pre_restore
    };

    Ok(RecoveryRestoreResponse {
        success: true,
        staged: true,
        restart_required: true,
        point_id: point.id,
        pre_restore_point_id: Some(pre_restore.id),
        message: "Recovery restore staged. Restart the app to apply it. Restored print jobs will be cancelled and will not replay automatically.".into(),
    })
}

fn create_snapshot_for_db(
    db: &db::DbState,
    kind: RecoveryPointKind,
) -> Result<RecoveryPointMetadata, String> {
    let app_data_dir = db
        .db_path
        .parent()
        .ok_or_else(|| "database path does not have a parent directory".to_string())?;
    let root = recovery_root_for_app_data(app_data_dir);
    let capture = |conn: &Connection| {
        create_snapshot_from_connection(conn, &db.db_path, kind, points_dir(&root), None)
    };
    let point = if matches!(
        kind,
        RecoveryPointKind::Scheduled
            | RecoveryPointKind::Manual
            | RecoveryPointKind::PreClearOperationalData
    ) {
        // VACUUM reads a consistent WAL snapshot without holding the checkout mutex.
        capture(&open_snapshot_connection(&db.db_path)?)?
    } else {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        capture(&conn)?
    };
    prune_recovery_points(&root)?;
    Ok(point)
}

fn create_snapshot_from_connection(
    conn: &Connection,
    db_path: &Path,
    kind: RecoveryPointKind,
    output_dir: PathBuf,
    error: Option<String>,
) -> Result<RecoveryPointMetadata, String> {
    if kind != RecoveryPointKind::PreFactoryReset
        && connection_contains_native_repair_data(conn)
            .map_err(|error| format!("could not verify native repair data: {error}"))?
        && (kind == RecoveryPointKind::PreEmergencyReset
            || !crate::repairs::recovery_material_available()?)
    {
        return Err("REPAIR_RECOVERY_SNAPSHOT_BLOCKED".into());
    }
    fs::create_dir_all(&output_dir).map_err(|e| format!("create recovery output dir: {e}"))?;
    let layout = build_snapshot_layout(&output_dir, kind);
    fs::create_dir_all(&layout.temp_dir).map_err(|e| format!("create recovery temp dir: {e}"))?;
    vacuum_into_snapshot(conn, &layout.temp_snapshot_path)?;

    let snapshot_size = fs::metadata(&layout.temp_snapshot_path)
        .map(|meta| meta.len())
        .unwrap_or(0);
    // Derive all evidence from the bytes copied, even if the live till kept writing.
    let saved = open_snapshot_connection(&layout.temp_snapshot_path)?;
    let metadata = build_metadata_from_connection(
        &saved,
        db_path,
        kind,
        layout
            .final_dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default(),
        &layout.final_dir,
        &layout.final_snapshot_path,
        None,
        None,
        error,
        snapshot_size,
    )?;
    if kind != RecoveryPointKind::PreFactoryReset && connection_contains_native_repair_data(&saved)?
    {
        crate::repairs::save_recovery_material(
            &saved,
            db_path,
            &layout.temp_snapshot_path,
            &metadata.id,
        )?;
    }
    drop(saved);

    write_json_file(&layout.temp_dir.join(METADATA_FILE_NAME), &metadata)?;
    fs::rename(
        &layout.temp_snapshot_path,
        layout.temp_dir.join(SNAPSHOT_FILE_NAME),
    )
    .map_err(|e| format!("finalize recovery snapshot file: {e}"))?;
    fs::rename(&layout.temp_dir, &layout.final_dir)
        .map_err(|e| format!("finalize recovery snapshot directory: {e}"))?;

    Ok(metadata)
}

fn build_snapshot_layout(output_dir: &Path, kind: RecoveryPointKind) -> SnapshotLayout {
    let id = Uuid::new_v4().to_string();
    let dir_name = format!(
        "{}-{}-{}",
        Utc::now().format("%Y%m%d_%H%M%S"),
        kind.as_str(),
        &id
    );
    let temp_dir = output_dir.join(format!(".tmp-{dir_name}"));
    let final_dir = output_dir.join(&dir_name);
    SnapshotLayout {
        temp_snapshot_path: temp_dir.join("snapshot.tmp.db"),
        final_snapshot_path: final_dir.join(SNAPSHOT_FILE_NAME),
        temp_dir,
        final_dir,
    }
}

fn vacuum_into_snapshot(conn: &Connection, snapshot_path: &Path) -> Result<(), String> {
    if let Some(parent) = snapshot_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create snapshot parent dir: {e}"))?;
    }
    if snapshot_path.exists() {
        fs::remove_file(snapshot_path)
            .map_err(|e| format!("remove existing snapshot file: {e}"))?;
    }
    let escaped = snapshot_path.to_string_lossy().replace('\'', "''");
    conn.execute_batch(&format!("VACUUM INTO '{escaped}';"))
        .map_err(|e| format!("vacuum into snapshot: {e}"))?;
    Ok(())
}

fn build_metadata_from_connection(
    conn: &Connection,
    db_path: &Path,
    kind: RecoveryPointKind,
    id: &str,
    point_dir: &Path,
    snapshot_path: &Path,
    wal_path: Option<&Path>,
    shm_path: Option<&Path>,
    error: Option<String>,
    snapshot_size_bytes: u64,
) -> Result<RecoveryPointMetadata, String> {
    let created_at = Utc::now().to_rfc3339();
    let schema_version = conn
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_version",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let table_counts = collect_table_counts(conn)?;
    let sync_backlog = collect_sync_backlog(conn)?;
    let fingerprint = compute_operational_fingerprint(conn)?;

    let terminal_id = read_identity_value(conn, "terminal_id");
    let branch_id = read_identity_value(conn, "branch_id");
    let organization_id = read_identity_value(conn, "organization_id");

    let (active_period_start_at, active_report_date) = if table_exists(conn, "staff_shifts")? {
        conn.query_row(
            "SELECT period_start_at, report_date
             FROM staff_shifts
             WHERE check_out_time IS NULL
             ORDER BY COALESCE(period_start_at, check_in_time) DESC
             LIMIT 1",
            [],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .optional()
        .map_err(|e| format!("read active shift business-day metadata: {e}"))?
        .unwrap_or((None, None))
    } else {
        (None, None)
    };

    let (
        latest_z_report_id,
        latest_z_report_date,
        latest_z_report_generated_at,
        latest_z_report_sync_state,
    ) = if table_exists(conn, "z_reports")? {
        let date_column =
            first_existing_column(conn, "z_reports", &["report_date", "date", "business_date"])?;
        let generated_column =
            first_existing_column(conn, "z_reports", &["generated_at", "created_at"])?;
        let sync_column = first_existing_column(conn, "z_reports", &["sync_state", "status"])?;
        let query = format!(
            "SELECT id, {}, {}, {}
                 FROM z_reports
                 ORDER BY COALESCE({}, {}) DESC
                 LIMIT 1",
            date_column
                .as_deref()
                .map(quote_identifier)
                .unwrap_or_else(|| "NULL".to_string()),
            generated_column
                .as_deref()
                .map(quote_identifier)
                .unwrap_or_else(|| "NULL".to_string()),
            sync_column
                .as_deref()
                .map(quote_identifier)
                .unwrap_or_else(|| "NULL".to_string()),
            generated_column
                .as_deref()
                .map(quote_identifier)
                .unwrap_or_else(|| "id".to_string()),
            date_column
                .as_deref()
                .map(quote_identifier)
                .unwrap_or_else(|| "id".to_string()),
        );
        conn.query_row(&query, [], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .optional()
        .map_err(|e| format!("read latest z report metadata: {e}"))?
        .unwrap_or((None, None, None, None))
    } else {
        (None, None, None, None)
    };

    let db_size_bytes = fs::metadata(db_path)
        .map(|meta| meta.len())
        .unwrap_or(snapshot_size_bytes);

    Ok(RecoveryPointMetadata {
        id: id.to_string(),
        kind,
        created_at,
        path: point_dir.to_string_lossy().to_string(),
        snapshot_path: snapshot_path.to_string_lossy().to_string(),
        wal_path: wal_path.map(|path| path.to_string_lossy().to_string()),
        shm_path: shm_path.map(|path| path.to_string_lossy().to_string()),
        schema_version,
        terminal_id,
        branch_id,
        organization_id,
        db_size_bytes,
        snapshot_size_bytes,
        fingerprint,
        table_counts,
        sync_backlog,
        active_period_start_at,
        active_report_date,
        latest_z_report_id,
        latest_z_report_date,
        latest_z_report_generated_at,
        latest_z_report_sync_state,
        last_z_report_timestamp: db::get_setting(conn, "system", "last_z_report_timestamp"),
        error,
    })
}

fn build_storage_only_metadata(
    db_path: &Path,
    kind: RecoveryPointKind,
    id: &str,
    created_at: &str,
    point_dir: &Path,
    snapshot_path: &Path,
    wal_path: Option<&Path>,
    shm_path: Option<&Path>,
    error: Option<String>,
    snapshot_size_bytes: u64,
) -> RecoveryPointMetadata {
    let db_size_bytes = fs::metadata(db_path)
        .map(|meta| meta.len())
        .unwrap_or(snapshot_size_bytes);
    let terminal_id = storage::get_credential("terminal_id");
    let branch_id = storage::get_credential("branch_id");
    let organization_id = storage::get_credential("organization_id");
    let fingerprint = hash_string(&format!(
        "{}:{}:{}:{}",
        id,
        created_at,
        snapshot_size_bytes,
        kind.as_str()
    ));

    RecoveryPointMetadata {
        id: id.to_string(),
        kind,
        created_at: created_at.to_string(),
        path: point_dir.to_string_lossy().to_string(),
        snapshot_path: snapshot_path.to_string_lossy().to_string(),
        wal_path: wal_path.map(|path| path.to_string_lossy().to_string()),
        shm_path: shm_path.map(|path| path.to_string_lossy().to_string()),
        schema_version: 0,
        terminal_id,
        branch_id,
        organization_id,
        db_size_bytes,
        snapshot_size_bytes,
        fingerprint,
        table_counts: BTreeMap::new(),
        sync_backlog: BTreeMap::new(),
        active_period_start_at: None,
        active_report_date: None,
        latest_z_report_id: None,
        latest_z_report_date: None,
        latest_z_report_generated_at: None,
        latest_z_report_sync_state: None,
        last_z_report_timestamp: None,
        error,
    }
}

fn collect_table_counts(conn: &Connection) -> Result<BTreeMap<String, i64>, String> {
    let mut counts = BTreeMap::new();
    for table in POINT_TABLES {
        if !table_exists(conn, table)? {
            continue;
        }
        let query = format!("SELECT COUNT(*) FROM {}", quote_identifier(table));
        let count = conn
            .query_row(&query, [], |row| row.get::<_, i64>(0))
            .map_err(|e| format!("count {table}: {e}"))?;
        counts.insert((*table).to_string(), count);
    }
    Ok(counts)
}

fn collect_sync_backlog(
    conn: &Connection,
) -> Result<BTreeMap<String, BTreeMap<String, i64>>, String> {
    let mut backlog = BTreeMap::new();

    // Older copies can have ledger-only sales or work in the legacy outbox.
    for (table, column) in [("orders", "sync_status"), ("sync_queue", "status")] {
        if !table_has_column(conn, table, column)? {
            continue;
        }
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {column}, COUNT(*) FROM {table}
             WHERE {column} NOT IN ('synced','applied','superseded') GROUP BY {column}"
            ))
            .map_err(|e| format!("prepare {table} backlog: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(|e| format!("query {table} backlog: {e}"))?;
        for row in rows {
            let (status, count) = row.map_err(|e| format!("read {table} backlog: {e}"))?;
            backlog
                .entry(table.to_string())
                .or_insert_with(BTreeMap::new)
                .insert(status, count);
        }
    }
    if table_exists(conn, "local_settings")? && crate::repairs::has_any_pending_money(conn)? {
        let count = conn
            .query_row(
                "SELECT COUNT(*) FROM local_settings WHERE setting_category='repair_money_pending'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|e| format!("read repair money backlog: {e}"))?;
        backlog.insert(
            "repair_money".to_string(),
            BTreeMap::from([("pending".to_string(), count)]),
        );
    }
    if table_exists(conn, "parity_sync_queue")? {
        let mut stmt = conn
            .prepare(
                "SELECT table_name, status, COUNT(*)
                 FROM parity_sync_queue
                 GROUP BY table_name, status",
            )
            .map_err(|e| format!("prepare parity_sync_queue backlog: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(|e| format!("query parity_sync_queue backlog: {e}"))?;
        for row in rows {
            let (table_name, status, count) =
                row.map_err(|e| format!("read parity_sync_queue backlog row: {e}"))?;
            let entry = backlog
                .entry(table_name)
                .or_insert_with(BTreeMap::new)
                .entry(status)
                .or_default();
            *entry = (*entry).max(count);
        }
    }

    for table in &[
        "order_payments",
        "payment_adjustments",
        "shift_expenses",
        "driver_earnings",
        "z_reports",
    ] {
        if !table_exists(conn, table)? {
            continue;
        }
        let Some(sync_column) = first_existing_column(conn, table, &["sync_state", "status"])?
        else {
            continue;
        };

        let query = format!(
            "SELECT {}, COUNT(*)
             FROM {}
             WHERE COALESCE({}, '') NOT IN ('', 'applied', 'synced', 'printed')
             GROUP BY {}",
            quote_identifier(&sync_column),
            quote_identifier(table),
            quote_identifier(&sync_column),
            quote_identifier(&sync_column),
        );
        let mut table_backlog = BTreeMap::new();
        let mut stmt = conn
            .prepare(&query)
            .map_err(|e| format!("prepare {table} backlog: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?
                        .unwrap_or_else(|| "unknown".to_string()),
                    row.get::<_, i64>(1)?,
                ))
            })
            .map_err(|e| format!("query {table} backlog: {e}"))?;
        for row in rows {
            let (state, count) = row.map_err(|e| format!("read {table} backlog row: {e}"))?;
            table_backlog.insert(state, count);
        }
        for (status, count) in table_backlog {
            let entry = backlog
                .entry((*table).to_string())
                .or_default()
                .entry(status)
                .or_default();
            *entry = (*entry).max(count);
        }
    }

    Ok(backlog)
}

fn compute_operational_fingerprint(conn: &Connection) -> Result<String, String> {
    let mut parts = Vec::new();

    for (table, candidate_columns) in FINGERPRINT_TABLES {
        if !table_exists(conn, table)? {
            continue;
        }
        let count_query = format!("SELECT COUNT(*) FROM {}", quote_identifier(table));
        let count = conn
            .query_row(&count_query, [], |row| row.get::<_, i64>(0))
            .unwrap_or(0);
        let max_timestamp =
            if let Some(column) = first_existing_column(conn, table, candidate_columns)? {
                let query = format!(
                    "SELECT MAX({}) FROM {}",
                    quote_identifier(&column),
                    quote_identifier(table)
                );
                conn.query_row(&query, [], |row| row.get::<_, Option<String>>(0))
                    .unwrap_or(None)
                    .unwrap_or_default()
            } else {
                String::new()
            };
        parts.push(format!("{table}:{count}:{max_timestamp}"));
    }

    if table_exists(conn, "local_settings")? {
        let (count, latest): (i64, Option<String>) = conn
            .query_row(
                "SELECT COUNT(*), MAX(updated_at) FROM local_settings
             WHERE setting_category GLOB 'repair_money_*'
                OR (setting_category = 'repairs' AND setting_key = 'settings_cache_v1')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|e| format!("read repair recovery fingerprint: {e}"))?;
        parts.push(format!("repairs:{count}:{}", latest.unwrap_or_default()));
    }
    Ok(hash_string(&parts.join("|")))
}

fn table_exists(conn: &Connection, table: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM sqlite_master
            WHERE type IN ('table', 'view') AND name = ?1
         )",
        [table],
        |row| row.get::<_, i64>(0),
    )
    .map(|exists| exists == 1)
    .map_err(|e| format!("table exists {table}: {e}"))
}

fn connection_contains_native_repair_data(conn: &Connection) -> Result<bool, String> {
    if table_exists(conn, "local_settings")?
        && conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM local_settings
         WHERE setting_category GLOB 'repair_money_*'
            OR (setting_category = 'repairs' AND setting_key = 'settings_cache_v1'))",
                [],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|e| format!("inspect private repair settings: {e}"))?
    {
        return Ok(true);
    }
    for table in [
        "repair_cache",
        "repair_alias_cache",
        "repair_attachment_staging",
        "repair_conflicts",
    ] {
        if !table_exists(conn, table)? {
            continue;
        }
        let query = format!(
            "SELECT EXISTS(SELECT 1 FROM {} LIMIT 1)",
            quote_identifier(table)
        );
        let exists = conn
            .query_row(&query, [], |row| row.get::<_, i64>(0))
            .map_err(|e| format!("inspect native repair table {table}: {e}"))?;
        if exists == 1 {
            return Ok(true);
        }
    }

    if table_exists(conn, "parity_sync_queue")? {
        let exists = conn
            .query_row(
                "SELECT EXISTS(
                     SELECT 1
                     FROM parity_sync_queue
                     WHERE lower(trim(COALESCE(module_type, ''))) = 'repairs'
                        OR lower(trim(COALESCE(table_name, '')))
                           IN ('repairs', 'repair_attachments')
                     LIMIT 1
                 )",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|e| format!("inspect native repair parity rows: {e}"))?;
        if exists == 1 {
            return Ok(true);
        }
    }

    if table_has_column(conn, "orders", "order_context")? {
        let exists = conn
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM orders
                     WHERE lower(trim(COALESCE(order_context, ''))) = 'repair_settlement'
                     LIMIT 1
                 )",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|e| format!("inspect repair settlement orders: {e}"))?;
        if exists == 1 {
            return Ok(true);
        }
    }

    if table_has_column(conn, "conflict_audit_log", "entity_type")? {
        let exists = conn
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM conflict_audit_log
                     WHERE lower(trim(COALESCE(entity_type, '')))
                           IN ('repairs', 'repair_attachments')
                     LIMIT 1
                 )",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|e| format!("inspect native repair conflict audit: {e}"))?;
        if exists == 1 {
            return Ok(true);
        }
    }

    Ok(false)
}

/// Read-only migration preflight. This intentionally exposes only the repair
/// ownership decision; it does not relax any generic snapshot, restore, or
/// export guard.
pub(crate) fn pre_migration_contains_native_repair_data(conn: &Connection) -> Result<bool, String> {
    connection_contains_native_repair_data(conn)
}

fn ensure_no_native_repair_data(
    conn: &Connection,
    error_code: &str,
    subject: &str,
) -> Result<(), String> {
    match connection_contains_native_repair_data(conn) {
        Ok(false) => Ok(()),
        Ok(true) => Err(format!(
            "{error_code}: {subject} contains native repair data; use the repair-safe recovery flow"
        )),
        Err(error) => Err(format!(
            "{error_code}: could not verify native repair data in {subject}: {error}"
        )),
    }
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, String> {
    if !table_exists(conn, table)? {
        return Ok(false);
    }
    Ok(read_table_columns(conn, table)?
        .iter()
        .any(|candidate| candidate == column))
}

fn first_existing_column(
    conn: &Connection,
    table: &str,
    columns: &[&str],
) -> Result<Option<String>, String> {
    let existing = read_table_columns(conn, table)?;
    Ok(columns
        .iter()
        .find(|candidate| existing.iter().any(|column| column == **candidate))
        .map(|candidate| (*candidate).to_string()))
}

fn hash_string(input: &str) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    input.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn read_identity_value(conn: &Connection, key: &str) -> Option<String> {
    db::get_setting(conn, "terminal", key)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| storage::get_credential(key))
        .map(|value| value.trim().to_string())
}

fn write_json_file<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let serialized = serde_json::to_vec_pretty(value)
        .map_err(|e| format!("serialize json {}: {e}", path.display()))?;
    fs::write(path, serialized).map_err(|e| format!("write json {}: {e}", path.display()))
}

fn load_recovery_points(root: &Path) -> Result<Vec<RecoveryPointMetadata>, String> {
    let mut points = Vec::new();
    for dir in [points_dir(root), quarantine_dir(root)] {
        if !dir.exists() {
            continue;
        }
        let entries =
            fs::read_dir(&dir).map_err(|e| format!("read recovery dir {}: {e}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("read recovery entry: {e}"))?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name();
            if name.to_string_lossy().starts_with(".tmp-") {
                continue;
            }
            let metadata_path = path.join(METADATA_FILE_NAME);
            if !metadata_path.exists() {
                continue;
            }
            let raw = fs::read_to_string(&metadata_path)
                .map_err(|e| format!("read recovery metadata {}: {e}", metadata_path.display()))?;
            let metadata: RecoveryPointMetadata = serde_json::from_str(&raw)
                .map_err(|e| format!("parse recovery metadata {}: {e}", metadata_path.display()))?;
            points.push(metadata);
        }
    }

    points.sort_by(|left, right| right.created_at.cmp(&left.created_at));
    Ok(points)
}

fn load_recovery_point_by_id(
    root: &Path,
    point_id: &str,
) -> Result<Option<RecoveryPointMetadata>, String> {
    Ok(load_recovery_points(root)?
        .into_iter()
        .find(|point| point.id == point_id))
}

fn prune_recovery_points(root: &Path) -> Result<(), String> {
    let now = Utc::now();
    let dense_cutoff = now - Duration::hours(DENSE_RETENTION_HOURS);
    let total_cutoff = now - Duration::days(TOTAL_RETENTION_DAYS);
    let mut hourly_buckets = HashSet::new();

    for point in load_recovery_points(root)? {
        if point.kind == RecoveryPointKind::QuarantinedOpenFailure
            || Path::new(&point.path).starts_with(quarantine_dir(root))
        {
            continue;
        }
        let created_at = DateTime::parse_from_rfc3339(&point.created_at)
            .map(|timestamp| timestamp.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc.timestamp_opt(0, 0).single().unwrap_or_else(Utc::now));
        let point_path = PathBuf::from(&point.path);
        // Only a specialist can reconcile this private journal. Keep it if unreadable too.
        if point.kind == RecoveryPointKind::PreFactoryReset
            && created_at < total_cutoff
            && open_snapshot_connection(&point_path.join(SNAPSHOT_FILE_NAME))
                .and_then(|conn| connection_contains_native_repair_data(&conn))
                .unwrap_or(true)
        {
            continue;
        }
        let keep = if created_at < total_cutoff {
            false
        } else if point.kind.is_destructive() || created_at >= dense_cutoff {
            true
        } else {
            hourly_buckets.insert(created_at.format("%Y%m%d%H").to_string())
        };
        if !keep && point_path.exists() {
            let _ = fs::remove_dir_all(&point_path);
        }
    }

    // Old .tmp- quarantines can be the only copy, even without a manifest.
    let dir = points_dir(root);
    if dir.exists() {
        let entries =
            fs::read_dir(&dir).map_err(|e| format!("read recovery dir {}: {e}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("read recovery entry: {e}"))?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if !entry.file_name().to_string_lossy().starts_with(".tmp-") {
                continue;
            }
            let modified = fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|ts| ts.elapsed().ok())
                .map(|elapsed| elapsed.as_secs() > 3600)
                .unwrap_or(false);
            if modified {
                let _ = fs::remove_dir_all(path);
            }
        }
    }

    Ok(())
}

fn validate_restore_point(db: &db::DbState, point: &RecoveryPointMetadata) -> Result<(), String> {
    let (current_terminal_id, current_branch_id, current_org_id, current_schema_version) = {
        let conn = db.conn.lock().map_err(|e| e.to_string())?;
        (
            read_identity_value(&conn, "terminal_id"),
            read_identity_value(&conn, "branch_id"),
            read_identity_value(&conn, "organization_id"),
            conn.query_row(
                "SELECT COALESCE(MAX(version), 0) FROM schema_version",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0),
        )
    };

    if point.schema_version > current_schema_version {
        return Err(format!(
            "Recovery point schema version {} is newer than the current terminal schema {}",
            point.schema_version, current_schema_version
        ));
    }
    if let (Some(current), Some(candidate)) =
        (current_terminal_id.as_deref(), point.terminal_id.as_deref())
    {
        if !current.trim().is_empty() && !candidate.trim().is_empty() && current != candidate {
            return Err(format!(
                "Recovery point terminal {} does not match current terminal {}",
                candidate, current
            ));
        }
    }
    if let (Some(current), Some(candidate)) =
        (current_branch_id.as_deref(), point.branch_id.as_deref())
    {
        if !current.trim().is_empty() && !candidate.trim().is_empty() && current != candidate {
            return Err(format!(
                "Recovery point branch {} does not match current branch {}",
                candidate, current
            ));
        }
    }
    if let (Some(current), Some(candidate)) =
        (current_org_id.as_deref(), point.organization_id.as_deref())
    {
        if !current.trim().is_empty() && !candidate.trim().is_empty() && current != candidate {
            return Err(format!(
                "Recovery point organization {} does not match current organization {}",
                candidate, current
            ));
        }
    }

    Ok(())
}

fn open_snapshot_connection(path: &Path) -> Result<Connection, String> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("open snapshot database {}: {e}", path.display()))
}

fn write_export_bundle(
    snapshot_conn: &Connection,
    metadata: &RecoveryPointMetadata,
    snapshot_path: &Path,
    final_zip: &Path,
) -> Result<(), String> {
    if let Some(parent) = final_zip.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create export parent dir: {e}"))?;
    }

    let file =
        fs::File::create(final_zip).map_err(|e| format!("create recovery export zip: {e}"))?;
    let mut zip = zip::ZipWriter::new(file);
    let zip_options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);

    zip.start_file("metadata.json", zip_options)
        .map_err(|e| format!("start metadata entry: {e}"))?;
    let metadata_json = serde_json::to_string_pretty(metadata)
        .map_err(|e| format!("serialize recovery metadata: {e}"))?;
    zip.write_all(metadata_json.as_bytes())
        .map_err(|e| format!("write metadata entry: {e}"))?;

    let summary = json!({
        "generatedAt": Utc::now().to_rfc3339(),
        "pointId": metadata.id,
        "kind": metadata.kind,
        "terminalId": metadata.terminal_id,
        "branchId": metadata.branch_id,
        "organizationId": metadata.organization_id,
        "schemaVersion": metadata.schema_version,
        "tableCounts": metadata.table_counts,
        "syncBacklog": metadata.sync_backlog,
        "activeReportDate": metadata.active_report_date,
        "activePeriodStartAt": metadata.active_period_start_at,
        "latestZReportId": metadata.latest_z_report_id,
        "latestZReportDate": metadata.latest_z_report_date,
        "latestZReportGeneratedAt": metadata.latest_z_report_generated_at,
        "lastZReportTimestamp": metadata.last_z_report_timestamp,
    });
    zip.start_file("summary.json", zip_options)
        .map_err(|e| format!("start summary entry: {e}"))?;
    let summary_json = serde_json::to_string_pretty(&summary)
        .map_err(|e| format!("serialize recovery summary: {e}"))?;
    zip.write_all(summary_json.as_bytes())
        .map_err(|e| format!("write summary entry: {e}"))?;

    for table in POINT_TABLES {
        if !table_exists(snapshot_conn, table)? {
            continue;
        }
        let csv = render_table_as_csv(snapshot_conn, table)?;
        zip.start_file(format!("{table}.csv"), zip_options)
            .map_err(|e| format!("start csv entry for {table}: {e}"))?;
        zip.write_all(csv.as_bytes())
            .map_err(|e| format!("write csv entry for {table}: {e}"))?;
    }

    zip.start_file(SNAPSHOT_FILE_NAME, zip_options)
        .map_err(|e| format!("start snapshot db entry: {e}"))?;
    let mut snapshot_file =
        fs::File::open(snapshot_path).map_err(|e| format!("open snapshot db for export: {e}"))?;
    let mut buffer = Vec::new();
    snapshot_file
        .read_to_end(&mut buffer)
        .map_err(|e| format!("read snapshot db for export: {e}"))?;
    zip.write_all(&buffer)
        .map_err(|e| format!("write snapshot db entry: {e}"))?;

    zip.finish()
        .map_err(|e| format!("finalize recovery export zip: {e}"))?;
    Ok(())
}

fn render_table_as_csv(conn: &Connection, table: &str) -> Result<String, String> {
    let columns = read_table_columns(conn, table)?;
    if columns.is_empty() {
        return Ok(String::new());
    }

    let select_columns = columns
        .iter()
        .map(|column| quote_identifier(column))
        .collect::<Vec<_>>()
        .join(", ");
    let query = format!(
        "SELECT {select_columns} FROM {} ORDER BY ROWID",
        quote_identifier(table)
    );
    let mut stmt = conn
        .prepare(&query)
        .map_err(|e| format!("prepare csv export for {table}: {e}"))?;
    let mut rows = stmt
        .query([])
        .map_err(|e| format!("query csv export for {table}: {e}"))?;

    let mut out = String::new();
    out.push_str(
        &columns
            .iter()
            .map(|column| csv_escape(column))
            .collect::<Vec<_>>()
            .join(","),
    );
    out.push('\n');

    while let Some(row) = rows
        .next()
        .map_err(|e| format!("iterate csv export for {table}: {e}"))?
    {
        let mut cells = Vec::with_capacity(columns.len());
        for index in 0..columns.len() {
            let value = sqlite_value_to_string(
                row.get_ref(index)
                    .map_err(|e| format!("read csv cell for {table}: {e}"))?,
            );
            cells.push(csv_escape(&value));
        }
        out.push_str(&cells.join(","));
        out.push('\n');
    }

    Ok(out)
}

fn read_table_columns(conn: &Connection, table: &str) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({})", quote_identifier(table)))
        .map_err(|e| format!("prepare table_info for {table}: {e}"))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|e| format!("query table_info for {table}: {e}"))?;
    let mut columns = Vec::new();
    for row in rows {
        columns.push(row.map_err(|e| format!("read table_info row for {table}: {e}"))?);
    }
    Ok(columns)
}

fn sqlite_value_to_string(value: ValueRef<'_>) -> String {
    match value {
        ValueRef::Null => String::new(),
        ValueRef::Integer(value) => value.to_string(),
        ValueRef::Real(value) => {
            if value.fract() == 0.0 {
                format!("{value:.1}")
            } else {
                value.to_string()
            }
        }
        ValueRef::Text(value) => String::from_utf8_lossy(value).to_string(),
        ValueRef::Blob(value) => value
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .join(""),
    }
}

fn csv_escape(value: &str) -> String {
    let needs_quotes =
        value.contains(',') || value.contains('"') || value.contains('\n') || value.contains('\r');
    if !needs_quotes {
        return value.to_string();
    }
    format!("\"{}\"", value.replace('"', "\"\""))
}

fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

// VACUUM INTO also needs room for the snapshot tree and SQLite sidecars.
#[cfg(test)]
pub(crate) fn snapshot_test_path(prefix: &str) -> PathBuf {
    let label: String = prefix.chars().take(8).collect();
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap()
        .join(".cache")
        .join(format!("{label}-{}", Uuid::new_v4().simple()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    fn temp_app_dir(prefix: &str) -> PathBuf {
        let dir = snapshot_test_path(prefix);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn seed_native_repair_queue_row(conn: &Connection) -> (String, String) {
        let operation_id = Uuid::new_v4().to_string();
        let repair_id = Uuid::new_v4().to_string();
        conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status, error_message,
                 repair_aggregate_id
             ) VALUES (
                 ?1, 'repairs', ?2, 'UPDATE',
                 '{\"ciphertext\":\"repair-recovery-export-ciphertext-secret\"}',
                 'repair-recovery-export-tenant-secret', datetime('now'), 4,
                 1000, 1, 'repairs', 'manual', 7, 'conflict',
                 'repair-recovery-export-error-secret', ?2
             )",
            params![operation_id, repair_id],
        )
        .expect("seed native repair parity row");
        (operation_id, repair_id)
    }

    fn seed_repair_settlement_order(conn: &Connection, order_id: &str) {
        conn.execute(
            "INSERT INTO orders (
                 id, items, total_amount, total_amount_cents, status, order_context,
                 sync_status, created_at, updated_at
             ) VALUES (
                 ?1, '[]', 13.0, 1300, 'pending', 'repair_settlement',
                 'pending', datetime('now'), datetime('now')
             )",
            params![order_id],
        )
        .expect("seed repair settlement order");
    }

    fn seed_repair_conflict_audit(conn: &Connection, audit_id: &str) {
        conn.execute(
            "INSERT INTO conflict_audit_log (
                 id, operation_type, entity_id, entity_type, local_version,
                 server_version, discarded_payload, resolution
             ) VALUES (
                 ?1, 'UPDATE', 'repair-audit-entity', 'repairs', 2, 3,
                 '{\"ciphertext\":\"repair-audit-secret\"}', 'manual_review'
             )",
            params![audit_id],
        )
        .expect("seed repair conflict audit");
    }

    fn assert_recovery_tree_absent(path: &Path, context: &str) {
        assert!(
            !path.exists(),
            "{context} created recovery directories or snapshot artifacts"
        );
    }

    fn mutate_snapshot<F>(point: &RecoveryPointMetadata, mutation: F)
    where
        F: FnOnce(&Connection),
    {
        let conn = Connection::open(&point.snapshot_path).expect("open snapshot for mutation");
        mutation(&conn);
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .expect("checkpoint mutated snapshot");
    }

    #[derive(Default)]
    struct DeterministicPendingRestoreHooks {
        swap_staged_with: Option<PathBuf>,
        create_live_sidecars_in: Option<PathBuf>,
        fail_before_move: Option<usize>,
        fail_rollback_file_name: Option<String>,
        fail_before_marker_commit: bool,
        fail_before_cleanup: bool,
    }

    impl PendingRestoreApplyHooks for DeterministicPendingRestoreHooks {
        fn after_staged_validation(&mut self, staged_snapshot: &Path) -> Result<(), String> {
            if let Some(source) = self.swap_staged_with.as_deref() {
                fs::copy(source, staged_snapshot)
                    .map_err(|e| format!("inject staged snapshot swap: {e}"))?;
            }
            if let Some(app_data_dir) = self.create_live_sidecars_in.as_deref() {
                fs::write(app_data_dir.join("pos.db-wal"), b"original-live-wal")
                    .map_err(|e| format!("inject live wal: {e}"))?;
                fs::write(app_data_dir.join("pos.db-shm"), b"original-live-shm")
                    .map_err(|e| format!("inject live shm: {e}"))?;
            }
            Ok(())
        }

        fn before_live_file_move(
            &mut self,
            move_index: usize,
            _original: &Path,
            _backup: &Path,
        ) -> Result<(), String> {
            if self.fail_before_move == Some(move_index) {
                return Err(format!("injected live move failure at index {move_index}"));
            }
            Ok(())
        }

        fn before_marker_commit(&mut self, _restore_file: &Path) -> Result<(), String> {
            if self.fail_before_marker_commit {
                return Err("injected restore marker commit failure".to_string());
            }
            Ok(())
        }

        fn before_rollback_restore(
            &mut self,
            _backup: &Path,
            original: &Path,
        ) -> Result<(), String> {
            if original.file_name().and_then(|name| name.to_str())
                == self.fail_rollback_file_name.as_deref()
            {
                return Err(format!(
                    "injected rollback failure for {}",
                    original.display()
                ));
            }
            Ok(())
        }

        fn before_committed_cleanup(&mut self, _pending_dir: &Path) -> Result<(), String> {
            if self.fail_before_cleanup {
                return Err("injected committed cleanup failure".to_string());
            }
            Ok(())
        }
    }

    fn count_orders(app_data_dir: &Path) -> i64 {
        let conn = Connection::open(app_data_dir.join("pos.db")).expect("open db");
        conn.query_row("SELECT COUNT(*) FROM orders", [], |row| row.get(0))
            .expect("count orders")
    }

    fn count_print_jobs_by_status(app_data_dir: &Path, status: &str) -> i64 {
        let conn = Connection::open(app_data_dir.join("pos.db")).expect("open db");
        conn.query_row(
            "SELECT COUNT(*) FROM print_jobs WHERE status = ?1",
            params![status],
            |row| row.get(0),
        )
        .expect("count print jobs by status")
    }

    fn stored_attempt_target(
        target: &crate::print_dispatch::PrinterTargetKey,
    ) -> (&'static str, String) {
        match target {
            crate::print_dispatch::PrinterTargetKey::WindowsQueue(queue) => {
                ("windows", queue.clone())
            }
            crate::print_dispatch::PrinterTargetKey::RawTcp { host, port } => {
                ("raw_tcp", format!("host:{}:{host}:{port}", host.len()))
            }
            crate::print_dispatch::PrinterTargetKey::Serial {
                port_name,
                baud_rate,
            } => (
                "serial",
                format!("port:{}:{port_name}:{baud_rate}", port_name.len()),
            ),
        }
    }

    fn insert_restored_job_attempt(
        conn: &Connection,
        job_id: Uuid,
        job_status: &str,
        attempt_id: Uuid,
        target: &crate::print_dispatch::PrinterTargetKey,
        attempt_state: &str,
        spool_job_id: Option<i64>,
    ) {
        conn.execute(
            "INSERT INTO print_jobs (
                id, entity_type, entity_id, status, created_at, updated_at
             ) VALUES (?1, 'order_receipt', ?1, ?2, ?3, ?3)",
            params![job_id.to_string(), job_status, "2026-07-01T00:00:00Z"],
        )
        .expect("insert restored parent print job");
        let (transport, resolved_target) = stored_attempt_target(target);
        let document_name =
            crate::windows_spooler::format_document_marker(job_id, attempt_id, "order_receipt")
                .expect("format restored attempt document marker");
        conn.execute(
            "INSERT INTO print_job_attempts (
                id, print_job_id, attempt_number, transport, resolved_target,
                document_name, spool_job_id, state, bytes_requested, bytes_written,
                started_at, last_seen_at
             ) VALUES (?1, ?2, 1, ?3, ?4, ?5, ?6, ?7, 10, 0, ?8, ?8)",
            params![
                attempt_id.to_string(),
                job_id.to_string(),
                transport,
                resolved_target,
                document_name,
                spool_job_id,
                attempt_state,
                "2026-07-01T00:00:00Z",
            ],
        )
        .expect("insert restored print attempt");
    }

    fn insert_stale_target_circuit(
        conn: &Connection,
        target: &crate::print_dispatch::PrinterTargetKey,
    ) -> String {
        let target_key = crate::print_dispatch::normalize_target(target)
            .expect("normalize restored attempt target");
        let (transport, _) = stored_attempt_target(target);
        conn.execute(
            "INSERT INTO print_target_state (
                target_key, transport, circuit_state, blocked_reason, blocked_at, updated_at
             ) VALUES (?1, ?2, 'open', 'stale restored outcome', ?3, ?3)",
            params![target_key, transport, "2026-07-01T00:00:00Z"],
        )
        .expect("insert stale restored target circuit");
        target_key
    }

    #[test]
    fn non_database_open_errors_leave_the_original_in_place() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let dir = temp_app_dir("unopenable_database");
        let path = dir.join("pos.db");
        fs::create_dir_all(&path).unwrap();
        let result = db::init(&dir);
        assert!(result.is_err() && path.is_dir());
    }

    #[test]
    fn quarantine_survives_weekly_pruning_even_when_unreadable() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let dir = temp_app_dir("quarantine_retention");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pos.db");
        fs::write(&path, b"unreadable database with possible receipts").unwrap();
        let mut point = quarantine_database_files(&dir, &path, "not a database")
            .unwrap()
            .unwrap();
        point.created_at = (Utc::now() - Duration::days(10)).to_rfc3339();
        let saved = PathBuf::from(&point.path);
        write_json_file(&saved.join(METADATA_FILE_NAME), &point).unwrap();
        let root = recovery_root_for_app_data(&dir);
        let interrupted = quarantine_dir(&root).join(".tmp-interrupted");
        fs::create_dir(&interrupted).unwrap();
        fs::write(interrupted.join(SNAPSHOT_FILE_NAME), b"only copy").unwrap();
        prune_recovery_points(&root).unwrap();
        assert!(saved.join(SNAPSHOT_FILE_NAME).exists());
        assert!(interrupted.join(SNAPSHOT_FILE_NAME).exists());
    }

    #[test]
    fn sqlite_notadb_is_preserved_before_a_new_database_opens() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let dir = temp_app_dir("notadb");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("pos.db"), b"not a sqlite file").unwrap();
        let db = db::init(&dir).unwrap();
        let saved = list_recovery_points(&db)
            .unwrap()
            .into_iter()
            .find(|point| point.kind == RecoveryPointKind::QuarantinedOpenFailure)
            .unwrap();
        assert_eq!(
            fs::read(Path::new(&saved.path).join(SNAPSHOT_FILE_NAME)).unwrap(),
            b"not a sqlite file"
        );
    }

    #[test]
    fn private_factory_repair_copy_survives_retention() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let dir = temp_app_dir("private_factory_repair");
        let db = db::init(&dir).unwrap();
        seed_native_repair_queue_row(&db.conn.lock().unwrap());
        preflight_snapshot_before_destructive_action(&db, RecoveryPointKind::PreFactoryReset)
            .unwrap();
        let mut point = list_recovery_points(&db).unwrap().remove(0);
        let path = PathBuf::from(&point.path);
        point.created_at = "2000-01-01T00:00:00Z".into();
        write_json_file(&path.join(METADATA_FILE_NAME), &point).unwrap();
        prune_recovery_points(path.parent().unwrap().parent().unwrap()).unwrap();
        assert!(path.join(SNAPSHOT_FILE_NAME).exists());
    }

    #[test]
    fn factory_reset_snapshot_preserves_repair_rows() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let dir = temp_app_dir("factory_repair_snapshot");
        let db = db::init(&dir).unwrap();
        seed_native_repair_queue_row(&db.conn.lock().unwrap());
        let result =
            preflight_snapshot_before_destructive_action(&db, RecoveryPointKind::PreFactoryReset)
                .unwrap();
        assert!(matches!(result, DestructiveSnapshotDecision::Created));
        let point = list_recovery_points(&db).unwrap().remove(0);
        let saved =
            open_snapshot_connection(&PathBuf::from(point.path).join(SNAPSHOT_FILE_NAME)).unwrap();
        assert!(connection_contains_native_repair_data(&saved).unwrap());
    }

    #[test]
    fn manual_snapshot_is_listed_with_table_counts() {
        let app_data_dir = temp_app_dir("recovery_snapshot");
        let db_state = db::init(&app_data_dir).expect("init db");
        {
            let conn = db_state.conn.lock().expect("lock db");
            db::set_setting(&conn, "terminal", "terminal_id", "terminal-1").expect("set terminal");
            // W4e Step 0: dual-populate (12.0 â†’ 1200).
            conn.execute(
                "INSERT INTO orders (
                    id, items, total_amount, total_amount_cents, status, order_type, sync_status, created_at, updated_at
                 ) VALUES (?1, '[]', 12.0, 1200, 'completed', 'pickup', 'pending', datetime('now'), datetime('now'))",
                params!["order-1"],
            )
            .expect("insert order");
        }

        let point = create_manual_snapshot(&db_state).expect("create snapshot");
        assert_eq!(point.table_counts.get("orders"), Some(&1));
        assert_eq!(point.terminal_id.as_deref(), Some("terminal-1"));

        let listed = list_recovery_points(&db_state).expect("list recovery points");
        assert_eq!(listed.len(), 1);

        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn repair_money_alone_never_leaks_through_generic_export() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let db = db::init(&temp_app_dir("recovery_repair_money")).unwrap();
        // A payment checked by hand leaves its evidence under other names than the waiting one.
        for category in [
            "repair_money_details",
            "repair_money_checked",
            "repair_money_pending_archive",
            "repair_money_pending",
        ] {
            {
                let conn = db.conn.lock().unwrap();
                conn.execute(
                    "DELETE FROM local_settings WHERE setting_category GLOB 'repair_money_*'",
                    [],
                )
                .unwrap();
                db::set_setting(&conn, category, "operation", "opaque").unwrap();
            }
            assert!(
                export_current_bundle(&db)
                    .unwrap_err()
                    .contains("REPAIR_RECOVERY_EXPORT_BLOCKED"),
                "{category}"
            );
        }
        assert!(create_manual_snapshot(&db).is_err());
        assert!(list_recovery_points(&db).unwrap().is_empty());
    }

    #[test]
    fn private_points_use_a_separate_reader_and_include_repair_only_changes() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let db = db::init(&temp_app_dir("recovery_observer")).unwrap();
        let conn = db.conn.lock().unwrap();
        let before = compute_operational_fingerprint(&conn).unwrap();
        db::set_setting(&conn, "repair_money_pending", "operation", "opaque").unwrap();
        assert_ne!(before, compute_operational_fingerprint(&conn).unwrap());
        db::delete_setting(&conn, "repair_money_pending", "operation").unwrap();
        assert!(maybe_create_scheduled_snapshot(&db).unwrap().is_some());
        assert!(create_manual_snapshot(&db).is_ok());
    }

    #[test]
    fn system_health_reports_that_repair_data_pauses_scheduled_backups() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let app_data_dir = temp_app_dir("health_repair_backups_paused");
        let db_state = db::init(&app_data_dir).expect("init db");
        let health = || crate::diagnostics::get_system_health(&db_state).expect("read health");
        assert_eq!(health()["recoveryBackupsPaused"], false);
        {
            let conn = db_state.conn.lock().expect("lock db");
            seed_native_repair_queue_row(&conn);
        }
        assert_eq!(health()["recoveryBackupsPaused"], true);
        drop(db_state);
        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn every_generic_snapshot_creator_rejects_repair_state_before_artifacts() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let app_data_dir = temp_app_dir("recovery_snapshot_all_entrypoints_repair_block");
        let db_state = db::init(&app_data_dir).expect("init db");
        {
            let conn = db_state.conn.lock().expect("lock db");
            seed_native_repair_queue_row(&conn);
        }
        let root = recovery_root_for_db(&db_state);
        if root.exists() {
            fs::remove_dir_all(&root).expect("remove initial recovery tree");
        }

        for (name, result) in [
            ("manual", create_manual_snapshot(&db_state).map(Some)),
            (
                "pre-recovery action",
                create_pre_recovery_action_snapshot(&db_state).map(Some),
            ),
            (
                "pre-destructive action",
                snapshot_before_destructive_action(&db_state, RecoveryPointKind::PreEmergencyReset)
                    .map(Some),
            ),
            ("scheduled", maybe_create_scheduled_snapshot(&db_state)),
        ] {
            let error = result.expect_err(name);
            assert!(
                error.contains("REPAIR_RECOVERY_SNAPSHOT_BLOCKED"),
                "{name}: {error}"
            );
            assert_recovery_tree_absent(&root, name);
        }

        {
            let conn = db_state.conn.lock().expect("lock db for pre-migration");
            let error =
                create_pre_migration_snapshot(&db_state.db_path, &conn).expect_err("pre-migration");
            assert!(
                error.contains("REPAIR_RECOVERY_SNAPSHOT_BLOCKED"),
                "pre-migration: {error}"
            );
        }
        assert_recovery_tree_absent(&root, "pre-migration");

        let direct_output = app_data_dir.join("direct-generic-recovery-points");
        {
            let conn = db_state.conn.lock().expect("lock db for internal creator");
            let error = create_snapshot_from_connection(
                &conn,
                &db_state.db_path,
                RecoveryPointKind::Manual,
                direct_output.clone(),
                None,
            )
            .expect_err("internal snapshot creator");
            assert!(
                error.contains("REPAIR_RECOVERY_SNAPSHOT_BLOCKED"),
                "internal creator: {error}"
            );
        }
        assert_recovery_tree_absent(&direct_output, "internal creator");

        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn normalized_repair_ownership_values_block_generic_snapshots() {
        let _keys = crate::tests::fake_keyring::install_empty();
        for case in ["module", "table", "order_context", "entity_type"] {
            let app_data_dir = temp_app_dir(&format!("recovery_normalized_{case}"));
            let db_state = db::init(&app_data_dir).expect("init normalized detector db");
            {
                let conn = db_state.conn.lock().expect("lock normalized detector db");
                match case {
                    "module" => {
                        conn.execute(
                            "INSERT INTO parity_sync_queue (
                                 id, table_name, record_id, operation, data, organization_id,
                                 created_at, attempts, retry_delay_ms, priority, module_type,
                                 conflict_strategy, version, status
                             ) VALUES (
                                 ?1, 'orders', ?2, 'UPDATE', '{}', 'org-normalized',
                                 datetime('now'), 0, 1000, 1, '  RePaIrS  ',
                                 'manual', 1, 'pending'
                             )",
                            params![Uuid::new_v4().to_string(), Uuid::new_v4().to_string()],
                        )
                        .expect("seed normalized module");
                    }
                    "table" => {
                        conn.execute(
                            "INSERT INTO parity_sync_queue (
                                 id, table_name, record_id, operation, data, organization_id,
                                 created_at, attempts, retry_delay_ms, priority, module_type,
                                 conflict_strategy, version, status
                             ) VALUES (
                                 ?1, '  RePaIr_AtTaChMeNtS  ', ?2, 'INSERT', '{}',
                                 'org-normalized', datetime('now'), 0, 1000, 1, 'orders',
                                 'manual', 1, 'pending'
                             )",
                            params![Uuid::new_v4().to_string(), Uuid::new_v4().to_string()],
                        )
                        .expect("seed normalized table");
                    }
                    "order_context" => {
                        seed_repair_settlement_order(&conn, "normalized-repair-settlement-order")
                    }
                    "entity_type" => {
                        seed_repair_conflict_audit(&conn, "normalized-repair-conflict");
                    }
                    _ => unreachable!(),
                }
                if case == "order_context" {
                    conn.execute(
                        "UPDATE orders
                         SET order_context = '  RePaIr_SeTtLeMeNt  '
                         WHERE id = 'normalized-repair-settlement-order'",
                        [],
                    )
                    .expect("normalize repair settlement context");
                } else if case == "entity_type" {
                    conn.execute(
                        "UPDATE conflict_audit_log
                         SET entity_type = '  RePaIrS  '
                         WHERE id = 'normalized-repair-conflict'",
                        [],
                    )
                    .expect("normalize repair conflict entity type");
                }
            }

            let root = recovery_root_for_db(&db_state);
            if root.exists() {
                fs::remove_dir_all(&root).expect("remove initial recovery tree");
            }
            let error = create_manual_snapshot(&db_state)
                .expect_err("normalized repair ownership must fail closed");
            assert!(
                error.contains("REPAIR_RECOVERY_SNAPSHOT_BLOCKED"),
                "{case}: {error}"
            );
            assert_recovery_tree_absent(&root, case);

            let _ = fs::remove_dir_all(app_data_dir);
        }
    }

    #[test]
    fn empty_v78_repair_tables_allow_current_recovery_export() {
        let app_data_dir = temp_app_dir("recovery_export_empty_repairs");
        let db_state = db::init(&app_data_dir).expect("init db");

        let export = export_current_bundle(&db_state)
            .expect("empty repair tables must not block recovery export");
        assert!(Path::new(&export.path).exists());

        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn current_repair_data_blocks_recovery_export_without_artifact() {
        let app_data_dir = temp_app_dir("recovery_export_current_repair_block");
        let db_state = db::init(&app_data_dir).expect("init db");
        {
            let conn = db_state.conn.lock().expect("lock db");
            seed_native_repair_queue_row(&conn);
        }

        let error = export_current_bundle(&db_state)
            .expect_err("current native repair data must fail closed");
        assert!(error.contains("REPAIR_RECOVERY_EXPORT_BLOCKED"));
        let root = recovery_root_for_db(&db_state);
        let export_root = exports_dir(&root);
        if export_root.exists() {
            let artifacts = fs::read_dir(&export_root)
                .unwrap()
                .filter_map(Result::ok)
                .collect::<Vec<_>>();
            assert!(artifacts.is_empty(), "blocked export left an artifact");
        }

        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn current_repair_data_blocks_export_before_creating_recovery_root() {
        let app_data_dir = temp_app_dir("recovery_export_preflight_repair_block");
        let db_state = db::init(&app_data_dir).expect("init db");
        {
            let conn = db_state.conn.lock().expect("lock db");
            seed_native_repair_queue_row(&conn);
        }
        let root = recovery_root_for_db(&db_state);
        if root.exists() {
            fs::remove_dir_all(&root).expect("remove pre-existing recovery root");
        }

        let error = export_current_bundle(&db_state)
            .expect_err("repair data must be rejected before export setup");
        assert!(error.contains("REPAIR_RECOVERY_EXPORT_BLOCKED"));
        assert!(
            !root.exists(),
            "blocked export created recovery directories or plaintext temp artifacts"
        );

        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn repair_settlement_only_blocks_current_export_before_artifacts() {
        let app_data_dir = temp_app_dir("recovery_export_settlement_only");
        let db_state = db::init(&app_data_dir).expect("init db");
        {
            let conn = db_state.conn.lock().expect("lock db");
            seed_repair_settlement_order(&conn, "repair-settlement-export");
        }
        let root = recovery_root_for_db(&db_state);
        if root.exists() {
            fs::remove_dir_all(&root).expect("remove pre-existing recovery root");
        }

        let error = export_current_bundle(&db_state)
            .expect_err("repair settlement data must block generic recovery export");
        assert!(error.contains("REPAIR_RECOVERY_EXPORT_BLOCKED"));
        assert!(
            !root.exists(),
            "blocked settlement export created artifacts"
        );

        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn repair_conflict_audit_only_blocks_current_export_before_artifacts() {
        let app_data_dir = temp_app_dir("recovery_export_repair_audit_only");
        let db_state = db::init(&app_data_dir).expect("init db");
        {
            let conn = db_state.conn.lock().expect("lock db");
            seed_repair_conflict_audit(&conn, "repair-audit-export");
        }
        let root = recovery_root_for_db(&db_state);
        if root.exists() {
            fs::remove_dir_all(&root).expect("remove pre-existing recovery root");
        }

        let error = export_current_bundle(&db_state)
            .expect_err("repair conflict audit must block generic recovery export");
        assert!(error.contains("REPAIR_RECOVERY_EXPORT_BLOCKED"));
        assert!(
            !root.exists(),
            "blocked repair audit export created artifacts"
        );

        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn repair_data_in_target_snapshot_blocks_export_without_artifact() {
        let app_data_dir = temp_app_dir("recovery_export_point_repair_block");
        let db_state = db::init(&app_data_dir).expect("init db");
        let point = create_manual_snapshot(&db_state).expect("create clean point");
        mutate_snapshot(&point, |conn| {
            seed_native_repair_queue_row(conn);
        });

        let error = export_recovery_point(&db_state, &point.id)
            .expect_err("repair-bearing recovery point must fail closed");
        assert!(error.contains("REPAIR_RECOVERY_EXPORT_BLOCKED"));
        let export_root = exports_dir(&recovery_root_for_db(&db_state));
        if export_root.exists() {
            let artifacts = fs::read_dir(&export_root)
                .unwrap()
                .filter_map(Result::ok)
                .collect::<Vec<_>>();
            assert!(
                artifacts.is_empty(),
                "blocked point export left an artifact"
            );
        }

        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn repair_data_in_current_or_target_db_blocks_restore_without_mutation() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let current_dir = temp_app_dir("recovery_restore_current_repair_block");
        let current_db = db::init(&current_dir).expect("init current-data db");
        let clean_point = create_manual_snapshot(&current_db).expect("create clean point");
        let current_operation_id = {
            let conn = current_db.conn.lock().expect("lock current db");
            seed_native_repair_queue_row(&conn).0
        };

        let current_error = stage_restore_from_point(&current_db, &clean_point.id)
            .expect_err("current repair data must block generic restore");
        assert!(current_error.contains("REPAIR_RECOVERY_RESTORE_BLOCKED"));
        let current_conn = current_db.conn.lock().expect("lock current db after block");
        let current_row_count: i64 = current_conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue WHERE id = ?1",
                params![current_operation_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(current_row_count, 1);
        drop(current_conn);
        assert!(!pending_restore_dir(&recovery_root_for_db(&current_db)).exists());

        let target_dir = temp_app_dir("recovery_restore_target_repair_block");
        let target_db = db::init(&target_dir).expect("init target-data db");
        let repair_point = create_manual_snapshot(&target_db).expect("create clean target point");
        mutate_snapshot(&repair_point, |conn| {
            seed_native_repair_queue_row(conn);
        });

        let target_error = stage_restore_from_point(&target_db, &repair_point.id)
            .expect_err("target repair data must block generic restore");
        assert!(target_error.contains("REPAIR_RECOVERY_RESTORE_BLOCKED"));
        let target_conn = target_db.conn.lock().expect("lock target db after block");
        let target_queue_count: i64 = target_conn
            .query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(target_queue_count, 0);
        drop(target_conn);
        assert!(!pending_restore_dir(&recovery_root_for_db(&target_db)).exists());

        let _ = fs::remove_dir_all(current_dir);
        let _ = fs::remove_dir_all(target_dir);
    }

    #[test]
    fn concurrent_repair_enqueue_after_target_check_blocks_stage_without_artifacts() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let app_data_dir = temp_app_dir("recovery_restore_concurrent_repair_enqueue");
        let db_state = Arc::new(db::init(&app_data_dir).expect("init db"));
        let clean_point = create_manual_snapshot(&db_state).expect("create clean point");
        let point_ids_before = list_recovery_points(&db_state)
            .expect("list initial recovery points")
            .into_iter()
            .map(|point| point.id)
            .collect::<HashSet<_>>();

        let target_validated = Arc::new(std::sync::Barrier::new(2));
        let repair_inserted = Arc::new(std::sync::Barrier::new(2));
        let stage_db = Arc::clone(&db_state);
        let stage_point_id = clean_point.id.clone();
        let stage_target_validated = Arc::clone(&target_validated);
        let stage_repair_inserted = Arc::clone(&repair_inserted);
        let stage = std::thread::spawn(move || {
            let _keys = crate::tests::fake_keyring::install_empty();
            stage_restore_from_point_with_target_validated_hook(
                &stage_db,
                &stage_point_id,
                move || {
                    stage_target_validated.wait();
                    stage_repair_inserted.wait();
                },
            )
        });

        target_validated.wait();
        {
            let conn = db_state
                .conn
                .lock()
                .expect("lock live db for repair enqueue");
            seed_native_repair_queue_row(&conn);
        }
        repair_inserted.wait();

        let error = stage
            .join()
            .expect("stage restore thread")
            .expect_err("repair enqueue racing stage must fail closed");
        assert!(error.contains("REPAIR_RECOVERY_RESTORE_BLOCKED"));
        assert!(
            !pending_restore_dir(&recovery_root_for_db(&db_state)).exists(),
            "blocked concurrent stage created pending restore artifacts"
        );
        let point_ids_after = list_recovery_points(&db_state)
            .expect("list recovery points after block")
            .into_iter()
            .map(|point| point.id)
            .collect::<HashSet<_>>();
        assert_eq!(
            point_ids_after, point_ids_before,
            "blocked concurrent stage created a pre-restore point"
        );

        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn target_swap_after_validation_blocks_stage_and_cleans_partial_artifacts() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let app_data_dir = temp_app_dir("recovery_restore_target_swap");
        let db_state = db::init(&app_data_dir).expect("init clean target db");
        let clean_point = create_manual_snapshot(&db_state).expect("create clean point");
        let point_ids_before = list_recovery_points(&db_state)
            .expect("list initial recovery points")
            .into_iter()
            .map(|point| point.id)
            .collect::<HashSet<_>>();

        let repair_source_dir = temp_app_dir("recovery_restore_target_swap_source");
        let repair_source_db = db::init(&repair_source_dir).expect("init repair source db");
        let repair_point = create_manual_snapshot(&repair_source_db).expect("create source point");
        mutate_snapshot(&repair_point, |conn| {
            seed_native_repair_queue_row(conn);
        });
        drop(repair_source_db);

        let clean_snapshot_path = PathBuf::from(&clean_point.snapshot_path);
        let repair_snapshot_path = PathBuf::from(&repair_point.snapshot_path);
        let error = stage_restore_from_point_with_target_validated_hook(
            &db_state,
            &clean_point.id,
            move || {
                fs::copy(&repair_snapshot_path, &clean_snapshot_path)
                    .expect("swap validated target with repair-bearing snapshot");
            },
        )
        .expect_err("a target swapped after validation must fail closed");

        assert!(error.contains("REPAIR_RECOVERY_RESTORE_BLOCKED"));
        assert!(
            !pending_restore_dir(&recovery_root_for_db(&db_state)).exists(),
            "blocked target swap left pending restore metadata or artifacts"
        );
        let point_ids_after = list_recovery_points(&db_state)
            .expect("list recovery points after target-swap block")
            .into_iter()
            .map(|point| point.id)
            .collect::<HashSet<_>>();
        assert_eq!(
            point_ids_after, point_ids_before,
            "blocked target swap left a pre-restore recovery point"
        );

        let _ = fs::remove_dir_all(app_data_dir);
        let _ = fs::remove_dir_all(repair_source_dir);
    }

    #[test]
    fn repair_settlement_only_target_blocks_restore_before_staging() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let app_data_dir = temp_app_dir("recovery_restore_settlement_only");
        let db_state = db::init(&app_data_dir).expect("init db");
        let point = create_manual_snapshot(&db_state).expect("create clean target point");
        mutate_snapshot(&point, |conn| {
            seed_repair_settlement_order(conn, "repair-settlement-target");
        });

        let error = stage_restore_from_point(&db_state, &point.id)
            .expect_err("settlement-bearing target must block generic restore");
        assert!(error.contains("REPAIR_RECOVERY_RESTORE_BLOCKED"));
        assert!(
            !pending_restore_dir(&recovery_root_for_db(&db_state)).exists(),
            "blocked settlement target was staged"
        );

        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn repair_conflict_audit_only_target_blocks_restore_before_staging() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let app_data_dir = temp_app_dir("recovery_restore_repair_audit_only");
        let db_state = db::init(&app_data_dir).expect("init db");
        let point = create_manual_snapshot(&db_state).expect("create clean target point");
        mutate_snapshot(&point, |conn| {
            seed_repair_conflict_audit(conn, "repair-audit-target");
        });

        let error = stage_restore_from_point(&db_state, &point.id)
            .expect_err("repair-audit-bearing target must block generic restore");
        assert!(error.contains("REPAIR_RECOVERY_RESTORE_BLOCKED"));
        assert!(
            !pending_restore_dir(&recovery_root_for_db(&db_state)).exists(),
            "blocked repair audit target was staged"
        );

        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn support_restore_keeps_the_unsent_close_made_by_the_support_action() {
        use crate::support::{critical_op, db::SupportDb, snapshot};

        let _keys = crate::tests::fake_keyring::install_empty();
        let _gate = critical_op::install_test_gate();
        let dir = temp_app_dir("support_unsent_close");
        let state = db::init(&dir).unwrap();
        let store = SupportDb::open(&dir).unwrap();
        let path = dir.join("pos.db");
        let cap = crate::support::clock::iso(Utc::now().timestamp_millis() + 60_000);
        store.conn.execute(
            "INSERT INTO support_session_state(session_id,status,tier_ceiling,max_expires_at,absolute_cap_at,updated_at)
             VALUES('session','active',3,?1,?1,?1)",
            [&cap],
        ).unwrap();
        let live = state.conn.lock().unwrap();
        live.execute_batch(
            "INSERT INTO staff_shifts(id,staff_id,role_type,check_in_time,sync_status,created_at,updated_at)
             VALUES('shift','staff','cashier',datetime('now'),'synced',datetime('now'),datetime('now'))",
        ).unwrap();
        let gate = critical_op::CriticalOpGate::new();
        let permit = gate.try_begin_support(false, None).unwrap();
        let snap =
            snapshot::take(&store.conn, &path, "session", None, "pre_command", &permit).unwrap();
        live.execute_batch(
            "UPDATE staff_shifts SET status='closed', closing_cash_amount=10, sync_status='pending';
             INSERT INTO sync_queue(entity_type,entity_id,operation,payload,idempotency_key)
             VALUES('staff_shift','shift','UPDATE','{}','close')",
        ).unwrap();
        snapshot::post_change(&store.conn, &live, &snap.id).unwrap();
        drop(permit);
        drop(live);
        drop(state);
        crate::support::restore::stage_restore(&store.conn, &path, &snap.id, "session", None)
            .unwrap();

        let result = maybe_apply_pending_restore(&dir).unwrap().unwrap();
        assert_eq!(result["status"], "refused");
        assert_eq!(result["error_code"], "RESTORE_WOULD_LOSE_SALES");
        let live = Connection::open(&path).unwrap();
        let retained: i64 = live
            .query_row(
                "SELECT COUNT(*) FROM staff_shifts s JOIN sync_queue q ON q.entity_id=s.id
             WHERE s.status='closed' AND s.closing_cash_amount=10 AND q.status='pending'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retained, 1);
        drop(live);
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn preclear_and_restore_refuse_unsent_money_before_writing_artifacts() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let dir = temp_app_dir("preclear_unsent");
        let db = db::init(&dir).unwrap();
        let point = create_manual_snapshot(&db).unwrap();
        db.conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO orders(id,items,total_amount,total_amount_cents,status,sync_status)
             VALUES ('newer-sale','[]',5,500,'pending','pending')",
                [],
            )
            .unwrap();
        let error =
            snapshot_before_destructive_action(&db, RecoveryPointKind::PreClearOperationalData)
                .unwrap_err();
        assert_eq!(error, "UNSYNCED_QUEUE");
        assert_eq!(
            stage_restore_from_point(&db, &point.id).unwrap_err(),
            "RESTORE_WOULD_LOSE_SALES"
        );
        assert_eq!(list_recovery_points(&db).unwrap().len(), 1);
        assert!(!pending_restore_dir(&recovery_root_for_db(&db)).exists());
        assert_eq!(count_orders(&dir), 1);
    }

    #[test]
    fn restore_staging_leaves_checkout_free_and_rechecks_before_publication() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let db = db::init(&temp_app_dir("restore_sale_during_copy")).unwrap();
        let point = create_manual_snapshot(&db).unwrap();
        let result = stage_restore_from_point_with_target_validated_hook(&db, &point.id, || {
            assert!(list_recovery_points(&db)
                .unwrap()
                .iter()
                .any(|copy| copy.kind == RecoveryPointKind::PreRestore));
            db.conn.try_lock().expect("checkout remains available").execute(
                "INSERT INTO orders(id,items,total_amount,total_amount_cents,status,sync_status)
                 VALUES ('sale-during-copy','[]',5,500,'pending','pending')", [],
            ).unwrap();
        });
        assert_eq!(result.unwrap_err(), "RESTORE_WOULD_LOSE_SALES");
        assert!(!pending_restore_dir(&recovery_root_for_db(&db)).exists());
        assert_eq!(list_recovery_points(&db).unwrap().len(), 1);
        assert_eq!(db.conn.lock().unwrap().query_row(
            "SELECT COUNT(*) FROM orders WHERE id='sale-during-copy' AND sync_status='pending'",
            [], |row| row.get::<_, i64>(0),
        ).unwrap(), 1);
    }

    #[test]
    fn restore_rechecks_a_late_sale_and_cannot_apply_on_a_later_boot() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let dir = temp_app_dir("restore_late_order");
        let db = db::init(&dir).unwrap();
        let point = create_manual_snapshot(&db).unwrap();
        stage_restore_from_point(&db, &point.id).unwrap();
        db.conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO orders(id,items,total_amount,total_amount_cents,status,sync_status)
             VALUES ('late-sale','[]',5,500,'pending','pending')",
                [],
            )
            .unwrap();
        drop(db);
        assert_eq!(
            maybe_apply_pending_restore(&dir).unwrap_err(),
            "RESTORE_WOULD_LOSE_SALES"
        );
        let live = db::init(&dir).unwrap();
        live.conn
            .lock()
            .unwrap()
            .execute("UPDATE orders SET sync_status='synced'", [])
            .unwrap();
        drop(live);
        assert!(maybe_apply_pending_restore(&dir).unwrap().is_none());
        assert_eq!(count_orders(&dir), 1);
    }

    #[test]
    fn staged_legacy_clear_is_reconciled_only_in_the_installed_copy() {
        use crate::commands::settings::{
            read_terminal_connection_rebind_markers, TERMINAL_CONNECTION_REBIND_CANDIDATE_KEY,
            TERMINAL_CONNECTION_REBIND_PENDING_KEY,
        };
        let _lifecycle = crate::repairs::isolate_lifecycle_for_test();
        let _keys = crate::tests::fake_keyring::install_empty();
        let dir = temp_app_dir("legacy_clear_publication");
        let db = db::init(&dir).unwrap();
        let point = create_manual_snapshot(&db).unwrap();
        let org = "11111111-1111-4111-8111-111111111111";
        let branch = "22222222-2222-4222-8222-222222222222";
        let journal = json!({
            "version":2, "operation":"clear", "phase":"mirrors_committed",
            "organization_id":"", "branch_id":"", "terminal_id":"", "admin_dashboard_url":"",
            "api_key_digest":crate::support::contracts::sha256(b""),
            "old_organization_id":org, "old_branch_id":branch,
            "old_terminal_id":"same-till", "old_admin_dashboard_url":"https://old.example.com",
            "old_api_key_present":true, "old_api_key_digest":crate::support::contracts::sha256(b"old")
        });
        mutate_snapshot(&point, |conn| {
            db::set_setting(conn, "sync", TERMINAL_CONNECTION_REBIND_PENDING_KEY, "1").unwrap();
            db::set_setting(
                conn,
                "sync",
                TERMINAL_CONNECTION_REBIND_CANDIDATE_KEY,
                &journal.to_string(),
            )
            .unwrap();
            conn.execute_batch(
                "INSERT INTO orders(id,items,total_amount,total_amount_cents,status,sync_status)
                 VALUES ('original','[]',5,500,'completed','pending');
                 INSERT INTO sync_queue(entity_type,entity_id,operation,payload,idempotency_key,status)
                 VALUES ('order','original','INSERT','{}','first-attempt','pending');"
            ).unwrap();
        });
        assert!(stage_restore_from_point(&db, &point.id).is_err());
        for (key, value) in [
            ("organization_id", org),
            ("branch_id", branch),
            ("terminal_id", "same-till"),
            ("admin_dashboard_url", "https://old.example.com"),
            ("pos_api_key", "replacement"),
        ] {
            crate::tests::fake_keyring::set(key, value);
        }
        stage_restore_from_point(&db, &point.id).unwrap();
        drop(db);
        maybe_apply_pending_restore(&dir).unwrap().unwrap();
        let original = open_snapshot_connection(Path::new(&point.snapshot_path)).unwrap();
        assert!(read_terminal_connection_rebind_markers(&original).unwrap());
        let restored = db::init(&dir).unwrap();
        crate::commands::settings::reconcile_startup_terminal_binding(&restored).unwrap();
        let conn = restored.conn.lock().unwrap();
        assert!(!read_terminal_connection_rebind_markers(&conn).unwrap());
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM orders o JOIN sync_queue q ON q.entity_id=o.id
             WHERE o.id='original' AND q.idempotency_key='first-attempt' AND q.status='pending'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
            1
        );
    }

    #[test]
    fn restore_never_retires_a_live_binding_journal() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let dir = temp_app_dir("restore_live_journal");
        let db = db::init(&dir).unwrap();
        let point = create_manual_snapshot(&db).unwrap();
        let key = crate::commands::settings::TERMINAL_CONNECTION_REBIND_PENDING_KEY;
        db::set_setting(&db.conn.lock().unwrap(), "sync", key, "1").unwrap();
        assert!(stage_restore_from_point(&db, &point.id).is_err());
        assert_eq!(
            db::get_setting(&db.conn.lock().unwrap(), "sync", key).as_deref(),
            Some("1")
        );
    }

    #[test]
    fn pending_restore_rechecks_live_database_before_moving_files() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let app_data_dir = temp_app_dir("recovery_apply_live_repair_toctou");
        let db_state = db::init(&app_data_dir).expect("init db");
        let clean_point = create_manual_snapshot(&db_state).expect("create clean point");
        stage_restore_from_point(&db_state, &clean_point.id).expect("stage clean restore");
        let operation_id = {
            let conn = db_state.conn.lock().expect("lock live db");
            seed_native_repair_queue_row(&conn).0
        };
        drop(db_state);

        let error = maybe_apply_pending_restore(&app_data_dir)
            .expect_err("live repair data inserted after staging must block apply");
        assert!(error.contains("REPAIR_RECOVERY_RESTORE_BLOCKED"));
        let conn = Connection::open(app_data_dir.join("pos.db")).expect("open unchanged live db");
        let repair_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM parity_sync_queue WHERE id = ?1",
                params![operation_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            repair_rows, 1,
            "live repair row was lost during blocked apply"
        );
        assert!(
            !pending_restore_dir(&recovery_root_for_app_data(&app_data_dir))
                .join("rollback")
                .exists(),
            "blocked apply moved database files into rollback"
        );
        drop(conn);

        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn pending_restore_rechecks_exact_staged_snapshot_before_moving_current_db() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let app_data_dir = temp_app_dir("recovery_apply_staged_repair_toctou");
        let db_state = db::init(&app_data_dir).expect("init current db");
        {
            let conn = db_state.conn.lock().expect("lock current db");
            conn.execute(
                "INSERT INTO orders (
                     id, items, total_amount, total_amount_cents, status, sync_status,
                     created_at, updated_at
                 ) VALUES (
                     'current-order-must-survive', '[]', 7.0, 700, 'pending', 'synced',
                     datetime('now'), datetime('now')
                 )",
                [],
            )
            .expect("seed current order");
        }
        let clean_point = create_manual_snapshot(&db_state).expect("create clean point");
        stage_restore_from_point(&db_state, &clean_point.id).expect("stage clean restore");

        let repair_source_dir = temp_app_dir("recovery_apply_staged_repair_source");
        let repair_source_db = db::init(&repair_source_dir).expect("init repair source db");
        let repair_point =
            create_manual_snapshot(&repair_source_db).expect("create clean source point");
        mutate_snapshot(&repair_point, |conn| {
            seed_native_repair_queue_row(conn);
        });
        drop(repair_source_db);

        let pending_dir = pending_restore_dir(&recovery_root_for_db(&db_state));
        fs::copy(
            PathBuf::from(repair_point.snapshot_path),
            pending_dir.join(SNAPSHOT_FILE_NAME),
        )
        .expect("replace staged snapshot with repair-bearing database");
        drop(db_state);

        let error = maybe_apply_pending_restore(&app_data_dir)
            .expect_err("repair data injected into staged snapshot must block apply");
        assert!(error.contains("REPAIR_RECOVERY_RESTORE_BLOCKED"));
        let conn =
            Connection::open(app_data_dir.join("pos.db")).expect("open unchanged current db");
        let current_order_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM orders WHERE id = 'current-order-must-survive'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            current_order_count, 1,
            "current database was replaced before guard"
        );
        assert!(
            !pending_dir.join("rollback").exists(),
            "blocked staged apply moved current database files"
        );
        drop(conn);

        let _ = fs::remove_dir_all(app_data_dir);
        let _ = fs::remove_dir_all(repair_source_dir);
    }

    #[test]
    fn pending_restore_rejects_metadata_controlled_snapshot_path_before_live_mutation() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let app_data_dir = temp_app_dir("recovery_apply_metadata_path_escape");
        let db_state = db::init(&app_data_dir).expect("init current db");
        let point = create_manual_snapshot(&db_state).expect("create canonical restore point");
        {
            let conn = db_state.conn.lock().expect("lock current db");
            conn.execute(
                "INSERT INTO orders (
                     id, items, total_amount, total_amount_cents, status, sync_status,
                     created_at, updated_at
                 ) VALUES (
                     'current-order-must-remain', '[]', 4.0, 400, 'pending', 'synced',
                     datetime('now'), datetime('now')
                 )",
                [],
            )
            .expect("seed current order");
        }
        stage_restore_from_point(&db_state, &point.id).expect("stage canonical restore");

        let external_dir = temp_app_dir("recovery_apply_metadata_path_escape_external");
        let external_db = db::init(&external_dir).expect("init external db");
        drop(external_db);

        let pending_dir = pending_restore_dir(&recovery_root_for_db(&db_state));
        let restore_file = pending_dir.join(RESTORE_FILE_NAME);
        let mut pending: PendingRestoreMetadata = serde_json::from_str(
            &fs::read_to_string(&restore_file).expect("read staged restore metadata"),
        )
        .expect("parse staged restore metadata");
        pending.staged_snapshot_path = external_dir.join("pos.db").to_string_lossy().to_string();
        write_json_file(&restore_file, &pending).expect("tamper staged snapshot path");
        drop(db_state);

        let error = maybe_apply_pending_restore(&app_data_dir)
            .expect_err("metadata-controlled snapshot path must fail closed");
        assert!(
            error.contains("RECOVERY_RESTORE_INVALID_STAGED_PATH"),
            "{error}"
        );
        let conn = Connection::open(app_data_dir.join("pos.db")).expect("open current db");
        let current_order_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM orders WHERE id = 'current-order-must-remain'",
                [],
                |row| row.get(0),
            )
            .expect("count preserved current order");
        assert_eq!(current_order_count, 1);
        assert!(
            !pending_dir.join("rollback").exists(),
            "path validation moved live files"
        );
        drop(conn);

        let _ = fs::remove_dir_all(app_data_dir);
        let _ = fs::remove_dir_all(external_dir);
    }

    #[test]
    fn partial_live_move_failure_restores_moved_files_without_deleting_unmoved_sidecars() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let app_data_dir = temp_app_dir("recovery_apply_partial_move_rollback");
        let db_state = db::init(&app_data_dir).expect("init current db");
        {
            let conn = db_state.conn.lock().expect("lock current db");
            conn.execute(
                "INSERT INTO orders (
                     id, items, total_amount, total_amount_cents, status, sync_status,
                     created_at, updated_at
                 ) VALUES (
                     'partial-move-current-order', '[]', 6.0, 600, 'pending', 'synced',
                     datetime('now'), datetime('now')
                 )",
                [],
            )
            .expect("seed current order");
        }
        let point = create_manual_snapshot(&db_state).expect("create restore point");
        stage_restore_from_point(&db_state, &point.id).expect("stage restore");
        drop(db_state);

        let db_path = app_data_dir.join("pos.db");
        let original_db = fs::read(&db_path).expect("read original db bytes");
        let mut hooks = DeterministicPendingRestoreHooks {
            create_live_sidecars_in: Some(app_data_dir.clone()),
            fail_before_move: Some(1),
            ..Default::default()
        };
        let error = maybe_apply_pending_restore_with_hooks(&app_data_dir, &mut hooks)
            .expect_err("second live-file move must fail deterministically");
        assert!(error.contains("injected live move failure at index 1"));
        assert_eq!(
            fs::read(&db_path).expect("restored original db"),
            original_db
        );
        assert_eq!(
            fs::read(app_data_dir.join("pos.db-wal")).expect("unmoved wal"),
            b"original-live-wal"
        );
        assert_eq!(
            fs::read(app_data_dir.join("pos.db-shm")).expect("unmoved shm"),
            b"original-live-shm"
        );
        assert!(
            !pending_restore_dir(&recovery_root_for_app_data(&app_data_dir))
                .join("rollback")
                .exists(),
            "successful rollback left a rollback directory"
        );

        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn rollback_failure_is_reported_together_with_the_original_move_failure() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let app_data_dir = temp_app_dir("recovery_apply_rollback_error_observable");
        let db_state = db::init(&app_data_dir).expect("init current db");
        let point = create_manual_snapshot(&db_state).expect("create restore point");
        stage_restore_from_point(&db_state, &point.id).expect("stage restore");
        drop(db_state);

        let mut hooks = DeterministicPendingRestoreHooks {
            create_live_sidecars_in: Some(app_data_dir.clone()),
            fail_before_move: Some(1),
            fail_rollback_file_name: Some("pos.db".to_string()),
            ..Default::default()
        };
        let error = maybe_apply_pending_restore_with_hooks(&app_data_dir, &mut hooks)
            .expect_err("injected rollback failure must be surfaced");
        assert!(error.contains("injected live move failure at index 1"));
        assert!(
            error.contains("RECOVERY_RESTORE_ROLLBACK_FAILED"),
            "{error}"
        );
        assert!(error.contains("injected rollback failure for"), "{error}");
        assert!(
            pending_restore_dir(&recovery_root_for_app_data(&app_data_dir))
                .join("rollback")
                .join("pos.db")
                .exists(),
            "failed rollback lost the recoverable database backup"
        );

        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn staged_bytes_swapped_after_validation_are_rejected_by_final_database_verification() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let app_data_dir = temp_app_dir("recovery_apply_post_validation_swap");
        let db_state = db::init(&app_data_dir).expect("init current db");
        let point = create_manual_snapshot(&db_state).expect("create clean target point");
        {
            let conn = db_state.conn.lock().expect("lock current db");
            conn.execute(
                "INSERT INTO orders (
                     id, items, total_amount, total_amount_cents, status, sync_status,
                     created_at, updated_at
                 ) VALUES (
                     'post-copy-current-order', '[]', 8.0, 800, 'pending', 'synced',
                     datetime('now'), datetime('now')
                 )",
                [],
            )
            .expect("seed current order");
        }
        stage_restore_from_point(&db_state, &point.id).expect("stage clean restore");

        let source_dir = temp_app_dir("recovery_apply_post_validation_swap_source");
        let source_db = db::init(&source_dir).expect("init swap source db");
        let repair_point = create_manual_snapshot(&source_db).expect("create clean source point");
        mutate_snapshot(&repair_point, |conn| {
            seed_native_repair_queue_row(conn);
        });
        drop(source_db);
        drop(db_state);

        let mut hooks = DeterministicPendingRestoreHooks {
            swap_staged_with: Some(PathBuf::from(repair_point.snapshot_path)),
            ..Default::default()
        };
        let error = maybe_apply_pending_restore_with_hooks(&app_data_dir, &mut hooks)
            .expect_err("post-validation staged swap must fail closed");
        assert!(error.contains("REPAIR_RECOVERY_RESTORE_BLOCKED"), "{error}");
        let conn = Connection::open(app_data_dir.join("pos.db")).expect("open rolled-back db");
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM orders WHERE id = 'post-copy-current-order'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .expect("count preserved current order"),
            1
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM parity_sync_queue", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect("count rolled-back repair rows"),
            0
        );
        drop(conn);

        let _ = fs::remove_dir_all(app_data_dir);
        let _ = fs::remove_dir_all(source_dir);
    }

    #[test]
    fn marker_commit_failure_rolls_back_and_leaves_restore_retryable() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let app_data_dir = temp_app_dir("recovery_apply_marker_commit_failure");
        let db_state = db::init(&app_data_dir).expect("init current db");
        let point = create_manual_snapshot(&db_state).expect("create target point");
        {
            let conn = db_state.conn.lock().expect("lock current db");
            conn.execute(
                "INSERT INTO orders (
                     id, items, total_amount, total_amount_cents, status, sync_status,
                     created_at, updated_at
                 ) VALUES (
                     'marker-current-order', '[]', 9.0, 900, 'pending', 'synced',
                     datetime('now'), datetime('now')
                 )",
                [],
            )
            .expect("seed current order");
        }
        stage_restore_from_point(&db_state, &point.id).expect("stage restore");
        let pending_dir = pending_restore_dir(&recovery_root_for_db(&db_state));
        drop(db_state);

        let mut hooks = DeterministicPendingRestoreHooks {
            fail_before_marker_commit: true,
            ..Default::default()
        };
        let error = maybe_apply_pending_restore_with_hooks(&app_data_dir, &mut hooks)
            .expect_err("marker commit failure must roll back");
        assert!(error.contains("injected restore marker commit failure"));
        assert!(pending_dir.join(RESTORE_FILE_NAME).exists());
        assert!(!pending_dir.join("restore.applied.json").exists());
        let conn = Connection::open(app_data_dir.join("pos.db")).expect("open rolled-back db");
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM orders WHERE id = 'marker-current-order'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .expect("count preserved current order"),
            1
        );
        drop(conn);

        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn cleanup_failure_after_marker_commit_is_observable_and_cannot_replay() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let app_data_dir = temp_app_dir("recovery_apply_committed_cleanup_failure");
        let db_state = db::init(&app_data_dir).expect("init current db");
        let point = create_manual_snapshot(&db_state).expect("create target point");
        {
            let conn = db_state.conn.lock().expect("lock current db");
            conn.execute(
                "INSERT INTO orders (
                     id, items, total_amount, total_amount_cents, status, sync_status,
                     created_at, updated_at
                 ) VALUES (
                     'cleanup-current-order', '[]', 10.0, 1000, 'pending', 'synced',
                     datetime('now'), datetime('now')
                 )",
                [],
            )
            .expect("seed current order");
        }
        stage_restore_from_point(&db_state, &point.id).expect("stage restore");
        let pending_dir = pending_restore_dir(&recovery_root_for_db(&db_state));
        drop(db_state);

        let mut hooks = DeterministicPendingRestoreHooks {
            fail_before_cleanup: true,
            ..Default::default()
        };
        let error = maybe_apply_pending_restore_with_hooks(&app_data_dir, &mut hooks)
            .expect_err("committed cleanup failure must be visible");
        assert!(
            error.contains("RECOVERY_RESTORE_APPLIED_CLEANUP_FAILED"),
            "{error}"
        );
        assert!(!pending_dir.join(RESTORE_FILE_NAME).exists());
        assert!(pending_dir.join("restore.applied.json").exists());
        assert_eq!(
            maybe_apply_pending_restore(&app_data_dir).expect("recheck consumed marker"),
            None,
            "a committed restore marker was replayable"
        );
        let conn = Connection::open(app_data_dir.join("pos.db")).expect("open applied db");
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM orders WHERE id = 'cleanup-current-order'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .expect("count removed current order"),
            0
        );
        drop(conn);

        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn scheduled_snapshot_skips_unchanged_state() {
        let app_data_dir = temp_app_dir("recovery_scheduled");
        let db_state = db::init(&app_data_dir).expect("init db");

        assert!(maybe_create_scheduled_snapshot(&db_state)
            .expect("create first scheduled snapshot")
            .is_some());
        assert!(maybe_create_scheduled_snapshot(&db_state)
            .expect("skip unchanged snapshot")
            .is_none());

        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn staged_v73_restore_cancels_replayable_jobs_with_history_timestamps() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let app_data_dir = temp_app_dir("recovery_restore");
        {
            let db_state = db::init(&app_data_dir).expect("init db");
            {
                let conn = db_state.conn.lock().expect("lock db");
                db::set_setting(&conn, "terminal", "terminal_id", "terminal-restore")
                    .expect("set terminal");
                // W4e Step 0: dual-populate (8.5 â†’ 850).
                conn.execute(
                    "INSERT INTO orders (
                        id, items, total_amount, total_amount_cents, status, order_type, sync_status, created_at, updated_at
                     ) VALUES (?1, '[]', 8.5, 850, 'completed', 'pickup', 'synced', datetime('now'), datetime('now'))",
                    params!["order-before"],
                )
                .expect("insert original order");
                conn.execute(
                    "INSERT INTO print_jobs (
                        id, entity_type, entity_id, status, created_at, updated_at
                     ) VALUES (?1, 'order_receipt', 'order-before', 'pending', datetime('now'), datetime('now'))",
                    params!["job-before-pending"],
                )
                .expect("insert pending print job");
                conn.execute(
                    "INSERT INTO print_jobs (
                        id, entity_type, entity_id, status, created_at, updated_at
                     ) VALUES (?1, 'order_receipt', 'order-before', 'printing', datetime('now'), datetime('now'))",
                    params!["job-before-printing"],
                )
                .expect("insert printing print job");
            }
            let point = create_manual_snapshot(&db_state).expect("create snapshot");
            {
                let conn = db_state.conn.lock().expect("lock db");
                // W4e Step 0: dual-populate (9.5 â†’ 950).
                conn.execute(
                    "INSERT INTO orders (
                        id, items, total_amount, total_amount_cents, status, order_type, sync_status, created_at, updated_at
                     ) VALUES (?1, '[]', 9.5, 950, 'completed', 'pickup', 'synced', datetime('now'), datetime('now'))",
                    params!["order-after"],
                )
                .expect("insert later order");
            }
            assert_eq!(count_orders(&app_data_dir), 2);
            stage_restore_from_point(&db_state, &point.id).expect("stage restore");
        }

        let restore_started_at = Utc::now();
        maybe_apply_pending_restore(&app_data_dir)
            .expect("apply pending restore")
            .expect("restore payload");
        let restore_finished_at = Utc::now();
        assert_eq!(count_orders(&app_data_dir), 1);
        assert_eq!(count_print_jobs_by_status(&app_data_dir, "cancelled"), 2);
        assert_eq!(count_print_jobs_by_status(&app_data_dir, "pending"), 0);
        assert_eq!(count_print_jobs_by_status(&app_data_dir, "printing"), 0);

        let history_expires_at = {
            let conn = Connection::open(app_data_dir.join("pos.db")).expect("open restored db");
            let mut statement = conn
                .prepare(
                    "SELECT id, updated_at, completed_at, history_expires_at
                     FROM print_jobs
                     ORDER BY id",
                )
                .expect("prepare restored print history query");
            let rows = statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })
                .expect("query restored print history")
                .collect::<Result<Vec<_>, _>>()
                .expect("collect restored print history");

            assert_eq!(rows.len(), 2);
            let mut common_expiry = None;
            for (id, updated_at, completed_at, history_expires_at) in rows {
                let completed_at = completed_at
                    .unwrap_or_else(|| panic!("restored job {id} missing completed_at"));
                let history_expires_at = history_expires_at
                    .unwrap_or_else(|| panic!("restored job {id} missing history_expires_at"));
                assert_eq!(completed_at, updated_at, "restored job {id}");

                let completed_at_utc = DateTime::parse_from_rfc3339(&completed_at)
                    .expect("parse restored completion timestamp")
                    .with_timezone(&Utc);
                assert!(completed_at_utc >= restore_started_at, "restored job {id}");
                assert!(completed_at_utc <= restore_finished_at, "restored job {id}");

                let expected_expiry = (completed_at_utc + Duration::days(30))
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string();
                assert_eq!(history_expires_at, expected_expiry, "restored job {id}");
                if let Some(expected_common_expiry) = &common_expiry {
                    assert_eq!(&history_expires_at, expected_common_expiry);
                } else {
                    common_expiry = Some(history_expires_at);
                }
            }
            common_expiry.expect("restored print history expiry")
        };

        let history_expires_at =
            chrono::NaiveDateTime::parse_from_str(&history_expires_at, "%Y-%m-%d %H:%M:%S")
                .expect("parse restored history expiry")
                .and_utc();
        let restored_db = db::init(&app_data_dir).expect("reopen restored db");
        let before_expiry = crate::print_history::purge_expired_print_jobs_at(
            &restored_db,
            &app_data_dir,
            history_expires_at - Duration::seconds(1),
        )
        .expect("purge restored history before expiry");
        assert_eq!(before_expiry.rows_deleted, 0);
        let at_expiry = crate::print_history::purge_expired_print_jobs_at(
            &restored_db,
            &app_data_dir,
            history_expires_at,
        )
        .expect("purge restored history at expiry");
        assert_eq!(at_expiry.rows_deleted, 2);
        drop(restored_db);

        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn staged_v73_restore_releases_orphan_lanes_but_preserves_owned_windows_attempt() {
        let _keys = crate::tests::fake_keyring::install_empty();
        use crate::print_dispatch::{
            DispatchError, DispatchManager, DispatchState, PrinterTargetKey,
        };

        let app_data_dir = temp_app_dir("recovery_restore_attempts");
        let nonce = Uuid::new_v4().to_string();
        let raw_target = PrinterTargetKey::RawTcp {
            host: format!("restore-raw-{nonce}.local"),
            port: 9100,
        };
        let serial_target = PrinterTargetKey::Serial {
            port_name: format!("COM-{nonce}"),
            baud_rate: 115_200,
        };
        let invalid_windows_target =
            PrinterTargetKey::WindowsQueue(format!("Restore Invalid {nonce}"));
        let owned_windows_target = PrinterTargetKey::WindowsQueue(format!("Restore Owned {nonce}"));
        let raw_job = Uuid::new_v4();
        let serial_job = Uuid::new_v4();
        let invalid_windows_job = Uuid::new_v4();
        let owned_windows_job = Uuid::new_v4();
        let raw_attempt = Uuid::new_v4();
        let serial_attempt = Uuid::new_v4();
        let invalid_windows_attempt = Uuid::new_v4();
        let owned_windows_attempt = Uuid::new_v4();
        let stale_target_keys;

        {
            let db_state = db::init(&app_data_dir).expect("init v73 restore db");
            {
                let conn = db_state.conn.lock().expect("lock v73 restore db");
                insert_restored_job_attempt(
                    &conn,
                    raw_job,
                    "pending",
                    raw_attempt,
                    &raw_target,
                    "submitting",
                    None,
                );
                insert_restored_job_attempt(
                    &conn,
                    serial_job,
                    "printing",
                    serial_attempt,
                    &serial_target,
                    "unknown",
                    None,
                );
                insert_restored_job_attempt(
                    &conn,
                    invalid_windows_job,
                    "pending",
                    invalid_windows_attempt,
                    &invalid_windows_target,
                    "windows_queued",
                    Some(0),
                );
                insert_restored_job_attempt(
                    &conn,
                    owned_windows_job,
                    "printing",
                    owned_windows_attempt,
                    &owned_windows_target,
                    "windows_queued",
                    Some(4_242),
                );
                stale_target_keys = [
                    insert_stale_target_circuit(&conn, &raw_target),
                    insert_stale_target_circuit(&conn, &serial_target),
                    insert_stale_target_circuit(&conn, &invalid_windows_target),
                ];
            }
            let point = create_manual_snapshot(&db_state).expect("create v73 attempt snapshot");
            stage_restore_from_point(&db_state, &point.id).expect("stage v73 attempt restore");
        }

        let restore_started_at = Utc::now();
        maybe_apply_pending_restore(&app_data_dir)
            .expect("apply v73 attempt restore")
            .expect("v73 attempt restore payload");
        let restore_finished_at = Utc::now();

        let conn = Connection::open(app_data_dir.join("pos.db")).expect("open restored v73 db");
        let mut restore_stamp = None;
        for job_id in [raw_job, serial_job, invalid_windows_job, owned_windows_job] {
            let row: (String, String, Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT status, updated_at, completed_at, history_expires_at
                     FROM print_jobs WHERE id = ?1",
                    [job_id.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .expect("read restored parent metadata");
            assert_eq!(row.0, "cancelled", "restored parent {job_id}");
            assert_eq!(row.2.as_deref(), Some(row.1.as_str()));
            let restored_at = DateTime::parse_from_rfc3339(&row.1)
                .expect("parse restored parent timestamp")
                .with_timezone(&Utc);
            assert!(restored_at >= restore_started_at);
            assert!(restored_at <= restore_finished_at);
            assert_eq!(
                row.3,
                Some(
                    (restored_at + Duration::days(30))
                        .format("%Y-%m-%d %H:%M:%S")
                        .to_string()
                )
            );
            if let Some(expected) = &restore_stamp {
                assert_eq!(&row.1, expected);
            } else {
                restore_stamp = Some(row.1);
            }
        }
        let restore_stamp = restore_stamp.expect("common restore timestamp");

        for attempt_id in [raw_attempt, serial_attempt, invalid_windows_attempt] {
            let row: (
                String,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
            ) = conn
                .query_row(
                    "SELECT state, last_seen_at, completed_at, cancel_confirmed_at, last_error
                     FROM print_job_attempts WHERE id = ?1",
                    [attempt_id.to_string()],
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
                .expect("read terminalized restored attempt");
            assert_eq!(row.0, "cancelled", "restored attempt {attempt_id}");
            assert_eq!(row.1.as_deref(), Some(restore_stamp.as_str()));
            assert_eq!(row.2.as_deref(), Some(restore_stamp.as_str()));
            assert_eq!(row.3.as_deref(), Some(restore_stamp.as_str()));
            assert_eq!(
                row.4.as_deref(),
                Some("Recovery cancelled an orphaned attempt; previous print outcome is unknown")
            );
        }

        let owned: (String, i64, Option<String>, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT state, spool_job_id, completed_at, cancel_confirmed_at, last_error
                 FROM print_job_attempts WHERE id = ?1",
                [owned_windows_attempt.to_string()],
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
            .expect("read preserved owned Windows attempt");
        assert_eq!(owned, ("windows_queued".into(), 4_242, None, None, None));

        for target_key in stale_target_keys {
            let row: (String, Option<String>, Option<String>, String) = conn
                .query_row(
                    "SELECT circuit_state, blocked_reason, blocked_at, updated_at
                     FROM print_target_state WHERE target_key = ?1",
                    [target_key],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .expect("read reset restored target circuit");
            assert_eq!(row, ("closed".into(), None, None, restore_stamp.clone()));
        }

        let manager = DispatchManager::hydrate(&conn).expect("hydrate restored dispatch manager");
        for target in [raw_target, serial_target, invalid_windows_target] {
            let mut lease = manager
                .claim(target)
                .expect("terminalized restored lane must be claimable");
            lease.release_unstarted();
        }
        assert!(matches!(
            manager.claim(owned_windows_target.clone()),
            Err(DispatchError::LaneBusy)
        ));
        let active =
            crate::print_dispatch::active_attempts_for_target(&conn, &owned_windows_target)
                .expect("owned Windows attempt remains reconcilable");
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].identity.attempt_id, owned_windows_attempt);
        assert_eq!(active[0].state, DispatchState::WindowsQueued);
        assert_eq!(active[0].spool_job_id, Some(4_242));
        drop(conn);

        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn restore_preserves_every_valid_windows_attempt_despite_newer_active_and_terminal_attempts() {
        use crate::print_dispatch::{DispatchError, DispatchManager, PrinterTargetKey};

        let app_data_dir = temp_app_dir("recovery_restore_windows_contract");
        let db_state = db::init(&app_data_dir).expect("init Windows contract restore db");
        let nonce = Uuid::new_v4().to_string();
        let valid_target = PrinterTargetKey::WindowsQueue(format!("Valid Restore {nonce}"));
        let created_target = PrinterTargetKey::WindowsQueue(format!("Created Restore {nonce}"));
        let submitting_target =
            PrinterTargetKey::WindowsQueue(format!("Submitting Restore {nonce}"));
        let fractional_target =
            PrinterTargetKey::WindowsQueue(format!("Fractional Restore {nonce}"));
        let blob_target = PrinterTargetKey::WindowsQueue(format!("Blob Restore {nonce}"));
        let shared_target = PrinterTargetKey::WindowsQueue(format!("Shared Restore {nonce}"));
        let terminal_target = PrinterTargetKey::WindowsQueue(format!("Terminal Restore {nonce}"));
        let bad_marker_target =
            PrinterTargetKey::WindowsQueue(format!("Bad Marker Restore {nonce}"));
        let too_large_target = PrinterTargetKey::WindowsQueue(format!("Too Large Restore {nonce}"));

        let valid_job = Uuid::new_v4();
        let created_job = Uuid::new_v4();
        let submitting_job = Uuid::new_v4();
        let fractional_job = Uuid::new_v4();
        let blob_job = Uuid::new_v4();
        let multi_attempt_job = Uuid::new_v4();
        let bad_marker_job = Uuid::new_v4();
        let too_large_job = Uuid::new_v4();
        let valid_attempt = Uuid::new_v4();
        let created_attempt = Uuid::new_v4();
        let submitting_attempt = Uuid::new_v4();
        let fractional_attempt = Uuid::new_v4();
        let blob_attempt = Uuid::new_v4();
        let non_latest_attempt = Uuid::new_v4();
        let same_target_active_attempt = Uuid::new_v4();
        let newer_terminal_attempt = Uuid::new_v4();
        let bad_marker_attempt = Uuid::new_v4();
        let too_large_attempt = Uuid::new_v4();

        {
            let conn = db_state
                .conn
                .lock()
                .expect("lock Windows contract restore db");
            for (job, attempt, target, state, spool_job_id) in [
                (
                    valid_job,
                    valid_attempt,
                    &valid_target,
                    "windows_queued",
                    1_i64,
                ),
                (created_job, created_attempt, &created_target, "created", 2),
                (
                    submitting_job,
                    submitting_attempt,
                    &submitting_target,
                    "submitting",
                    3,
                ),
                (
                    fractional_job,
                    fractional_attempt,
                    &fractional_target,
                    "windows_queued",
                    4,
                ),
                (blob_job, blob_attempt, &blob_target, "windows_queued", 5),
                (
                    multi_attempt_job,
                    non_latest_attempt,
                    &shared_target,
                    "windows_queued",
                    6,
                ),
                (
                    bad_marker_job,
                    bad_marker_attempt,
                    &bad_marker_target,
                    "windows_queued",
                    8,
                ),
                (
                    too_large_job,
                    too_large_attempt,
                    &too_large_target,
                    "windows_queued",
                    i64::from(u32::MAX) + 1,
                ),
            ] {
                insert_restored_job_attempt(
                    &conn,
                    job,
                    "pending",
                    attempt,
                    target,
                    state,
                    Some(spool_job_id),
                );
            }

            conn.execute(
                "UPDATE print_job_attempts
                 SET spool_job_id = CAST(4.5 AS REAL)
                 WHERE id = ?1",
                [fractional_attempt.to_string()],
            )
            .expect("store fractional REAL JobId");
            conn.execute(
                "UPDATE print_job_attempts
                 SET spool_job_id = X'00000005'
                 WHERE id = ?1",
                [blob_attempt.to_string()],
            )
            .expect("store BLOB JobId");
            conn.execute(
                "UPDATE print_job_attempts
                 SET document_name = 'not-a-pos-owned-document'
                 WHERE id = ?1",
                [bad_marker_attempt.to_string()],
            )
            .expect("corrupt restored ownership marker");

            let (_, shared_resolved_target) = stored_attempt_target(&shared_target);
            let same_target_document_name = crate::windows_spooler::format_document_marker(
                multi_attempt_job,
                same_target_active_attempt,
                "order_receipt",
            )
            .expect("format same-target restored attempt marker");
            conn.execute(
                "INSERT INTO print_job_attempts (
                    id, print_job_id, attempt_number, transport, resolved_target,
                    document_name, spool_job_id, state, bytes_requested, bytes_written,
                    started_at, last_seen_at
                 ) VALUES (?1, ?2, 2, 'windows', ?3, ?4, ?5, 'windows_queued',
                           10, 0, ?6, ?6)",
                params![
                    same_target_active_attempt.to_string(),
                    multi_attempt_job.to_string(),
                    shared_resolved_target,
                    same_target_document_name,
                    i64::from(u32::MAX),
                    "2026-07-01T00:00:01Z",
                ],
            )
            .expect("insert same-target restored Windows attempt");

            let (_, terminal_resolved_target) = stored_attempt_target(&terminal_target);
            let terminal_document_name = crate::windows_spooler::format_document_marker(
                multi_attempt_job,
                newer_terminal_attempt,
                "order_receipt",
            )
            .expect("format newer terminal restored attempt marker");
            conn.execute(
                "INSERT INTO print_job_attempts (
                    id, print_job_id, attempt_number, transport, resolved_target,
                    document_name, spool_job_id, state, bytes_requested, bytes_written,
                    started_at, last_seen_at, completed_at
                 ) VALUES (?1, ?2, 3, 'windows', ?3, ?4, ?5, 'spool_completed',
                           10, 10, ?6, ?6, ?6)",
                params![
                    newer_terminal_attempt.to_string(),
                    multi_attempt_job.to_string(),
                    terminal_resolved_target,
                    terminal_document_name,
                    9_i64,
                    "2026-07-01T00:00:02Z",
                ],
            )
            .expect("insert newer terminal restored Windows attempt");

            let stored_types: (String, String) = conn
                .query_row(
                    "SELECT
                       (SELECT typeof(spool_job_id) FROM print_job_attempts WHERE id = ?1),
                       (SELECT typeof(spool_job_id) FROM print_job_attempts WHERE id = ?2)",
                    params![fractional_attempt.to_string(), blob_attempt.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("read corrupt restored JobId storage classes");
            assert_eq!(stored_types, ("real".into(), "blob".into()));
        }

        cancel_replayable_restored_print_jobs(&db_state.db_path)
            .expect("cancel attempts outside Windows reconciliation contract");

        let conn = db_state
            .conn
            .lock()
            .expect("relock Windows contract restore db");
        for attempt_id in [
            valid_attempt,
            non_latest_attempt,
            same_target_active_attempt,
        ] {
            assert_eq!(
                conn.query_row(
                    "SELECT state FROM print_job_attempts WHERE id = ?1",
                    [attempt_id.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .expect("read preserved reconcilable attempt"),
                "windows_queued",
                "attempt {attempt_id} must remain reconcilable"
            );
        }
        for attempt_id in [
            created_attempt,
            submitting_attempt,
            fractional_attempt,
            blob_attempt,
            bad_marker_attempt,
            too_large_attempt,
        ] {
            let row: (String, Option<String>, Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT state, completed_at, cancel_confirmed_at, last_error
                     FROM print_job_attempts WHERE id = ?1",
                    [attempt_id.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .expect("read terminalized non-reconcilable attempt");
            assert_eq!(row.0, "cancelled", "attempt {attempt_id}");
            assert!(row.1.is_some(), "attempt {attempt_id}");
            assert_eq!(row.2, row.1, "attempt {attempt_id}");
            assert_eq!(
                row.3.as_deref(),
                Some("Recovery cancelled an orphaned attempt; previous print outcome is unknown"),
                "attempt {attempt_id}"
            );
        }
        for job_id in [valid_job, multi_attempt_job] {
            assert_eq!(
                conn.query_row(
                    "SELECT status FROM print_jobs WHERE id = ?1",
                    [job_id.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .expect("read restored parent cancellation"),
                "cancelled",
                "recovery must cancel parent replay without discarding reconcilable Windows attempts"
            );
        }

        let manager = DispatchManager::hydrate(&conn)
            .expect("hydrate only contract-valid restored Windows attempts");
        for target in [valid_target, shared_target] {
            assert!(matches!(
                manager.claim(target),
                Err(DispatchError::LaneBusy)
            ));
        }
        for target in [
            created_target,
            submitting_target,
            fractional_target,
            blob_target,
            bad_marker_target,
            too_large_target,
            terminal_target,
        ] {
            let mut lease = manager
                .claim(target)
                .expect("non-reconcilable restored Windows lane must be released");
            lease.release_unstarted();
        }
        drop(conn);
        drop(db_state);

        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn restore_cancellation_rolls_back_parent_attempt_and_circuit_together() {
        use crate::print_dispatch::PrinterTargetKey;

        let app_data_dir = temp_app_dir("recovery_restore_atomic");
        let db_state = db::init(&app_data_dir).expect("init atomic restore db");
        let job_id = Uuid::new_v4();
        let attempt_id = Uuid::new_v4();
        let target = PrinterTargetKey::RawTcp {
            host: format!("atomic-{}.local", Uuid::new_v4()),
            port: 9100,
        };
        let target_key;
        {
            let conn = db_state.conn.lock().expect("lock atomic restore db");
            insert_restored_job_attempt(
                &conn,
                job_id,
                "pending",
                attempt_id,
                &target,
                "submitting",
                None,
            );
            target_key = insert_stale_target_circuit(&conn, &target);
            conn.execute_batch(
                "CREATE TRIGGER inject_restore_final_parent_failure
                 AFTER UPDATE OF status ON print_jobs
                 WHEN NEW.status = 'cancelled'
                 BEGIN
                     SELECT CASE WHEN (
                         SELECT state FROM print_job_attempts
                         WHERE print_job_id = NEW.id
                     ) <> 'cancelled'
                     THEN RAISE(ABORT, 'attempt was not terminal before parent mutation') END;
                     SELECT CASE WHEN (
                         SELECT circuit_state FROM print_target_state LIMIT 1
                     ) <> 'closed'
                     THEN RAISE(ABORT, 'circuit was not reset before parent mutation') END;
                     SELECT RAISE(ABORT, 'injected after final parent mutation');
                 END;",
            )
            .expect("install final parent mutation failure trigger");
        }

        let error = cancel_replayable_restored_print_jobs(&db_state.db_path)
            .expect_err("final parent failure must roll back restore cancellation");
        assert!(error.contains("injected after final parent mutation"));

        let conn = db_state.conn.lock().expect("relock atomic restore db");
        let parent: (String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT status, completed_at, history_expires_at
                 FROM print_jobs WHERE id = ?1",
                [job_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("read rolled-back parent");
        assert_eq!(parent, ("pending".into(), None, None));
        let attempt: (String, Option<String>, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT state, completed_at, cancel_confirmed_at, last_error
                 FROM print_job_attempts WHERE id = ?1",
                [attempt_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("read rolled-back attempt");
        assert_eq!(attempt, ("submitting".into(), None, None, None));
        assert_eq!(
            conn.query_row(
                "SELECT circuit_state FROM print_target_state WHERE target_key = ?1",
                [target_key],
                |row| row.get::<_, String>(0),
            )
            .expect("read rolled-back circuit"),
            "open"
        );
        drop(conn);
        drop(db_state);

        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn restored_print_job_cancellation_supports_pre_v73_schema_without_history_columns() {
        let app_data_dir = temp_app_dir("recovery_restore_pre_v73");
        let db_path = app_data_dir.join("pre-v73.db");
        {
            let conn = Connection::open(&db_path).expect("open pre-v73 db");
            conn.execute_batch(
                "CREATE TABLE print_jobs (
                    id TEXT PRIMARY KEY,
                    status TEXT NOT NULL CHECK (
                        status IN ('pending', 'printing', 'printed', 'failed', 'cancelled')
                    ),
                    warning_code TEXT,
                    warning_message TEXT,
                    updated_at TEXT NOT NULL
                );
                INSERT INTO print_jobs (id, status, updated_at)
                VALUES ('legacy-pending', 'pending', '2026-07-01T00:00:00Z');
                INSERT INTO print_jobs (id, status, updated_at)
                VALUES ('legacy-printing', 'printing', '2026-07-01T00:00:00Z');",
            )
            .expect("create pre-v73 print job schema");
            let columns = read_table_columns(&conn, "print_jobs").expect("read pre-v73 columns");
            assert!(!columns.iter().any(|column| column == "completed_at"));
            assert!(!columns.iter().any(|column| column == "history_expires_at"));
        }

        assert_eq!(
            cancel_replayable_restored_print_jobs(&db_path)
                .expect("cancel replayable pre-v73 print jobs"),
            2
        );
        let conn = Connection::open(&db_path).expect("reopen pre-v73 db");
        let cancelled = conn
            .query_row(
                "SELECT COUNT(*) FROM print_jobs WHERE status = 'cancelled'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .expect("count cancelled pre-v73 print jobs");
        assert_eq!(cancelled, 2);
        drop(conn);

        let _ = fs::remove_dir_all(app_data_dir);
    }

    // ----------------------------------------------------------------------
    // Wave 5 C18 â€” collect_sync_backlog covers parity_sync_queue too
    // ----------------------------------------------------------------------

    #[test]
    fn point_marks_unsent_ledger_and_legacy_only_sales() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let db = db::init(&temp_app_dir("recovery_unsent_contents")).unwrap();
        let conn = db.conn.lock().unwrap();
        conn.execute_batch(
            "INSERT INTO orders (id, items, total_amount, total_amount_cents, status, sync_status)
             VALUES ('waiting','[]',4,400,'completed','pending'),
                    ('sent','[]',4,400,'completed','synced');",
        )
        .unwrap();
        let before = compute_operational_fingerprint(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO sync_queue(entity_type, entity_id, operation, payload, idempotency_key, status)
             VALUES ('order', 'legacy', 'INSERT', '{}', 'legacy', 'failed');"
        ).unwrap();
        assert_ne!(before, compute_operational_fingerprint(&conn).unwrap());
        assert_eq!(collect_table_counts(&conn).unwrap()["sync_queue"], 1);
        let backlog = collect_sync_backlog(&conn).unwrap();
        assert_eq!(backlog["orders"]["pending"], 1);
        assert_eq!(backlog["sync_queue"]["failed"], 1);
    }

    #[test]
    fn collect_sync_backlog_includes_parity_sync_queue_rows() {
        let app_data_dir = temp_app_dir("recovery_parity_backlog");
        let db_state = db::init(&app_data_dir).expect("init db");
        let conn = db_state.conn.lock().expect("lock db");

        // Seed BOTH queues so the test proves the aggregation covers
        // parity_sync_queue rows even when sync_queue is empty.
        conn.execute(
            "INSERT INTO parity_sync_queue
                (id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status)
             VALUES (?1, 'order_payments', 'pay-1', 'INSERT', '{}', 'org-1',
                     datetime('now'), 0, 1000, 0, 'payments',
                     'manual', 1, 'pending')",
            params!["queue-w5-c18-1"],
        )
        .expect("seed pending parity row");
        conn.execute(
            "INSERT INTO parity_sync_queue
                (id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, retry_delay_ms, priority, module_type,
                 conflict_strategy, version, status)
             VALUES (?1, 'order_payments', 'pay-2', 'INSERT', '{}', 'org-1',
                     datetime('now'), 0, 1000, 0, 'payments',
                     'manual', 1, 'failed')",
            params!["queue-w5-c18-2"],
        )
        .expect("seed failed parity row");

        let backlog = collect_sync_backlog(&conn).expect("collect backlog");
        let payments = backlog
            .get("order_payments")
            .expect("order_payments present in backlog after parity queue aggregation");
        assert_eq!(payments.get("pending").copied(), Some(1));
        assert_eq!(payments.get("failed").copied(), Some(1));

        drop(conn);
        let _ = fs::remove_dir_all(app_data_dir);
    }

    #[test]
    fn point_tables_include_parity_sync_queue_and_conflict_audit_log() {
        assert!(
            POINT_TABLES.contains(&"parity_sync_queue"),
            "W5 C18: POINT_TABLES must include parity_sync_queue so recovery \
             snapshots reflect the active queue"
        );
        assert!(
            POINT_TABLES.contains(&"conflict_audit_log"),
            "W5 C18: POINT_TABLES must include conflict_audit_log so recovery \
             snapshots reflect conflict history"
        );
        let fingerprint_tables: std::collections::HashSet<&str> =
            FINGERPRINT_TABLES.iter().map(|(t, _)| *t).collect();
        assert!(
            fingerprint_tables.contains("parity_sync_queue"),
            "W5 C18: FINGERPRINT_TABLES must include parity_sync_queue"
        );
    }
}
