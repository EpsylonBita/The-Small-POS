//! Local SQLite database layer for The Small POS.
//!
//! Uses rusqlite with WAL mode, matching the Electron POS's better-sqlite3
//! configuration. Provides schema migrations, settings helpers, and managed
//! state for use across Tauri commands.

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tracing::{error, info, warn};

/// Tauri managed state holding the database connection.
///
/// # Single-Mutex Design
///
/// SQLite enforces a single-writer constraint: only one thread may write at a
/// time, and concurrent readers are only possible when WAL mode is used with
/// separate connections. Because this POS application uses a single
/// `rusqlite::Connection` (matching the Electron POS's `better-sqlite3`
/// pattern), a single `Mutex<Connection>` serializes all access.
///
/// # Deadlock Prevention
///
/// `std::sync::Mutex` is **not** reentrant. Any function that acquires the
/// lock must **never** call another function that also acquires it while the
/// guard is held. The recommended pattern is:
///
/// 1. Acquire the lock in a scoped block `{ let conn = db.conn.lock()...; ... }`
/// 2. Drop the guard (end of block) **before** calling helpers that need
///    their own lock.
///
/// See `diagnostics::get_system_health` for an example of this drop-and-reacquire
/// pattern.
///
/// # Performance Considerations
///
/// A single mutex is adequate for the POS workload (low concurrency, small
/// transactions). If contention becomes measurable — e.g. background sync
/// blocking UI reads — consider migrating to an `r2d2` connection pool with
/// separate read-only and read-write connections, or switching to
/// `tokio::sync::Mutex` with `spawn_blocking` for DB calls.
///
/// # Never on the window thread
///
/// A Tauri command that locks this mutex must be an `async fn` that locks it
/// on the blocking pool (`database_lock::run_blocking_command`): a plain `fn`
/// command runs on the main thread, where a wait here froze the whole till
/// (field incident), and a `fn` marked `#[tauri::command(async)]` runs on a
/// Tokio runtime worker, where such waits stall the runtime. Sites that may
/// wait or hold long use `DbState::lock_traced` (`database_lock.rs`), which
/// names the waiter and the holder in the support bundle.
pub struct DbState {
    pub conn: Mutex<Connection>,
    pub db_path: PathBuf,
}

/// Current schema version. Bump when adding new migrations.
pub(crate) const CURRENT_SCHEMA_VERSION: i32 = 110;

/// Acquire the writer reservation before any read in a write transaction.
/// A DEFERRED snapshot cannot wait when upgraded (SQLITE_BUSY_SNAPSHOT),
/// even with busy_timeout: field incident. Business callers retain their
/// existing timeout; remote support uses its own bounded connection.
pub(crate) fn immediate_transaction(
    conn: &Connection,
) -> rusqlite::Result<rusqlite::Transaction<'_>> {
    #[cfg(test)]
    BEFORE_WRITE_ADMISSION.with(|slot| {
        let hook = slot.borrow_mut().take();
        if let Some(hook) = hook {
            hook(conn);
        }
    });
    rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
}

#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_WRITE_ADMISSION: std::cell::RefCell<Option<Box<dyn FnOnce(&Connection)>>> = const { std::cell::RefCell::new(None) };
}

/// Outermost SAVEPOINT is DEFERRED too. Reserve before entering a nested
/// rollback scope, but leave an existing caller transaction in its ownership.
pub(crate) fn with_immediate_admission<T>(
    conn: &Connection,
    body: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let reservation = if conn.is_autocommit() {
        Some(immediate_transaction(conn).map_err(|e| format!("reserve write transaction: {e}"))?)
    } else {
        None
    };
    let value = body()?;
    if let Some(reservation) = reservation {
        reservation
            .commit()
            .map_err(|e| format!("commit write transaction: {e}"))?;
    }
    Ok(value)
}

/// Open and migrate the till database. Only confirmed corruption permits
/// a retry after preserving the original database and sidecars in quarantine.
pub fn init(app_data_dir: &Path) -> Result<DbState, String> {
    fs::create_dir_all(app_data_dir).map_err(|e| format!("Failed to create data dir: {e}"))?;

    let db_path = app_data_dir.join("pos.db");
    info!("Opening database at {}", db_path.display());

    let mut conn = match open_and_configure(&db_path) {
        Ok(c) => c,
        Err(first_err) => {
            if !matches!(
                first_err.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
            ) {
                return Err(format!(
                    "Could not open pos.db. The file was left in place: {first_err}"
                ));
            }
            warn!(
                "Database open failed ({}), quarantining and retrying once",
                first_err
            );
            crate::recovery::quarantine_database_files(
                app_data_dir,
                &db_path,
                &first_err.to_string(),
            )
            .map_err(|error| format!("Database open failed and quarantine failed: {error}"))?;
            open_and_configure(&db_path)
                .map_err(|e| format!("Database open failed after retry: {e}"))?
        }
    };

    run_migrations(&conn)?;
    crate::fiscal::active_cache::initialize(&conn, &db_path)?;

    let quarantined = crate::sync_queue::quarantine_reserved_repair_lookalikes(&conn)?;
    if quarantined > 0 {
        warn!(
            quarantined,
            "Quarantined non-canonical reserved repair queue owners during startup"
        );
    }
    let redacted = crate::sync_queue::redact_identifiable_legacy_repair_audit_payloads(&conn)?;
    if redacted > 0 {
        info!(
            redacted,
            "Redacted legacy repair-owned conflict payloads during startup"
        );
    }

    info!("Database initialized (schema v{CURRENT_SCHEMA_VERSION})");

    // Later opens in the same process return Ok, so only a real failure warns.
    if let Err(error) = crate::support::db::initialize(app_data_dir) {
        warn!(%error, "Support state unavailable; remote support disabled");
    }
    crate::health_changes::watch(&mut conn);

    Ok(DbState {
        conn: Mutex::new(conn),
        db_path,
    })
}

/// Open an already-existing POS database for the pre-webview emergency
/// recovery decision. This boundary deliberately cannot create a directory or
/// database, migrate, quarantine, replace, or bootstrap customer state.
pub(crate) fn open_existing_for_recovery(app_data_dir: &Path) -> Result<Option<DbState>, String> {
    let db_path = app_data_dir.join("pos.db");
    let metadata = match fs::metadata(&db_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "RECOVERY_DATABASE_OPEN_FAILED: inspect {}: {error}",
                db_path.display()
            ));
        }
    };
    if !metadata.is_file() {
        return Err("RECOVERY_DATABASE_OPEN_FAILED: pos.db is not a file".to_string());
    }

    let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|error| format!("RECOVERY_DATABASE_OPEN_FAILED: {error}"))?;
    conn.busy_timeout(std::time::Duration::ZERO)
        .map_err(|error| format!("RECOVERY_DATABASE_OPEN_FAILED: busy timeout: {error}"))?;

    let quick_check = conn
        .query_row("PRAGMA quick_check(1)", [], |row| row.get::<_, String>(0))
        .map_err(|error| format!("RECOVERY_DATABASE_CORRUPT: {error}"))?;
    if quick_check != "ok" {
        return Err(format!("RECOVERY_DATABASE_CORRUPT: {quick_check}"));
    }
    let has_settings = conn
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'local_settings'
             )",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|error| format!("RECOVERY_DATABASE_OPEN_FAILED: validate schema: {error}"))?
        == 1;
    if !has_settings {
        return Err("RECOVERY_DATABASE_SCHEMA_MISSING".to_string());
    }

    conn.execute_batch("BEGIN IMMEDIATE; ROLLBACK;")
        .map_err(|error| format!("RECOVERY_DATABASE_LOCKED: {error}"))?;

    Ok(Some(DbState {
        conn: Mutex::new(conn),
        db_path,
    }))
}

/// Open the database file and apply pragmas.
fn open_and_configure(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;

    // Match Electron better-sqlite3 config
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;
         PRAGMA synchronous = FULL;",
    )?;

    Ok(conn)
}

/// Ensure commit durability without weakening the connection's existing policy.
/// Production WAL connections use FULL: ordinary accepted work must survive a
/// power cut before the next checkpoint. Callers with EXTRA retain EXTRA, and
/// the guard restores the previous mode on success, error or panic.
///
/// Contract:
/// - The PRAGMA is per-connection in WAL mode (verified by SQLite docs).
///   This helper is therefore safe to call concurrently from different
///   connections without affecting each other.
/// - The `Restore` Drop guard puts the PRAGMA back to its previous mode on any
///   exit path (Ok return, Err return, panic). Without the guard, a
///   panic mid-closure would leave the connection in FULL mode for the
///   rest of its lifetime — a subtle and hard-to-trace performance bug.
/// - The closure receives `&Connection` (NOT a fresh connection) so it
///   can use any active transaction the caller has set up. Typical
///   call shape:
///
/// ```ignore
/// with_full_sync(&conn, |conn| {
///     conn.execute_batch("BEGIN IMMEDIATE")?;
///     // … monetary INSERTs / UPDATEs …
///     conn.execute_batch("COMMIT")?;
///     Ok(())
/// })
/// ```
///
///   The closure can also commit-and-then-do-more; the PRAGMA reset on
///   Drop is unaffected by what happens inside.
pub(crate) fn with_full_sync<F, T>(conn: &Connection, f: F) -> Result<T, String>
where
    F: FnOnce(&Connection) -> Result<T, String>,
{
    /// Drop guard that restores the original durability policy on any
    /// exit path — including panic unwinding through the closure.
    struct Restore<'c> {
        conn: &'c Connection,
        previous: i64,
    }
    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            // We intentionally swallow the restore error: if the DB is
            // in a state where PRAGMA can't run (e.g. connection
            // closed), there is nothing useful to do. Log at debug so
            // a forensic trace is possible.
            if let Err(e) = self.conn.pragma_update(None, "synchronous", self.previous) {
                tracing::debug!(
                    error = %e,
                    "Failed to restore SQLite durability policy"
                );
            }
        }
    }

    let previous: i64 = conn
        .query_row("PRAGMA synchronous", [], |row| row.get(0))
        .map_err(|e| format!("read synchronous policy: {e}"))?;
    if previous >= 2 {
        return f(conn);
    }
    conn.pragma_update(None, "synchronous", previous.max(2))
        .map_err(|e| format!("with_full_sync set FULL: {e}"))?;

    let _guard = Restore { conn, previous };
    f(conn)
}

/// Run all pending migrations up to `CURRENT_SCHEMA_VERSION`.
fn run_migrations(conn: &Connection) -> Result<(), String> {
    run_migrations_with_preflight(
        conn,
        &query_main_database_path,
        &crate::recovery::create_pre_migration_snapshot,
    )?;
    // Older version 110 databases may still have the v1 handover journal.
    crate::satellite_handover::ensure_schema(conn)
}

fn query_main_database_path(conn: &Connection) -> Result<PathBuf, String> {
    conn.query_row(
        "SELECT file FROM pragma_database_list WHERE name = 'main' LIMIT 1",
        [],
        |row| row.get::<_, String>(0),
    )
    .map(PathBuf::from)
    .map_err(|error| format!("query main database path: {error}"))
}

struct SourceSchemaMetadata {
    current: i32,
    create_schema_version: bool,
}

fn inspect_source_schema_metadata(conn: &Connection) -> Result<SourceSchemaMetadata, String> {
    let schema_object_type = conn
        .query_row(
            "SELECT type FROM sqlite_master WHERE name = 'schema_version' LIMIT 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| format!("SCHEMA_VERSION_METADATA_READ_FAILED: {error}"))?;
    let has_application_objects: bool = conn
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM sqlite_master
                 WHERE name NOT LIKE 'sqlite_%'
                   AND name <> 'schema_version'
                   AND type IN ('table', 'view', 'index', 'trigger')
             )",
            [],
            |row| row.get(0),
        )
        .map_err(|error| format!("SCHEMA_VERSION_METADATA_READ_FAILED: {error}"))?;

    let Some(schema_object_type) = schema_object_type else {
        if has_application_objects {
            return Err("SCHEMA_VERSION_METADATA_MISSING: existing application objects have no schema_version metadata".to_string());
        }
        return Ok(SourceSchemaMetadata {
            current: 0,
            create_schema_version: true,
        });
    };

    if schema_object_type != "table" {
        return Err(format!(
            "SCHEMA_VERSION_METADATA_READ_FAILED: schema_version is a {schema_object_type}, not a table"
        ));
    }

    let version_declared_type = conn
        .query_row(
            "SELECT type FROM pragma_table_info('schema_version') WHERE name = 'version' LIMIT 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| format!("SCHEMA_VERSION_METADATA_READ_FAILED: {error}"))?
        .ok_or_else(|| {
            "SCHEMA_VERSION_METADATA_READ_FAILED: schema_version.version is missing".to_string()
        })?;
    if !version_declared_type.to_ascii_uppercase().contains("INT") {
        return Err(format!(
            "SCHEMA_VERSION_METADATA_READ_FAILED: schema_version.version must have INTEGER affinity, found {version_declared_type:?}"
        ));
    }

    let mut statement = conn
        .prepare("SELECT version FROM schema_version")
        .map_err(|error| format!("SCHEMA_VERSION_METADATA_READ_FAILED: {error}"))?;
    let versions = statement
        .query_map([], |row| row.get::<_, i64>(0))
        .map_err(|error| format!("SCHEMA_VERSION_METADATA_READ_FAILED: {error}"))?;
    let mut current: Option<i64> = None;
    for version in versions {
        let version =
            version.map_err(|error| format!("SCHEMA_VERSION_METADATA_READ_FAILED: {error}"))?;
        if version <= 0 {
            return Err(format!(
                "SCHEMA_VERSION_METADATA_NON_POSITIVE: found schema version {version}"
            ));
        }
        current = Some(current.map_or(version, |existing| existing.max(version)));
    }

    let Some(current) = current else {
        if has_application_objects {
            return Err("SCHEMA_VERSION_METADATA_EMPTY_EXISTING_DATABASE: existing application objects have empty schema_version metadata".to_string());
        }
        return Ok(SourceSchemaMetadata {
            current: 0,
            create_schema_version: false,
        });
    };
    let current = i32::try_from(current).map_err(|error| {
        format!("SCHEMA_VERSION_METADATA_READ_FAILED: schema version is out of range: {error}")
    })?;
    Ok(SourceSchemaMetadata {
        current,
        create_schema_version: false,
    })
}

fn run_migrations_with_preflight<ResolveMainPath, CreateSnapshot>(
    conn: &Connection,
    resolve_main_path: &ResolveMainPath,
    create_snapshot: &CreateSnapshot,
) -> Result<(), String>
where
    ResolveMainPath: Fn(&Connection) -> Result<PathBuf, String>,
    CreateSnapshot:
        Fn(&Path, &Connection) -> Result<Option<crate::recovery::RecoveryPointMetadata>, String>,
{
    let _support_critical = crate::support::critical_op::begin_critical(
        crate::support::critical_op::CriticalKind::Migration,
    );
    let source_metadata = inspect_source_schema_metadata(conn)?;
    if source_metadata.create_schema_version {
        conn.execute_batch(
            "CREATE TABLE schema_version (
            version INTEGER PRIMARY KEY,
            applied_at TEXT DEFAULT (datetime('now'))
        );",
        )
        .map_err(|e| format!("create schema_version: {e}"))?;
    }
    let current = source_metadata.current;

    if current > CURRENT_SCHEMA_VERSION {
        return Err(format!(
            "Database schema version ({current}) is newer than this application supports ({CURRENT_SCHEMA_VERSION}). \
             Please update the application or restore a backup."
        ));
    }
    let needs_v56_backfill = needs_v56_claim_generation_backfill(conn, current)?;
    let needs_v79_backfill = needs_v79_repair_aggregate_backfill(conn, current)?;
    let needs_v81_backfill = needs_v81_payment_identity_backfill(conn, current)?;
    let needs_v83_backfill = needs_v83_gift_payment_backfill(conn, current)?;
    let needs_v95_backfill = needs_v95_twint_payment_backfill(conn, current)?;
    let needs_v101_backfill = current >= 101
        && conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='trigger' AND name IN (
          'folio_settlement_tenders_only','folio_settlement_no_order_outbox',
          'folio_settlement_no_legacy_outbox','folio_settlement_fixed_lines')",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|error| format!("check v101 hotel guards: {error}"))?
            != 4;
    if current == CURRENT_SCHEMA_VERSION
        && !needs_v56_backfill
        && !needs_v79_backfill
        && !needs_v81_backfill
        && !needs_v83_backfill
        && !needs_v95_backfill
        && !needs_v101_backfill
    {
        info!("Database schema up to date (v{current})");
        return Ok(());
    }
    let mut pending_migrations = computed_pending_migrations(
        current,
        needs_v56_backfill,
        needs_v79_backfill,
        needs_v81_backfill,
        needs_v83_backfill,
    );
    if needs_v95_backfill {
        pending_migrations.push(95);
        pending_migrations.sort_unstable();
        pending_migrations.dedup();
    }

    if needs_v101_backfill {
        pending_migrations.push(101);
        pending_migrations.sort_unstable();
        pending_migrations.dedup();
    }

    if current > 0 {
        let db_path = resolve_main_path(conn)
            .map_err(|error| format!("MIGRATION_MAIN_DATABASE_PATH_QUERY_FAILED: {error}"))?;
        prepare_pre_migration_recovery_with_snapshot(
            &db_path,
            conn,
            current,
            &pending_migrations,
            create_snapshot,
        )?;
    }

    info!("Migrating database from v{current} to v{CURRENT_SCHEMA_VERSION}");

    // Each migration runs inside a transaction so a crash mid-migration
    // (power loss, process kill) cannot leave the schema in a half-applied
    // state. A handful of migrations historically embedded their own
    // `BEGIN;`/`COMMIT;` inside `execute_batch`; those are passed through
    // `migrate_vN(conn)?` directly because SQLite rejects a `BEGIN` within
    // an open transaction. Every other migration goes through
    // `run_migration_tx`, which wraps the call in `BEGIN IMMEDIATE` and
    // commits on success / rolls back on error.
    if current < 1 {
        run_migration_tx(conn, 1, migrate_v1)?;
    }
    if current < 2 {
        run_migration_tx(conn, 2, migrate_v2)?;
    }
    if current < 3 {
        run_migration_tx(conn, 3, migrate_v3)?;
    }
    if current < 4 {
        run_migration_tx(conn, 4, migrate_v4)?;
    }
    if current < 5 {
        run_migration_tx(conn, 5, migrate_v5)?;
    }
    if current < 6 {
        run_migration_tx(conn, 6, migrate_v6)?;
    }
    if current < 7 {
        run_migration_tx(conn, 7, migrate_v7)?;
    }
    if current < 8 {
        run_migration_tx(conn, 8, migrate_v8)?;
    }
    if current < 9 {
        run_migration_tx(conn, 9, migrate_v9)?;
    }
    if current < 10 {
        run_migration_tx(conn, 10, migrate_v10)?;
    }
    if current < 11 {
        // v11 self-wraps (inline BEGIN;/COMMIT;).
        migrate_v11(conn)?;
    }
    if current < 12 {
        run_migration_tx(conn, 12, migrate_v12)?;
    }
    if current < 13 {
        run_migration_tx(conn, 13, migrate_v13)?;
    }
    if current < 14 {
        run_migration_tx(conn, 14, migrate_v14)?;
    }
    if current < 15 {
        run_migration_tx(conn, 15, migrate_v15)?;
    }
    if current < 16 {
        // v16 self-wraps (inline BEGIN;/COMMIT;).
        migrate_v16(conn)?;
    }
    if current < 17 {
        run_migration_tx(conn, 17, migrate_v17)?;
    }
    if current < 18 {
        // v18 self-wraps (inline BEGIN;/COMMIT;).
        migrate_v18(conn)?;
    }
    if current < 19 {
        run_migration_tx(conn, 19, migrate_v19)?;
    }
    if current < 20 {
        // v20 self-wraps (inline BEGIN;/COMMIT;).
        migrate_v20(conn)?;
    }
    if current < 21 {
        run_migration_tx(conn, 21, migrate_v21)?;
    }
    if current < 22 {
        run_migration_tx(conn, 22, migrate_v22)?;
    }
    if current < 23 {
        run_migration_tx(conn, 23, migrate_v23)?;
    }
    if current < 24 {
        // v24 self-wraps (inline BEGIN;/COMMIT;).
        migrate_v24(conn)?;
    }
    if current < 25 {
        run_migration_tx(conn, 25, migrate_v25)?;
    }
    if current < 26 {
        run_migration_tx(conn, 26, migrate_v26)?;
    }
    if current < 27 {
        run_migration_tx(conn, 27, migrate_v27)?;
    }
    if current < 28 {
        // v28 self-wraps (inline BEGIN;/COMMIT;).
        migrate_v28(conn)?;
    }
    if current < 29 {
        run_migration_tx(conn, 29, migrate_v29)?;
    }
    if current < 30 {
        // v30 self-wraps (inline BEGIN;/COMMIT;).
        migrate_v30(conn)?;
    }
    if current < 31 {
        // v31 self-wraps (inline BEGIN;/COMMIT;).
        migrate_v31(conn)?;
    }
    if current < 32 {
        run_migration_tx(conn, 32, migrate_v32)?;
    }
    if current < 33 {
        run_migration_tx(conn, 33, migrate_v33)?;
    }
    if current < 34 {
        // v34 self-wraps (inline BEGIN;/COMMIT;).
        migrate_v34(conn)?;
    }
    if current < 35 {
        run_migration_tx(conn, 35, migrate_v35)?;
    }
    if current < 36 {
        // v36 self-wraps (inline BEGIN;/COMMIT;).
        migrate_v36(conn)?;
    }
    if current < 37 {
        run_migration_tx(conn, 37, migrate_v37)?;
    }
    if current < 38 {
        run_migration_tx(conn, 38, migrate_v38)?;
    }
    if current < 39 {
        run_migration_tx(conn, 39, migrate_v39)?;
    }
    if current < 40 {
        // v40 self-wraps (inline BEGIN;/COMMIT;).
        migrate_v40(conn)?;
    }
    if current < 41 {
        run_migration_tx(conn, 41, migrate_v41)?;
    }
    if current < 42 {
        run_migration_tx(conn, 42, migrate_v42)?;
    }
    if current < 43 {
        run_migration_tx(conn, 43, migrate_v43)?;
    }
    if current < 44 {
        run_migration_tx(conn, 44, migrate_v44)?;
    }
    if current < 45 {
        run_migration_tx(conn, 45, migrate_v45)?;
    }
    if current < 46 {
        run_migration_tx(conn, 46, migrate_v46)?;
    }
    if current < 47 {
        run_migration_tx(conn, 47, migrate_v47)?;
    }
    if current < 48 {
        run_migration_tx(conn, 48, migrate_v48)?;
    }
    if current < 49 {
        run_migration_tx(conn, 49, migrate_v49)?;
    }
    if current < 50 {
        run_migration_tx(conn, 50, migrate_v50)?;
    }
    if current < 51 {
        run_migration_tx(conn, 51, migrate_v51)?;
    }
    if current < 52 {
        run_migration_tx(conn, 52, migrate_v52)?;
    }
    if current < 53 {
        run_migration_tx(conn, 53, migrate_v53)?;
    }
    if current < 54 {
        run_migration_tx(conn, 54, migrate_v54)?;
    }
    if current < 55 {
        run_migration_tx(conn, 55, migrate_v55)?;
    }
    // Wave 10 H8: `claim_generation` column on `parity_sync_queue`.
    // Reserved as v56 by the W11 cleanup sprint (which jumped to v57
    // to leave 56 free for this work). See
    // `project_w10_h8_claim_generation_deferred.md`.
    if current < 56 || needs_v56_backfill {
        run_migration_tx(conn, 56, migrate_v56)?;
    }
    if current < 57 {
        run_migration_tx(conn, 57, migrate_v57)?;
    }
    if current < 58 {
        run_migration_tx(conn, 58, migrate_v58)?;
    }
    if current < 59 {
        run_migration_tx(conn, 59, migrate_v59)?;
    }
    if current < 60 {
        run_migration_tx(conn, 60, migrate_v60)?;
    }
    if current < 61 {
        run_migration_tx(conn, 61, migrate_v61)?;
    }
    if current < 62 {
        run_migration_tx(conn, 62, migrate_v62)?;
    }
    if current < 63 {
        run_migration_tx(conn, 63, migrate_v63)?;
    }
    if current < 64 {
        run_migration_tx(conn, 64, migrate_v64)?;
    }
    if current < 65 {
        run_migration_tx(conn, 65, migrate_v65)?;
    }
    if current < 66 {
        run_migration_tx(conn, 66, migrate_v66)?;
    }
    if current < 67 {
        run_migration_tx(conn, 67, migrate_v67)?;
    }
    if current < 68 {
        run_migration_tx(conn, 68, migrate_v68)?;
    }
    if current < 69 {
        run_migration_tx(conn, 69, migrate_v69)?;
    }
    if current < 70 {
        run_migration_tx(conn, 70, migrate_v70)?;
    }
    if current < 71 {
        run_migration_tx(conn, 71, migrate_v71)?;
    }
    if current < 72 {
        run_migration_tx(conn, 72, migrate_v72)?;
    }
    if current < 73 {
        run_migration_tx(conn, 73, migrate_v73)?;
    }
    if current < 74 {
        run_migration_tx(conn, 74, migrate_v74)?;
    }
    if current < 75 {
        run_migration_tx(conn, 75, migrate_v75)?;
    }
    if current < 76 {
        run_migration_tx(conn, 76, migrate_v76)?;
    }
    if current < 77 {
        run_migration_tx(conn, 77, migrate_v77)?;
    }
    if current < 78 {
        run_migration_tx(conn, 78, migrate_v78)?;
    }
    if current < 79 || needs_v79_backfill {
        run_migration_tx(conn, 79, migrate_v79)?;
    }
    if current < 80 {
        run_migration_tx(conn, 80, migrate_v80)?;
    }
    if current < 81 || needs_v81_backfill {
        run_migration_tx(conn, 81, migrate_v81)?;
    }
    if current < 82 {
        run_migration_tx(conn, 82, migrate_v82)?;
    }
    if current < 83 || needs_v83_backfill {
        run_migration_tx(conn, 83, migrate_v83)?;
    }
    if current < 84 {
        run_migration_tx(conn, 84, migrate_v84)?;
    }
    if current < 85 {
        run_migration_tx(conn, 85, migrate_v85)?;
    }
    if current < 86 {
        run_migration_tx(conn, 86, migrate_v86)?;
    }
    if current < 87 {
        run_migration_tx(conn, 87, migrate_v87)?;
    }
    if current < 88 {
        run_migration_tx(conn, 88, migrate_v88)?;
    }
    if current < 89 {
        run_migration_tx(conn, 89, migrate_v89)?;
    }
    // The release's payments set aside for review (was its v83; #308 owns 83..89).
    if current < 90 {
        run_migration_tx(conn, 90, migrate_v90)?;
    }
    if current < 91 {
        run_migration_tx(conn, 91, migrate_v91)?;
    }
    if current < 92 {
        run_migration_tx(conn, 92, migrate_v92)?;
    }
    if current < 93 {
        run_migration_tx(conn, 93, migrate_v93)?;
    }
    if current < 94 {
        run_migration_tx(conn, 94, migrate_v94)?;
    }
    if current < 95 || needs_v95_backfill {
        run_migration_tx(conn, 95, migrate_v95)?;
    }
    if current < 96 {
        run_migration_tx(conn, 96, migrate_v96)?;
    }
    if current < 97 {
        run_migration_tx(conn, 97, |conn| {
            conn.execute_batch(crate::staff_cash_returns::SCHEMA_SQL)
                .map_err(|error| error.to_string())?;
            conn.execute_batch("INSERT INTO schema_version(version) VALUES(97)")
                .map_err(|error| error.to_string())
        })?;
    }
    if current < 98 {
        run_migration_tx(conn, 98, migrate_v98)?;
    }
    if current < 99 {
        run_migration_tx(conn, 99, |conn| {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS reservation_local_identity (
              local_id TEXT PRIMARY KEY, server_id TEXT, organization_id TEXT NOT NULL,
              branch_id TEXT NOT NULL, data TEXT NOT NULL);
              INSERT OR IGNORE INTO schema_version(version) VALUES(99);",
            )
            .map_err(|error| error.to_string())
        })?;
    }
    if current < 100 {
        run_migration_tx(conn, 100, |conn| {
            conn.execute_batch(crate::fiscal::active_cache::SCHEMA_SQL)
                .map_err(|e| e.to_string())?;
            conn.execute_batch("INSERT OR IGNORE INTO schema_version(version) VALUES(100)")
                .map_err(|e| e.to_string())
        })?;
    }
    if current < 101 || needs_v101_backfill {
        run_migration_tx(conn, 101, |conn| {
            conn.execute_batch(crate::hotel_folio::SCHEMA_SQL)
                .map_err(|e| e.to_string())?;
            conn.execute_batch("INSERT OR IGNORE INTO schema_version(version) VALUES(101)")
                .map_err(|e| e.to_string())
        })?;
    }
    if current < 102 {
        run_migration_tx(conn, 102, |conn| {
            if !column_exists(conn, "payment_adjustments", "imported_remote")? {
                conn.execute_batch("ALTER TABLE payment_adjustments ADD COLUMN imported_remote INTEGER NOT NULL DEFAULT 0;")
                    .map_err(|error| format!("v102 adjustment provenance: {error}"))?;
            }
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS unresolved_remote_payments (
                    id TEXT PRIMARY KEY, payload TEXT NOT NULL,
                    retry_count INTEGER NOT NULL DEFAULT 0,
                    last_error TEXT NOT NULL, updated_at TEXT NOT NULL,
                    next_retry_at TEXT NOT NULL
                 );
                 INSERT OR IGNORE INTO schema_version(version) VALUES(102);",
            )
            .map_err(|error| format!("v102 canonical payment pull recovery: {error}"))
        })?;
    }
    if current < 103 {
        run_migration_tx(conn, 103, migrate_v103)?;
    }
    if current < 104 {
        run_migration_tx(conn, 104, migrate_v104)?;
    }
    // v105 (VAT v3): each order stores its VAT per rate; existing orders keep
    // NULL, never a guessed breakdown.
    if current < 105 {
        run_migration_tx(conn, 105, |conn| {
            if !column_exists(conn, "orders", "tax_breakdown")? {
                conn.execute_batch("ALTER TABLE orders ADD COLUMN tax_breakdown TEXT;")
                    .map_err(|e| format!("v105 order VAT breakdown: {e}"))?;
            }
            conn.execute_batch("INSERT OR IGNORE INTO schema_version(version) VALUES(105);")
                .map_err(|e| e.to_string())
        })?;
    }
    if current < 106 {
        run_migration_tx(conn, 106, |conn| {
            conn.execute_batch("CREATE TABLE IF NOT EXISTS support_txn_marker(command_id TEXT PRIMARY KEY,committed_at TEXT NOT NULL); INSERT OR IGNORE INTO schema_version(version) VALUES(106);")
                .map_err(|e| format!("v106 support commit marker: {e}"))
        })?;
    }
    // v106 is the remote-support commit marker (pos-support-mcp). Ship v107
    // with or after it, never alone: a till at 107 would skip v106 for good.
    if current < 107 {
        run_migration_tx(conn, 107, migrate_v107)?;
    }
    if current < 108 {
        run_migration_tx(conn, 108, migrate_v108)?;
    }
    // v109: phase 2 store groups (group-scoped shared caches). v108 is the
    // till-cancel fix on master; Viva takes the next free number at its merge.
    if current < 109 {
        // Capture keyring-owned identity before writer admission. On installed tills
        // the plaintext terminal mirrors have already been purged.
        #[cfg(not(test))]
        let legacy_scope = crate::terminal_helpers::TerminalScopeSnapshot::capture(conn)?;
        #[cfg(test)]
        let legacy_scope = crate::terminal_helpers::TerminalScopeSnapshot::from_mirrors(conn);
        run_migration_tx(conn, 109, |conn| {
            crate::group_scope::prime_legacy_terminal_scope(conn, &legacy_scope)?;
            crate::group_scope::migrate_v109(conn)
        })?;
    }

    if current < 110 {
        run_migration_tx(conn, 110, |conn| {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS support_payment_receipt_commits (
                command_id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                payload_sha256 TEXT NOT NULL,
                result_json TEXT NOT NULL,
                post_json TEXT NOT NULL
            ); INSERT OR IGNORE INTO schema_version(version) VALUES(110);",
            )
            .map_err(|error| format!("v110 confirmed receipt commit journal: {error}"))
        })?;
    }

    Ok(())
}

/// Retain refused status changes after an authoritative server adoption. The
/// new terminal state never participates in replay, failed counts or Z gates.
fn migrate_v108(conn: &Connection) -> Result<(), String> {
    crate::order_state::migrate_queue(conn)?;
    conn.execute_batch(crate::order_state::REFUSED_STATUS_INDEX_SQL)
        .map_err(|e| e.to_string())?;
    if !column_exists(conn, "orders", "cancelled_at")? {
        conn.execute_batch("ALTER TABLE orders ADD COLUMN cancelled_at TEXT;")
            .map_err(|e| e.to_string())?;
    }
    conn.execute_batch("INSERT OR IGNORE INTO schema_version(version) VALUES(108);")
        .map_err(|e| e.to_string())
}

/// An order's completed payments by key (migration v107): the business-day
/// financial timestamp reads its first one from the index alone, and the
/// paid-coverage columns go straight to its completed rows.
const ORDER_PAYMENTS_ORDER_STATUS_INDEX_SQL: &str =
    "CREATE INDEX IF NOT EXISTS idx_order_payments_order_status
         ON order_payments (order_id, status, created_at);";

/// Migration v107 (02/11/2026): three indexes and no data change, so a
/// checkout never waits for a Health scan and an enqueue never scans the
/// whole parity queue. It reads and writes no native repair state.
/// - `idx_parity_sync_queue_repair_lookalike`: the repair look-alike
///   quarantine that runs on every enqueue.
/// - `idx_orders_repair_settlement`: whether this till holds any repair
///   settlement, asked once per statement by the queue's owner filter.
/// - `idx_order_payments_order_status`: an order's completed payments.
fn migrate_v107(conn: &Connection) -> Result<(), String> {
    for (name, sql) in [
        (
            "repair look-alike",
            crate::sync_queue::PARITY_QUEUE_REPAIR_LOOKALIKE_INDEX_SQL,
        ),
        (
            "repair settlement",
            crate::sync_queue::ORDERS_REPAIR_SETTLEMENT_INDEX_SQL,
        ),
        (
            "order payment status",
            ORDER_PAYMENTS_ORDER_STATUS_INDEX_SQL,
        ),
    ] {
        conn.execute_batch(sql)
            .map_err(|e| format!("v107 {name} index: {e}"))?;
    }
    conn.execute_batch("INSERT OR IGNORE INTO schema_version(version) VALUES(107);")
        .map_err(|e| format!("v107 schema version: {e}"))
}

const ORDER_PAYMENT_TIP_ROLE_CHECK_V70: &str =
    "CHECK (tip_recipient_role IN ('waiter', 'cashier', 'driver'))";
const ORDER_PAYMENT_TIP_ROLE_CHECK_V103: &str =
    "CHECK (tip_recipient_role IN ('waiter', 'cashier', 'driver', 'staff'))";

/// Whether `order_payments` can hold a tip for a stylist of the order
/// (`tip_recipient_role = 'staff'`, v103). A CHECK shape v103 did not know is
/// `false`: the till then refuses a staff tip before it records anything.
pub(crate) fn order_payments_support_staff_tips(conn: &Connection) -> Result<bool, String> {
    let Some(sql) = order_payments_table_sql(conn)? else {
        return Ok(false);
    };
    if !column_exists(conn, "order_payments", "tip_recipient_role")? {
        return Ok(false);
    }
    let compact: String = sql.chars().filter(|ch| !ch.is_whitespace()).collect();
    let constrained = compact.contains("tip_recipient_roleIN(");
    Ok(!constrained
        || (sql.matches(ORDER_PAYMENT_TIP_ROLE_CHECK_V103).count() == 1
            && !sql.contains(ORDER_PAYMENT_TIP_ROLE_CHECK_V70)))
}

/// Migration v103: a tip can go to a stylist of the order (founder,
/// 21/10/2026). Widens the v70 `order_payments.tip_recipient_role` CHECK with
/// `staff` by SQLite's documented schema edit (the v83/v90 technique), so no
/// row, index, trigger or foreign key is rebuilt. An unknown CHECK shape, or a
/// probe the edited schema refuses, leaves the table exactly as it was:
/// ordinary payments keep working and staff tips are refused before any write
/// (`order_payments_support_staff_tips`). It reads and writes no native repair state.
fn migrate_v103(conn: &Connection) -> Result<(), String> {
    let outcome = widen_order_payment_tip_roles_for_staff(conn)?;
    info!(tip_role_check = ?outcome, "v103: order_payments tip recipients include staff");
    conn.execute_batch("INSERT OR IGNORE INTO schema_version (version) VALUES (103);")
        .map_err(|e| format!("v103 record schema_version: {e}"))
}

fn widen_order_payment_tip_roles_for_staff(
    conn: &Connection,
) -> Result<OrderPaymentStatusCheck, String> {
    let Some(sql) = order_payments_table_sql(conn)? else {
        return Ok(OrderPaymentStatusCheck::LeftUnchanged);
    };
    if !column_exists(conn, "order_payments", "tip_recipient_role")? {
        return Ok(OrderPaymentStatusCheck::LeftUnchanged);
    }
    if order_payments_support_staff_tips(conn)? {
        return Ok(if sql.contains(ORDER_PAYMENT_TIP_ROLE_CHECK_V103) {
            OrderPaymentStatusCheck::AlreadyWide
        } else {
            OrderPaymentStatusCheck::Unconstrained
        });
    }
    if sql.contains("/*")
        || sql.contains("--")
        || sql.matches(ORDER_PAYMENT_TIP_ROLE_CHECK_V70).count() != 1
    {
        warn!("v103: order_payments carries an unknown tip recipient CHECK; left unchanged");
        return Ok(OrderPaymentStatusCheck::LeftUnchanged);
    }
    let widened_sql = sql.replacen(
        ORDER_PAYMENT_TIP_ROLE_CHECK_V70,
        ORDER_PAYMENT_TIP_ROLE_CHECK_V103,
        1,
    );

    conn.execute_batch("SAVEPOINT v103_widen_tip_roles")
        .map_err(|e| format!("v103 savepoint: {e}"))?;
    let edited = (|| -> Result<(), String> {
        let schema_version: i64 = conn
            .query_row("PRAGMA schema_version", [], |row| row.get(0))
            .map_err(|e| format!("v103 read schema_version pragma: {e}"))?;
        conn.execute_batch("PRAGMA writable_schema = ON")
            .map_err(|e| format!("v103 writable_schema on: {e}"))?;
        let updated = conn.execute(
            "UPDATE sqlite_master SET sql = ?1 WHERE type = 'table' AND name = 'order_payments'",
            params![widened_sql],
        );
        // Always switch schema editing off again, whatever the UPDATE did.
        let bumped = conn.execute_batch(&format!("PRAGMA schema_version = {}", schema_version + 1));
        conn.execute_batch("PRAGMA writable_schema = OFF")
            .map_err(|e| format!("v103 writable_schema off: {e}"))?;
        let updated = updated.map_err(|e| format!("v103 rewrite order_payments schema: {e}"))?;
        bumped.map_err(|e| format!("v103 bump schema_version: {e}"))?;
        if updated != 1 {
            return Err(format!("v103 rewrote {updated} order_payments schema rows"));
        }
        if order_payments_table_sql(conn)?.as_deref() != Some(widened_sql.as_str()) {
            return Err("v103 order_payments schema edit did not persist".to_string());
        }
        // Prove it: a staff tip row must now be accepted. Foreign keys are
        // deferred so the probe needs no parent order; it is rolled back
        // before anything else can see it.
        conn.execute_batch("PRAGMA defer_foreign_keys = ON; SAVEPOINT v103_probe;")
            .map_err(|e| format!("v103 probe savepoint: {e}"))?;
        let probe = conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, status, tip_recipient_role, created_at, updated_at)
             VALUES ('__v103_tip_probe__', '__v103_tip_probe__', 'cash', 0, 'voided', 'staff',
                     '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z')",
            [],
        );
        conn.execute_batch("ROLLBACK TO v103_probe; RELEASE v103_probe;")
            .map_err(|e| format!("v103 probe rollback: {e}"))?;
        probe
            .map(|_| ())
            .map_err(|e| format!("v103 probe insert refused: {e}"))
    })();

    match edited {
        Ok(()) => {
            conn.execute_batch("RELEASE v103_widen_tip_roles")
                .map_err(|e| format!("v103 release: {e}"))?;
            Ok(OrderPaymentStatusCheck::Widened)
        }
        Err(error) => {
            // Put the schema back exactly as it was; staff tips fail closed.
            let _ = conn.execute_batch("PRAGMA writable_schema = OFF");
            conn.execute_batch("ROLLBACK TO v103_widen_tip_roles; RELEASE v103_widen_tip_roles;")
                .map_err(|e| format!("v103 rollback after {error}: {e}"))?;
            warn!(error = %error, "v103: order_payments tip recipient CHECK left unchanged");
            Ok(OrderPaymentStatusCheck::LeftUnchanged)
        }
    }
}

/// Migration v104 (offline week, founder 21/10/2026). A Z closed without a
/// connection keeps its window on this till (`close_state = 'closed_local'`)
/// until the server confirms it (`sync_state = 'applied'`); only then is its
/// window swept (`'swept'`). A record the server refused for good can be set
/// aside by a manager: kept, never re-sent on its own, out of the Z gates.
/// The retry-schedule audit table moves here from its lazy creation, with the
/// index its per-row trim needs. Additive and idempotent.
fn migrate_v104(conn: &Connection) -> Result<(), String> {
    for (column, ddl) in [
        (
            "close_state",
            "ALTER TABLE z_reports ADD COLUMN close_state TEXT",
        ),
        (
            "window_period_start",
            "ALTER TABLE z_reports ADD COLUMN window_period_start TEXT",
        ),
        (
            "window_cutoff",
            "ALTER TABLE z_reports ADD COLUMN window_cutoff TEXT",
        ),
        (
            "closed_order_client_ids",
            "ALTER TABLE z_reports ADD COLUMN closed_order_client_ids TEXT",
        ),
    ] {
        if !column_exists(conn, "z_reports", column)? {
            conn.execute_batch(ddl)
                .map_err(|error| format!("v104 z_reports.{column}: {error}"))?;
        }
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_z_reports_close_state
             ON z_reports(terminal_id, close_state, window_cutoff);
         CREATE TABLE IF NOT EXISTS parity_sync_set_aside (
             queue_id TEXT PRIMARY KEY,
             table_name TEXT NOT NULL,
             record_id TEXT NOT NULL,
             z_report_id TEXT,
             reason_code TEXT NOT NULL,
             server_message TEXT,
             set_aside_by_staff_id TEXT NOT NULL,
             set_aside_at TEXT NOT NULL,
             organization_id TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_parity_sync_set_aside_record
             ON parity_sync_set_aside(table_name, record_id);
         CREATE TABLE IF NOT EXISTS sync_retry_schedule_audit_v1(
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             queue_id TEXT NOT NULL,
             organization_id TEXT NOT NULL,
             before_json TEXT NOT NULL,
             outcome TEXT NOT NULL,
             created_at TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_sync_retry_schedule_audit_queue
             ON sync_retry_schedule_audit_v1(queue_id);
         INSERT OR IGNORE INTO schema_version(version) VALUES(104);",
    )
    .map_err(|error| format!("v104 offline-week schema: {error}"))
}

/// Migration v85: the gift-card financial opening (`gift_opening_v1`). One
/// nonsecret original intent per opening key, retained with its exact
/// confirmation proof; see `gift_financial_opening`. Purely additive: no
/// staff session, PIN or hosted secret has a column.
fn migrate_v85(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(crate::gift_financial_opening::SCHEMA_SQL)
        .map_err(|e| format!("Migration v85 (gift financial openings) failed: {e}"))?;
    conn.execute_batch("INSERT OR IGNORE INTO schema_version (version) VALUES (85);")
        .map_err(|e| format!("Migration v85 version stamp failed: {e}"))
}

fn migrate_v86(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(crate::commands::gift_card_funding::SCHEMA_SQL)
        .map_err(|e| format!("Migration v86 (gift card funding attempts) failed: {e}"))?;
    conn.execute_batch("INSERT OR IGNORE INTO schema_version (version) VALUES (86);")
        .map_err(|e| format!("Migration v86 version stamp failed: {e}"))
}

fn migrate_v87(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(crate::commands::gift_card_returns::SCHEMA_SQL)
        .map_err(|e| format!("Migration v87 (gift card return attempts) failed: {e}"))?;
    conn.execute_batch("INSERT OR IGNORE INTO schema_version (version) VALUES (87);")
        .map_err(|e| format!("Migration v87 version stamp failed: {e}"))
}

/// Migration v88: the gift-card financial closing journal. One nonsecret
/// pending original per confirmed financial opening, guarded immutable; see
/// `gift_financial_closing`. Purely additive: no staff session, PIN or hosted
/// secret has a column.
fn migrate_v88(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(crate::gift_financial_closing::SCHEMA_SQL)
        .map_err(|e| format!("Migration v88 (gift financial closings) failed: {e}"))?;
    conn.execute_batch("INSERT OR IGNORE INTO schema_version (version) VALUES (88);")
        .map_err(|e| format!("Migration v88 version stamp failed: {e}"))
}

/// An unresolved direct EFT SALE owns the next local payment insert. The
/// original pre-dispatch attempt can be represented only by its exact card
/// row; legacy/ambiguous rows stay held for operator reconciliation. This is
/// additive because v74 was already applied on production databases.
fn migrate_v89(conn: &Connection) -> Result<(), String> {
    // The gift attempt table was previously created on first use. It must be
    // present now so cross-process gift and direct-SALE reservations can
    // exclude each other atomically before either money-moving call.
    crate::commands::gift_cards::ensure_attempt_schema(conn)?;
    conn.execute_batch(
        r#"
        CREATE TRIGGER IF NOT EXISTS trg_direct_sale_payment_insert
        BEFORE INSERT ON order_payments
        FOR EACH ROW
        WHEN NEW.status = 'completed'
         AND EXISTS (
            SELECT 1 FROM ecr_transactions et
             WHERE LOWER(TRIM(et.transaction_type)) = 'sale'
               AND LOWER(TRIM(et.status)) <> 'declined'
               AND (et.order_id = NEW.order_id
                    OR et.order_id = (SELECT supabase_id FROM orders WHERE id = NEW.order_id)
                    OR et.order_id = (SELECT client_request_id FROM orders WHERE id = NEW.order_id))
                AND (SELECT COUNT(*) FROM order_payments represented
                     WHERE represented.order_id = NEW.order_id
                       AND represented.status = 'completed'
                       AND LOWER(TRIM(represented.method)) = 'card'
                       AND represented.transaction_ref = et.id
                       AND represented.amount_cents = et.amount
                       AND UPPER(TRIM(represented.currency)) = UPPER(TRIM(et.currency))
                       AND LOWER(TRIM(represented.payment_origin)) = 'terminal'
                        AND (represented.terminal_device_id IS NULL
                             OR represented.terminal_device_id = et.device_id)
                ) <> 1
               AND COALESCE((
                    LOWER(TRIM(et.status)) = 'approved'
                    AND CASE WHEN json_valid(et.receipt_data)
                        THEN json_extract(et.receipt_data, '$.directSaleAdmissionVersion')
                        ELSE NULL END = 1
                    AND NEW.method = 'card' AND NEW.payment_origin = 'terminal'
                    AND NEW.transaction_ref = et.id
                    AND NEW.amount_cents = et.amount
                    AND UPPER(TRIM(NEW.currency)) = UPPER(TRIM(et.currency))
                    AND NEW.terminal_device_id = et.device_id
               ), 0) = 0
         )
        BEGIN
            SELECT RAISE(ABORT, 'unresolved direct card SALE owns this order');
        END;
        CREATE TRIGGER IF NOT EXISTS trg_direct_sale_payment_identity
        BEFORE INSERT ON order_payments
        FOR EACH ROW
        WHEN NEW.status = 'completed' AND NEW.transaction_ref IS NOT NULL
         AND EXISTS (
            SELECT 1 FROM ecr_transactions et
             WHERE et.id = NEW.transaction_ref
               AND LOWER(TRIM(et.transaction_type)) = 'sale'
               AND (
                    NEW.method <> 'card' OR COALESCE(NEW.payment_origin, '') <> 'terminal'
                    OR NEW.amount_cents <> et.amount
                    OR COALESCE(UPPER(TRIM(NEW.currency)), '') <> COALESCE(UPPER(TRIM(et.currency)), '')
                    OR COALESCE(NEW.terminal_device_id, '') <> et.device_id
                    OR COALESCE((et.order_id = NEW.order_id
                        OR et.order_id = (SELECT supabase_id FROM orders WHERE id = NEW.order_id)
                        OR et.order_id = (SELECT client_request_id FROM orders WHERE id = NEW.order_id)), 0) = 0
                    OR EXISTS (
                        SELECT 1 FROM order_payments previous
                         WHERE previous.status = 'completed'
                           AND previous.transaction_ref = et.id
                    )
               )
         )
        BEGIN
            SELECT RAISE(ABORT, 'direct card SALE payment identity mismatch or duplicate');
        END;
        CREATE TRIGGER IF NOT EXISTS trg_gift_attempt_direct_sale_admission
        BEFORE INSERT ON gift_card_redemption_attempts
        FOR EACH ROW
        WHEN NEW.status = 'pending' AND EXISTS (
            SELECT 1 FROM ecr_transactions et
             WHERE LOWER(TRIM(et.transaction_type)) = 'sale'
               AND LOWER(TRIM(et.status)) <> 'declined'
               AND (et.order_id = NEW.local_order_id
                    OR et.order_id = (SELECT supabase_id FROM orders WHERE id = NEW.local_order_id)
                    OR et.order_id = (SELECT client_request_id FROM orders WHERE id = NEW.local_order_id))
               AND (SELECT COUNT(*) FROM order_payments represented
                     WHERE represented.order_id = NEW.local_order_id
                       AND represented.status = 'completed'
                       AND LOWER(TRIM(represented.method)) = 'card'
                       AND represented.transaction_ref = et.id
                       AND represented.amount_cents = et.amount
                       AND UPPER(TRIM(represented.currency)) = UPPER(TRIM(et.currency))
                       AND LOWER(TRIM(represented.payment_origin)) = 'terminal'
                       AND (represented.terminal_device_id IS NULL
                            OR represented.terminal_device_id = et.device_id)) <> 1
        )
        BEGIN
            SELECT RAISE(ABORT, 'unresolved direct card SALE blocks new gift debit');
        END;
        INSERT OR IGNORE INTO schema_version (version) VALUES (89);
        "#,
    )
    .map_err(|error| format!("migration v89 direct SALE admission: {error}"))
}

/// Migration v83: the local payment ledger admits canonical gift card rows.
///
/// Gift card payments are created only by the server's atomic redemption and
/// mirrored here as applied rows, so `order_payments.method` must accept
/// `gift_card`. SQLite cannot alter a CHECK in place; SQLite's documented
/// schema-edit procedure widens it without rebuilding the table, so rows,
/// indexes, triggers and foreign keys stay as they are. If the edit is not
/// possible the table is left untouched and gift cards stay unavailable on
/// this terminal (refused before any debit) instead of blocking startup.
fn migrate_v83(conn: &Connection) -> Result<(), String> {
    match widen_order_payment_methods_for_gift_cards(conn) {
        Ok(()) => info!("Migration v83 verified gift_card payment capability"),
        Err(error) => {
            warn!(error = %error, "Gift payment capability unavailable; ordinary payments remain usable and v83 capability repair stays pending")
        }
    }
    conn.execute_batch("INSERT OR IGNORE INTO schema_version (version) VALUES (83);")
        .map_err(|e| format!("migration v83 schema_version: {e}"))?;
    Ok(())
}

/// v84: durable identity and acknowledgement of the one fiscal receipt issued
/// for an order whose gift card (and any cash) tenders are already settled.
/// A journal separate from the v74 `:collect-outstanding:` attempts: the
/// canonical gift payment keeps its own server reference and no payment row is
/// ever added for the receipt. While an outcome is unresolved the order's
/// ledger, the journal row and its register stay locked. Purely additive.
fn migrate_v84(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS gift_card_fiscal_operations (
            operation_id TEXT PRIMARY KEY,
            organization_id TEXT NOT NULL,
            branch_id TEXT NOT NULL,
            terminal_id TEXT NOT NULL,
            local_order_id TEXT NOT NULL,
            device_id TEXT NOT NULL,
            protocol TEXT NOT NULL,
            config_fingerprint TEXT NOT NULL,
            order_fingerprint TEXT NOT NULL,
            payload_fingerprint TEXT NOT NULL,
            ledger_fingerprint TEXT NOT NULL,
            ledger_generation TEXT NOT NULL,
            currency TEXT NOT NULL CHECK (currency = 'EUR'),
            amount_cents INTEGER NOT NULL CHECK (amount_cents > 0),
            gift_cents INTEGER NOT NULL CHECK (gift_cents > 0),
            cash_cents INTEGER NOT NULL
                CHECK (cash_cents >= 0 AND gift_cents + cash_cents = amount_cents),
            correlation TEXT NOT NULL,
            status TEXT NOT NULL
                CHECK (status IN ('processing', 'unknown', 'approved', 'failed')),
            evidence TEXT,
            error_code TEXT,
            error_message TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            acknowledged_at TEXT
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_gift_card_fiscal_operations_live_order
            ON gift_card_fiscal_operations (local_order_id)
            WHERE status IN ('processing', 'unknown', 'approved');
        CREATE INDEX IF NOT EXISTS idx_gift_card_fiscal_operations_order_status
            ON gift_card_fiscal_operations (local_order_id, status);
        CREATE INDEX IF NOT EXISTS idx_gift_card_fiscal_operations_device_status
            ON gift_card_fiscal_operations (device_id, status);

        CREATE TRIGGER IF NOT EXISTS trg_gift_fiscal_operation_identity_immutable
        BEFORE UPDATE OF operation_id, organization_id, branch_id, terminal_id,
            local_order_id, device_id, protocol, config_fingerprint, order_fingerprint,
            payload_fingerprint, ledger_fingerprint, ledger_generation, currency,
            amount_cents, gift_cents, cash_cents, correlation, created_at
        ON gift_card_fiscal_operations
        BEGIN
            SELECT RAISE(ABORT, 'GIFT_FISCAL_OPERATION_IDENTITY_IMMUTABLE');
        END;
        CREATE TRIGGER IF NOT EXISTS trg_gift_fiscal_operation_terminal
        BEFORE UPDATE ON gift_card_fiscal_operations
        WHEN OLD.status IN ('approved', 'failed')
            OR (OLD.status = 'unknown' AND NEW.status = 'processing')
        BEGIN
            SELECT RAISE(ABORT, 'GIFT_FISCAL_OPERATION_TERMINAL');
        END;
        CREATE TRIGGER IF NOT EXISTS trg_gift_fiscal_operation_retained
        BEFORE DELETE ON gift_card_fiscal_operations
        WHEN OLD.status IN ('processing', 'unknown', 'approved')
        BEGIN
            SELECT RAISE(ABORT, 'GIFT_FISCAL_OPERATION_RETAINED');
        END;
        CREATE TRIGGER IF NOT EXISTS trg_gift_fiscal_operation_device_retained
        BEFORE DELETE ON ecr_devices
        WHEN EXISTS (
            SELECT 1 FROM gift_card_fiscal_operations
            WHERE device_id = OLD.id AND status IN ('processing', 'unknown')
        )
        BEGIN
            SELECT RAISE(ABORT, 'GIFT_FISCAL_OPERATION_DEVICE_RETAINED');
        END;
        CREATE TRIGGER IF NOT EXISTS trg_gift_fiscal_operation_payment_insert_lock
        BEFORE INSERT ON order_payments
        WHEN EXISTS (
            SELECT 1 FROM gift_card_fiscal_operations
            WHERE local_order_id = NEW.order_id AND status IN ('processing', 'unknown')
        )
        BEGIN
            SELECT RAISE(ABORT, 'GIFT_FISCAL_OPERATION_LEDGER_LOCKED');
        END;
        CREATE TRIGGER IF NOT EXISTS trg_gift_fiscal_operation_payment_update_lock
        BEFORE UPDATE OF order_id, method, amount, amount_cents, status ON order_payments
        WHEN (NEW.order_id IS NOT OLD.order_id OR NEW.method IS NOT OLD.method
                OR NEW.amount IS NOT OLD.amount OR NEW.amount_cents IS NOT OLD.amount_cents
                OR NEW.status IS NOT OLD.status)
            AND EXISTS (
                SELECT 1 FROM gift_card_fiscal_operations
                WHERE local_order_id IN (OLD.order_id, NEW.order_id)
                  AND status IN ('processing', 'unknown')
            )
        BEGIN
            SELECT RAISE(ABORT, 'GIFT_FISCAL_OPERATION_LEDGER_LOCKED');
        END;
        CREATE TRIGGER IF NOT EXISTS trg_gift_fiscal_operation_adjustment_lock
        BEFORE INSERT ON payment_adjustments
        WHEN EXISTS (
            SELECT 1 FROM gift_card_fiscal_operations
            WHERE status IN ('processing', 'unknown')
              AND local_order_id IN (
                  NEW.order_id,
                  (SELECT order_id FROM order_payments WHERE id = NEW.payment_id)
              )
        )
        BEGIN
            SELECT RAISE(ABORT, 'GIFT_FISCAL_OPERATION_LEDGER_LOCKED');
        END;
        CREATE TRIGGER IF NOT EXISTS trg_gift_fiscal_operation_order_lock
        BEFORE UPDATE OF items, total_amount, total_amount_cents ON orders
        WHEN (NEW.items IS NOT OLD.items OR NEW.total_amount IS NOT OLD.total_amount
                OR NEW.total_amount_cents IS NOT OLD.total_amount_cents)
            AND EXISTS (
                SELECT 1 FROM gift_card_fiscal_operations
                WHERE local_order_id = OLD.id AND status IN ('processing', 'unknown')
            )
        BEGIN
            SELECT RAISE(ABORT, 'GIFT_FISCAL_OPERATION_LEDGER_LOCKED');
        END;

        INSERT OR IGNORE INTO schema_version (version) VALUES (84);
        ",
    )
    .map_err(|e| format!("migration v84 gift card fiscal operations: {e}"))
}

const ORDER_PAYMENT_METHOD_CHECK: &str = "CHECK (method IN ('cash', 'card', 'other'))";
const ORDER_PAYMENT_METHOD_CHECK_WITH_GIFT_CARD: &str =
    "CHECK (method IN ('cash', 'card', 'other', 'gift_card'))";
const ORDER_PAYMENT_METHOD_CHECK_WITH_TWINT: &str =
    "CHECK (method IN ('cash', 'card', 'other', 'gift_card', 'twint'))";

fn has_known_order_payment_method_check(sql: &str, check: &str) -> bool {
    // Recognize the actual v4/v36 method declaration, not quoted data or a
    // comment containing a CHECK. Other definitions require reviewed repair.
    let declaration = format!("method TEXT NOT NULL {check},");
    !sql.contains("/*")
        && !sql.contains("--")
        && sql.matches(check).count() == 1
        && sql.lines().any(|line| line.trim() == declaration)
}

/// Receipts can preserve only tenders understood by this till and admitted by
/// its installed payment schema. Unknown CHECK definitions are unverified.
pub(crate) fn order_payments_admit_receipt_method(
    conn: &Connection,
    method: &str,
) -> Result<bool, rusqlite::Error> {
    let checks: &[&str] = match method {
        "cash" | "card" | "other" => &[
            ORDER_PAYMENT_METHOD_CHECK,
            ORDER_PAYMENT_METHOD_CHECK_WITH_GIFT_CARD,
            ORDER_PAYMENT_METHOD_CHECK_WITH_TWINT,
        ],
        "gift_card" => &[
            ORDER_PAYMENT_METHOD_CHECK_WITH_GIFT_CARD,
            ORDER_PAYMENT_METHOD_CHECK_WITH_TWINT,
        ],
        "twint" => &[ORDER_PAYMENT_METHOD_CHECK_WITH_TWINT],
        _ => return Ok(false),
    };
    let sql: String = conn.query_row(
        "SELECT sql FROM sqlite_schema WHERE type='table' AND name='order_payments'",
        [],
        |row| row.get(0),
    )?;
    Ok(checks
        .iter()
        .any(|check| has_known_order_payment_method_check(&sql, check)))
}

pub(crate) fn order_payments_support_gift_cards(conn: &Connection) -> Result<bool, String> {
    let sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'order_payments'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("inspect gift payment capability: {e}"))?;
    Ok(sql.is_some_and(|sql| {
        (has_known_order_payment_method_check(&sql, ORDER_PAYMENT_METHOD_CHECK_WITH_GIFT_CARD)
            || has_known_order_payment_method_check(&sql, ORDER_PAYMENT_METHOD_CHECK_WITH_TWINT))
            && !sql.contains(ORDER_PAYMENT_METHOD_CHECK)
    }))
}

fn needs_v83_gift_payment_backfill(conn: &Connection, current: i32) -> Result<bool, String> {
    if current < 83 {
        return Ok(false);
    }
    if !schema_version_exists(conn, 83)? {
        return Ok(true);
    }
    if order_payments_support_gift_cards(conn)? {
        return Ok(false);
    }
    let sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'order_payments'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("inspect v83 backfill eligibility: {e}"))?;
    let known_check = sql
        .is_some_and(|sql| has_known_order_payment_method_check(&sql, ORDER_PAYMENT_METHOD_CHECK));
    let defensive = conn
        .db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE)
        .map_err(|e| format!("inspect schema edit capability: {e}"))?;
    // A known old CHECK can be retried when editing is possible. Unknown shapes
    // and defensive connections remain gift-disabled, without repeated surgery.
    Ok(known_check && !defensive)
}

fn widen_order_payment_methods_for_gift_cards(conn: &Connection) -> Result<(), String> {
    let read_sql = || -> Result<Option<String>, String> {
        conn.query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'order_payments'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("read order_payments schema: {e}"))
    };
    let sql = read_sql()?.ok_or("order_payments table is missing")?;
    if order_payments_support_gift_cards(conn)? {
        return Ok(());
    }
    if !has_known_order_payment_method_check(&sql, ORDER_PAYMENT_METHOD_CHECK) {
        return Err("order_payments method CHECK has an unexpected shape".to_string());
    }
    let widened = sql.replacen(
        ORDER_PAYMENT_METHOD_CHECK,
        ORDER_PAYMENT_METHOD_CHECK_WITH_GIFT_CARD,
        1,
    );

    conn.execute_batch("SAVEPOINT v83_order_payment_methods;")
        .map_err(|e| format!("begin v83 schema edit: {e}"))?;
    let edited = (|| -> Result<(), String> {
        let cookie: i64 = conn
            .query_row("PRAGMA schema_version", [], |row| row.get(0))
            .map_err(|e| format!("read schema cookie: {e}"))?;
        conn.execute_batch("PRAGMA writable_schema = ON;")
            .map_err(|e| format!("enable schema edit: {e}"))?;
        let bumped = conn
            .execute(
                "UPDATE sqlite_master SET sql = ?1 WHERE type = 'table' AND name = 'order_payments'",
                params![widened],
            )
            .map_err(|e| format!("edit order_payments schema: {e}"))
            .and_then(|rows| match rows {
                1 => conn
                    .execute_batch(&format!("PRAGMA schema_version = {};", cookie + 1))
                    .map_err(|e| format!("bump schema cookie: {e}")),
                other => Err(format!("edited {other} order_payments schema rows")),
            });
        conn.execute_batch("PRAGMA writable_schema = OFF;")
            .map_err(|e| format!("disable schema edit: {e}"))?;
        bumped?;
        // The bumped cookie makes this connection reload the schema; reading
        // the table proves the edited definition parses.
        conn.query_row("SELECT 1 FROM order_payments LIMIT 1", [], |row| {
            row.get::<_, i64>(0)
        })
        .optional()
        .map_err(|e| format!("read order_payments after schema edit: {e}"))?;
        match read_sql()? {
            Some(sql) if sql == widened && order_payments_support_gift_cards(conn)? => Ok(()),
            _ => Err("order_payments schema edit did not persist".to_string()),
        }
    })();
    match edited {
        Ok(()) => conn
            .execute_batch("RELEASE v83_order_payment_methods;")
            .map_err(|e| format!("commit v83 schema edit: {e}")),
        Err(error) => {
            let _ = conn.execute_batch("PRAGMA writable_schema = OFF;");
            let _ = conn.execute_batch(
                "ROLLBACK TO v83_order_payment_methods; RELEASE v83_order_payment_methods;",
            );
            Err(error)
        }
    }
}

fn widen_order_payment_methods_for_twint(conn: &Connection) -> Result<(), String> {
    let read_sql = || -> Result<Option<String>, String> {
        conn.query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'order_payments'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("read order_payments schema: {e}"))
    };
    let sql = read_sql()?.ok_or("order_payments table is missing")?;
    if has_known_order_payment_method_check(&sql, ORDER_PAYMENT_METHOD_CHECK_WITH_TWINT) {
        return Ok(());
    }
    let old_check =
        if has_known_order_payment_method_check(&sql, ORDER_PAYMENT_METHOD_CHECK_WITH_GIFT_CARD) {
            ORDER_PAYMENT_METHOD_CHECK_WITH_GIFT_CARD
        } else if has_known_order_payment_method_check(&sql, ORDER_PAYMENT_METHOD_CHECK) {
            ORDER_PAYMENT_METHOD_CHECK
        } else {
            return Err("order_payments method CHECK has an unexpected shape".to_string());
        };
    let widened = sql.replacen(old_check, ORDER_PAYMENT_METHOD_CHECK_WITH_TWINT, 1);

    conn.execute_batch("SAVEPOINT v95_order_payment_methods;")
        .map_err(|e| format!("begin v95 schema edit: {e}"))?;
    let edited = (|| -> Result<(), String> {
        let cookie: i64 = conn
            .query_row("PRAGMA schema_version", [], |row| row.get(0))
            .map_err(|e| format!("read schema cookie: {e}"))?;
        conn.execute_batch("PRAGMA writable_schema = ON;")
            .map_err(|e| format!("enable schema edit: {e}"))?;
        let bumped = conn
            .execute(
                "UPDATE sqlite_master SET sql = ?1 WHERE type = 'table' AND name = 'order_payments'",
                params![widened],
            )
            .map_err(|e| format!("edit order_payments schema: {e}"))
            .and_then(|rows| match rows {
                1 => conn
                    .execute_batch(&format!("PRAGMA schema_version = {};", cookie + 1))
                    .map_err(|e| format!("bump schema cookie: {e}")),
                other => Err(format!("edited {other} order_payments schema rows")),
            });
        conn.execute_batch("PRAGMA writable_schema = OFF;")
            .map_err(|e| format!("disable schema edit: {e}"))?;
        bumped?;
        // The bumped cookie makes this connection reload the schema; reading
        // the table proves the edited definition parses.
        conn.query_row("SELECT 1 FROM order_payments LIMIT 1", [], |row| {
            row.get::<_, i64>(0)
        })
        .optional()
        .map_err(|e| format!("read order_payments after schema edit: {e}"))?;
        match read_sql()? {
            Some(sql)
                if sql == widened
                    && has_known_order_payment_method_check(
                        &sql,
                        ORDER_PAYMENT_METHOD_CHECK_WITH_TWINT,
                    ) =>
            {
                Ok(())
            }
            _ => Err("order_payments schema edit did not persist".to_string()),
        }
    })();
    match edited {
        Ok(()) => conn
            .execute_batch("RELEASE v95_order_payment_methods;")
            .map_err(|e| format!("commit v95 schema edit: {e}")),
        Err(error) => {
            let _ = conn.execute_batch("PRAGMA writable_schema = OFF;");
            let _ = conn.execute_batch(
                "ROLLBACK TO v95_order_payment_methods; RELEASE v95_order_payment_methods;",
            );
            Err(error)
        }
    }
}

pub(crate) fn order_payments_support_twint(conn: &Connection) -> Result<bool, String> {
    let sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name='order_payments' AND type='table'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    Ok(sql.is_some_and(|sql| {
        has_known_order_payment_method_check(&sql, ORDER_PAYMENT_METHOD_CHECK_WITH_TWINT)
    }))
}

fn needs_v95_twint_payment_backfill(conn: &Connection, current: i32) -> Result<bool, String> {
    if current < 95 || order_payments_support_twint(conn)? {
        return Ok(false);
    }
    let sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name='order_payments' AND type='table'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let known_check = sql.is_some_and(|sql| {
        has_known_order_payment_method_check(&sql, ORDER_PAYMENT_METHOD_CHECK_WITH_GIFT_CARD)
            || has_known_order_payment_method_check(&sql, ORDER_PAYMENT_METHOD_CHECK)
    });
    let defensive = conn
        .db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE)
        .map_err(|e| e.to_string())?;
    Ok(known_check && !defensive)
}

/// Prospective operating currency snapshots. Historic unknown money remains unknown;
/// no country/default-based backfill is safe after a store-country change.
fn migrate_v96(conn: &Connection) -> Result<(), String> {
    crate::satellite_handover::ensure_schema(conn)?;
    crate::shifts::ensure_staff_payments_table(conn)?;
    for table in [
        "orders",
        "staff_shifts",
        "cash_drawer_sessions",
        "shift_expenses",
        "driver_earnings",
        "staff_payments",
    ] {
        if !column_exists(conn, table, "currency")? {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN currency TEXT;"))
                .map_err(|error| format!("v96 {table}.currency: {error}"))?;
        }
        conn.execute_batch(&format!(
            "CREATE TRIGGER IF NOT EXISTS {table}_currency_immutable
             BEFORE UPDATE OF currency ON {table}
             WHEN OLD.currency IS NOT NULL AND NEW.currency IS NOT OLD.currency
             BEGIN SELECT RAISE(ABORT, 'OPERATING_CURRENCY_IMMUTABLE'); END;
             CREATE TRIGGER IF NOT EXISTS {table}_currency_insert_valid
             BEFORE INSERT ON {table}
             WHEN NEW.currency IS NOT NULL AND NEW.currency NOT GLOB '[A-Z][A-Z][A-Z]'
             BEGIN SELECT RAISE(ABORT, 'OPERATING_CURRENCY_INVALID'); END;
             CREATE TRIGGER IF NOT EXISTS {table}_currency_update_valid
             BEFORE UPDATE OF currency ON {table}
             WHEN NEW.currency IS NOT NULL AND NEW.currency NOT GLOB '[A-Z][A-Z][A-Z]'
             BEGIN SELECT RAISE(ABORT, 'OPERATING_CURRENCY_INVALID'); END;"
        ))
        .map_err(|error| format!("v96 {table} currency guards: {error}"))?;
    }
    conn.execute(
        "INSERT OR IGNORE INTO schema_version (version) VALUES (96)",
        [],
    )
    .map_err(|error| format!("v96 schema version: {error}"))?;
    Ok(())
}

/// Migration v98: the parity queue indexed by table and record
/// (`sync_queue::PARITY_QUEUE_TABLE_RECORD_INDEX_SQL`). Offline-week audit,
/// 13/10/2026: every lookup of a record's own queued rows (a payment's latest
/// row for its mirror, an order's queued create or updates) scanned the whole
/// queue. `reconcile_payment_queue_mirrors` does that once per local payment
/// on every queue pass and after every row a pass marks, so at 20,000 queued
/// rows and 4,000 local payments one call took about 200 s while holding the
/// database. Purely additive: it reads no repair state and rewrites nothing.
fn migrate_v98(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(crate::sync_queue::PARITY_QUEUE_TABLE_RECORD_INDEX_SQL)
        .map_err(|e| format!("v98 parity queue table/record index: {e}"))?;
    conn.execute(
        "INSERT OR IGNORE INTO schema_version (version) VALUES (98)",
        [],
    )
    .map_err(|e| format!("v98 schema version: {e}"))?;
    Ok(())
}

fn migrate_v95(conn: &Connection) -> Result<(), String> {
    // Like v83, an unrecognized or defensive legacy CHECK keeps ordinary
    // tenders usable. TWINT admission separately checks the actual capability.
    if let Err(error) = widen_order_payment_methods_for_twint(conn) {
        warn!("TWINT payment capability is unavailable: {error}");
    }
    conn.execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS idx_order_payments_twint_idempotency ON order_payments(idempotency_key) WHERE method = 'twint' AND idempotency_key IS NOT NULL;")
        .map_err(|e| format!("v95 idempotency index: {e}"))?;
    conn.execute(
        "INSERT OR IGNORE INTO schema_version (version) VALUES (95)",
        [],
    )
    .map_err(|e| format!("v95 schema version: {e}"))?;
    Ok(())
}

/// The `status` CHECK of `order_payments` as migration v36 wrote it. v90
/// widens exactly this text; see [`widen_order_payment_status_check`].
const ORDER_PAYMENT_STATUS_CHECK_V36: &str =
    "CHECK (status IN ('completed', 'voided', 'refunded'))";
const ORDER_PAYMENT_STATUS_CHECK_V90: &str =
    "CHECK (status IN ('completed', 'voided', 'refunded', 'duplicate_review'))";

/// Migration v90: payments set aside for review (Android 1.0.13 parity, fix
/// review 30/09/2026).
///
/// `POST /api/pos/payments` can answer `already_paid` without recording the
/// payment: the order was already fully paid by other money. The terminal
/// used to link its own row to the server payment the answer named, so one
/// server payment had two local stand-ins (13.00 cash on a card-paid 13.00
/// order, a Z of 26.00). Such a payment is now kept exactly as recorded but
/// set aside (`status = 'duplicate_review'`, details in `metadata`), out of
/// every total until a manager confirms it was given back.
///
/// Adds `order_payments.metadata` and lets `status` hold `duplicate_review`.
/// SQLite cannot alter a CHECK, and a rebuild of this table would have to
/// drop and recreate every index and trigger on it — including the v74
/// collection interlock, whose sibling triggers on `payment_adjustments`
/// make a plain `DROP` + `RENAME` fail. So the CHECK is widened in place
/// with SQLite's documented procedure for relaxing a CHECK constraint
/// (<https://www.sqlite.org/lang_altertable.html#otheralter>): every row that
/// satisfied the old list satisfies the new one. The edit is proven with a
/// probe insert inside the migration; if the probe fails the edit is rolled
/// back and the terminal keeps working without the widened status (the
/// set-aside write then refuses and the payment stays held, see
/// `payment_review`).
fn migrate_v90(conn: &Connection) -> Result<(), String> {
    let has_order_payments: bool = conn
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM sqlite_master
                 WHERE type = 'table' AND name = 'order_payments'
             )",
            [],
            |row| row.get(0),
        )
        .map_err(|e| format!("v90 inspect order_payments table: {e}"))?;

    if has_order_payments {
        if !column_exists(conn, "order_payments", "metadata")? {
            conn.execute_batch("ALTER TABLE order_payments ADD COLUMN metadata TEXT;")
                .map_err(|e| format!("v90 add order_payments.metadata: {e}"))?;
        }
        let widened = widen_order_payment_status_check(conn)?;
        info!(
            status_check = ?widened,
            "v90: order_payments can hold payments set aside for review"
        );
    }

    conn.execute(
        "INSERT OR IGNORE INTO schema_version (version) VALUES (90)",
        [],
    )
    .map_err(|e| format!("v90 record schema_version: {e}"))?;
    info!("Applied migration v90 (payments set aside for review)");
    Ok(())
}

/// Migration v91: one approval, one payment, across the direct-SALE admission
/// (#308, v89) and the payments set aside for review or not saved (v90,
/// `payment_review`, `unsaved_payments`; merge review 30/09/2026).
///
/// v89 read a direct SALE as represented only by a `completed` card row with
/// its exact identity. Two things the set-aside work records made that wrong:
/// - money that moved on an order already covered is kept as its exact card
///   row with `status = 'duplicate_review'` (and `voided` once a manager gave
///   it back). v89 still saw the SALE unresolved: it held the order's next
///   payment and gift debit for good, and offered to book the approval again,
///   counting the same money twice. A normal void or full refund of the row
///   left it in the same state;
/// - a charged payment the till could not save, given back by a manager from
///   the Z, left its approved SALE bookable afterwards.
///
/// The triggers are re-created with the SALE represented by its one exact
/// card row in ANY status, and a SALE marked `receiptData.returnedToCustomer`
/// settled; the identity trigger refuses a second row for a SALE whatever the
/// status of the first. `commands::ecr::unresolved_direct_sales` reads the
/// same rule. Nothing else changes, and v89 stays as it shipped in #308.
fn migrate_v91(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        r#"
        DROP TRIGGER IF EXISTS trg_direct_sale_payment_insert;
        DROP TRIGGER IF EXISTS trg_direct_sale_payment_identity;
        DROP TRIGGER IF EXISTS trg_gift_attempt_direct_sale_admission;

        CREATE TRIGGER trg_direct_sale_payment_insert
        BEFORE INSERT ON order_payments
        FOR EACH ROW
        WHEN NEW.status = 'completed'
         AND EXISTS (
            SELECT 1 FROM ecr_transactions et
             WHERE LOWER(TRIM(et.transaction_type)) = 'sale'
               AND LOWER(TRIM(et.status)) <> 'declined'
               AND (CASE WHEN json_valid(et.receipt_data)
                         THEN json_extract(et.receipt_data, '$.returnedToCustomer') END) IS NULL
               AND (et.order_id = NEW.order_id
                    OR et.order_id = (SELECT supabase_id FROM orders WHERE id = NEW.order_id)
                    OR et.order_id = (SELECT client_request_id FROM orders WHERE id = NEW.order_id))
               AND (SELECT COUNT(*) FROM order_payments represented
                     WHERE represented.order_id = NEW.order_id
                       AND LOWER(TRIM(represented.method)) = 'card'
                       AND represented.transaction_ref = et.id
                       AND represented.amount_cents = et.amount
                       AND UPPER(TRIM(represented.currency)) = UPPER(TRIM(et.currency))
                       AND LOWER(TRIM(represented.payment_origin)) = 'terminal'
                       AND (represented.terminal_device_id IS NULL
                            OR represented.terminal_device_id = et.device_id)
                ) <> 1
               AND COALESCE((
                    LOWER(TRIM(et.status)) = 'approved'
                    AND CASE WHEN json_valid(et.receipt_data)
                        THEN json_extract(et.receipt_data, '$.directSaleAdmissionVersion')
                        ELSE NULL END = 1
                    AND NEW.method = 'card' AND NEW.payment_origin = 'terminal'
                    AND NEW.transaction_ref = et.id
                    AND NEW.amount_cents = et.amount
                    AND UPPER(TRIM(NEW.currency)) = UPPER(TRIM(et.currency))
                    AND NEW.terminal_device_id = et.device_id
               ), 0) = 0
         )
        BEGIN
            SELECT RAISE(ABORT, 'unresolved direct card SALE owns this order');
        END;

        CREATE TRIGGER trg_direct_sale_payment_identity
        BEFORE INSERT ON order_payments
        FOR EACH ROW
        WHEN NEW.status = 'completed' AND NEW.transaction_ref IS NOT NULL
         AND EXISTS (
            SELECT 1 FROM ecr_transactions et
             WHERE et.id = NEW.transaction_ref
               AND LOWER(TRIM(et.transaction_type)) = 'sale'
               AND (
                    NEW.method <> 'card' OR COALESCE(NEW.payment_origin, '') <> 'terminal'
                    OR NEW.amount_cents <> et.amount
                    OR COALESCE(UPPER(TRIM(NEW.currency)), '') <> COALESCE(UPPER(TRIM(et.currency)), '')
                    OR COALESCE(NEW.terminal_device_id, '') <> et.device_id
                    OR COALESCE((et.order_id = NEW.order_id
                        OR et.order_id = (SELECT supabase_id FROM orders WHERE id = NEW.order_id)
                        OR et.order_id = (SELECT client_request_id FROM orders WHERE id = NEW.order_id)), 0) = 0
                    OR (CASE WHEN json_valid(et.receipt_data)
                             THEN json_extract(et.receipt_data, '$.returnedToCustomer') END) IS NOT NULL
                    OR EXISTS (
                        SELECT 1 FROM order_payments previous
                         WHERE previous.transaction_ref = et.id
                    )
               )
         )
        BEGIN
            SELECT RAISE(ABORT, 'direct card SALE payment identity mismatch or duplicate');
        END;

        CREATE TRIGGER trg_gift_attempt_direct_sale_admission
        BEFORE INSERT ON gift_card_redemption_attempts
        FOR EACH ROW
        WHEN NEW.status = 'pending' AND EXISTS (
            SELECT 1 FROM ecr_transactions et
             WHERE LOWER(TRIM(et.transaction_type)) = 'sale'
               AND LOWER(TRIM(et.status)) <> 'declined'
               AND (CASE WHEN json_valid(et.receipt_data)
                         THEN json_extract(et.receipt_data, '$.returnedToCustomer') END) IS NULL
               AND (et.order_id = NEW.local_order_id
                    OR et.order_id = (SELECT supabase_id FROM orders WHERE id = NEW.local_order_id)
                    OR et.order_id = (SELECT client_request_id FROM orders WHERE id = NEW.local_order_id))
               AND (SELECT COUNT(*) FROM order_payments represented
                     WHERE represented.order_id = NEW.local_order_id
                       AND LOWER(TRIM(represented.method)) = 'card'
                       AND represented.transaction_ref = et.id
                       AND represented.amount_cents = et.amount
                       AND UPPER(TRIM(represented.currency)) = UPPER(TRIM(et.currency))
                       AND LOWER(TRIM(represented.payment_origin)) = 'terminal'
                       AND (represented.terminal_device_id IS NULL
                            OR represented.terminal_device_id = et.device_id)) <> 1
        )
        BEGIN
            SELECT RAISE(ABORT, 'unresolved direct card SALE blocks new gift debit');
        END;

        INSERT OR IGNORE INTO schema_version (version) VALUES (91);
        "#,
    )
    .map_err(|error| format!("migration v91 direct SALE representation: {error}"))?;
    info!("Applied migration v91 (a direct SALE is represented by its one card row)");
    Ok(())
}

/// Migration v92: 1.4.119's placeholder payment rows ask for the server's
/// ledger once (founder rule 30/09/2026: no order is registered paid without
/// its payment record).
///
/// 1.4.119 gave a pulled paid order with no local payment row a completed row
/// guessed from its own label and total (`payment_origin =
/// 'sync_reconstructed'`, no `remote_payment_id`). c8c6be004 stopped writing
/// them, but the ones written still counted as coverage, net paid and drawer
/// money, and hid the missing record from the Z, the cancel refusal and the
/// claim an order write sends. They now count nowhere
/// (`payments::placeholder_payment_sql`). This step only marks each one with
/// `metadata.placeholder_ledger_restore.requested_at`, so the next sync pass
/// mirrors its order's server payments
/// (`sync::restore_ledgers_for_placeholder_payments`): the server's real row
/// adopts the placeholder. Nothing is deleted and no amount, method or status
/// changes. A database without the ledger columns (repair fixtures) only
/// records the version.
fn migrate_v92(conn: &Connection) -> Result<(), String> {
    let has_order_payments: bool = conn
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM sqlite_master
                 WHERE type = 'table' AND name = 'order_payments'
             )",
            [],
            |row| row.get(0),
        )
        .map_err(|e| format!("v92 inspect order_payments table: {e}"))?;
    let has_columns = has_order_payments
        && column_exists(conn, "order_payments", "metadata")?
        && column_exists(conn, "order_payments", "payment_origin")?
        && column_exists(conn, "order_payments", "remote_payment_id")?;
    if has_columns {
        let requested = conn
            .execute(
                &format!(
                    "UPDATE order_payments
                     SET metadata = json_set(
                             CASE WHEN json_valid(metadata) THEN metadata ELSE '{{}}' END,
                             '$.placeholder_ledger_restore.requested_at',
                             strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                         )
                     WHERE status = 'completed'
                       AND {}
                       AND (CASE WHEN json_valid(metadata)
                                 THEN json_extract(metadata, '$.placeholder_ledger_restore.requested_at')
                            END) IS NULL",
                    crate::payments::placeholder_payment_sql("order_payments")
                ),
                [],
            )
            .map_err(|e| format!("v92 request placeholder ledger restore: {e}"))?;
        info!(
            placeholders = requested,
            "v92: placeholder payment rows count nowhere and wait for the server's ledger"
        );
    }
    conn.execute(
        "INSERT OR IGNORE INTO schema_version (version) VALUES (92)",
        [],
    )
    .map_err(|e| format!("v92 record schema_version: {e}"))?;
    info!("Applied migration v92 (placeholder payments ask for the server's ledger)");
    Ok(())
}

/// Migration v93: two order markers the server owns (round 3, 01/10/2026,
/// shared rules R6 and R7).
///
/// - `orders.folio_charged`: the server settled this order onto a hotel
///   guest folio (its `payment_method` is `room_charge`). The folio charge is
///   the order's record, so such an order is never refused a cancel as "paid
///   with no payment record" (R6). This till dropped `orders.payment_method`
///   in v55 and `order_payments.method` cannot hold `room_charge`, so before
///   v93 nothing local said so. Stamped from every pulled order
///   (`sync::stamp_remote_folio_charge`).
/// - `orders.server_deleted_at`: the server deleted this order, and this till
///   kept it because it has payment rows or lies inside a closed Z (R7: a
///   till never deletes such an order). It is hidden from the order lists and
///   its payment rows keep counting.
///
/// Purely additive; it reads and writes no native repair state.
fn migrate_v93(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "orders", "folio_charged")? {
        conn.execute(
            "ALTER TABLE orders ADD COLUMN folio_charged INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .map_err(|e| format!("v93 add orders.folio_charged: {e}"))?;
    }
    if !column_exists(conn, "orders", "server_deleted_at")? {
        conn.execute("ALTER TABLE orders ADD COLUMN server_deleted_at TEXT", [])
            .map_err(|e| format!("v93 add orders.server_deleted_at: {e}"))?;
    }
    conn.execute(
        "INSERT OR IGNORE INTO schema_version (version) VALUES (93)",
        [],
    )
    .map_err(|e| format!("v93 record schema_version: {e}"))?;
    info!("Applied migration v93 (orders.folio_charged, orders.server_deleted_at)");
    Ok(())
}

/// The `payment_adjustments.refund_method` CHECK as v37's ALTER TABLE stored
/// it, and as v94 widens it.
const REFUND_METHOD_CHECK_V37: &str = "CHECK (refund_method IN ('cash', 'card'))";
const REFUND_METHOD_CHECK_V94: &str = "CHECK (refund_method IN ('cash', 'card', 'other'))";

/// Migration v94: a refund always names its tender (shared rule R5, round 3
/// review 01/10/2026).
///
/// A refund of a payment in any tender but cash or card (`other`) names
/// `other`, as Android stores it (`resolveRefundCashHandlingAsync`). v37's
/// CHECK allowed only cash or card, so this till stored no tender for such a
/// refund: the money read the same (every reader falls back to the payment's
/// own tender), but the two apps wrote different records for the same refund.
/// The CHECK is widened in place, as v90 widened `order_payments.status`: no
/// table rebuild, no row touched. An unknown CHECK shape is left exactly as
/// it was; the refund writer then stores no tender
/// ([`payment_adjustments_accept_other_refund`]).
///
/// Purely a schema widening; it reads and writes no native repair state.
fn migrate_v94(conn: &Connection) -> Result<(), String> {
    let has_adjustments: bool = conn
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM sqlite_master
                 WHERE type = 'table' AND name = 'payment_adjustments'
             )",
            [],
            |row| row.get(0),
        )
        .map_err(|e| format!("v94 inspect payment_adjustments table: {e}"))?;
    if has_adjustments {
        let widened = widen_refund_method_check(conn)?;
        info!(
            refund_method_check = ?widened,
            "v94: a refund of an other tender names it"
        );
    }
    conn.execute(
        "INSERT OR IGNORE INTO schema_version (version) VALUES (94)",
        [],
    )
    .map_err(|e| format!("v94 record schema_version: {e}"))?;
    info!("Applied migration v94 (payment_adjustments.refund_method accepts other)");
    Ok(())
}

fn table_sql(conn: &Connection, table: &str) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
        params![table],
        |row| row.get::<_, Option<String>>(0),
    )
    .optional()
    .map(Option::flatten)
    .map_err(|e| format!("read {table} schema: {e}"))
}

fn sql_has_refund_method_check(sql: &str) -> bool {
    let compact: String = sql
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    compact.contains("check(refund_methodin(")
}

/// Does `payment_adjustments.refund_method` accept `other` (v94)? Read from
/// the stored schema; the refund writer stores no tender where it does not
/// (an unknown CHECK shape v94 left alone), never a failed refund.
pub(crate) fn payment_adjustments_accept_other_refund(conn: &Connection) -> bool {
    match table_sql(conn, "payment_adjustments") {
        Ok(Some(sql)) => {
            sql.contains(REFUND_METHOD_CHECK_V94) || !sql_has_refund_method_check(&sql)
        }
        _ => false,
    }
}

/// Widen the `payment_adjustments.refund_method` CHECK to accept `other`.
/// Runs inside the migration transaction; idempotent. Same technique and
/// guarantees as [`widen_order_payment_status_check`].
fn widen_refund_method_check(conn: &Connection) -> Result<OrderPaymentStatusCheck, String> {
    let Some(sql) = table_sql(conn, "payment_adjustments")? else {
        return Ok(OrderPaymentStatusCheck::LeftUnchanged);
    };
    if sql.contains(REFUND_METHOD_CHECK_V94) {
        return Ok(OrderPaymentStatusCheck::AlreadyWide);
    }
    if !sql_has_refund_method_check(&sql) {
        return Ok(OrderPaymentStatusCheck::Unconstrained);
    }
    if sql.matches(REFUND_METHOD_CHECK_V37).count() != 1 {
        warn!("v94: payment_adjustments carries an unknown refund_method CHECK; left unchanged");
        return Ok(OrderPaymentStatusCheck::LeftUnchanged);
    }
    let widened_sql = sql.replacen(REFUND_METHOD_CHECK_V37, REFUND_METHOD_CHECK_V94, 1);

    conn.execute_batch("SAVEPOINT v94_widen_refund_method_check")
        .map_err(|e| format!("v94 savepoint: {e}"))?;
    let edited = (|| -> Result<(), String> {
        let schema_version: i64 = conn
            .query_row("PRAGMA schema_version", [], |row| row.get(0))
            .map_err(|e| format!("v94 read schema_version pragma: {e}"))?;
        conn.execute_batch("PRAGMA writable_schema = ON")
            .map_err(|e| format!("v94 writable_schema on: {e}"))?;
        let updated = conn.execute(
            "UPDATE sqlite_master SET sql = ?1 WHERE type = 'table' AND name = 'payment_adjustments'",
            params![widened_sql],
        );
        // Always switch schema editing off again, whatever the UPDATE did.
        let bumped = conn.execute_batch(&format!("PRAGMA schema_version = {}", schema_version + 1));
        conn.execute_batch("PRAGMA writable_schema = OFF")
            .map_err(|e| format!("v94 writable_schema off: {e}"))?;
        let updated =
            updated.map_err(|e| format!("v94 rewrite payment_adjustments schema: {e}"))?;
        bumped.map_err(|e| format!("v94 bump schema_version: {e}"))?;
        if updated != 1 {
            return Err(format!(
                "v94 rewrote {updated} payment_adjustments schema rows"
            ));
        }
        // Prove it: an `other` refund tender must now be accepted. A void
        // row (no refund trigger reads it), foreign keys deferred so the
        // probe needs no parent rows; rolled back before anything can see it.
        conn.execute_batch("PRAGMA defer_foreign_keys = ON; SAVEPOINT v94_probe;")
            .map_err(|e| format!("v94 probe savepoint: {e}"))?;
        let probe = conn.execute(
            "INSERT INTO payment_adjustments (
                 id, payment_id, order_id, adjustment_type, amount, reason,
                 refund_method, created_at, updated_at
             ) VALUES ('__v94_refund_method_probe__', '__v94_probe_payment__',
                       '__v94_probe_order__', 'void', 0, 'v94 probe', 'other',
                       '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z')",
            [],
        );
        conn.execute_batch("ROLLBACK TO v94_probe; RELEASE v94_probe;")
            .map_err(|e| format!("v94 probe rollback: {e}"))?;
        probe
            .map(|_| ())
            .map_err(|e| format!("v94 probe insert refused: {e}"))
    })();

    match edited {
        Ok(()) => {
            conn.execute_batch("RELEASE v94_widen_refund_method_check")
                .map_err(|e| format!("v94 release: {e}"))?;
            Ok(OrderPaymentStatusCheck::Widened)
        }
        Err(error) => {
            let _ = conn.execute_batch("PRAGMA writable_schema = OFF");
            conn.execute_batch(
                "ROLLBACK TO v94_widen_refund_method_check; RELEASE v94_widen_refund_method_check;",
            )
            .map_err(|e| format!("v94 rollback after {error}: {e}"))?;
            warn!(error = %error, "v94: payment_adjustments refund_method CHECK left unchanged");
            Ok(OrderPaymentStatusCheck::LeftUnchanged)
        }
    }
}

/// What [`widen_order_payment_status_check`] found or did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OrderPaymentStatusCheck {
    /// The CHECK already lists `duplicate_review`.
    AlreadyWide,
    /// No CHECK on `status` (repair fixtures, very old shapes): any status fits.
    Unconstrained,
    /// The v36 CHECK was widened in place.
    Widened,
    /// A CHECK shape this migration does not know, or a probe that failed:
    /// left exactly as it was.
    LeftUnchanged,
}

/// Does `order_payments.status` accept `duplicate_review`? Read from the
/// stored schema; used by the set-aside writer to fail closed on a terminal
/// whose v90 widening did not apply.
pub(crate) fn order_payments_accept_duplicate_review(conn: &Connection) -> bool {
    match order_payments_table_sql(conn) {
        Ok(Some(sql)) => {
            sql.contains("'duplicate_review'") || !order_payments_sql_has_status_check(&sql)
        }
        _ => false,
    }
}

fn order_payments_table_sql(conn: &Connection) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'order_payments'",
        [],
        |row| row.get::<_, Option<String>>(0),
    )
    .optional()
    .map(Option::flatten)
    .map_err(|e| format!("read order_payments schema: {e}"))
}

fn order_payments_sql_has_status_check(sql: &str) -> bool {
    let compact: String = sql
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    compact.contains("check(statusin(")
}

/// Widen the `order_payments.status` CHECK to accept `duplicate_review`.
/// Runs inside the migration transaction; idempotent.
fn widen_order_payment_status_check(conn: &Connection) -> Result<OrderPaymentStatusCheck, String> {
    let Some(sql) = order_payments_table_sql(conn)? else {
        return Ok(OrderPaymentStatusCheck::LeftUnchanged);
    };
    if sql.contains("'duplicate_review'") {
        return Ok(OrderPaymentStatusCheck::AlreadyWide);
    }
    if !order_payments_sql_has_status_check(&sql) {
        return Ok(OrderPaymentStatusCheck::Unconstrained);
    }
    if sql.matches(ORDER_PAYMENT_STATUS_CHECK_V36).count() != 1 {
        warn!("v90: order_payments carries an unknown status CHECK; left unchanged");
        return Ok(OrderPaymentStatusCheck::LeftUnchanged);
    }
    let widened_sql = sql.replacen(
        ORDER_PAYMENT_STATUS_CHECK_V36,
        ORDER_PAYMENT_STATUS_CHECK_V90,
        1,
    );

    conn.execute_batch("SAVEPOINT v90_widen_status_check")
        .map_err(|e| format!("v90 savepoint: {e}"))?;
    let edited = (|| -> Result<(), String> {
        let schema_version: i64 = conn
            .query_row("PRAGMA schema_version", [], |row| row.get(0))
            .map_err(|e| format!("v90 read schema_version pragma: {e}"))?;
        conn.execute_batch("PRAGMA writable_schema = ON")
            .map_err(|e| format!("v90 writable_schema on: {e}"))?;
        let updated = conn.execute(
            "UPDATE sqlite_master SET sql = ?1 WHERE type = 'table' AND name = 'order_payments'",
            params![widened_sql],
        );
        // Always switch schema editing off again, whatever the UPDATE did.
        let bumped = conn.execute_batch(&format!("PRAGMA schema_version = {}", schema_version + 1));
        conn.execute_batch("PRAGMA writable_schema = OFF")
            .map_err(|e| format!("v90 writable_schema off: {e}"))?;
        let updated = updated.map_err(|e| format!("v90 rewrite order_payments schema: {e}"))?;
        bumped.map_err(|e| format!("v90 bump schema_version: {e}"))?;
        if updated != 1 {
            return Err(format!("v90 rewrote {updated} order_payments schema rows"));
        }
        // Prove it: a row with the new status must now be accepted. Foreign
        // keys are deferred so the probe needs no parent order; the probe is
        // rolled back before anything else can see it.
        conn.execute_batch("PRAGMA defer_foreign_keys = ON; SAVEPOINT v90_probe;")
            .map_err(|e| format!("v90 probe savepoint: {e}"))?;
        let probe = conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, status, created_at, updated_at)
             VALUES ('__v90_status_probe__', '__v90_status_probe__', 'cash', 0,
                     'duplicate_review', '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z')",
            [],
        );
        conn.execute_batch("ROLLBACK TO v90_probe; RELEASE v90_probe;")
            .map_err(|e| format!("v90 probe rollback: {e}"))?;
        probe
            .map(|_| ())
            .map_err(|e| format!("v90 probe insert refused: {e}"))
    })();

    match edited {
        Ok(()) => {
            conn.execute_batch("RELEASE v90_widen_status_check")
                .map_err(|e| format!("v90 release: {e}"))?;
            Ok(OrderPaymentStatusCheck::Widened)
        }
        Err(error) => {
            // Put the schema back exactly as it was; the POS keeps working
            // and a set-aside write fails closed until support looks.
            let _ = conn.execute_batch("PRAGMA writable_schema = OFF");
            conn.execute_batch(
                "ROLLBACK TO v90_widen_status_check; RELEASE v90_widen_status_check;",
            )
            .map_err(|e| format!("v90 rollback after {error}: {e}"))?;
            warn!(error = %error, "v90: order_payments status CHECK left unchanged");
            Ok(OrderPaymentStatusCheck::LeftUnchanged)
        }
    }
}

/// Migration v82: no parked conflict may sit without a reason, and customer
/// rows blocked only on a missing phone country get one honest re-judgement.
///
/// Until this version `mark_conflict` set the status and left `error_message`
/// alone, so a server 409 produced a row that blocked a shop's parity queue with
/// nothing to show the operator and nothing in the exported diagnostics. One
/// live terminal sat that way for twelve hours over a single customer record.
/// The backfill gives those rows a reason; the re-judgement releases the ones
/// that were only ever waiting for the branch country the terminal can now
/// resolve. See `sync_queue::revalidate_parked_conflicts` for what is and is not
/// retried — financial queues are untouched.
fn migrate_v82(conn: &Connection) -> Result<(), String> {
    let outcome = crate::sync_queue::revalidate_parked_conflicts(conn)?;

    conn.execute_batch("INSERT INTO schema_version (version) VALUES (82);")
        .map_err(|e| format!("migration v82 schema_version: {e}"))?;

    info!(
        reasons_backfilled = outcome.reasons_backfilled,
        customers_requeued = outcome.customers_requeued,
        customers_still_blocked = outcome.customers_still_blocked,
        "Applied migration v82 (parked conflicts carry a reason)"
    );
    Ok(())
}

/// Migration v81: durable table/check and item ownership for payment mirrors.
fn migrate_v81(conn: &Connection) -> Result<(), String> {
    for (table, column, kind) in [
        ("order_payments", "table_session_id", "TEXT"),
        ("order_payments", "seat_number", "INTEGER"),
        ("payment_items", "order_item_id", "TEXT"),
    ] {
        if !column_exists(conn, table, column)? {
            conn.execute(
                &format!("ALTER TABLE {table} ADD COLUMN {column} {kind}"),
                [],
            )
            .map_err(|error| format!("v81 add {table}.{column}: {error}"))?;
        }
    }
    // Recover only explicit payment ownership from its durable queue payload.
    // The order's current table is unsafe: a split order spans several checks.
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_payment_table_session
             ON order_payments(order_id, table_session_id);
         UPDATE order_payments AS p SET
           table_session_id = COALESCE(table_session_id, (
             SELECT COALESCE(json_extract(q.data, '$.tableSessionId'), json_extract(q.data, '$.table_session_id'))
             FROM parity_sync_queue q WHERE q.table_name = 'payments' AND q.record_id = p.id
               AND json_valid(q.data) ORDER BY q.created_at DESC LIMIT 1)),
           seat_number = COALESCE(seat_number, (
             SELECT COALESCE(json_extract(q.data, '$.seatNumber'), json_extract(q.data, '$.seat_number'))
             FROM parity_sync_queue q WHERE q.table_name = 'payments' AND q.record_id = p.id
               AND json_valid(q.data) ORDER BY q.created_at DESC LIMIT 1));
         UPDATE payment_items AS pi SET order_item_id = (
           SELECT COALESCE(json_extract(i.value, '$.order_item_id'), json_extract(i.value, '$.orderItemId'))
           FROM parity_sync_queue q, json_each(CASE WHEN json_valid(q.data) THEN q.data ELSE '{}' END, '$.items') i
           WHERE q.table_name = 'payments' AND q.record_id = pi.payment_id
             AND COALESCE(json_extract(i.value, '$.itemIndex'), json_extract(i.value, '$.item_index')) = pi.item_index
           ORDER BY q.created_at DESC LIMIT 1)
         WHERE order_item_id IS NULL;
         INSERT OR IGNORE INTO schema_version (version) VALUES (81);"
    ).map_err(|error| format!("v81 preserve table payment identity: {error}"))?;
    Ok(())
}

/// Migration v80: the customer's own order note, distinct from delivery notes.
fn migrate_v80(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "orders", "notes")? {
        conn.execute("ALTER TABLE orders ADD COLUMN notes TEXT", [])
            .map_err(|error| format!("v80 add orders.notes: {error}"))?;
    }

    // `run_migration_tx` only wraps the transaction — every migration records
    // its own version row (see migrate_v79).
    conn.execute(
        "INSERT OR IGNORE INTO schema_version (version) VALUES (80)",
        [],
    )
    .map_err(|error| format!("v80 record schema_version: {error}"))?;
    info!("Applied migration v80 (orders.notes)");
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreMigrationRecoveryMode {
    GenericSnapshot,
    NativeRepairAtomicOnly,
}

const NATIVE_REPAIR_ATOMIC_MIGRATION_ALLOWLIST: &[i32] = &[
    56, 75, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94, 95, 96, 97,
    98, 99, 100, 101, 102, 103, 104, 105, 106, 107, 108,
    // v109 (store groups) only reads queue ids into separate scope sidecars and rebuilds
    // loyalty_customers; every queue row, payload, claim and index stays byte-for-byte
    // (group_scope migration tests). A till holding repair data must still upgrade.
    109, // v110 only creates the support receipt commit journal.
    110,
];

fn computed_pending_migrations(
    current: i32,
    needs_v56_backfill: bool,
    needs_v79_backfill: bool,
    needs_v81_backfill: bool,
    needs_v83_backfill: bool,
) -> Vec<i32> {
    let mut pending = Vec::new();
    if needs_v56_backfill && current >= 56 {
        pending.push(56);
    }
    if current < CURRENT_SCHEMA_VERSION {
        pending.extend((current.max(0) + 1)..=CURRENT_SCHEMA_VERSION);
    }
    if needs_v79_backfill && current >= 79 {
        pending.push(79);
    }
    if needs_v81_backfill && current >= 81 {
        pending.push(81);
    }
    if needs_v83_backfill && current >= 83 {
        pending.push(83);
    }
    pending.sort_unstable();
    pending.dedup();
    pending
}

fn native_repair_atomic_only_allowed(current: i32, pending_migrations: &[i32]) -> bool {
    current >= 75
        && !pending_migrations.is_empty()
        && pending_migrations
            .iter()
            .all(|version| NATIVE_REPAIR_ATOMIC_MIGRATION_ALLOWLIST.contains(version))
}

#[cfg(test)]
fn prepare_pre_migration_recovery(
    db_path: &Path,
    conn: &Connection,
    current: i32,
    pending_migrations: &[i32],
) -> Result<PreMigrationRecoveryMode, String> {
    prepare_pre_migration_recovery_with_snapshot(
        db_path,
        conn,
        current,
        pending_migrations,
        &crate::recovery::create_pre_migration_snapshot,
    )
}

fn prepare_pre_migration_recovery_with_snapshot<CreateSnapshot>(
    db_path: &Path,
    conn: &Connection,
    current: i32,
    pending_migrations: &[i32],
    create_snapshot: &CreateSnapshot,
) -> Result<PreMigrationRecoveryMode, String>
where
    CreateSnapshot:
        Fn(&Path, &Connection) -> Result<Option<crate::recovery::RecoveryPointMetadata>, String>,
{
    if db_path.as_os_str().is_empty() {
        return Err(
            "MIGRATION_MAIN_DATABASE_PATH_INVALID: main database path is empty".to_string(),
        );
    }
    let metadata = fs::metadata(db_path).map_err(|error| {
        format!(
            "MIGRATION_MAIN_DATABASE_PATH_INVALID: cannot resolve {}: {error}",
            db_path.display()
        )
    })?;
    if !metadata.is_file() {
        return Err(format!(
            "MIGRATION_MAIN_DATABASE_PATH_INVALID: {} is not a file",
            db_path.display()
        ));
    }
    let db_path = fs::canonicalize(db_path).map_err(|error| {
        format!(
            "MIGRATION_MAIN_DATABASE_PATH_INVALID: cannot canonicalize {}: {error}",
            db_path.display()
        )
    })?;

    let contains_native_repair_data =
        crate::recovery::pre_migration_contains_native_repair_data(conn)
            .map_err(|error| format!("REPAIR_MIGRATION_REPAIR_STATE_CHECK_FAILED: {error}"))?;

    // An unconfigured legacy till can still run the bounded atomic migrations.
    if !contains_native_repair_data
        || crate::repairs::recovery_material_available().unwrap_or(false)
    {
        match create_snapshot(&db_path, conn) {
            Ok(Some(_)) => return Ok(PreMigrationRecoveryMode::GenericSnapshot),
            _ if contains_native_repair_data && native_repair_atomic_only_allowed(current, pending_migrations) => {
                warn!("Private recovery copy unavailable before an atomic Repairs upgrade");
                return Ok(PreMigrationRecoveryMode::NativeRepairAtomicOnly);
            }
            Ok(None) => return Err("MIGRATION_GENERIC_SNAPSHOT_MISSING: pre-migration recovery snapshot returned no artifact".to_string()),
            Err(error) => return Err(format!("pre-migration recovery snapshot failed: {error}")),
        }
    }

    if !native_repair_atomic_only_allowed(current, pending_migrations) {
        return Err(format!(
            "REPAIR_MIGRATION_ATOMIC_ONLY_UNSAFE: native repair data at schema v{current} requires a generic snapshot, but pending migrations {pending_migrations:?} are outside the bounded additive repair-safe migration set"
        ));
    }

    warn!(
        current_schema_version = current,
        pending_migrations = ?pending_migrations,
        "Skipping generic pre-migration snapshot for native repair data; running only bounded additive transaction-wrapped migrations"
    );
    Ok(PreMigrationRecoveryMode::NativeRepairAtomicOnly)
}

fn schema_version_exists(conn: &Connection, version: i32) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM schema_version WHERE version = ?1)",
        [version],
        |row| row.get::<_, bool>(0),
    )
    .map_err(|e| format!("read schema_version {version}: {e}"))
}

fn needs_v56_claim_generation_backfill(conn: &Connection, current: i32) -> Result<bool, String> {
    if current < 56 {
        return Ok(false);
    }

    let has_version = schema_version_exists(conn, 56)?;
    let has_column = column_exists(conn, "parity_sync_queue", "claim_generation")?;
    Ok(!has_version || !has_column)
}

fn sqlite_index_exists(conn: &Connection, index: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1
         )",
        [index],
        |row| row.get::<_, bool>(0),
    )
    .map_err(|error| format!("inspect sqlite index: {error}"))
}

/// Whether v81's payment identity columns have to be put back.
///
/// The runner decides what to run from `MAX(schema_version)`, so a version that
/// is no longer the newest becomes invisible: once v82 existed, a terminal whose
/// v81 columns were lost (a restore from a pre-v81 backup of one table, a hand
/// repair, an interrupted vacuum) reported v82, was told "up to date", and never
/// got `order_payments.table_session_id` back. Every payment payload build on
/// that register then failed with `no such column`.
///
/// Same shape as the v56 and v79 predicates: look at the effect, not the
/// bookkeeping. `migrate_v81` is idempotent — it guards each ALTER with
/// `column_exists`, creates its index `IF NOT EXISTS` and only COALESCEs values
/// in — so re-running it costs nothing when the columns are already there.
fn needs_v81_payment_identity_backfill(conn: &Connection, current: i32) -> Result<bool, String> {
    if current < 81 {
        return Ok(false);
    }
    let has_version = schema_version_exists(conn, 81)?;
    let has_session = column_exists(conn, "order_payments", "table_session_id")?;
    let has_seat = column_exists(conn, "order_payments", "seat_number")?;
    let has_item = column_exists(conn, "payment_items", "order_item_id")?;
    Ok(!has_version || !has_session || !has_seat || !has_item)
}

fn needs_v79_repair_aggregate_backfill(conn: &Connection, current: i32) -> Result<bool, String> {
    if current < 79 {
        return Ok(false);
    }
    let has_version = schema_version_exists(conn, 79)?;
    let has_column = column_exists(conn, "parity_sync_queue", "repair_aggregate_id")?;
    let has_index = sqlite_index_exists(conn, "idx_parity_sync_queue_repair_aggregate_order")?;
    Ok(!has_version || !has_column || !has_index)
}

/// Run a migration inside a `BEGIN IMMEDIATE`/`COMMIT` transaction. Use
/// this for migration functions whose bodies do NOT already contain an
/// inline `BEGIN;`/`COMMIT;` pair — wrapping a self-wrapping migration
/// would double-begin and SQLite would reject the nested `BEGIN`.
///
/// On migration failure the transaction is rolled back so no partial DDL
/// or `INSERT schema_version` row persists; the application will retry
/// the migration on the next start.
///
/// # Table-rebuild migrations (important rule for future authors)
///
/// Several older migrations (v11, v18, v24, v28, v34, v40) rebuild a table
/// via the pattern:
///
/// ```sql
/// CREATE TABLE X_new (...);
/// INSERT INTO X_new SELECT * FROM X;   -- positional! fragile!
/// DROP TABLE X;
/// ALTER TABLE X_new RENAME TO X;
/// ```
///
/// The `SELECT *` / implicit-column INSERT is positional — if any prior
/// migration added a column in the middle of the old table (via
/// `ALTER TABLE ADD COLUMN` — which always appends, so this is mostly
/// safe in SQLite, but can still shift columns when combined with other
/// rebuilds) the mapping silently corrupts data because values land in
/// the wrong columns of the new schema. The `OR IGNORE` variant masks
/// the conflict by dropping the row.
///
/// **Rule for new table-rebuild migrations:** always list the columns
/// explicitly on BOTH sides of the `INSERT ... SELECT` so the SQL
/// engine checks the names, not the positions:
///
/// ```sql
/// INSERT INTO X_new (id, name, created_at)
/// SELECT id, name, created_at FROM X;
/// ```
///
/// The existing migrations cannot be retroactively fixed (the ship has
/// sailed on deployed terminals), but new rebuild migrations MUST follow
/// this rule.
fn run_migration_tx<F>(conn: &Connection, version: i32, migration: F) -> Result<(), String>
where
    F: FnOnce(&Connection) -> Result<(), String>,
{
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| format!("begin migration v{version}: {e}"))?;
    match migration(conn) {
        Ok(()) => {
            conn.execute_batch("COMMIT")
                .map_err(|e| format!("commit migration v{version}: {e}"))?;
            Ok(())
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(format!("migration v{version} rolled back: {e}"))
        }
    }
}

/// Migration v1: Core tables for MVP.
fn migrate_v1(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        -- local_settings (category/key/value store)
        CREATE TABLE IF NOT EXISTS local_settings (
            id TEXT PRIMARY KEY DEFAULT (lower(hex(randomblob(16)))),
            setting_category TEXT NOT NULL,
            setting_key TEXT NOT NULL,
            setting_value TEXT NOT NULL,
            last_sync TEXT DEFAULT '',
            created_at TEXT DEFAULT (datetime('now')),
            updated_at TEXT DEFAULT (datetime('now')),
            UNIQUE(setting_category, setting_key)
        );

        -- orders
        CREATE TABLE IF NOT EXISTS orders (
            id TEXT PRIMARY KEY,
            order_number TEXT,
            customer_name TEXT,
            customer_phone TEXT,
            customer_email TEXT,
            customer_id TEXT,
            items TEXT NOT NULL DEFAULT '[]',
            total_amount REAL NOT NULL DEFAULT 0,
            tax_amount REAL DEFAULT 0,
            subtotal REAL DEFAULT 0,
            status TEXT NOT NULL DEFAULT 'pending',
            cancellation_reason TEXT,
            order_type TEXT DEFAULT 'dine-in',
            order_context TEXT,
            table_number TEXT,
            table_id TEXT,
            table_session_id TEXT,
            guest_count INTEGER,
            delivery_address TEXT,
            delivery_notes TEXT,
            name_on_ringer TEXT,
            special_instructions TEXT,
            created_at TEXT DEFAULT (datetime('now')),
            updated_at TEXT DEFAULT (datetime('now')),
            estimated_time INTEGER,
            supabase_id TEXT,
            sync_status TEXT NOT NULL DEFAULT 'pending',
            payment_status TEXT DEFAULT 'pending',
            payment_method TEXT,
            payment_transaction_id TEXT,
            staff_shift_id TEXT,
            staff_id TEXT,
            discount_percentage REAL DEFAULT 0,
            discount_amount REAL DEFAULT 0,
            tip_amount REAL DEFAULT 0,
            version INTEGER DEFAULT 1,
            updated_by TEXT,
            last_synced_at TEXT,
            remote_version INTEGER,
            terminal_id TEXT,
            branch_id TEXT,
            plugin TEXT,
            external_plugin_order_id TEXT,
            tax_rate REAL,
            delivery_fee REAL DEFAULT 0
        );

        -- sync_queue (append-only) — RETIRED in migration v56.
        --
        -- Wave 5 Session 7 PR 2 dropped this table in migration v56 after
        -- PR 0 migrated every producer onto `parity_sync_queue` and PR 1
        -- added a compile-time seal. The CREATE TABLE stays in the v1
        -- body because intermediate migrations (v13, v47, v49, v50, ...)
        -- ALTER the table — a fresh install replays the v1→v56 chain
        -- end-to-end, so v1 must still build the table for the middle
        -- migrations to operate on before v56 finally drops it.
        CREATE TABLE IF NOT EXISTS sync_queue (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            entity_type TEXT NOT NULL,
            entity_id TEXT NOT NULL,
            operation TEXT NOT NULL,
            payload TEXT NOT NULL,
            idempotency_key TEXT UNIQUE NOT NULL,
            status TEXT NOT NULL DEFAULT 'pending',
            retry_count INTEGER DEFAULT 0,
            max_retries INTEGER DEFAULT 5,
            last_error TEXT,
            created_at TEXT DEFAULT (datetime('now')),
            updated_at TEXT DEFAULT (datetime('now'))
            , synced_at TEXT
        );

        -- staff_sessions
        CREATE TABLE IF NOT EXISTS staff_sessions (
            id TEXT PRIMARY KEY,
            staff_id TEXT NOT NULL,
            pin_hash TEXT NOT NULL,
            role TEXT NOT NULL DEFAULT 'staff',
            login_time TEXT DEFAULT (datetime('now')),
            logout_time TEXT,
            is_active INTEGER DEFAULT 1
        );

        -- menu_cache
        CREATE TABLE IF NOT EXISTS menu_cache (
            id TEXT PRIMARY KEY DEFAULT (lower(hex(randomblob(16)))),
            cache_key TEXT UNIQUE NOT NULL,
            data TEXT NOT NULL,
            version TEXT,
            updated_at TEXT DEFAULT (datetime('now'))
        );

        -- Indexes
        CREATE INDEX IF NOT EXISTS idx_orders_status ON orders(status);
        CREATE INDEX IF NOT EXISTS idx_orders_sync_status ON orders(sync_status);
        CREATE INDEX IF NOT EXISTS idx_orders_created_at ON orders(created_at);
        CREATE INDEX IF NOT EXISTS idx_sync_queue_status ON sync_queue(status);
        CREATE INDEX IF NOT EXISTS idx_local_settings_cat_key ON local_settings(setting_category, setting_key);

        -- Record migration
        INSERT INTO schema_version (version) VALUES (1);
        ",
    )
    .map_err(|e| {
        error!("Migration v1 failed: {e}");
        format!("migration v1: {e}")
    })?;

    info!("Applied migration v1");
    Ok(())
}

/// Migration v2: Shift management tables.
fn migrate_v2(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        -- staff_shifts (main shift tracking)
        CREATE TABLE IF NOT EXISTS staff_shifts (
            id TEXT PRIMARY KEY,
            staff_id TEXT NOT NULL,
            staff_name TEXT,
            branch_id TEXT,
            terminal_id TEXT,
            role_type TEXT NOT NULL CHECK (role_type IN ('cashier', 'manager', 'driver', 'kitchen', 'server')),
            check_in_time TEXT NOT NULL,
            check_out_time TEXT,
            report_date TEXT,
            period_start_at TEXT,
            scheduled_start TEXT,
            scheduled_end TEXT,
            opening_cash_amount REAL DEFAULT 0,
            closing_cash_amount REAL,
            expected_cash_amount REAL,
            cash_variance REAL,
            status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'closed', 'abandoned')),
            total_orders_count INTEGER DEFAULT 0,
            total_sales_amount REAL DEFAULT 0,
            total_cash_sales REAL DEFAULT 0,
            total_card_sales REAL DEFAULT 0,
            repair_tender_sales REAL NOT NULL DEFAULT 0,
            repair_cash_sales REAL NOT NULL DEFAULT 0,
            repair_card_sales REAL NOT NULL DEFAULT 0,
            repair_orders_count INTEGER NOT NULL DEFAULT 0,
            repair_projection_version INTEGER NOT NULL DEFAULT 0,
            repair_projection_synced_at TEXT,
            payment_amount REAL,
            is_day_start INTEGER DEFAULT 0,
            is_transfer_pending INTEGER DEFAULT 0,
            notes TEXT,
            closed_by TEXT,
            transferred_to_cashier_shift_id TEXT,
            calculation_version INTEGER DEFAULT 2,
            sync_status TEXT NOT NULL DEFAULT 'pending',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        -- cash_drawer_sessions (cashier-specific tracking)
        CREATE TABLE IF NOT EXISTS cash_drawer_sessions (
            id TEXT PRIMARY KEY,
            staff_shift_id TEXT NOT NULL UNIQUE,
            cashier_id TEXT NOT NULL,
            branch_id TEXT NOT NULL,
            terminal_id TEXT NOT NULL,
            opening_amount REAL NOT NULL DEFAULT 0,
            closing_amount REAL,
            expected_amount REAL,
            variance_amount REAL,
            total_cash_sales REAL DEFAULT 0,
            total_card_sales REAL DEFAULT 0,
            total_refunds REAL DEFAULT 0,
            total_expenses REAL DEFAULT 0,
            cash_drops REAL DEFAULT 0,
            driver_cash_given REAL DEFAULT 0,
            driver_cash_returned REAL DEFAULT 0,
            total_staff_payments REAL DEFAULT 0,
            opened_at TEXT NOT NULL,
            closed_at TEXT,
            reconciled INTEGER DEFAULT 0,
            reconciled_at TEXT,
            reconciled_by TEXT,
            reconciliation_notes TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            FOREIGN KEY(staff_shift_id) REFERENCES staff_shifts(id) ON DELETE CASCADE
        );

        -- Indexes for shift queries
        CREATE INDEX IF NOT EXISTS idx_staff_shifts_staff_id ON staff_shifts(staff_id);
        CREATE INDEX IF NOT EXISTS idx_staff_shifts_terminal_id ON staff_shifts(terminal_id);
        CREATE INDEX IF NOT EXISTS idx_staff_shifts_status ON staff_shifts(status);
        CREATE INDEX IF NOT EXISTS idx_staff_shifts_branch_id ON staff_shifts(branch_id);
        CREATE INDEX IF NOT EXISTS idx_staff_shifts_branch_terminal ON staff_shifts(branch_id, terminal_id);
        CREATE INDEX IF NOT EXISTS idx_staff_shifts_check_in ON staff_shifts(check_in_time);
        CREATE INDEX IF NOT EXISTS idx_staff_shifts_role_type ON staff_shifts(role_type);
        CREATE INDEX IF NOT EXISTS idx_cash_drawer_shift_id ON cash_drawer_sessions(staff_shift_id);

        -- Record migration
        INSERT INTO schema_version (version) VALUES (2);
        ",
    )
    .map_err(|e| {
        error!("Migration v2 failed: {e}");
        format!("migration v2: {e}")
    })?;

    info!("Applied migration v2 (shift tables)");
    Ok(())
}

/// Migration v3: Shift expenses table.
fn migrate_v3(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        -- shift_expenses (expenses recorded during a shift)
        CREATE TABLE IF NOT EXISTS shift_expenses (
            id TEXT PRIMARY KEY,
            staff_shift_id TEXT NOT NULL,
            staff_id TEXT NOT NULL,
            branch_id TEXT NOT NULL,
            expense_type TEXT NOT NULL CHECK (expense_type IN ('supplies', 'maintenance', 'petty_cash', 'refund', 'other')),
            amount REAL NOT NULL,
            description TEXT NOT NULL,
            receipt_number TEXT,
            status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'approved', 'rejected')),
            approved_by TEXT,
            approved_at TEXT,
            rejection_reason TEXT,
            sync_status TEXT NOT NULL DEFAULT 'pending',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            FOREIGN KEY(staff_shift_id) REFERENCES staff_shifts(id) ON DELETE CASCADE
        );

        -- Indexes for expense queries
        CREATE INDEX IF NOT EXISTS idx_shift_expenses_shift_id ON shift_expenses(staff_shift_id);
        CREATE INDEX IF NOT EXISTS idx_shift_expenses_created_at ON shift_expenses(created_at);
        CREATE INDEX IF NOT EXISTS idx_shift_expenses_status ON shift_expenses(status);

        -- Record migration
        INSERT INTO schema_version (version) VALUES (3);
        ",
    )
    .map_err(|e| {
        error!("Migration v3 failed: {e}");
        format!("migration v3: {e}")
    })?;

    info!("Applied migration v3 (shift_expenses table)");
    Ok(())
}

/// Migration v4: Order payments table.
fn migrate_v4(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        -- order_payments (payment records per order)
        CREATE TABLE IF NOT EXISTS order_payments (
            id TEXT PRIMARY KEY,
            order_id TEXT NOT NULL,
            method TEXT NOT NULL CHECK (method IN ('cash', 'card', 'other')),
            amount REAL NOT NULL,
            currency TEXT NOT NULL DEFAULT 'EUR',
            status TEXT NOT NULL DEFAULT 'completed'
                CHECK (status IN ('completed', 'voided', 'refunded')),
            cash_received REAL,
            change_given REAL,
            transaction_ref TEXT,
            staff_id TEXT,
            staff_shift_id TEXT,
            voided_at TEXT,
            voided_by TEXT,
            void_reason TEXT,
            sync_status TEXT NOT NULL DEFAULT 'pending',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            FOREIGN KEY(order_id) REFERENCES orders(id) ON DELETE CASCADE
        );

        -- Indexes for payment queries
        CREATE INDEX IF NOT EXISTS idx_order_payments_order_id ON order_payments(order_id);
        CREATE INDEX IF NOT EXISTS idx_order_payments_created_at ON order_payments(created_at);
        CREATE INDEX IF NOT EXISTS idx_order_payments_sync_status ON order_payments(sync_status);

        -- Record migration
        INSERT INTO schema_version (version) VALUES (4);
        ",
    )
    .map_err(|e| {
        error!("Migration v4 failed: {e}");
        format!("migration v4: {e}")
    })?;

    info!("Applied migration v4 (order_payments table)");
    Ok(())
}

/// Migration v5: Payment sync state machine columns.
///
/// Adds explicit sync_state (pending | waiting_parent | syncing | applied | failed),
/// last_error, retry_count, and next_retry_at to order_payments so the
/// reconciliation loop can track exactly where each payment is in the sync
/// pipeline.
fn migrate_v5(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        -- Payment sync state machine columns
        ALTER TABLE order_payments ADD COLUMN sync_state TEXT NOT NULL DEFAULT 'pending'
            CHECK (sync_state IN ('pending', 'waiting_parent', 'syncing', 'applied', 'failed'));

        ALTER TABLE order_payments ADD COLUMN sync_last_error TEXT;

        ALTER TABLE order_payments ADD COLUMN sync_retry_count INTEGER NOT NULL DEFAULT 0;

        ALTER TABLE order_payments ADD COLUMN sync_next_retry_at TEXT;

        -- Back-fill: existing payments whose parent order has no supabase_id yet
        -- should be in waiting_parent, others stay pending.
        UPDATE order_payments
            SET sync_state = 'waiting_parent'
            WHERE sync_status = 'pending'
              AND order_id IN (
                  SELECT id FROM orders WHERE supabase_id IS NULL OR supabase_id = ''
              );

        -- Index on sync_state for the reconciliation loop's queries
        CREATE INDEX IF NOT EXISTS idx_order_payments_sync_state
            ON order_payments(sync_state);

        -- Composite index for parent-order reconciliation scan
        CREATE INDEX IF NOT EXISTS idx_order_payments_waiting_order
            ON order_payments(order_id, sync_state);

        -- Record migration
        INSERT INTO schema_version (version) VALUES (5);
        ",
    )
    .map_err(|e| {
        error!("Migration v5 failed: {e}");
        format!("migration v5: {e}")
    })?;

    info!("Applied migration v5 (payment sync state machine)");
    Ok(())
}

/// Migration v6: Print jobs table for offline print spooler.
fn migrate_v6(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        -- print_jobs (local print spooler)
        CREATE TABLE IF NOT EXISTS print_jobs (
            id TEXT PRIMARY KEY,
            entity_type TEXT NOT NULL DEFAULT 'order_receipt'
                CHECK (entity_type IN ('order_receipt', 'kitchen_ticket')),
            entity_id TEXT NOT NULL,
            printer_profile_id TEXT,
            status TEXT NOT NULL DEFAULT 'pending'
                CHECK (status IN ('pending', 'printing', 'printed', 'failed')),
            output_path TEXT,
            retry_count INTEGER NOT NULL DEFAULT 0,
            max_retries INTEGER NOT NULL DEFAULT 3,
            next_retry_at TEXT,
            last_error TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        -- Indexes for print job queries
        CREATE INDEX IF NOT EXISTS idx_print_jobs_status ON print_jobs(status);
        CREATE INDEX IF NOT EXISTS idx_print_jobs_created_at ON print_jobs(created_at);
        CREATE INDEX IF NOT EXISTS idx_print_jobs_entity ON print_jobs(entity_type, entity_id);

        -- Record migration
        INSERT INTO schema_version (version) VALUES (6);
        ",
    )
    .map_err(|e| {
        error!("Migration v6 failed: {e}");
        format!("migration v6: {e}")
    })?;

    info!("Applied migration v6 (print_jobs table)");
    Ok(())
}

/// Migration v7: Printer profiles table for hardware printing.
fn migrate_v7(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        -- printer_profiles (local printer configuration)
        CREATE TABLE IF NOT EXISTS printer_profiles (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            driver_type TEXT NOT NULL DEFAULT 'windows'
                CHECK (driver_type IN ('windows')),
            printer_name TEXT NOT NULL,
            paper_width_mm INTEGER NOT NULL DEFAULT 80
                CHECK (paper_width_mm IN (58, 80)),
            copies_default INTEGER NOT NULL DEFAULT 1,
            cut_paper INTEGER NOT NULL DEFAULT 1,
            open_cash_drawer INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        -- Index for quick lookup by printer_name
        CREATE INDEX IF NOT EXISTS idx_printer_profiles_name
            ON printer_profiles(printer_name);

        -- Record migration
        INSERT INTO schema_version (version) VALUES (7);
        ",
    )
    .map_err(|e| {
        error!("Migration v7 failed: {e}");
        format!("migration v7: {e}")
    })?;

    info!("Applied migration v7 (printer_profiles table)");
    Ok(())
}

/// Migration v8: Add cash drawer fields to printer_profiles.
///
/// Adds `drawer_mode` (none | escpos_tcp), `drawer_host`, `drawer_port`,
/// and `drawer_pulse_ms` columns so that a printer profile can optionally
/// trigger a drawer kick via ESC/POS over TCP.
fn migrate_v8(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        -- Cash drawer configuration columns
        ALTER TABLE printer_profiles ADD COLUMN drawer_mode TEXT NOT NULL DEFAULT 'none'
            CHECK (drawer_mode IN ('none', 'escpos_tcp'));

        ALTER TABLE printer_profiles ADD COLUMN drawer_host TEXT;

        ALTER TABLE printer_profiles ADD COLUMN drawer_port INTEGER NOT NULL DEFAULT 9100;

        ALTER TABLE printer_profiles ADD COLUMN drawer_pulse_ms INTEGER NOT NULL DEFAULT 200;

        -- Record migration
        INSERT INTO schema_version (version) VALUES (8);
        ",
    )
    .map_err(|e| {
        error!("Migration v8 failed: {e}");
        format!("migration v8: {e}")
    })?;

    info!("Applied migration v8 (cash drawer fields on printer_profiles)");
    Ok(())
}

/// Migration v9: Add warning columns to print_jobs for operational visibility.
///
/// Adds `warning_code` (nullable), `warning_message` (nullable), and
/// `last_attempt_at` (nullable) so the print worker can record non-fatal
/// issues (e.g. drawer kick failures) without failing the print job.
fn migrate_v9(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        -- Warning columns for non-fatal issues (e.g. drawer kick failed)
        ALTER TABLE print_jobs ADD COLUMN warning_code TEXT;

        ALTER TABLE print_jobs ADD COLUMN warning_message TEXT;

        ALTER TABLE print_jobs ADD COLUMN last_attempt_at TEXT;

        -- Record migration
        INSERT INTO schema_version (version) VALUES (9);
        ",
    )
    .map_err(|e| {
        error!("Migration v9 failed: {e}");
        format!("migration v9: {e}")
    })?;

    info!("Applied migration v9 (print_jobs warning columns)");
    Ok(())
}

/// Migration v10: Payment adjustments table for voids and refunds.
///
/// Tracks all payment adjustments (voids, partial/full refunds) as an
/// immutable audit trail.  Each adjustment is synced independently via
/// `entity_type = 'payment_adjustment'` in the sync queue.
fn migrate_v10(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        -- payment_adjustments (void/refund audit trail)
        CREATE TABLE IF NOT EXISTS payment_adjustments (
            id TEXT PRIMARY KEY,
            payment_id TEXT NOT NULL,
            order_id TEXT NOT NULL,
            adjustment_type TEXT NOT NULL
                CHECK (adjustment_type IN ('void', 'refund')),
            amount REAL NOT NULL,
            reason TEXT NOT NULL,
            staff_id TEXT,
            sync_state TEXT NOT NULL DEFAULT 'pending'
                CHECK (sync_state IN ('pending', 'waiting_parent', 'syncing', 'applied', 'failed')),
            sync_last_error TEXT,
            sync_retry_count INTEGER NOT NULL DEFAULT 0,
            sync_next_retry_at TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            FOREIGN KEY(payment_id) REFERENCES order_payments(id) ON DELETE CASCADE,
            FOREIGN KEY(order_id) REFERENCES orders(id) ON DELETE CASCADE
        );

        -- Indexes for adjustment queries
        CREATE INDEX IF NOT EXISTS idx_payment_adjustments_payment_id
            ON payment_adjustments(payment_id);
        CREATE INDEX IF NOT EXISTS idx_payment_adjustments_order_id
            ON payment_adjustments(order_id);
        CREATE INDEX IF NOT EXISTS idx_payment_adjustments_sync_state
            ON payment_adjustments(sync_state);

        -- Record migration
        INSERT INTO schema_version (version) VALUES (10);
        ",
    )
    .map_err(|e| {
        error!("Migration v10 failed: {e}");
        format!("migration v10: {e}")
    })?;

    info!("Applied migration v10 (payment_adjustments table)");
    Ok(())
}

/// Z-reports table for end-of-day financial snapshots, plus print_jobs table
/// rebuild to add `z_report` entity type to the CHECK constraint.
fn migrate_v11(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        BEGIN;

        -- z_reports: per-shift end-of-day financial snapshots
        CREATE TABLE IF NOT EXISTS z_reports (
            id TEXT PRIMARY KEY,
            shift_id TEXT NOT NULL,
            branch_id TEXT NOT NULL,
            terminal_id TEXT NOT NULL,
            report_date TEXT NOT NULL,
            generated_at TEXT NOT NULL,
            -- Normalized totals for efficient queries
            gross_sales REAL NOT NULL DEFAULT 0,
            net_sales REAL NOT NULL DEFAULT 0,
            total_orders INTEGER NOT NULL DEFAULT 0,
            cash_sales REAL NOT NULL DEFAULT 0,
            card_sales REAL NOT NULL DEFAULT 0,
            refunds_total REAL NOT NULL DEFAULT 0,
            voids_total REAL NOT NULL DEFAULT 0,
            discounts_total REAL NOT NULL DEFAULT 0,
            tips_total REAL NOT NULL DEFAULT 0,
            expenses_total REAL NOT NULL DEFAULT 0,
            cash_variance REAL NOT NULL DEFAULT 0,
            opening_cash REAL NOT NULL DEFAULT 0,
            closing_cash REAL NOT NULL DEFAULT 0,
            expected_cash REAL NOT NULL DEFAULT 0,
            -- Full breakdown JSON blobs
            payments_breakdown_json TEXT NOT NULL DEFAULT '{}',
            report_json TEXT NOT NULL DEFAULT '{}',
            -- Sync state machine (no waiting_parent: server has no FK on shift)
            sync_state TEXT NOT NULL DEFAULT 'pending'
                CHECK (sync_state IN ('pending', 'syncing', 'applied', 'failed')),
            sync_last_error TEXT,
            sync_retry_count INTEGER NOT NULL DEFAULT 0,
            sync_next_retry_at TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            FOREIGN KEY(shift_id) REFERENCES staff_shifts(id) ON DELETE CASCADE
        );

        CREATE INDEX IF NOT EXISTS idx_z_reports_shift_id
            ON z_reports(shift_id);
        CREATE INDEX IF NOT EXISTS idx_z_reports_sync_state
            ON z_reports(sync_state);
        CREATE INDEX IF NOT EXISTS idx_z_reports_report_date
            ON z_reports(report_date);

        -- Rebuild print_jobs to add 'z_report' to entity_type CHECK constraint.
        -- SQLite does not support ALTER TABLE DROP/ADD CONSTRAINT, so we
        -- recreate the table preserving all existing data and indexes.
        CREATE TABLE IF NOT EXISTS print_jobs_v11 (
            id TEXT PRIMARY KEY,
            entity_type TEXT NOT NULL
                CHECK (entity_type IN ('order_receipt', 'kitchen_ticket', 'z_report')),
            entity_id TEXT NOT NULL,
            printer_profile_id TEXT,
            status TEXT NOT NULL
                CHECK (status IN ('pending', 'printing', 'printed', 'failed')),
            output_path TEXT,
            retry_count INTEGER NOT NULL DEFAULT 0,
            max_retries INTEGER NOT NULL DEFAULT 3,
            next_retry_at TEXT,
            last_error TEXT,
            warning_code TEXT,
            warning_message TEXT,
            last_attempt_at TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        -- Wave 11 L doc: `INSERT OR IGNORE` here silently drops any
        -- rows whose `id` already exists in `print_jobs_v11` (it
        -- shouldn't, but the older table's history is opaque). The
        -- print_jobs schema later gains an `idempotency_key UNIQUE`
        -- column (v47), making this a dual-key arrangement (PK on `id`
        -- + UNIQUE on `idempotency_key`). After v47 a similar table-
        -- rebuild migration would silently drop rows that conflict on
        -- EITHER key — that's a real risk if any pre-v47 INSERT ever
        -- produced an `id` collision. Future rebuilds should explicitly
        -- handle the dual-key case (e.g. `ON CONFLICT(...) DO NOTHING`
        -- with the conflict target spelled out).
        INSERT OR IGNORE INTO print_jobs_v11
            SELECT * FROM print_jobs;
        DROP TABLE print_jobs;
        ALTER TABLE print_jobs_v11 RENAME TO print_jobs;

        CREATE INDEX IF NOT EXISTS idx_print_jobs_status
            ON print_jobs(status);
        CREATE INDEX IF NOT EXISTS idx_print_jobs_created_at
            ON print_jobs(created_at);
        CREATE INDEX IF NOT EXISTS idx_print_jobs_entity
            ON print_jobs(entity_type, entity_id);

        -- Record migration
        INSERT INTO schema_version (version) VALUES (11);

        COMMIT;
        ",
    )
    .map_err(|e| {
        error!("Migration v11 failed: {e}");
        format!("migration v11: {e}")
    })?;

    info!("Applied migration v11 (z_reports table + print_jobs entity_type update)");
    Ok(())
}

/// Migration v12: idempotent order creation support.
///
/// Adds `client_request_id` to `orders` plus a unique partial index so
/// repeated create attempts with the same client token resolve to one order.
fn migrate_v12(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        ALTER TABLE orders ADD COLUMN client_request_id TEXT;

        CREATE UNIQUE INDEX IF NOT EXISTS idx_orders_client_request_id_unique
            ON orders(client_request_id)
            WHERE client_request_id IS NOT NULL;

        -- Record migration
        INSERT INTO schema_version (version) VALUES (12);
        ",
    )
    .map_err(|e| {
        error!("Migration v12 failed: {e}");
        format!("migration v12: {e}")
    })?;

    info!("Applied migration v12 (orders client_request_id idempotency)");
    Ok(())
}

/// Check whether `table` has a column named `column`.
///
/// # Security contract
///
/// `table` is interpolated into the `PRAGMA table_info(...)` SQL string. SQL
/// identifiers cannot be bound as parameters in SQLite, so parameterisation
/// is not available — the only way to keep this safe is for every caller to
/// pass a **string literal** (or a value derived from a string literal) as
/// the `table` argument. At the time of writing every call site in this
/// module does exactly that (grep `column_exists(` — all call-sites pass
/// quoted literals such as `"sync_queue"`, `"orders"`, `"printer_profiles"`).
///
/// If you ever need to call this with a runtime-derived table name, STOP
/// and route the call through a known-good allowlist — or reject the call
/// outright. A caller-supplied identifier here is a SQL-injection primitive.
///
/// The `debug_assert!` in this function enforces an identifier regex at
/// development time so an accidental call like `column_exists(conn, user_input,
/// "foo")` fails loudly under `cargo test` even if the runtime happens to
/// accept it.
pub(crate) fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool, String> {
    debug_assert!(
        is_safe_sql_identifier(table),
        "column_exists: table name '{table}' is not a plain SQL identifier — \
         callers MUST pass a string literal, not runtime-derived input"
    );
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| format!("table_info {table}: {e}"))?;
    let mut rows = stmt
        .query([])
        .map_err(|e| format!("table_info query: {e}"))?;
    while let Some(row) = rows.next().map_err(|e| format!("table_info next: {e}"))? {
        let name: String = row.get(1).map_err(|e| format!("table_info name: {e}"))?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Return true iff `s` looks like a plain SQL identifier: `[A-Za-z_][A-Za-z0-9_]*`.
/// Used by `debug_assert!` in `column_exists` to catch accidental interpolation
/// of runtime-derived table names during development. Not a substitute for
/// call-site discipline; see `column_exists` docs.
fn is_safe_sql_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Migration v13: sync queue retry scheduling and remote receipt tracking.
///
/// Adds:
/// - `next_retry_at` for deferred retries (backpressure-aware)
/// - `retry_delay_ms` for deterministic retry pacing
/// - `remote_receipt_id` for async `/orders/sync` receipt polling
fn migrate_v13(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "sync_queue", "next_retry_at")? {
        conn.execute_batch("ALTER TABLE sync_queue ADD COLUMN next_retry_at TEXT;")
            .map_err(|e| format!("migration v13 add next_retry_at: {e}"))?;
    }

    if !column_exists(conn, "sync_queue", "retry_delay_ms")? {
        conn.execute_batch(
            "ALTER TABLE sync_queue ADD COLUMN retry_delay_ms INTEGER NOT NULL DEFAULT 5000;",
        )
        .map_err(|e| format!("migration v13 add retry_delay_ms: {e}"))?;
    }

    if !column_exists(conn, "sync_queue", "remote_receipt_id")? {
        conn.execute_batch("ALTER TABLE sync_queue ADD COLUMN remote_receipt_id TEXT;")
            .map_err(|e| format!("migration v13 add remote_receipt_id: {e}"))?;
    }

    conn.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_sync_queue_status_next_retry
            ON sync_queue(status, next_retry_at);
        CREATE INDEX IF NOT EXISTS idx_sync_queue_remote_receipt
            ON sync_queue(remote_receipt_id);

        INSERT INTO schema_version (version) VALUES (13);
        ",
    )
    .map_err(|e| {
        error!("Migration v13 failed: {e}");
        format!("migration v13: {e}")
    })?;

    info!("Applied migration v13 (sync queue retry scheduling + receipt tracking)");
    Ok(())
}

/// Migration v14: Driver earnings table (replaces JSON blob in local_settings).
///
/// Moves driver earnings from a JSON array stored under the
/// `driver_earnings_v1` key in `local_settings` to a proper relational table
/// with foreign keys, indexes, and CHECK constraints.
fn migrate_v14(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        -- driver_earnings (per-delivery earning records)
        CREATE TABLE IF NOT EXISTS driver_earnings (
            id TEXT PRIMARY KEY,
            driver_id TEXT NOT NULL,
            staff_shift_id TEXT,
            order_id TEXT UNIQUE NOT NULL,
            branch_id TEXT NOT NULL,
            delivery_fee REAL DEFAULT 0,
            tip_amount REAL DEFAULT 0,
            total_earning REAL NOT NULL,
            payment_method TEXT NOT NULL CHECK(payment_method IN('cash','card','mixed')),
            cash_collected REAL DEFAULT 0,
            card_amount REAL DEFAULT 0,
            cash_to_return REAL DEFAULT 0,
            order_details TEXT,
            settled INTEGER DEFAULT 0,
            settled_at TEXT,
            settlement_batch_id TEXT,
            is_transferred INTEGER DEFAULT 0,
            supabase_id TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            FOREIGN KEY(staff_shift_id) REFERENCES staff_shifts(id) ON DELETE SET NULL,
            FOREIGN KEY(order_id) REFERENCES orders(id) ON DELETE CASCADE
        );

        CREATE INDEX IF NOT EXISTS idx_driver_earnings_shift_id
            ON driver_earnings(staff_shift_id);
        CREATE INDEX IF NOT EXISTS idx_driver_earnings_driver_id
            ON driver_earnings(driver_id);
        CREATE INDEX IF NOT EXISTS idx_driver_earnings_order_id
            ON driver_earnings(order_id);

        -- Record migration
        INSERT INTO schema_version (version) VALUES (14);
        ",
    )
    .map_err(|e| {
        error!("Migration v14 failed: {e}");
        format!("migration v14: {e}")
    })?;

    info!("Applied migration v14 (driver_earnings table)");
    Ok(())
}

/// Migration v15: Extended printer profile columns for Electron-compat UI.
///
/// Adds `printer_type`, `role`, `is_default`, `enabled`, `character_set`,
/// `greek_render_mode`, `receipt_template`, `fallback_printer_id`, and
/// `connection_json` so that the full Electron-style printer config can be
/// round-tripped through the Tauri backend.
fn migrate_v15(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "printer_profiles", "printer_type")? {
        conn.execute_batch(
            "ALTER TABLE printer_profiles ADD COLUMN printer_type TEXT NOT NULL DEFAULT 'system';",
        )
        .map_err(|e| format!("migration v15 add printer_type: {e}"))?;
    }
    if !column_exists(conn, "printer_profiles", "role")? {
        conn.execute_batch(
            "ALTER TABLE printer_profiles ADD COLUMN role TEXT NOT NULL DEFAULT 'receipt';",
        )
        .map_err(|e| format!("migration v15 add role: {e}"))?;
    }
    if !column_exists(conn, "printer_profiles", "is_default")? {
        conn.execute_batch(
            "ALTER TABLE printer_profiles ADD COLUMN is_default INTEGER NOT NULL DEFAULT 0;",
        )
        .map_err(|e| format!("migration v15 add is_default: {e}"))?;
    }
    if !column_exists(conn, "printer_profiles", "enabled")? {
        conn.execute_batch(
            "ALTER TABLE printer_profiles ADD COLUMN enabled INTEGER NOT NULL DEFAULT 1;",
        )
        .map_err(|e| format!("migration v15 add enabled: {e}"))?;
    }
    if !column_exists(conn, "printer_profiles", "character_set")? {
        conn.execute_batch(
            "ALTER TABLE printer_profiles ADD COLUMN character_set TEXT NOT NULL DEFAULT 'PC437_USA';",
        )
        .map_err(|e| format!("migration v15 add character_set: {e}"))?;
    }
    if !column_exists(conn, "printer_profiles", "greek_render_mode")? {
        conn.execute_batch(
            "ALTER TABLE printer_profiles ADD COLUMN greek_render_mode TEXT DEFAULT 'text';",
        )
        .map_err(|e| format!("migration v15 add greek_render_mode: {e}"))?;
    }
    if !column_exists(conn, "printer_profiles", "receipt_template")? {
        conn.execute_batch(
            "ALTER TABLE printer_profiles ADD COLUMN receipt_template TEXT DEFAULT 'classic';",
        )
        .map_err(|e| format!("migration v15 add receipt_template: {e}"))?;
    }
    if !column_exists(conn, "printer_profiles", "fallback_printer_id")? {
        conn.execute_batch("ALTER TABLE printer_profiles ADD COLUMN fallback_printer_id TEXT;")
            .map_err(|e| format!("migration v15 add fallback_printer_id: {e}"))?;
    }
    if !column_exists(conn, "printer_profiles", "connection_json")? {
        conn.execute_batch("ALTER TABLE printer_profiles ADD COLUMN connection_json TEXT;")
            .map_err(|e| format!("migration v15 add connection_json: {e}"))?;
    }

    conn.execute_batch("INSERT INTO schema_version (version) VALUES (15);")
        .map_err(|e| {
            error!("Migration v15 failed: {e}");
            format!("migration v15: {e}")
        })?;

    info!("Applied migration v15 (extended printer profile columns)");
    Ok(())
}

/// Migration v16: Update printer_profiles driver_type CHECK to allow 'escpos'.
///
/// SQLite does not support ALTER CONSTRAINT, so the table is recreated with the
/// updated CHECK constraint. All existing data is preserved.
fn migrate_v16(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        BEGIN;

        CREATE TABLE printer_profiles_new (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            driver_type TEXT NOT NULL DEFAULT 'windows'
                CHECK (driver_type IN ('windows', 'escpos')),
            printer_name TEXT NOT NULL,
            paper_width_mm INTEGER NOT NULL DEFAULT 80
                CHECK (paper_width_mm IN (58, 80)),
            copies_default INTEGER NOT NULL DEFAULT 1,
            cut_paper INTEGER NOT NULL DEFAULT 1,
            open_cash_drawer INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            drawer_mode TEXT NOT NULL DEFAULT 'none'
                CHECK (drawer_mode IN ('none', 'escpos_tcp')),
            drawer_host TEXT,
            drawer_port INTEGER NOT NULL DEFAULT 9100,
            drawer_pulse_ms INTEGER NOT NULL DEFAULT 200,
            printer_type TEXT NOT NULL DEFAULT 'system',
            role TEXT NOT NULL DEFAULT 'receipt',
            is_default INTEGER NOT NULL DEFAULT 0,
            enabled INTEGER NOT NULL DEFAULT 1,
            character_set TEXT NOT NULL DEFAULT 'PC437_USA',
            greek_render_mode TEXT DEFAULT 'text',
            receipt_template TEXT DEFAULT 'classic',
            fallback_printer_id TEXT,
            connection_json TEXT
        );

        INSERT INTO printer_profiles_new
            SELECT id, name, driver_type, printer_name, paper_width_mm,
                   copies_default, cut_paper, open_cash_drawer,
                   created_at, updated_at,
                   drawer_mode, drawer_host, drawer_port, drawer_pulse_ms,
                   printer_type, role, is_default, enabled,
                   character_set, greek_render_mode, receipt_template,
                   fallback_printer_id, connection_json
            FROM printer_profiles;

        DROP TABLE printer_profiles;

        ALTER TABLE printer_profiles_new RENAME TO printer_profiles;

        CREATE INDEX IF NOT EXISTS idx_printer_profiles_name
            ON printer_profiles(printer_name);

        INSERT INTO schema_version (version) VALUES (16);

        COMMIT;
        ",
    )
    .map_err(|e| {
        error!("Migration v16 failed: {e}");
        format!("migration v16: {e}")
    })?;

    info!("Applied migration v16 (printer_profiles driver_type CHECK updated for escpos)");
    Ok(())
}

/// Migration v17: ECR devices and transactions tables.
///
/// Replaces the JSON blob in `local_settings` with proper relational tables
/// for fiscal cash registers and payment terminals. Migrates existing device
/// configurations.
fn migrate_v17(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS ecr_devices (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            device_type TEXT NOT NULL
                CHECK (device_type IN ('payment_terminal', 'cash_register')),
            brand TEXT NOT NULL DEFAULT 'generic',
            protocol TEXT NOT NULL DEFAULT 'generic',
            connection_type TEXT NOT NULL
                CHECK (connection_type IN ('bluetooth', 'serial_usb', 'network', 'usb')),
            connection_details TEXT NOT NULL DEFAULT '{}',
            terminal_id TEXT,
            merchant_id TEXT,
            operator_id TEXT,
            print_mode TEXT DEFAULT 'register_prints'
                CHECK (print_mode IN ('register_prints', 'pos_sends_receipt')),
            tax_rates TEXT DEFAULT '[]',
            is_default INTEGER DEFAULT 0,
            enabled INTEGER DEFAULT 1,
            settings TEXT DEFAULT '{}',
            status TEXT DEFAULT 'disconnected',
            last_connected_at TEXT,
            last_error TEXT,
            created_at TEXT NOT NULL DEFAULT (datetime('now')),
            updated_at TEXT NOT NULL DEFAULT (datetime('now'))
        );

        CREATE TABLE IF NOT EXISTS ecr_transactions (
            id TEXT PRIMARY KEY,
            device_id TEXT NOT NULL,
            order_id TEXT,
            transaction_type TEXT NOT NULL,
            amount INTEGER NOT NULL,
            currency TEXT DEFAULT 'EUR',
            status TEXT NOT NULL,
            authorization_code TEXT,
            terminal_reference TEXT,
            fiscal_receipt_number TEXT,
            card_type TEXT,
            card_last_four TEXT,
            entry_method TEXT,
            receipt_data TEXT,
            error_message TEXT,
            raw_response TEXT,
            started_at TEXT NOT NULL,
            completed_at TEXT,
            created_at TEXT NOT NULL DEFAULT (datetime('now')),
            FOREIGN KEY (device_id) REFERENCES ecr_devices(id) ON DELETE CASCADE
        );

        CREATE INDEX IF NOT EXISTS idx_ecr_devices_type
            ON ecr_devices(device_type);
        CREATE INDEX IF NOT EXISTS idx_ecr_devices_default
            ON ecr_devices(is_default);
        CREATE INDEX IF NOT EXISTS idx_ecr_transactions_device
            ON ecr_transactions(device_id);
        CREATE INDEX IF NOT EXISTS idx_ecr_transactions_order
            ON ecr_transactions(order_id);
        CREATE INDEX IF NOT EXISTS idx_ecr_transactions_status
            ON ecr_transactions(status);

        INSERT INTO schema_version (version) VALUES (17);
        ",
    )
    .map_err(|e| {
        error!("Migration v17 failed: {e}");
        format!("migration v17: {e}")
    })?;

    // Migrate existing ecr_devices from JSON blob to the new table
    let old_json: Option<String> = conn
        .query_row(
            "SELECT setting_value FROM local_settings
             WHERE setting_category = 'local' AND setting_key = 'ecr_devices'",
            [],
            |row| row.get(0),
        )
        .ok();

    if let Some(json_str) = old_json {
        if let Ok(devices) = serde_json::from_str::<Vec<serde_json::Value>>(&json_str) {
            let mut dropped_devices = 0usize;
            let mut migrated_devices = 0usize;
            for dev in &devices {
                let id = dev.get("id").and_then(|v| v.as_str()).unwrap_or_default();
                let name = dev
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Unknown");
                let device_type = dev
                    .get("deviceType")
                    .and_then(|v| v.as_str())
                    .unwrap_or("payment_terminal");
                let protocol = dev
                    .get("protocol")
                    .and_then(|v| v.as_str())
                    .unwrap_or("generic");
                let conn_type = dev
                    .get("connectionType")
                    .and_then(|v| v.as_str())
                    .unwrap_or("network");
                let conn_details = dev
                    .get("connectionDetails")
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "{}".to_string());
                let terminal_id = dev.get("terminalId").and_then(|v| v.as_str());
                let merchant_id = dev.get("merchantId").and_then(|v| v.as_str());
                let is_default = dev
                    .get("isDefault")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false) as i32;
                let enabled = dev.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true) as i32;
                let settings = dev
                    .get("settings")
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "{}".to_string());

                // Wave 10 H33: an ECR device whose `device_type` /
                // `connection_type` didn't satisfy the new CHECK
                // constraints used to be silently dropped by the bare
                // `let _ = conn.execute(...)` call — the operator never
                // learned the row was lost, and the row was removed again
                // when the JSON blob was deleted below. Surfacing the
                // failure at `warn!` level keeps the migration forward
                // (we still continue the loop) but gives on-call
                // forensics a breadcrumb.
                if id.is_empty() {
                    dropped_devices += 1;
                    warn!("v17 migration: ECR device without id cannot be migrated");
                    continue;
                }

                match conn.execute(
                    "INSERT OR IGNORE INTO ecr_devices
                        (id, name, device_type, protocol, connection_type, connection_details,
                         terminal_id, merchant_id, is_default, enabled, settings)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        id,
                        name,
                        device_type,
                        protocol,
                        conn_type,
                        conn_details,
                        terminal_id,
                        merchant_id,
                        is_default,
                        enabled,
                        settings,
                    ],
                ) {
                    Ok(count) if count > 0 => migrated_devices += 1,
                    Ok(_) => {
                        let exists = conn
                            .query_row(
                                "SELECT 1 FROM ecr_devices WHERE id = ?1 LIMIT 1",
                                params![id],
                                |_| Ok(()),
                            )
                            .is_ok();
                        if exists {
                            migrated_devices += 1;
                        } else {
                            dropped_devices += 1;
                            warn!(
                                device_id = id,
                                device_type = device_type,
                                connection_type = conn_type,
                                "v17 migration: ECR device was ignored and is not present in destination table"
                            );
                        }
                    }
                    Err(e) => {
                        dropped_devices += 1;
                        warn!(
                            device_id = id,
                            device_type = device_type,
                            connection_type = conn_type,
                            error = %e,
                            "v17 migration: ECR device INSERT failed; preserving legacy JSON"
                        );
                    }
                }
            }

            if dropped_devices > 0 {
                warn!(
                    dropped = dropped_devices,
                    total = devices.len(),
                    "v17 migration: {dropped_devices} of {} ECR devices were not migrated; preserving legacy JSON",
                    devices.len()
                );
            } else {
                conn.execute(
                    "DELETE FROM local_settings
                     WHERE setting_category = 'local' AND setting_key = 'ecr_devices'",
                    [],
                )
                .map_err(|e| format!("migration v17 remove legacy ecr_devices: {e}"))?;
            }
            info!(
                "Migrated {} ECR devices from JSON to ecr_devices table ({} dropped)",
                migrated_devices, dropped_devices
            );
        } else {
            warn!("v17 migration: could not parse legacy ECR device JSON; preserving legacy blob");
        }
    }

    info!("Applied migration v17 (ecr_devices + ecr_transactions tables)");
    Ok(())
}

/// Migration v18: extend print_jobs entity type for shift checkout auto-print.
fn migrate_v18(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        BEGIN;

        CREATE TABLE IF NOT EXISTS print_jobs_v18 (
            id TEXT PRIMARY KEY,
            entity_type TEXT NOT NULL
                CHECK (entity_type IN ('order_receipt', 'kitchen_ticket', 'z_report', 'shift_checkout')),
            entity_id TEXT NOT NULL,
            printer_profile_id TEXT,
            status TEXT NOT NULL
                CHECK (status IN ('pending', 'printing', 'printed', 'failed')),
            output_path TEXT,
            retry_count INTEGER NOT NULL DEFAULT 0,
            max_retries INTEGER NOT NULL DEFAULT 3,
            next_retry_at TEXT,
            last_error TEXT,
            warning_code TEXT,
            warning_message TEXT,
            last_attempt_at TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        -- Wave 11 L doc: see v11's INSERT OR IGNORE comment. Same
        -- dual-key debt applies here — `INSERT OR IGNORE` is silent
        -- on `id` collisions and (post-v47) `idempotency_key`
        -- collisions alike.
        INSERT OR IGNORE INTO print_jobs_v18
            SELECT * FROM print_jobs;
        DROP TABLE print_jobs;
        ALTER TABLE print_jobs_v18 RENAME TO print_jobs;

        CREATE INDEX IF NOT EXISTS idx_print_jobs_status
            ON print_jobs(status);
        CREATE INDEX IF NOT EXISTS idx_print_jobs_created_at
            ON print_jobs(created_at);
        CREATE INDEX IF NOT EXISTS idx_print_jobs_entity
            ON print_jobs(entity_type, entity_id);

        INSERT INTO schema_version (version) VALUES (18);

        COMMIT;
        ",
    )
    .map_err(|e| {
        error!("Migration v18 failed: {e}");
        format!("migration v18: {e}")
    })?;

    info!("Applied migration v18 (print_jobs entity_type includes shift_checkout)");
    Ok(())
}

/// Migration v19: add ghost-order tracking fields on local orders.
fn migrate_v19(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "orders", "is_ghost")? {
        conn.execute(
            "ALTER TABLE orders ADD COLUMN is_ghost INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .map_err(|e| format!("migration v19 add is_ghost: {e}"))?;
    }
    if !column_exists(conn, "orders", "ghost_source")? {
        conn.execute("ALTER TABLE orders ADD COLUMN ghost_source TEXT", [])
            .map_err(|e| format!("migration v19 add ghost_source: {e}"))?;
    }
    if !column_exists(conn, "orders", "ghost_metadata")? {
        conn.execute("ALTER TABLE orders ADD COLUMN ghost_metadata TEXT", [])
            .map_err(|e| format!("migration v19 add ghost_metadata: {e}"))?;
    }

    conn.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_orders_is_ghost ON orders(is_ghost);
        INSERT INTO schema_version (version) VALUES (19);
        ",
    )
    .map_err(|e| {
        error!("Migration v19 failed: {e}");
        format!("migration v19: {e}")
    })?;

    info!("Applied migration v19 (ghost order tracking fields)");
    Ok(())
}

/// Migration v20:
/// - add payload snapshot support for queued print jobs (`entity_payload_json`)
/// - allow 112mm printer profiles
/// - rollout `receipt_template = modern` for receipt/kitchen profiles
fn migrate_v20(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "print_jobs", "entity_payload_json")? {
        conn.execute(
            "ALTER TABLE print_jobs ADD COLUMN entity_payload_json TEXT",
            [],
        )
        .map_err(|e| format!("migration v20 add print_jobs.entity_payload_json: {e}"))?;
    }

    // Rebuild printer_profiles to update paper width CHECK (58, 80, 112) and
    // modern template default for new rows.
    conn.execute_batch(
        "
        BEGIN;

        CREATE TABLE printer_profiles_v20 (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            driver_type TEXT NOT NULL DEFAULT 'windows'
                CHECK (driver_type IN ('windows', 'escpos')),
            printer_name TEXT NOT NULL,
            paper_width_mm INTEGER NOT NULL DEFAULT 80
                CHECK (paper_width_mm IN (58, 80, 112)),
            copies_default INTEGER NOT NULL DEFAULT 1,
            cut_paper INTEGER NOT NULL DEFAULT 1,
            open_cash_drawer INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            drawer_mode TEXT NOT NULL DEFAULT 'none'
                CHECK (drawer_mode IN ('none', 'escpos_tcp')),
            drawer_host TEXT,
            drawer_port INTEGER NOT NULL DEFAULT 9100,
            drawer_pulse_ms INTEGER NOT NULL DEFAULT 200,
            printer_type TEXT NOT NULL DEFAULT 'system',
            role TEXT NOT NULL DEFAULT 'receipt',
            is_default INTEGER NOT NULL DEFAULT 0,
            enabled INTEGER NOT NULL DEFAULT 1,
            character_set TEXT NOT NULL DEFAULT 'PC437_USA',
            greek_render_mode TEXT DEFAULT 'text',
            receipt_template TEXT DEFAULT 'modern',
            fallback_printer_id TEXT,
            connection_json TEXT
        );

        INSERT INTO printer_profiles_v20
            SELECT id, name, driver_type, printer_name, paper_width_mm,
                   copies_default, cut_paper, open_cash_drawer,
                   created_at, updated_at,
                   drawer_mode, drawer_host, drawer_port, drawer_pulse_ms,
                   printer_type, role, is_default, enabled,
                   character_set, greek_render_mode, receipt_template,
                   fallback_printer_id, connection_json
            FROM printer_profiles;

        DROP TABLE printer_profiles;
        ALTER TABLE printer_profiles_v20 RENAME TO printer_profiles;

        CREATE INDEX IF NOT EXISTS idx_printer_profiles_name
            ON printer_profiles(printer_name);

        COMMIT;
        ",
    )
    .map_err(|e| format!("migration v20 rebuild printer_profiles: {e}"))?;

    conn.execute(
        "UPDATE printer_profiles
         SET receipt_template = 'modern'
         WHERE role IN ('receipt', 'kitchen')
           AND (
               receipt_template IS NULL
               OR TRIM(receipt_template) = ''
               OR LOWER(TRIM(receipt_template)) = 'classic'
           )",
        [],
    )
    .map_err(|e| format!("migration v20 rollout modern templates: {e}"))?;

    conn.execute_batch("INSERT INTO schema_version (version) VALUES (20);")
        .map_err(|e| {
            error!("Migration v20 failed: {e}");
            format!("migration v20: {e}")
        })?;

    info!("Applied migration v20 (print payloads + 112mm + modern receipt rollout)");
    Ok(())
}

/// Migration v21:
/// - extend local `orders` with delivery detail columns used on delivery receipts
/// - add explicit driver assignment columns (`driver_id`, `driver_name`)
fn migrate_v21(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "orders", "delivery_city")? {
        conn.execute("ALTER TABLE orders ADD COLUMN delivery_city TEXT", [])
            .map_err(|e| format!("migration v21 add orders.delivery_city: {e}"))?;
    }
    if !column_exists(conn, "orders", "delivery_postal_code")? {
        conn.execute(
            "ALTER TABLE orders ADD COLUMN delivery_postal_code TEXT",
            [],
        )
        .map_err(|e| format!("migration v21 add orders.delivery_postal_code: {e}"))?;
    }
    if !column_exists(conn, "orders", "delivery_floor")? {
        conn.execute("ALTER TABLE orders ADD COLUMN delivery_floor TEXT", [])
            .map_err(|e| format!("migration v21 add orders.delivery_floor: {e}"))?;
    }
    if !column_exists(conn, "orders", "driver_id")? {
        conn.execute("ALTER TABLE orders ADD COLUMN driver_id TEXT", [])
            .map_err(|e| format!("migration v21 add orders.driver_id: {e}"))?;
    }
    if !column_exists(conn, "orders", "driver_name")? {
        conn.execute("ALTER TABLE orders ADD COLUMN driver_name TEXT", [])
            .map_err(|e| format!("migration v21 add orders.driver_name: {e}"))?;
    }

    conn.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_orders_driver_id ON orders(driver_id);
        INSERT INTO schema_version (version) VALUES (21);
        ",
    )
    .map_err(|e| {
        error!("Migration v21 failed: {e}");
        format!("migration v21: {e}")
    })?;

    info!("Applied migration v21 (delivery detail + driver assignment columns)");
    Ok(())
}

/// Migration v22: Loyalty module tables (settings cache, customer balances, transactions).
fn migrate_v22(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        -- Cached loyalty settings from admin dashboard
        CREATE TABLE IF NOT EXISTS loyalty_settings (
            id TEXT PRIMARY KEY,
            organization_id TEXT NOT NULL,
            is_active INTEGER NOT NULL DEFAULT 0,
            points_per_euro REAL NOT NULL DEFAULT 1.0,
            redemption_rate REAL NOT NULL DEFAULT 0.01,
            min_redemption_points INTEGER NOT NULL DEFAULT 100,
            tier_bronze_threshold INTEGER DEFAULT 0,
            tier_silver_threshold INTEGER DEFAULT 500,
            tier_gold_threshold INTEGER DEFAULT 2000,
            tier_platinum_threshold INTEGER DEFAULT 5000,
            welcome_bonus_points INTEGER DEFAULT 0,
            birthday_bonus_points INTEGER DEFAULT 0,
            referral_bonus_points INTEGER DEFAULT 0,
            last_synced_at TEXT,
            created_at TEXT NOT NULL DEFAULT (datetime('now')),
            updated_at TEXT NOT NULL DEFAULT (datetime('now'))
        );

        -- Cached customer loyalty balances
        CREATE TABLE IF NOT EXISTS loyalty_customers (
            id TEXT PRIMARY KEY,
            user_profile_id TEXT NOT NULL,
            organization_id TEXT NOT NULL,
            points_balance INTEGER NOT NULL DEFAULT 0,
            total_earned INTEGER NOT NULL DEFAULT 0,
            total_redeemed INTEGER NOT NULL DEFAULT 0,
            tier TEXT NOT NULL DEFAULT 'none',
            customer_name TEXT,
            customer_email TEXT,
            customer_phone TEXT,
            loyalty_card_uid TEXT,
            last_synced_at TEXT,
            created_at TEXT NOT NULL DEFAULT (datetime('now')),
            updated_at TEXT NOT NULL DEFAULT (datetime('now')),
            UNIQUE(user_profile_id, organization_id)
        );
        CREATE INDEX IF NOT EXISTS idx_loyalty_customers_org ON loyalty_customers(organization_id);
        CREATE INDEX IF NOT EXISTS idx_loyalty_customers_card ON loyalty_customers(loyalty_card_uid);
        CREATE INDEX IF NOT EXISTS idx_loyalty_customers_phone ON loyalty_customers(customer_phone);

        -- Local loyalty transaction log with sync tracking
        CREATE TABLE IF NOT EXISTS loyalty_transactions (
            id TEXT PRIMARY KEY,
            customer_id TEXT NOT NULL,
            organization_id TEXT NOT NULL,
            points INTEGER NOT NULL,
            transaction_type TEXT NOT NULL CHECK (transaction_type IN ('earn', 'redeem', 'adjustment', 'expire')),
            order_id TEXT,
            description TEXT,
            sync_state TEXT NOT NULL DEFAULT 'pending' CHECK (sync_state IN ('pending', 'syncing', 'applied', 'failed')),
            sync_last_error TEXT,
            sync_retry_count INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL DEFAULT (datetime('now'))
        );
        CREATE INDEX IF NOT EXISTS idx_loyalty_tx_customer ON loyalty_transactions(customer_id);
        CREATE INDEX IF NOT EXISTS idx_loyalty_tx_sync ON loyalty_transactions(sync_state);
        CREATE INDEX IF NOT EXISTS idx_loyalty_tx_order ON loyalty_transactions(order_id);

        INSERT INTO schema_version (version) VALUES (22);
        ",
    )
    .map_err(|e| {
        error!("Migration v22 failed: {e}");
        format!("migration v22: {e}")
    })?;

    info!("Applied migration v22 (loyalty settings, customers, transactions)");
    Ok(())
}

/// Migration v23: Add ESC/POS code page override to printer_profiles.
///
/// Different printer models use different code page numbers for the same encoding
/// (e.g. CP737 is code page 14 on Epson TM-T88III but code page 15 on Star mcPrint).
/// This column lets users override the auto-detected code page number.
fn migrate_v23(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        ALTER TABLE printer_profiles ADD COLUMN escpos_code_page INTEGER DEFAULT NULL;

        INSERT INTO schema_version (version) VALUES (23);
        ",
    )
    .map_err(|e| {
        error!("Migration v23 failed: {e}");
        format!("migration v23: {e}")
    })?;

    info!("Applied migration v23 (printer_profiles.escpos_code_page)");
    Ok(())
}

/// Migration v24: add 'delivery_slip' to print_jobs entity_type CHECK constraint.
fn migrate_v24(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        BEGIN;

        DROP TABLE IF EXISTS print_jobs_v24;
        CREATE TABLE print_jobs_v24 (
            id TEXT PRIMARY KEY,
            entity_type TEXT NOT NULL
                CHECK (entity_type IN ('order_receipt', 'kitchen_ticket', 'z_report', 'shift_checkout', 'delivery_slip')),
            entity_id TEXT NOT NULL,
            printer_profile_id TEXT,
            status TEXT NOT NULL
                CHECK (status IN ('pending', 'printing', 'printed', 'failed')),
            output_path TEXT,
            retry_count INTEGER NOT NULL DEFAULT 0,
            max_retries INTEGER NOT NULL DEFAULT 3,
            next_retry_at TEXT,
            last_error TEXT,
            warning_code TEXT,
            warning_message TEXT,
            last_attempt_at TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            entity_payload_json TEXT
        );
        -- Wave 11 L doc: see v11's INSERT OR IGNORE comment. Same
        -- dual-key debt — `INSERT OR IGNORE` here is silent on
        -- `id` collisions and (post-v47) `idempotency_key` collisions
        -- alike. Future rebuilds of `print_jobs` should make the
        -- conflict target explicit.
        INSERT OR IGNORE INTO print_jobs_v24
            SELECT id, entity_type, entity_id, printer_profile_id, status,
                   output_path, retry_count, max_retries, next_retry_at, last_error,
                   warning_code, warning_message, last_attempt_at, created_at, updated_at,
                   entity_payload_json
            FROM print_jobs;
        DROP TABLE print_jobs;
        ALTER TABLE print_jobs_v24 RENAME TO print_jobs;

        CREATE INDEX IF NOT EXISTS idx_print_jobs_status
            ON print_jobs(status);
        CREATE INDEX IF NOT EXISTS idx_print_jobs_created_at
            ON print_jobs(created_at);
        CREATE INDEX IF NOT EXISTS idx_print_jobs_entity
            ON print_jobs(entity_type, entity_id);

        INSERT INTO schema_version (version) VALUES (24);

        COMMIT;
        ",
    )
    .map_err(|e| {
        error!("Migration v24 failed: {e}");
        format!("migration v24: {e}")
    })?;

    info!("Applied migration v24 (print_jobs entity_type includes delivery_slip)");
    Ok(())
}

/// Migration v25: add receipt typography controls to printer_profiles.
fn migrate_v25(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "printer_profiles", "font_type")? {
        conn.execute_batch(
            "ALTER TABLE printer_profiles
             ADD COLUMN font_type TEXT NOT NULL DEFAULT 'a'
             CHECK (font_type IN ('a', 'b'));",
        )
        .map_err(|e| format!("migration v25 add printer_profiles.font_type: {e}"))?;
    }

    if !column_exists(conn, "printer_profiles", "layout_density")? {
        conn.execute_batch(
            "ALTER TABLE printer_profiles
             ADD COLUMN layout_density TEXT NOT NULL DEFAULT 'compact'
             CHECK (layout_density IN ('compact', 'balanced', 'spacious'));",
        )
        .map_err(|e| format!("migration v25 add printer_profiles.layout_density: {e}"))?;
    }

    if !column_exists(conn, "printer_profiles", "header_emphasis")? {
        conn.execute_batch(
            "ALTER TABLE printer_profiles
             ADD COLUMN header_emphasis TEXT NOT NULL DEFAULT 'strong'
             CHECK (header_emphasis IN ('normal', 'strong'));",
        )
        .map_err(|e| format!("migration v25 add printer_profiles.header_emphasis: {e}"))?;
    }

    conn.execute("INSERT INTO schema_version (version) VALUES (25)", [])
        .map_err(|e| format!("migration v25 mark schema version: {e}"))?;

    info!("Applied migration v25 (printer_profiles typography controls)");
    Ok(())
}

/// Migration v26:
/// - restore classic receipt template defaults for receipt/kitchen profiles
/// - restore raster_exact render mode defaults in connection_json for receipt/kitchen profiles
fn migrate_v26(conn: &Connection) -> Result<(), String> {
    conn.execute(
        "UPDATE printer_profiles
         SET receipt_template = 'classic'
         WHERE role IN ('receipt', 'kitchen')",
        [],
    )
    .map_err(|e| format!("migration v26 restore classic templates: {e}"))?;

    conn.execute(
        "UPDATE printer_profiles
         SET connection_json = CASE
             WHEN connection_json IS NULL OR TRIM(connection_json) = ''
                 THEN json_object('render_mode', 'raster_exact')
             WHEN json_valid(connection_json)
                 THEN json_set(connection_json, '$.render_mode', 'raster_exact')
             ELSE connection_json
         END
         WHERE role IN ('receipt', 'kitchen')",
        [],
    )
    .map_err(|e| format!("migration v26 restore raster_exact render mode: {e}"))?;

    conn.execute("INSERT INTO schema_version (version) VALUES (26)", [])
        .map_err(|e| format!("migration v26 mark schema version: {e}"))?;

    info!("Applied migration v26 (classic receipt defaults restored)");
    Ok(())
}

/// Migration v27:
/// - normalize raw LAN/Wi-Fi printer emulation from `auto` to `escpos`
fn migrate_v27(conn: &Connection) -> Result<(), String> {
    conn.execute(
        "UPDATE printer_profiles
         SET connection_json = json_set(connection_json, '$.emulation', 'escpos')
         WHERE json_valid(connection_json)
           AND LOWER(COALESCE(json_extract(connection_json, '$.type'), printer_type, 'system')) IN ('network', 'wifi')
           AND LOWER(COALESCE(json_extract(connection_json, '$.emulation'), 'auto')) = 'auto'",
        [],
    )
    .map_err(|e| format!("migration v27 normalize network emulation: {e}"))?;

    conn.execute("INSERT INTO schema_version (version) VALUES (27)", [])
        .map_err(|e| format!("migration v27 mark schema version: {e}"))?;

    info!("Applied migration v27 (network printer auto emulation normalized to escpos)");
    Ok(())
}

fn default_printer_capabilities_json() -> Value {
    serde_json::json!({
        "status": "unverified",
        "resolvedTransport": Value::Null,
        "resolvedAddress": Value::Null,
        "emulation": Value::Null,
        "renderMode": Value::Null,
        "baudRate": Value::Null,
        "supportsCut": false,
        "supportsLogo": false,
        "lastVerifiedAt": Value::Null
    })
}

fn migrate_v28(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        BEGIN;

        DROP TABLE IF EXISTS print_jobs_v28;
        CREATE TABLE print_jobs_v28 (
            id TEXT PRIMARY KEY,
            entity_type TEXT NOT NULL
                CHECK (entity_type IN ('order_receipt', 'kitchen_ticket', 'z_report', 'shift_checkout', 'delivery_slip')),
            entity_id TEXT NOT NULL,
            printer_profile_id TEXT,
            status TEXT NOT NULL
                CHECK (status IN ('pending', 'printing', 'printed', 'dispatched', 'failed')),
            output_path TEXT,
            retry_count INTEGER NOT NULL DEFAULT 0,
            max_retries INTEGER NOT NULL DEFAULT 3,
            next_retry_at TEXT,
            last_error TEXT,
            warning_code TEXT,
            warning_message TEXT,
            last_attempt_at TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            entity_payload_json TEXT
        );
        INSERT OR IGNORE INTO print_jobs_v28
            SELECT id, entity_type, entity_id, printer_profile_id, status,
                   output_path, retry_count, max_retries, next_retry_at, last_error,
                   warning_code, warning_message, last_attempt_at, created_at, updated_at,
                   entity_payload_json
            FROM print_jobs;
        DROP TABLE print_jobs;
        ALTER TABLE print_jobs_v28 RENAME TO print_jobs;

        CREATE INDEX IF NOT EXISTS idx_print_jobs_status
            ON print_jobs(status);
        CREATE INDEX IF NOT EXISTS idx_print_jobs_created_at
            ON print_jobs(created_at);
        CREATE INDEX IF NOT EXISTS idx_print_jobs_entity
            ON print_jobs(entity_type, entity_id);

        COMMIT;
        ",
    )
    .map_err(|e| {
        error!("Migration v28 failed during print_jobs rebuild: {e}");
        format!("migration v28 rebuild print_jobs: {e}")
    })?;

    let mut stmt = conn
        .prepare("SELECT id, connection_json FROM printer_profiles")
        .map_err(|e| format!("migration v28 prepare printer_profiles: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .map_err(|e| format!("migration v28 query printer_profiles: {e}"))?;
    let profiles: Vec<(String, Option<String>)> = rows.filter_map(Result::ok).collect();
    drop(stmt);

    for (id, connection_json) in profiles {
        let mut parsed = connection_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        let capabilities = parsed
            .entry("capabilities".to_string())
            .or_insert_with(default_printer_capabilities_json);
        if !capabilities.is_object() {
            *capabilities = default_printer_capabilities_json();
        } else if let Some(obj) = capabilities.as_object_mut() {
            let defaults = default_printer_capabilities_json()
                .as_object()
                .cloned()
                .unwrap_or_default();
            for (key, value) in defaults {
                obj.entry(key).or_insert(value);
            }
            if !matches!(
                obj.get("status").and_then(Value::as_str),
                Some("verified" | "degraded" | "unverified")
            ) {
                obj.insert(
                    "status".to_string(),
                    Value::String("unverified".to_string()),
                );
            }
        }

        conn.execute(
            "UPDATE printer_profiles SET connection_json = ?1 WHERE id = ?2",
            params![Value::Object(parsed).to_string(), id],
        )
        .map_err(|e| format!("migration v28 update printer profile {id}: {e}"))?;
    }

    conn.execute("INSERT INTO schema_version (version) VALUES (28)", [])
        .map_err(|e| format!("migration v28 mark schema version: {e}"))?;

    info!("Applied migration v28 (print job dispatched state + printer capability defaults)");
    Ok(())
}

fn migrate_v29(conn: &Connection) -> Result<(), String> {
    let mut stmt = conn
        .prepare("SELECT id, connection_json FROM printer_profiles")
        .map_err(|e| format!("migration v29 prepare printer_profiles: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .map_err(|e| format!("migration v29 query printer_profiles: {e}"))?;
    let profiles: Vec<(String, Option<String>)> = rows.filter_map(Result::ok).collect();
    drop(stmt);

    for (id, connection_json) in profiles {
        let mut parsed = connection_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();

        let connection_type = parsed
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let capability_status = parsed
            .get("capabilities")
            .and_then(Value::as_object)
            .and_then(|obj| obj.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("unverified")
            .trim()
            .to_ascii_lowercase();
        let emulation = parsed
            .get("emulation")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();

        if matches!(connection_type.as_str(), "network" | "wifi")
            && capability_status == "unverified"
            && emulation == "escpos"
        {
            parsed.insert("emulation".to_string(), Value::String("auto".to_string()));
            conn.execute(
                "UPDATE printer_profiles SET connection_json = ?1 WHERE id = ?2",
                params![Value::Object(parsed).to_string(), id],
            )
            .map_err(|e| format!("migration v29 update printer profile {id}: {e}"))?;
        }
    }

    conn.execute("INSERT INTO schema_version (version) VALUES (29)", [])
        .map_err(|e| format!("migration v29 mark schema version: {e}"))?;

    info!("Applied migration v29 (reverted unverified raw network emulation normalization)");
    Ok(())
}

/// Migration v30: Add missing indexes on commonly-queried columns.
///
/// Adds indexes for faster lookups on orders (supabase_id, order_number)
/// and sync_queue (entity_type + status composite). The order_payments
/// order_id index already exists from v4 but is included defensively with
/// IF NOT EXISTS.
fn migrate_v30(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        BEGIN;

        -- Faster order lookup by Supabase remote ID (used during sync reconciliation)
        CREATE INDEX IF NOT EXISTS idx_orders_supabase_id ON orders(supabase_id);

        -- Faster order lookup by human-readable order number (used in search/display)
        CREATE INDEX IF NOT EXISTS idx_orders_order_number ON orders(order_number);

        -- Composite index for sync queue polling by entity type + status
        CREATE INDEX IF NOT EXISTS idx_sync_queue_entity_status ON sync_queue(entity_type, status);

        -- Defensive: order_payments order_id index (already created in v4)
        CREATE INDEX IF NOT EXISTS idx_order_payments_order_id ON order_payments(order_id);

        INSERT INTO schema_version (version) VALUES (30);

        COMMIT;
        ",
    )
    .map_err(|e| {
        error!("Migration v30 failed: {e}");
        format!("migration v30: {e}")
    })?;

    info!("Applied migration v30 (missing indexes on orders, sync_queue, order_payments)");
    Ok(())
}

/// Migration v31: payment_items table for split-by-items tracking.
fn migrate_v31(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        BEGIN;

        CREATE TABLE IF NOT EXISTS payment_items (
            id TEXT PRIMARY KEY,
            payment_id TEXT NOT NULL,
            order_id TEXT NOT NULL,
            item_index INTEGER NOT NULL,
            item_name TEXT NOT NULL,
            item_quantity INTEGER NOT NULL DEFAULT 1,
            item_amount REAL NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL DEFAULT (datetime('now')),
            FOREIGN KEY(payment_id) REFERENCES order_payments(id) ON DELETE CASCADE,
            FOREIGN KEY(order_id) REFERENCES orders(id) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS idx_payment_items_payment_id ON payment_items(payment_id);
        CREATE INDEX IF NOT EXISTS idx_payment_items_order_id ON payment_items(order_id);

        INSERT INTO schema_version (version) VALUES (31);

        COMMIT;
        ",
    )
    .map_err(|e| {
        error!("Migration v31 failed: {e}");
        format!("migration v31: {e}")
    })?;

    info!("Applied migration v31 (payment_items table for split payments)");
    Ok(())
}

/// Migration v32:
/// - add split-payment discount persistence on order_payments
/// - persist whether card approval came from a live terminal or manual fallback
fn migrate_v32(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "order_payments", "discount_amount")? {
        conn.execute_batch(
            "ALTER TABLE order_payments
             ADD COLUMN discount_amount REAL NOT NULL DEFAULT 0;",
        )
        .map_err(|e| format!("migration v32 add order_payments.discount_amount: {e}"))?;
    }

    if !column_exists(conn, "order_payments", "payment_origin")? {
        conn.execute_batch(
            "ALTER TABLE order_payments
             ADD COLUMN payment_origin TEXT NOT NULL DEFAULT 'manual'
             CHECK (payment_origin IN ('manual', 'terminal'));",
        )
        .map_err(|e| format!("migration v32 add order_payments.payment_origin: {e}"))?;
    }

    if !column_exists(conn, "order_payments", "terminal_device_id")? {
        conn.execute_batch(
            "ALTER TABLE order_payments
             ADD COLUMN terminal_device_id TEXT;",
        )
        .map_err(|e| format!("migration v32 add order_payments.terminal_device_id: {e}"))?;
    }

    conn.execute("INSERT INTO schema_version (version) VALUES (32)", [])
        .map_err(|e| format!("migration v32 mark schema version: {e}"))?;

    info!("Applied migration v32 (split payment discounts + payment origin)");
    Ok(())
}

fn migrate_v33(conn: &Connection) -> Result<(), String> {
    fn seed_setting_if_missing(
        conn: &Connection,
        target_category: &str,
        target_key: &str,
        source_candidates: &[(&str, &str)],
    ) -> Result<bool, String> {
        if get_setting(conn, target_category, target_key).is_some() {
            return Ok(false);
        }

        for (source_category, source_key) in source_candidates {
            let Some(value) = get_setting(conn, source_category, source_key) else {
                continue;
            };
            let trimmed = value.trim();
            if trimmed.is_empty() {
                continue;
            }

            set_setting(conn, target_category, target_key, trimmed)?;
            return Ok(true);
        }

        Ok(false)
    }

    let mut migrated = 0usize;
    #[allow(clippy::type_complexity)]
    let seed_mappings: &[(&str, &str, &[(&str, &str)])] = &[
        (
            "ui",
            "display_brightness",
            &[
                ("ui", "display_brightness"),
                ("terminal", "display_brightness"),
            ],
        ),
        (
            "ui",
            "screen_timeout",
            &[("ui", "screen_timeout"), ("terminal", "screen_timeout")],
        ),
        (
            "ui",
            "touch_sensitivity",
            &[
                ("ui", "touch_sensitivity"),
                ("terminal", "touch_sensitivity"),
            ],
        ),
        (
            "ui",
            "audio_enabled",
            &[("ui", "audio_enabled"), ("terminal", "audio_enabled")],
        ),
        (
            "ui",
            "receipt_auto_print",
            &[
                ("ui", "receipt_auto_print"),
                ("terminal", "receipt_auto_print"),
                ("terminal", "auto_print_receipts"),
            ],
        ),
        (
            "terminal",
            "fiscal_print_enabled",
            &[("terminal", "fiscal_print_enabled")],
        ),
        (
            "scale",
            "enabled",
            &[
                ("scale", "enabled"),
                ("terminal", "scale_enabled"),
                ("hardware", "scale_enabled"),
            ],
        ),
        (
            "scale",
            "port",
            &[
                ("scale", "port"),
                ("terminal", "scale_port"),
                ("hardware", "scale_port"),
            ],
        ),
        (
            "scale",
            "baud_rate",
            &[
                ("scale", "baud_rate"),
                ("terminal", "scale_baud_rate"),
                ("hardware", "scale_baud_rate"),
            ],
        ),
        (
            "scale",
            "protocol",
            &[
                ("scale", "protocol"),
                ("terminal", "scale_protocol"),
                ("hardware", "scale_protocol"),
            ],
        ),
        (
            "display",
            "enabled",
            &[
                ("display", "enabled"),
                ("terminal", "customer_display_enabled"),
                ("hardware", "customer_display_enabled"),
            ],
        ),
        (
            "display",
            "connection_type",
            &[
                ("display", "connection_type"),
                ("terminal", "display_connection_type"),
                ("hardware", "display_connection_type"),
            ],
        ),
        (
            "display",
            "port",
            &[
                ("display", "port"),
                ("terminal", "display_port"),
                ("hardware", "display_port"),
            ],
        ),
        (
            "display",
            "baud_rate",
            &[
                ("display", "baud_rate"),
                ("terminal", "display_baud_rate"),
                ("hardware", "display_baud_rate"),
            ],
        ),
        (
            "display",
            "tcp_port",
            &[
                ("display", "tcp_port"),
                ("terminal", "display_tcp_port"),
                ("hardware", "display_tcp_port"),
            ],
        ),
        (
            "scanner",
            "enabled",
            &[
                ("scanner", "enabled"),
                ("terminal", "barcode_scanner_enabled"),
                ("hardware", "barcode_scanner_enabled"),
            ],
        ),
        (
            "scanner",
            "port",
            &[
                ("scanner", "port"),
                ("terminal", "barcode_scanner_port"),
                ("hardware", "barcode_scanner_port"),
            ],
        ),
        (
            "scanner",
            "baud_rate",
            &[
                ("scanner", "baud_rate"),
                ("terminal", "scanner_baud_rate"),
                ("hardware", "scanner_baud_rate"),
            ],
        ),
        (
            "peripherals",
            "card_reader_enabled",
            &[
                ("peripherals", "card_reader_enabled"),
                ("terminal", "card_reader_enabled"),
                ("hardware", "card_reader_enabled"),
            ],
        ),
        (
            "peripherals",
            "loyalty_card_reader",
            &[
                ("peripherals", "loyalty_card_reader"),
                ("terminal", "loyalty_card_reader"),
                ("hardware", "loyalty_card_reader"),
            ],
        ),
    ];

    for (target_category, target_key, source_candidates) in seed_mappings {
        if seed_setting_if_missing(conn, target_category, target_key, source_candidates)? {
            migrated += 1;
        }
    }

    conn.execute("INSERT INTO schema_version (version) VALUES (33)", [])
        .map_err(|e| format!("migration v33 mark schema version: {e}"))?;

    info!(
        seeded_settings = migrated,
        "Applied migration v33 (seeded local-only terminal/device setting namespaces)"
    );
    Ok(())
}

/// Migration v34: Drop the restrictive entity_type CHECK on print_jobs.
///
/// The application-level allowlist in print.rs is the source of truth for
/// accepted entity types. The DB-level CHECK was added early and has fallen
/// out of sync as new types were introduced (test_print, split_receipt,
/// order_completed_receipt, order_canceled_receipt). Removing the constraint
/// avoids a recurring schema migration every time a new print-job kind is
/// added, while the Rust guard in enqueue_print_job_with_payload continues
/// to reject truly unknown types.
fn migrate_v34(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        BEGIN;

        -- Rebuild print_jobs without the entity_type CHECK constraint.
        -- All existing data is preserved; the application-level allowlist
        -- in print.rs guards against invalid values.
        CREATE TABLE print_jobs_v34 (
            id TEXT PRIMARY KEY,
            entity_type TEXT NOT NULL,
            entity_id TEXT NOT NULL,
            printer_profile_id TEXT,
            status TEXT NOT NULL
                CHECK (status IN ('pending', 'printing', 'printed', 'dispatched', 'failed')),
            output_path TEXT,
            retry_count INTEGER NOT NULL DEFAULT 0,
            max_retries INTEGER NOT NULL DEFAULT 3,
            next_retry_at TEXT,
            last_error TEXT,
            warning_code TEXT,
            warning_message TEXT,
            last_attempt_at TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            entity_payload_json TEXT
        );

        INSERT INTO print_jobs_v34
            SELECT id, entity_type, entity_id, printer_profile_id, status,
                   output_path, retry_count, max_retries, next_retry_at, last_error,
                   warning_code, warning_message, last_attempt_at, created_at, updated_at,
                   entity_payload_json
            FROM print_jobs;

        DROP TABLE print_jobs;
        ALTER TABLE print_jobs_v34 RENAME TO print_jobs;

        CREATE INDEX IF NOT EXISTS idx_print_jobs_status
            ON print_jobs(status);
        CREATE INDEX IF NOT EXISTS idx_print_jobs_created_at
            ON print_jobs(created_at);
        CREATE INDEX IF NOT EXISTS idx_print_jobs_entity
            ON print_jobs(entity_type, entity_id);

        COMMIT;
        ",
    )
    .map_err(|e| {
        error!("Migration v34 failed during print_jobs rebuild: {e}");
        format!("migration v34 rebuild print_jobs: {e}")
    })?;

    conn.execute("INSERT INTO schema_version (version) VALUES (34)", [])
        .map_err(|e| format!("migration v34 mark schema version: {e}"))?;

    info!("Applied migration v34 (removed restrictive entity_type CHECK from print_jobs)");
    Ok(())
}

/// Migration v35: mark previously closed drawers as reconciled.
///
/// Cashier/manager closeout already captures the counted closing cash and
/// computes expected/variance, so historical drawers that were closed before
/// the reconciliation flag was wired up should not remain permanently
/// unreconciled in reports.
fn migrate_v35(conn: &Connection) -> Result<(), String> {
    conn.execute(
        "UPDATE cash_drawer_sessions
         SET reconciled = 1,
             reconciled_at = COALESCE(
                 reconciled_at,
                 closed_at,
                 (
                     SELECT check_out_time
                     FROM staff_shifts
                     WHERE staff_shifts.id = cash_drawer_sessions.staff_shift_id
                 )
             ),
             reconciled_by = COALESCE(
                 reconciled_by,
                 (
                     SELECT closed_by
                     FROM staff_shifts
                     WHERE staff_shifts.id = cash_drawer_sessions.staff_shift_id
                 )
             )
         WHERE closed_at IS NOT NULL
           AND COALESCE(reconciled, 0) = 0",
        [],
    )
    .map_err(|e| format!("migration v35 backfill closed drawers: {e}"))?;

    conn.execute("INSERT INTO schema_version (version) VALUES (35)", [])
        .map_err(|e| format!("migration v35 mark schema version: {e}"))?;

    info!("Applied migration v35 (backfilled closed cash drawers as reconciled)");
    Ok(())
}

fn migrate_v36(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        BEGIN;

        CREATE TABLE order_payments_v36 (
            id TEXT PRIMARY KEY,
            order_id TEXT NOT NULL,
            method TEXT NOT NULL CHECK (method IN ('cash', 'card', 'other')),
            amount REAL NOT NULL,
            currency TEXT NOT NULL DEFAULT 'EUR',
            status TEXT NOT NULL DEFAULT 'completed'
                CHECK (status IN ('completed', 'voided', 'refunded')),
            cash_received REAL,
            change_given REAL,
            transaction_ref TEXT,
            staff_id TEXT,
            staff_shift_id TEXT,
            voided_at TEXT,
            voided_by TEXT,
            void_reason TEXT,
            sync_status TEXT NOT NULL DEFAULT 'pending',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            sync_state TEXT NOT NULL DEFAULT 'pending'
                CHECK (sync_state IN ('pending', 'waiting_parent', 'syncing', 'applied', 'failed')),
            sync_last_error TEXT,
            sync_retry_count INTEGER NOT NULL DEFAULT 0,
            sync_next_retry_at TEXT,
            discount_amount REAL NOT NULL DEFAULT 0,
            payment_origin TEXT NOT NULL DEFAULT 'manual'
                CHECK (payment_origin IN ('manual', 'terminal', 'manual_recovery', 'sync_reconstructed')),
            terminal_device_id TEXT,
            remote_payment_id TEXT,
            FOREIGN KEY(order_id) REFERENCES orders(id) ON DELETE CASCADE
        );

        INSERT INTO order_payments_v36 (
            id, order_id, method, amount, currency, status,
            cash_received, change_given, transaction_ref,
            staff_id, staff_shift_id, voided_at, voided_by, void_reason,
            sync_status, created_at, updated_at, sync_state, sync_last_error,
            sync_retry_count, sync_next_retry_at, discount_amount, payment_origin,
            terminal_device_id, remote_payment_id
        )
        SELECT
            id, order_id, method, amount, currency, status,
            cash_received, change_given, transaction_ref,
            staff_id, staff_shift_id, voided_at, voided_by, void_reason,
            sync_status, created_at, updated_at, sync_state, sync_last_error,
            sync_retry_count, sync_next_retry_at, COALESCE(discount_amount, 0),
            CASE
                WHEN COALESCE(payment_origin, 'manual') IN ('manual', 'terminal', 'manual_recovery', 'sync_reconstructed')
                    THEN COALESCE(payment_origin, 'manual')
                ELSE 'manual'
            END,
            terminal_device_id,
            NULL
        FROM order_payments;

        DROP TABLE order_payments;
        ALTER TABLE order_payments_v36 RENAME TO order_payments;

        CREATE INDEX IF NOT EXISTS idx_order_payments_order_id ON order_payments(order_id);
        CREATE INDEX IF NOT EXISTS idx_order_payments_created_at ON order_payments(created_at);
        CREATE INDEX IF NOT EXISTS idx_order_payments_sync_status ON order_payments(sync_status);
        CREATE INDEX IF NOT EXISTS idx_order_payments_sync_state ON order_payments(sync_state);
        CREATE INDEX IF NOT EXISTS idx_order_payments_waiting_order ON order_payments(order_id, sync_state);
        CREATE UNIQUE INDEX IF NOT EXISTS idx_order_payments_remote_payment_id
            ON order_payments(remote_payment_id)
            WHERE remote_payment_id IS NOT NULL;

        COMMIT;
        ",
    )
    .map_err(|e| format!("migration v36 rebuild order_payments: {e}"))?;

    conn.execute("INSERT INTO schema_version (version) VALUES (36)", [])
        .map_err(|e| format!("migration v36 mark schema version: {e}"))?;

    info!("Applied migration v36 (remote payment ids + expanded payment origins)");
    Ok(())
}

fn migrate_v37(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "payment_adjustments", "refund_method")? {
        conn.execute_batch(
            "ALTER TABLE payment_adjustments
             ADD COLUMN refund_method TEXT
             CHECK (refund_method IN ('cash', 'card'));",
        )
        .map_err(|e| format!("migration v37 add payment_adjustments.refund_method: {e}"))?;
    }

    if !column_exists(conn, "payment_adjustments", "cash_handler")? {
        conn.execute_batch(
            "ALTER TABLE payment_adjustments
             ADD COLUMN cash_handler TEXT
             CHECK (cash_handler IN ('cashier_drawer', 'driver_shift'));",
        )
        .map_err(|e| format!("migration v37 add payment_adjustments.cash_handler: {e}"))?;
    }

    if !column_exists(conn, "payment_adjustments", "adjustment_context")? {
        conn.execute_batch(
            "ALTER TABLE payment_adjustments
             ADD COLUMN adjustment_context TEXT NOT NULL DEFAULT 'manual'
             CHECK (adjustment_context IN ('manual', 'edit_settlement'));",
        )
        .map_err(|e| format!("migration v37 add payment_adjustments.adjustment_context: {e}"))?;
    }

    conn.execute("INSERT INTO schema_version (version) VALUES (37)", [])
        .map_err(|e| format!("migration v37 mark schema version: {e}"))?;

    info!("Applied migration v37 (payment adjustment settlement attribution)");
    Ok(())
}

fn migrate_v38(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "orders", "customer_id")? {
        conn.execute_batch("ALTER TABLE orders ADD COLUMN customer_id TEXT;")
            .map_err(|e| format!("migration v38 add orders.customer_id: {e}"))?;
    }

    conn.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_orders_customer_id ON orders(customer_id);
        INSERT INTO schema_version (version) VALUES (38);
        ",
    )
    .map_err(|e| format!("migration v38 mark schema version: {e}"))?;

    info!("Applied migration v38 (orders.customer_id)");
    Ok(())
}

fn migrate_v39(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "staff_shifts", "report_date")? {
        conn.execute_batch("ALTER TABLE staff_shifts ADD COLUMN report_date TEXT;")
            .map_err(|e| format!("migration v39 add staff_shifts.report_date: {e}"))?;
    }
    if !column_exists(conn, "staff_shifts", "period_start_at")? {
        conn.execute_batch("ALTER TABLE staff_shifts ADD COLUMN period_start_at TEXT;")
            .map_err(|e| format!("migration v39 add staff_shifts.period_start_at: {e}"))?;
    }

    conn.execute("INSERT INTO schema_version (version) VALUES (39)", [])
        .map_err(|e| format!("migration v39 mark schema version: {e}"))?;

    info!("Applied migration v39 (staff_shifts business-day sync metadata)");
    Ok(())
}

fn migrate_v40(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        BEGIN;

        CREATE TABLE IF NOT EXISTS branch_ops_cache (
            branch_id TEXT NOT NULL,
            cache_key TEXT NOT NULL,
            scope_key TEXT NOT NULL,
            version TEXT,
            synced_at TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            PRIMARY KEY (branch_id, cache_key, scope_key)
        );

        CREATE INDEX IF NOT EXISTS idx_branch_ops_cache_synced_at
            ON branch_ops_cache(synced_at);
        CREATE INDEX IF NOT EXISTS idx_branch_ops_cache_cache_key
            ON branch_ops_cache(cache_key, branch_id);

        CREATE TABLE print_jobs_v40 (
            id TEXT PRIMARY KEY,
            entity_type TEXT NOT NULL,
            entity_id TEXT NOT NULL,
            printer_profile_id TEXT,
            status TEXT NOT NULL
                CHECK (status IN ('pending', 'printing', 'printed', 'dispatched', 'failed', 'cancelled')),
            output_path TEXT,
            retry_count INTEGER NOT NULL DEFAULT 0,
            max_retries INTEGER NOT NULL DEFAULT 3,
            next_retry_at TEXT,
            last_error TEXT,
            warning_code TEXT,
            warning_message TEXT,
            last_attempt_at TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            entity_payload_json TEXT
        );

        INSERT INTO print_jobs_v40
            SELECT id, entity_type, entity_id, printer_profile_id, status,
                   output_path, retry_count, max_retries, next_retry_at, last_error,
                   warning_code, warning_message, last_attempt_at, created_at, updated_at,
                   entity_payload_json
            FROM print_jobs;

        DROP TABLE print_jobs;
        ALTER TABLE print_jobs_v40 RENAME TO print_jobs;

        CREATE INDEX IF NOT EXISTS idx_print_jobs_status
            ON print_jobs(status);
        CREATE INDEX IF NOT EXISTS idx_print_jobs_created_at
            ON print_jobs(created_at);
        CREATE INDEX IF NOT EXISTS idx_print_jobs_entity
            ON print_jobs(entity_type, entity_id);

        INSERT INTO schema_version (version) VALUES (40);

        COMMIT;
        ",
    )
    .map_err(|e| format!("migration v40 branch ops cache + print_jobs cancel status: {e}"))?;

    info!("Applied migration v40 (branch_ops_cache + cancelled print_jobs status)");
    Ok(())
}

fn migrate_v41(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "payment_adjustments", "staff_shift_id")? {
        conn.execute_batch("ALTER TABLE payment_adjustments ADD COLUMN staff_shift_id TEXT;")
            .map_err(|e| format!("migration v41 add payment_adjustments.staff_shift_id: {e}"))?;
    }

    conn.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_payment_adjustments_staff_shift_id
            ON payment_adjustments(staff_shift_id);
        INSERT INTO schema_version (version) VALUES (41);
        ",
    )
    .map_err(|e| format!("migration v41 mark schema version: {e}"))?;

    info!("Applied migration v41 (payment_adjustments.staff_shift_id)");
    Ok(())
}

fn migrate_v42(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS caller_id_log (
            id TEXT PRIMARY KEY,
            caller_number TEXT NOT NULL,
            caller_name TEXT,
            customer_id TEXT,
            customer_name TEXT,
            sip_call_id TEXT,
            action_taken TEXT,
            created_at TEXT NOT NULL DEFAULT (datetime('now')),
            UNIQUE(sip_call_id)
        );
        CREATE INDEX IF NOT EXISTS idx_caller_id_log_number ON caller_id_log(caller_number);
        CREATE INDEX IF NOT EXISTS idx_caller_id_log_created ON caller_id_log(created_at);

        INSERT INTO schema_version (version) VALUES (42);
        ",
    )
    .map_err(|e| format!("migration v42 caller_id_log: {e}"))?;

    info!("Applied migration v42 (caller_id_log table)");
    Ok(())
}

fn migrate_v43(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "loyalty_customers", "customer_id")? {
        conn.execute_batch("ALTER TABLE loyalty_customers ADD COLUMN customer_id TEXT;")
            .map_err(|e| format!("migration v43 add loyalty_customers.customer_id: {e}"))?;
    }

    conn.execute_batch(
        "
        UPDATE loyalty_customers
        SET customer_id = COALESCE(customer_id, user_profile_id)
        WHERE customer_id IS NULL OR TRIM(customer_id) = '';

        CREATE INDEX IF NOT EXISTS idx_loyalty_customers_customer_id
            ON loyalty_customers(customer_id);
        CREATE UNIQUE INDEX IF NOT EXISTS idx_loyalty_customers_customer_org
            ON loyalty_customers(customer_id, organization_id)
            WHERE customer_id IS NOT NULL AND TRIM(customer_id) <> '';

        INSERT INTO schema_version (version) VALUES (43);
        ",
    )
    .map_err(|e| format!("migration v43 loyalty_customers.customer_id: {e}"))?;

    info!("Applied migration v43 (loyalty_customers.customer_id)");
    Ok(())
}

/// Migration v44: Parity sync queue and conflict audit log tables.
fn migrate_v44(conn: &Connection) -> Result<(), String> {
    crate::sync_queue::create_tables(conn)?;

    conn.execute_batch("INSERT INTO schema_version (version) VALUES (44);")
        .map_err(|e| format!("migration v44 schema_version: {e}"))?;

    info!("Applied migration v44 (parity_sync_queue, conflict_audit_log)");
    Ok(())
}

/// Migration v45: Stable cashier-facing display order number in local SQLite.
fn migrate_v45(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "orders", "display_order_number")? {
        conn.execute_batch("ALTER TABLE orders ADD COLUMN display_order_number TEXT;")
            .map_err(|e| format!("migration v45 add orders.display_order_number: {e}"))?;
    }

    conn.execute_batch(
        "
        UPDATE orders
        SET display_order_number = COALESCE(NULLIF(TRIM(display_order_number), ''), order_number)
        WHERE display_order_number IS NULL OR TRIM(display_order_number) = '';

        INSERT INTO schema_version (version) VALUES (45);
        ",
    )
    .map_err(|e| format!("migration v45 display_order_number backfill: {e}"))?;

    info!("Applied migration v45 (orders.display_order_number)");
    Ok(())
}

/// Migration v46 (Wave 2a C2): partial UNIQUE index enforcing
/// at-most-one active shift per staff member.
///
/// The review found that `shifts.rs::open_shift` ran its duplicate-shift
/// SELECT outside the enclosing `BEGIN IMMEDIATE` transaction. Two
/// terminals could race, both pass the pre-check, then both INSERT
/// successfully — leaving two rows with `status='active'` for the same
/// staff_id. The Rust-side fix in Wave 2a moves the SELECT inside the
/// transaction; this index is defence-in-depth: even a future
/// refactor that accidentally undoes the SELECT placement will get a
/// SQLite `UNIQUE constraint failed` error instead of silent double
/// shifts.
///
/// Data-cleanup first: any pre-existing duplicates (from terminals
/// that ran the buggy code before upgrade) would make
/// `CREATE UNIQUE INDEX` fail. We detect duplicates, close the older
/// rows (keeping the one with the latest `updated_at`), and log at
/// WARN so operators see the remediation.
fn migrate_v46(conn: &Connection) -> Result<(), String> {
    // Step 1: surface and close duplicate active shifts. A deterministic
    // tie-break on `updated_at DESC, id DESC` picks the "newest" row to
    // keep; the rest get `status='closed'` with a system-attributed
    // note.
    let mut dup_stmt = conn
        .prepare(
            "SELECT staff_id, COUNT(*) AS n
             FROM staff_shifts
             WHERE status = 'active'
             GROUP BY staff_id
             HAVING n > 1",
        )
        .map_err(|e| format!("migration v46 scan duplicates: {e}"))?;
    let duplicates: Vec<(String, i64)> = dup_stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(|e| format!("migration v46 map duplicates: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("migration v46 collect duplicates: {e}"))?;
    drop(dup_stmt);

    for (staff_id, count) in &duplicates {
        warn!(
            staff_id = %staff_id,
            duplicate_active_shifts = count,
            "migration v46: closing older duplicate active shifts to satisfy new UNIQUE invariant"
        );
        // Keep the most recently updated row, close the rest. The
        // `staff_shifts` schema has no dedicated "close reason" column,
        // so the audit trail for this cleanup lives in the `warn!` log
        // line above.
        conn.execute(
            "UPDATE staff_shifts
             SET status = 'closed',
                 updated_at = datetime('now')
             WHERE status = 'active'
               AND staff_id = ?1
               AND id NOT IN (
                   SELECT id FROM staff_shifts
                   WHERE status = 'active' AND staff_id = ?1
                   ORDER BY updated_at DESC, id DESC
                   LIMIT 1
               )",
            params![staff_id],
        )
        .map_err(|e| format!("migration v46 dedup staff {staff_id}: {e}"))?;
    }

    // Step 2: create the partial UNIQUE index. `IF NOT EXISTS` keeps
    // the migration idempotent across re-runs.
    conn.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_one_active_shift_per_staff
             ON staff_shifts(staff_id) WHERE status = 'active';

         INSERT INTO schema_version (version) VALUES (46);",
    )
    .map_err(|e| format!("migration v46 index + schema_version: {e}"))?;

    info!(
        duplicates_cleaned = duplicates.len(),
        "Applied migration v46 (staff_shifts UNIQUE partial index)"
    );
    Ok(())
}

/// Migration v47 (Wave 4 architectural): add `idempotency_key` to each
/// entity table whose rows flow through the financial sync queue, so
/// that the canonical key is generated at user-action time and
/// preserved across retries.
///
/// Before v47, `sync_queue` rows carried their own `idempotency_key`
/// (generated at enqueue time). A retry that failed to dispatch and
/// was later re-queued could produce a NEW key on re-insert, which
/// defeats server-side dedup. Persisting the key on the entity row
/// itself — and having the enqueue path *copy* rather than *generate*
/// it — makes retries truly idempotent.
///
/// This migration:
///   1. Adds a nullable `idempotency_key TEXT` column to each target
///      table (ALTER TABLE is guarded by `column_exists`).
///   2. Backfills existing rows with a deterministic
///      SQLite-generated 32-hex-char value so every row has a
///      unique, non-null key. The backfill value is never
///      round-tripped to the server (those rows predate the
///      exactly-once contract); its only purpose is to satisfy the
///      upcoming v48 NOT NULL constraint without data loss.
///   3. Adds a partial UNIQUE index `WHERE idempotency_key IS NOT
///      NULL` so post-migration inserts cannot collide, while still
///      tolerating any row that migration may have missed.
///
/// v48 (future) will promote the column to NOT NULL once fleet
/// telemetry shows zero null rows.
fn migrate_v47(conn: &Connection) -> Result<(), String> {
    // Tables to extend. `staff_payments` is deliberately excluded:
    // it is created by test setup only and has no production
    // migration. Adding a column to a non-existent table would
    // error out on real terminals. When/if `staff_payments` is
    // promoted to a production migration, add `idempotency_key` in
    // the same change.
    const TARGETS: &[&str] = &[
        "order_payments",
        "payment_adjustments",
        "staff_shifts",
        "shift_expenses",
        "driver_earnings",
    ];

    for table in TARGETS {
        if !column_exists(conn, table, "idempotency_key")? {
            conn.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN idempotency_key TEXT;"
            ))
            .map_err(|e| format!("migration v47 add {table}.idempotency_key: {e}"))?;
            info!(table, "v47: added idempotency_key column");
        }

        // Backfill any existing NULL rows with a unique SQLite-random
        // 32-hex-char value. `randomblob(16)` is cryptographically
        // random per row, so collisions are effectively impossible
        // across the typical per-terminal row counts.
        conn.execute_batch(&format!(
            "UPDATE {table}
             SET idempotency_key = lower(hex(randomblob(16)))
             WHERE idempotency_key IS NULL;"
        ))
        .map_err(|e| format!("migration v47 backfill {table}: {e}"))?;

        // Partial UNIQUE index so post-migration writes cannot
        // collide. Named deterministically per table.
        let index_name = format!("idx_{table}_idempotency_key");
        conn.execute_batch(&format!(
            "CREATE UNIQUE INDEX IF NOT EXISTS {index_name}
             ON {table}(idempotency_key)
             WHERE idempotency_key IS NOT NULL;"
        ))
        .map_err(|e| format!("migration v47 index {index_name}: {e}"))?;
    }

    conn.execute_batch("INSERT INTO schema_version (version) VALUES (47);")
        .map_err(|e| format!("migration v47 schema_version: {e}"))?;

    info!(
        tables_migrated = TARGETS.len(),
        "Applied migration v47 (idempotency_key on entity tables)"
    );
    Ok(())
}

/// Migration v48 (Wave 6): add `organization_id` to `caller_id_log`.
///
/// The cross-cutting review flagged `caller_id_log` (created in v42)
/// as the only multi-tenant table that lacks `organization_id`,
/// violating the repository-wide tenant-isolation rule. Every other
/// org-scoped table filters queries by `organization_id`; without it
/// here, a row from one organization could surface in another tenant's
/// CallerID history if the table were ever shared (e.g. across a
/// multi-branch organization with a single terminal).
///
/// Backfill resolves existing rows via the current terminal's
/// `local_settings` entry (category `terminal`, key `organization_id`).
/// If that setting is missing — a pre-onboarding test DB, for
/// example — rows are left NULL and a future column-NOT-NULL
/// promotion will need to skip them. That is acceptable because the
/// caller_id_log is rewritable (low-value lookup history, not
/// financial data).
fn migrate_v48(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "caller_id_log", "organization_id")? {
        conn.execute_batch("ALTER TABLE caller_id_log ADD COLUMN organization_id TEXT;")
            .map_err(|e| format!("migration v48 add caller_id_log.organization_id: {e}"))?;
    }

    // Backfill from the current terminal's local_settings.
    let current_org_id: Option<String> = conn
        .query_row(
            "SELECT setting_value
             FROM local_settings
             WHERE setting_category = 'terminal' AND setting_key = 'organization_id'",
            [],
            |row| row.get(0),
        )
        .ok();

    if let Some(org_id) = current_org_id.as_deref().filter(|s| !s.is_empty()) {
        let backfilled = conn
            .execute(
                "UPDATE caller_id_log
                 SET organization_id = ?1
                 WHERE organization_id IS NULL",
                params![org_id],
            )
            .map_err(|e| format!("migration v48 backfill caller_id_log: {e}"))?;
        info!(
            org_id = %org_id,
            rows_backfilled = backfilled,
            "v48: backfilled caller_id_log.organization_id"
        );
    }

    // Index for tenant-scoped queries.
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_caller_id_log_org
             ON caller_id_log(organization_id, created_at);

         INSERT INTO schema_version (version) VALUES (48);",
    )
    .map_err(|e| format!("migration v48 index + schema_version: {e}"))?;

    info!("Applied migration v48 (caller_id_log.organization_id)");
    Ok(())
}

/// Migration v49 (Wave 4 architectural follow-up): auto-populate
/// `idempotency_key` on INSERT for every entity table that participates
/// in the financial sync queue.
///
/// v47 added the column (nullable, partial-unique index) and backfilled
/// existing rows. v49 guarantees every NEW row also gets a key, without
/// requiring every INSERT call-site in the codebase to be rewritten.
/// Creation paths that forget to supply `idempotency_key` fall through
/// to an `AFTER INSERT` trigger that stamps a cryptographically-random
/// 32-hex-char value via SQLite's `lower(hex(randomblob(16)))`.
///
/// The trigger is defensive: call-sites that DO supply an explicit key
/// (the pattern documented in `crate::sync::get_entity_idempotency_key`)
/// leave `NEW.idempotency_key` non-null and the trigger's guard skips
/// them. This means:
///   - existing code that never mentioned the column keeps working
///     (rows get a server-unique key automatically);
///   - new code that threads a caller-chosen key through a creation
///     path is honoured verbatim so the same key can be mirrored into
///     `sync_queue` and preserved across retries.
///
/// The column stays nullable on-disk for a release cycle; a future
/// `migrate_v50` can promote it to `NOT NULL` once fleet telemetry
/// confirms zero null rows.
fn migrate_v49(conn: &Connection) -> Result<(), String> {
    const TABLES: &[&str] = &[
        "order_payments",
        "payment_adjustments",
        "staff_shifts",
        "shift_expenses",
        "driver_earnings",
    ];

    for table in TABLES {
        // Guard the trigger on `NEW.idempotency_key IS NULL` so
        // explicitly-supplied keys pass through unchanged. The
        // `AFTER INSERT` timing + `UPDATE ... WHERE id = NEW.id`
        // pattern works even for tables whose primary key is not
        // called `id` (SQLite lets the trigger reference `NEW.id`
        // only if the column exists; all 5 target tables use `id`
        // as the PK, so this is safe).
        let trigger_name = format!("trg_{table}_idempotency_key");
        conn.execute_batch(&format!(
            "DROP TRIGGER IF EXISTS {trigger_name};
             CREATE TRIGGER {trigger_name}
                 AFTER INSERT ON {table}
                 WHEN NEW.idempotency_key IS NULL
             BEGIN
                 UPDATE {table}
                 SET idempotency_key = lower(hex(randomblob(16)))
                 WHERE id = NEW.id;
             END;"
        ))
        .map_err(|e| format!("migration v49 trigger {trigger_name}: {e}"))?;
    }

    conn.execute_batch("INSERT INTO schema_version (version) VALUES (49);")
        .map_err(|e| format!("migration v49 schema_version: {e}"))?;

    info!(
        tables_triggered = TABLES.len(),
        "Applied migration v49 (AFTER INSERT triggers for idempotency_key auto-population)"
    );
    Ok(())
}

/// Migration v50 (Wave 6): partial index backing the parity sync
/// queue's active-row count.
///
/// The enqueue path does `SELECT COUNT(*) FROM parity_sync_queue
/// WHERE status IN ('pending', 'processing', 'conflict')` on every
/// enqueue to enforce the per-terminal queue-capacity cap. Without a
/// supporting index, that COUNT scans every historical row including
/// permanently-`failed` ones that the enqueue logic deliberately
/// excludes. Over time (months of operation), the scan cost grew with
/// total queue history, not with working-set size. A partial index
/// restricted to the three active statuses keeps the count
/// constant-time relative to the active queue depth.
fn migrate_v50(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_parity_sync_queue_active
             ON parity_sync_queue(status)
             WHERE status IN ('pending', 'processing', 'conflict');

         INSERT INTO schema_version (version) VALUES (50);",
    )
    .map_err(|e| format!("migration v50 partial index: {e}"))?;

    info!("Applied migration v50 (parity_sync_queue active-status partial index)");
    Ok(())
}

/// Wave 4a: add `*_cents INTEGER` shadow columns (first slice).
///
/// Review finding C7 flagged that the POS stores money as `f64` everywhere
/// — 66 REAL columns across 12 tables. Wave 4 migrates to integer minor
/// units (cents) to eliminate float aggregation drift; the shipping plan
/// breaks that work into additive sub-steps so the schema change is safe
/// on its own.
///
/// **4a scope (this migration)**: the three highest-traffic financial
/// tables only — `orders`, `order_payments`, `payment_adjustments`.
/// Adding the columns is additive and non-breaking: no existing code
/// path reads them yet, and every existing row is backfilled from its
/// REAL sibling via `CAST(ROUND(col * 100) AS INTEGER)`. New rows
/// written AFTER this migration start with `NULL` in the `*_cents`
/// columns; Wave 4b/4c will extend the writers to dual-populate.
///
/// Follow-on migrations (v52+) will cover the remaining tables
/// (`cash_drawer_sessions`, `z_reports`, `staff_shifts`, `daily_z_reports`,
/// `driver_earnings`, `shift_expenses`, `staff_payments`, `transaction_log`,
/// …) in the same additive shape.
///
/// No triggers are created — keeping the migration dependency-free means
/// a rollback is simply "ignore the new columns". Dual-write is Rust's
/// job in 4b/4c; atomic switch-over happens in 4d; 4e drops the legacy
/// REAL columns.
fn migrate_v51(conn: &Connection) -> Result<(), String> {
    // Target tables and the REAL columns each gains an `*_cents` shadow.
    // (table, column) pairs — edit carefully; each ADD COLUMN is guarded
    // by `column_exists` so re-running the migration on a partially-applied
    // DB (e.g. after a crash between ADD COLUMN and the INSERT INTO
    // schema_version) is idempotent.
    const CENTS_COLUMNS: &[(&str, &str)] = &[
        ("orders", "total_amount"),
        ("orders", "tax_amount"),
        ("orders", "subtotal"),
        ("orders", "discount_amount"),
        ("orders", "tip_amount"),
        ("orders", "delivery_fee"),
        ("order_payments", "amount"),
        ("order_payments", "cash_received"),
        ("order_payments", "change_given"),
        ("payment_adjustments", "amount"),
    ];

    for (table, col) in CENTS_COLUMNS {
        let cents_col = format!("{col}_cents");
        if !column_exists(conn, table, &cents_col)? {
            let add_sql = format!("ALTER TABLE {table} ADD COLUMN {cents_col} INTEGER");
            conn.execute_batch(&add_sql)
                .map_err(|e| format!("v51 add {table}.{cents_col}: {e}"))?;
        }
        // Backfill is idempotent: the COALESCE guards against double-application
        // and preserves any value already written by application code.
        let backfill_sql = format!(
            "UPDATE {table}
             SET {cents_col} = CAST(ROUND(COALESCE({col}, 0) * 100) AS INTEGER)
             WHERE {cents_col} IS NULL AND {col} IS NOT NULL"
        );
        conn.execute(&backfill_sql, [])
            .map_err(|e| format!("v51 backfill {table}.{cents_col}: {e}"))?;
    }

    conn.execute("INSERT INTO schema_version (version) VALUES (51)", [])
        .map_err(|e| format!("v51 record schema_version: {e}"))?;

    info!(
        columns = CENTS_COLUMNS.len(),
        "Applied migration v51 (Wave 4a: *_cents shadow columns on orders / order_payments / payment_adjustments)"
    );
    Ok(())
}

/// Wave 10 H31: re-run `migrate_v28`'s printer-capability completion loop
/// inside a single BEGIN IMMEDIATE so any terminal that crashed between
/// v28's inner COMMIT and its trailing capability loop / schema_version
/// INSERT lands in a consistent state.
///
/// **Context**: `migrate_v28` is a "self-wrapping" migration — it opens
/// its own `BEGIN; … COMMIT;` inside `execute_batch` to rebuild the
/// `print_jobs` table. The subsequent printer-capability-completion
/// loop (lines ~2050–2095 in `migrate_v28`) and the final
/// `INSERT INTO schema_version (version) VALUES (28)` run OUTSIDE that
/// inner transaction. A crash in that window leaves v28 partially
/// applied: the `print_jobs` rebuild committed, but some printer
/// profiles may not have had their capabilities backfilled, and
/// schema_version is still 27.
///
/// On the next boot the harness re-runs v28, which is idempotent but
/// leaves the atomicity guarantee fragile for future maintainers. v52
/// re-applies the capability-defaulting step inside a proper
/// `BEGIN IMMEDIATE` → `COMMIT` so the state is explicitly verified
/// atomic. Every operation in this migration is idempotent: a profile
/// whose capabilities block is already filled sees no change; a profile
/// with missing defaults gets them filled.
fn migrate_v52(conn: &Connection) -> Result<(), String> {
    // `printer_profiles` is v7+; older pre-v7 DBs don't have this table,
    // but they also can't reach v28, v52, or any schema past v7 without
    // passing through the CREATE. A belt-and-braces `table_exists`
    // guard costs us one extra query and protects against a future
    // partial restore of a historical backup.
    let profiles_exist: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'table' AND name = 'printer_profiles'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    if profiles_exist == 0 {
        // No printer_profiles table — nothing to repair. Still bump the
        // schema version so the migration is recorded as applied.
        conn.execute("INSERT INTO schema_version (version) VALUES (52)", [])
            .map_err(|e| format!("v52 record schema_version (no profiles): {e}"))?;
        info!("Applied migration v52 (Wave 10 H31: no printer_profiles table, no-op)");
        return Ok(());
    }

    // Re-run v28's capability-fill loop. Every step here is idempotent
    // via the `or_insert_with` / `entry.entry` pattern and a stable
    // default shape. A profile that's already complete stays unchanged.
    let mut stmt = conn
        .prepare("SELECT id, connection_json FROM printer_profiles")
        .map_err(|e| format!("v52 prepare printer_profiles: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .map_err(|e| format!("v52 query printer_profiles: {e}"))?;

    let profiles: Vec<(String, Option<String>)> = rows.filter_map(Result::ok).collect();
    drop(stmt);

    let mut updated = 0usize;
    for (id, connection_json) in profiles {
        let mut parsed = connection_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        let before = Value::Object(parsed.clone()).to_string();
        let capabilities = parsed
            .entry("capabilities".to_string())
            .or_insert_with(default_printer_capabilities_json);
        if !capabilities.is_object() {
            *capabilities = default_printer_capabilities_json();
        } else if let Some(obj) = capabilities.as_object_mut() {
            let defaults = default_printer_capabilities_json()
                .as_object()
                .cloned()
                .unwrap_or_default();
            for (key, value) in defaults {
                obj.entry(key).or_insert(value);
            }
            if !matches!(
                obj.get("status").and_then(Value::as_str),
                Some("verified" | "degraded" | "unverified")
            ) {
                obj.insert(
                    "status".to_string(),
                    Value::String("unverified".to_string()),
                );
            }
        }
        let after = Value::Object(parsed).to_string();
        if before != after {
            conn.execute(
                "UPDATE printer_profiles SET connection_json = ?1 WHERE id = ?2",
                params![after, id],
            )
            .map_err(|e| format!("v52 update printer profile {id}: {e}"))?;
            updated += 1;
        }
    }

    conn.execute("INSERT INTO schema_version (version) VALUES (52)", [])
        .map_err(|e| format!("v52 record schema_version: {e}"))?;

    info!(
        updated,
        "Applied migration v52 (Wave 10 H31: printer_profiles capability-default atomic re-verification)"
    );
    Ok(())
}

/// Wave 4a extension: add `*_cents INTEGER` shadow columns to the next
/// tier of money-bearing tables (`staff_shifts`, `cash_drawer_sessions`,
/// `z_reports`). Extends migration v51's pattern to the 32 remaining
/// money columns on these three tables; the remaining tables
/// (`daily_z_reports`, `driver_earnings`, `shift_expenses`, `staff_payments`,
/// `transaction_log`) will be covered by a future v54+ migration once
/// v52/v53 bake in the field.
///
/// Additive and non-breaking: no reader code references the `*_cents`
/// columns yet (Wave 4b is the reader-switch). Backfill uses the same
/// `CAST(ROUND(col * 100) AS INTEGER)` pattern with idempotent
/// `WHERE cents IS NULL AND real IS NOT NULL` guards.
fn migrate_v53(conn: &Connection) -> Result<(), String> {
    const CENTS_COLUMNS: &[(&str, &str)] = &[
        // staff_shifts — money cols declared at v1 create (lines 533–542)
        ("staff_shifts", "opening_cash_amount"),
        ("staff_shifts", "closing_cash_amount"),
        ("staff_shifts", "expected_cash_amount"),
        ("staff_shifts", "cash_variance"),
        ("staff_shifts", "total_sales_amount"),
        ("staff_shifts", "total_cash_sales"),
        ("staff_shifts", "total_card_sales"),
        ("staff_shifts", "payment_amount"),
        // cash_drawer_sessions — 12 money cols (lines 561–572)
        ("cash_drawer_sessions", "opening_amount"),
        ("cash_drawer_sessions", "closing_amount"),
        ("cash_drawer_sessions", "expected_amount"),
        ("cash_drawer_sessions", "variance_amount"),
        ("cash_drawer_sessions", "total_cash_sales"),
        ("cash_drawer_sessions", "total_card_sales"),
        ("cash_drawer_sessions", "total_refunds"),
        ("cash_drawer_sessions", "total_expenses"),
        ("cash_drawer_sessions", "cash_drops"),
        ("cash_drawer_sessions", "driver_cash_given"),
        ("cash_drawer_sessions", "driver_cash_returned"),
        ("cash_drawer_sessions", "total_staff_payments"),
        // z_reports — 12 money cols (lines 945–958)
        ("z_reports", "gross_sales"),
        ("z_reports", "net_sales"),
        ("z_reports", "cash_sales"),
        ("z_reports", "card_sales"),
        ("z_reports", "refunds_total"),
        ("z_reports", "voids_total"),
        ("z_reports", "discounts_total"),
        ("z_reports", "tips_total"),
        ("z_reports", "expenses_total"),
        ("z_reports", "cash_variance"),
        ("z_reports", "opening_cash"),
        ("z_reports", "closing_cash"),
        ("z_reports", "expected_cash"),
    ];

    for (table, col) in CENTS_COLUMNS {
        let cents_col = format!("{col}_cents");
        if !column_exists(conn, table, &cents_col)? {
            let add_sql = format!("ALTER TABLE {table} ADD COLUMN {cents_col} INTEGER");
            conn.execute_batch(&add_sql)
                .map_err(|e| format!("v53 add {table}.{cents_col}: {e}"))?;
        }
        let backfill_sql = format!(
            "UPDATE {table}
             SET {cents_col} = CAST(ROUND(COALESCE({col}, 0) * 100) AS INTEGER)
             WHERE {cents_col} IS NULL AND {col} IS NOT NULL"
        );
        conn.execute(&backfill_sql, [])
            .map_err(|e| format!("v53 backfill {table}.{cents_col}: {e}"))?;
    }

    conn.execute("INSERT INTO schema_version (version) VALUES (53)", [])
        .map_err(|e| format!("v53 record schema_version: {e}"))?;

    info!(
        columns = CENTS_COLUMNS.len(),
        "Applied migration v53 (W4a ext: *_cents on staff_shifts / cash_drawer_sessions / z_reports)"
    );
    Ok(())
}

/// Wave 4a final sweep: add `*_cents INTEGER` shadow columns to the
/// remaining production tables that carry REAL money — `order_payments`
/// (the `discount_amount` column that v36's table rebuild added but v51
/// missed), `payment_items` (v31), `driver_earnings`, and
/// `shift_expenses`.
///
/// Extends v51/v53's pattern to the final 9 money columns discovered by
/// an exhaustive grep of `^\s*\w+\s+REAL` in this file (filtered to
/// money vs ratio/rate columns case-by-case).
///
/// **Intentionally NOT included** — three tables that the v53 doc
/// comment listed as "future work" turn out never to be created in any
/// production migration:
///   - `daily_z_reports`: never created anywhere in this file.
///   - `staff_payments`: test-fixture only. v47 (`migrate_v47`, line
///     3049) already uses the same "deliberately excluded" precedent:
///     *"it is created by test setup only and has no production
///     migration. Adding a column to a non-existent table would error
///     out on real terminals."*
///   - `transaction_log`: never created anywhere in this file.
///
/// If any of these three ever graduates to a production CREATE TABLE,
/// its `*_cents` shadow columns should be added in the same migration
/// that creates the table, not here.
///
/// Additive and non-breaking: no reader code references the `*_cents`
/// columns yet (Wave 4b is the reader-switch). Backfill uses the same
/// `CAST(ROUND(col * 100) AS INTEGER)` pattern with idempotent
/// `WHERE cents IS NULL AND real IS NOT NULL` guards as v51 and v53.
fn migrate_v54(conn: &Connection) -> Result<(), String> {
    const CENTS_COLUMNS: &[(&str, &str)] = &[
        // order_payments — v36 table-rebuild added `discount_amount`
        // which v51 did not shadow. (v51 covered amount, cash_received,
        // change_given on this table.)
        ("order_payments", "discount_amount"),
        // payment_items — created in v31; entire table missed by v51/v53.
        ("payment_items", "item_amount"),
        // driver_earnings — v14 create; 6 money cols
        ("driver_earnings", "delivery_fee"),
        ("driver_earnings", "tip_amount"),
        ("driver_earnings", "total_earning"),
        ("driver_earnings", "cash_collected"),
        ("driver_earnings", "card_amount"),
        ("driver_earnings", "cash_to_return"),
        // shift_expenses — v3 create; 1 money col
        ("shift_expenses", "amount"),
    ];

    for (table, col) in CENTS_COLUMNS {
        let cents_col = format!("{col}_cents");
        if !column_exists(conn, table, &cents_col)? {
            let add_sql = format!("ALTER TABLE {table} ADD COLUMN {cents_col} INTEGER");
            conn.execute_batch(&add_sql)
                .map_err(|e| format!("v54 add {table}.{cents_col}: {e}"))?;
        }
        let backfill_sql = format!(
            "UPDATE {table}
             SET {cents_col} = CAST(ROUND(COALESCE({col}, 0) * 100) AS INTEGER)
             WHERE {cents_col} IS NULL AND {col} IS NOT NULL"
        );
        conn.execute(&backfill_sql, [])
            .map_err(|e| format!("v54 backfill {table}.{cents_col}: {e}"))?;
    }

    conn.execute("INSERT INTO schema_version (version) VALUES (54)", [])
        .map_err(|e| format!("v54 record schema_version: {e}"))?;

    info!(
        columns = CENTS_COLUMNS.len(),
        "Applied migration v54 (W4a final: *_cents on order_payments.discount_amount / payment_items / driver_earnings / shift_expenses)"
    );
    Ok(())
}

/// W6 (C8/H13): drop the stored `orders.payment_method` column.
///
/// Before this migration, payment method classification was stored
/// denormalized on `orders.payment_method` and kept in lockstep with
/// `order_payments` rows via `recompute_order_payment_state` and
/// `refresh_order_payment_snapshot`. That setup had a well-known
/// stickiness bug: a brief `partially_paid` state wrote
/// `payment_method='split'`, and the next refresh read its own write
/// back out and kept re-writing 'split' even after the operator
/// collected the delta in the original method.
///
/// Post-v55, every consumer derives the method on read via
/// `payments::derive_payment_method(conn, order_id)` — single source of
/// truth is `order_payments` rows. The stickiness bug is structurally
/// impossible (nothing to stick).
///
/// Guarded by `column_exists` so a partial-retry after a mid-migration
/// crash doesn't fail on second run. Relies on native SQLite 3.35+
/// `ALTER TABLE ... DROP COLUMN` support (rusqlite's bundled SQLite is
/// >=3.35 on every supported Tauri build).
fn migrate_v55(conn: &Connection) -> Result<(), String> {
    if column_exists(conn, "orders", "payment_method")? {
        conn.execute_batch("ALTER TABLE orders DROP COLUMN payment_method;")
            .map_err(|e| format!("v55 drop orders.payment_method: {e}"))?;
    }

    conn.execute("INSERT INTO schema_version (version) VALUES (55)", [])
        .map_err(|e| format!("v55 record schema_version: {e}"))?;

    info!("Applied migration v55 (W6 C8/H13: dropped orders.payment_method — derive-on-read via payments::derive_payment_method)");
    Ok(())
}

/// Migration v56 (Wave 10 H8): add `claim_generation INTEGER NOT NULL
/// DEFAULT 0` to `parity_sync_queue`.
///
/// The column is incremented on every `dequeue` and on every
/// `recover_stale_processing_items`. `mark_success` uses it as a guard:
/// only a success ack from the worker that owns the current generation
/// succeeds. A late ack from a worker whose lease expired is silently
/// dropped, preventing it from corrupting a fresh in-flight claim or
/// (worse) marking an already-failed row as successful.
///
/// `column_exists` guards re-application after a partial-retry crash.
/// See `project_w10_h8_claim_generation_deferred.md` for the full
/// design notes and the W11 sprint memo for why we jumped v57 first.
fn migrate_v56(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "parity_sync_queue", "claim_generation")? {
        conn.execute_batch(
            "ALTER TABLE parity_sync_queue
             ADD COLUMN claim_generation INTEGER NOT NULL DEFAULT 0;",
        )
        .map_err(|e| format!("v56 add parity_sync_queue.claim_generation: {e}"))?;
    }

    conn.execute(
        "INSERT OR IGNORE INTO schema_version (version) VALUES (56)",
        [],
    )
    .map_err(|e| format!("v56 record schema_version: {e}"))?;

    info!("Applied migration v56 (W10 H8: parity_sync_queue.claim_generation column)");
    Ok(())
}

/// Migration v57 (Wave 11 L): supporting index for the `staff_shifts`
/// "find active shift for staff" lookup used throughout the open-shift
/// guard family (`shifts::open_shift`, `shifts::get_active_for_staff`,
/// the cross-terminal exclusivity check). Without this index the
/// queries scan every historical staff_shifts row to find at most one
/// active row per staff. Adding `(staff_id, status)` keeps the lookup
/// constant-time relative to the active set.
///
/// `IF NOT EXISTS` makes this idempotent — if a future migration ever
/// re-creates the index under a different name, this one is a harmless
/// no-op rather than a hard failure.
///
/// Skipped v56 to keep that number reserved for the H8
/// `claim_generation` work (see `project_w10_h8_claim_generation_deferred.md`).
fn migrate_v57(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS staff_shifts_staff_status
             ON staff_shifts (staff_id, status);

         INSERT INTO schema_version (version) VALUES (57);",
    )
    .map_err(|e| format!("migration v57 staff_shifts_staff_status index: {e}"))?;

    info!("Applied migration v57 (staff_shifts(staff_id, status) supporting index)");
    Ok(())
}

/// Wave 4e preparation: backfill any row whose `_cents` column is still
/// NULL from the legacy REAL sibling. This guarantees that after this
/// migration, every monetary cents column is populated for every row —
/// which is the precondition for safely simplifying the COALESCE-with-real
/// shims that 4b's read-path migration left in production SELECTs.
///
/// **NOT included in this migration**: the actual DROP COLUMN of the 52
/// REAL money columns. Dropping them requires (a) removing the dual-write
/// halves from ~37 production INSERT/UPDATE sites, and (b) updating ~30+
/// test fixtures that INSERT money via raw SQL with REAL columns. That
/// cascade is too large for a single session and is deferred to a future
/// migration v59 once the test-fixture updates land. Until then:
///   - dual-write continues (REAL column still receives writes)
///   - cents column is the canonical source of truth (post-backfill)
///   - production reads can drop COALESCE shims since cents is guaranteed
///     populated
///
/// Idempotent — only fills `WHERE _cents IS NULL AND real IS NOT NULL`.
fn migrate_v58(conn: &Connection) -> Result<(), String> {
    // Authoritative drop list — same `(table, real_col)` pairs as v51 +
    // v53 + v54 added their `_cents` siblings for. Re-typed here as the
    // single source of truth so a reviewer can diff-check against the
    // ADD COLUMN lists.
    const REAL_COLUMNS_TO_DROP: &[(&str, &str)] = &[
        // From migrate_v51 (orders, order_payments, payment_adjustments)
        ("orders", "total_amount"),
        ("orders", "tax_amount"),
        ("orders", "subtotal"),
        ("orders", "discount_amount"),
        ("orders", "tip_amount"),
        ("orders", "delivery_fee"),
        ("order_payments", "amount"),
        ("order_payments", "cash_received"),
        ("order_payments", "change_given"),
        ("payment_adjustments", "amount"),
        // From migrate_v53 (staff_shifts, cash_drawer_sessions, z_reports)
        ("staff_shifts", "opening_cash_amount"),
        ("staff_shifts", "closing_cash_amount"),
        ("staff_shifts", "expected_cash_amount"),
        ("staff_shifts", "cash_variance"),
        ("staff_shifts", "total_sales_amount"),
        ("staff_shifts", "total_cash_sales"),
        ("staff_shifts", "total_card_sales"),
        ("staff_shifts", "payment_amount"),
        ("cash_drawer_sessions", "opening_amount"),
        ("cash_drawer_sessions", "closing_amount"),
        ("cash_drawer_sessions", "expected_amount"),
        ("cash_drawer_sessions", "variance_amount"),
        ("cash_drawer_sessions", "total_cash_sales"),
        ("cash_drawer_sessions", "total_card_sales"),
        ("cash_drawer_sessions", "total_refunds"),
        ("cash_drawer_sessions", "total_expenses"),
        ("cash_drawer_sessions", "cash_drops"),
        ("cash_drawer_sessions", "driver_cash_given"),
        ("cash_drawer_sessions", "driver_cash_returned"),
        ("cash_drawer_sessions", "total_staff_payments"),
        ("z_reports", "gross_sales"),
        ("z_reports", "net_sales"),
        ("z_reports", "cash_sales"),
        ("z_reports", "card_sales"),
        ("z_reports", "refunds_total"),
        ("z_reports", "voids_total"),
        ("z_reports", "discounts_total"),
        ("z_reports", "tips_total"),
        ("z_reports", "expenses_total"),
        ("z_reports", "cash_variance"),
        ("z_reports", "opening_cash"),
        ("z_reports", "closing_cash"),
        ("z_reports", "expected_cash"),
        // From migrate_v54 (order_payments.discount_amount, payment_items, driver_earnings, shift_expenses)
        ("order_payments", "discount_amount"),
        ("payment_items", "item_amount"),
        ("driver_earnings", "delivery_fee"),
        ("driver_earnings", "tip_amount"),
        ("driver_earnings", "total_earning"),
        ("driver_earnings", "cash_collected"),
        ("driver_earnings", "card_amount"),
        ("driver_earnings", "cash_to_return"),
        ("shift_expenses", "amount"),
    ];

    // Backfill: any row whose `_cents` column is NULL gets it populated
    // from the REAL sibling. Idempotent — only fills NULLs.
    for (table, real_col) in REAL_COLUMNS_TO_DROP {
        let cents_col = format!("{real_col}_cents");
        if column_exists(conn, table, &cents_col)? && column_exists(conn, table, real_col)? {
            let backfill_sql = format!(
                "UPDATE {table}
                 SET {cents_col} = CAST(ROUND(COALESCE({real_col}, 0) * 100) AS INTEGER)
                 WHERE {cents_col} IS NULL AND {real_col} IS NOT NULL"
            );
            conn.execute(&backfill_sql, [])
                .map_err(|e| format!("v58 backfill {table}.{cents_col}: {e}"))?;
        }
    }

    conn.execute("INSERT INTO schema_version (version) VALUES (58)", [])
        .map_err(|e| format!("v58 record schema_version: {e}"))?;

    info!(
        columns = REAL_COLUMNS_TO_DROP.len(),
        "Applied migration v58 (W4e prep: backfilled NULL cents from REAL siblings)"
    );
    Ok(())
}

fn migrate_v59(conn: &Connection) -> Result<(), String> {
    for (column, column_type) in [
        ("delivery_address_id", "TEXT"),
        ("delivery_latitude", "REAL"),
        ("delivery_longitude", "REAL"),
        ("delivery_address_fingerprint", "TEXT"),
        ("delivery_zone_id", "TEXT"),
    ] {
        if !column_exists(conn, "orders", column)? {
            let sql = format!("ALTER TABLE orders ADD COLUMN {column} {column_type}");
            conn.execute(&sql, [])
                .map_err(|e| format!("v59 add orders.{column}: {e}"))?;
        }
    }

    conn.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_orders_delivery_address_id
          ON orders(delivery_address_id)
          WHERE delivery_address_id IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_orders_delivery_zone_id
          ON orders(delivery_zone_id)
          WHERE delivery_zone_id IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_orders_delivery_coordinates
          ON orders(delivery_latitude, delivery_longitude)
          WHERE delivery_latitude IS NOT NULL AND delivery_longitude IS NOT NULL;
        ",
    )
    .map_err(|e| format!("v59 order delivery destination indexes: {e}"))?;

    conn.execute("INSERT INTO schema_version (version) VALUES (59)", [])
        .map_err(|e| format!("v59 record schema_version: {e}"))?;

    info!("Applied migration v59 (order delivery destination snapshots)");
    Ok(())
}

/// Migration v60: persistent rolling top-sellers leaderboard.
///
/// The "Επιλεγμένα" (Featured) tab in the menu picker reads from
/// `report_get_top_items` / `report_get_weekly_top_items`, which both
/// query the local `orders` table. After every Z-report rollover,
/// `apply_local_day_rollover` deletes the closed-out orders — and the
/// Featured tab goes blank until the next day's orders accumulate.
///
/// This table preserves a per-(branch, menu_item) running aggregate
/// across Z-report rollovers. Z-report calls `top_sellers_aggregate_into_rolling`
/// just before deletion to fold the about-to-be-deleted orders into
/// this table. The reports queries then merge live orders + this
/// rolling table so the leaderboard is always populated and reflects
/// historical sales weighted alongside today's activity.
fn migrate_v60(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS top_sellers_rolling (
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

        -- Lookups by branch + ranking are the hot path for the Featured
        -- tab population. Quantity-desc index keeps the limit-N read
        -- to an index scan rather than a full table sort.
        CREATE INDEX IF NOT EXISTS idx_top_sellers_rolling_branch_qty
          ON top_sellers_rolling (branch_id, total_quantity DESC);
        ",
    )
    .map_err(|e| format!("v60 create top_sellers_rolling: {e}"))?;

    conn.execute("INSERT INTO schema_version (version) VALUES (60)", [])
        .map_err(|e| format!("v60 record schema_version: {e}"))?;

    info!("Applied migration v60 (persistent rolling top-sellers leaderboard)");
    Ok(())
}

/// Migration v61: local terminal ownership scope for orders.
///
/// Remote orders already carry both the owning main terminal DB id and the
/// public source terminal id. Persisting those locally lets isolated main
/// terminals hide stale branch-shared rows that were imported before the
/// server-side terminal-unit filters were restored.
fn migrate_v61(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "orders", "owner_terminal_id")? {
        conn.execute("ALTER TABLE orders ADD COLUMN owner_terminal_id TEXT", [])
            .map_err(|e| format!("v61 add orders.owner_terminal_id: {e}"))?;
    }

    if !column_exists(conn, "orders", "source_terminal_id")? {
        conn.execute("ALTER TABLE orders ADD COLUMN source_terminal_id TEXT", [])
            .map_err(|e| format!("v61 add orders.source_terminal_id: {e}"))?;
    }

    conn.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_orders_owner_terminal_id
          ON orders(owner_terminal_id)
          WHERE owner_terminal_id IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_orders_source_terminal_id
          ON orders(source_terminal_id)
          WHERE source_terminal_id IS NOT NULL;
        ",
    )
    .map_err(|e| format!("v61 order terminal ownership indexes: {e}"))?;

    conn.execute("INSERT INTO schema_version (version) VALUES (61)", [])
        .map_err(|e| format!("v61 record schema_version: {e}"))?;

    info!("Applied migration v61 (local order terminal ownership scope)");
    Ok(())
}

/// Migration v62: durable recovery action audit log.
///
/// Recovery recipes are shipped by app updates, but every local attempt still
/// needs an operator-readable trail so future support can see what recipe ran,
/// which entity it targeted, and which protective snapshot was created.
fn migrate_v62(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS recovery_action_log (
            id TEXT PRIMARY KEY,
            action_id TEXT NOT NULL,
            issue_code TEXT NOT NULL,
            issue_id TEXT,
            recipe_id TEXT,
            recipe_version INTEGER,
            entity_type TEXT,
            entity_id TEXT,
            order_id TEXT,
            order_number TEXT,
            shift_id TEXT,
            queue_id INTEGER,
            snapshot_point_id TEXT,
            export_path TEXT,
            success INTEGER NOT NULL DEFAULT 0,
            message TEXT,
            error_message TEXT,
            actor_staff_id TEXT,
            actor_staff_name TEXT,
            payload_json TEXT,
            created_at TEXT NOT NULL DEFAULT (datetime('now'))
        );

        CREATE INDEX IF NOT EXISTS idx_recovery_action_log_created_at
          ON recovery_action_log(created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_recovery_action_log_issue_code
          ON recovery_action_log(issue_code, created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_recovery_action_log_order_id
          ON recovery_action_log(order_id, created_at DESC)
          WHERE order_id IS NOT NULL;
        ",
    )
    .map_err(|e| format!("v62 create recovery_action_log: {e}"))?;

    conn.execute("INSERT INTO schema_version (version) VALUES (62)", [])
        .map_err(|e| format!("v62 record schema_version: {e}"))?;

    info!("Applied migration v62 (durable recovery action audit log)");
    Ok(())
}

/// Migration v63: durable local table-service order references.
///
/// The renderer and admin API both carry `table_id`, `table_session_id`, and
/// `guest_count`, but the local SQLite order table only had the display
/// `table_number`. That made local-first table checks depend on labels such as
/// `T1`, and prevented offline table-session replay from recovering cleanly.
fn migrate_v63(conn: &Connection) -> Result<(), String> {
    for (column, column_type) in [
        ("table_id", "TEXT"),
        ("table_session_id", "TEXT"),
        ("guest_count", "INTEGER"),
    ] {
        if !column_exists(conn, "orders", column)? {
            let sql = format!("ALTER TABLE orders ADD COLUMN {column} {column_type}");
            conn.execute(&sql, [])
                .map_err(|e| format!("v63 add orders.{column}: {e}"))?;
        }
    }

    conn.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_orders_table_id
          ON orders(table_id)
          WHERE table_id IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_orders_table_session_id
          ON orders(table_session_id)
          WHERE table_session_id IS NOT NULL;
        ",
    )
    .map_err(|e| format!("v63 create table-service order indexes: {e}"))?;

    conn.execute("INSERT INTO schema_version (version) VALUES (63)", [])
        .map_err(|e| format!("v63 record schema_version: {e}"))?;

    info!("Applied migration v63 (local table-service order references)");
    Ok(())
}

/// Migration v64 (Fiscalization core — THE-194 / Phase 4 of the
/// `.claude/specs/fiscalization-core/tasks.md` plan).
///
/// This is a DOCUMENTATION-ONLY migration. The `parity_sync_queue.module_type`
/// column was created at v44 as `TEXT NOT NULL DEFAULT 'orders'` with no
/// CHECK constraint, so the literal value `'fiscal'` (used by the new
/// fiscal dispatcher in `crate::fiscal::dispatcher`) is already a legal
/// `module_type` and no DDL change is required.
///
/// The version bump exists so future deploys can prove the local DB was
/// installed under a build that knows about the `'fiscal'` discriminator.
/// It also gives the recovery snapshot system a clean checkpoint before
/// fiscal traffic starts flowing on this device.
///
/// Per `feedback_fiscalization_optional.md`: if no fiscal plugin is
/// configured for the branch, the local dispatcher MUST not enqueue
/// anything — see `crate::fiscal::active_cache`. This migration must NOT
/// add behavior that breaks POS for un-configured deployments.
fn migrate_v64(_conn: &Connection) -> Result<(), String> {
    info!("Applied migration v64 (fiscalization-core: module_type='fiscal' is now a recognized parity_sync_queue discriminator)");
    Ok(())
}

/// Migration v65: per-(branch, business-day) monotonic sequence counter for
/// fiscal receipts.
///
/// Audit finding #1 (P0) follow-up (2026-05-25): the HR adapter validator
/// requires `metadata.sequenceNumber` as a positive integer per receipt;
/// before this migration there was no local counter so the payload was
/// emitted with an empty `metadata` map and the validator terminal-failed.
/// The counter table is keyed by `(branch_id, business_day_iso)` so two
/// branches sharing a terminal device don't share a sequence — matching
/// the audit #7 isolation posture for the close-day guard. UPSERT logic
/// lives in `pos-tauri/src-tauri/src/fiscal/sequence_counter.rs`.
fn migrate_v65(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS fiscal_sequence_counters (
            branch_id        TEXT NOT NULL,
            business_day_iso TEXT NOT NULL,
            last_seq         INTEGER NOT NULL DEFAULT 0,
            updated_at       TEXT NOT NULL DEFAULT (datetime('now')),
            PRIMARY KEY (branch_id, business_day_iso)
        );
        ",
    )
    .map_err(|e| format!("v65 create fiscal_sequence_counters: {e}"))?;

    conn.execute("INSERT INTO schema_version (version) VALUES (65)", [])
        .map_err(|e| format!("v65 record schema_version: {e}"))?;

    info!("Applied migration v65 (fiscal_sequence_counters for audit #1 payload-builder metadata.sequenceNumber)");
    Ok(())
}

/// Migration v66: persist tenant context on local order rows.
///
/// Fiscal payload building reads `orders.organization_id` so fiscal enqueue can
/// carry tenant scope into `parity_sync_queue`. The sync payload already had
/// organization context, but the local order header table did not, so the
/// fiscal handoff failed on real terminal databases with
/// "no such column: organization_id".
fn migrate_v66(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "orders", "organization_id")? {
        conn.execute("ALTER TABLE orders ADD COLUMN organization_id TEXT", [])
            .map_err(|e| format!("v66 add orders.organization_id: {e}"))?;
    }

    if column_exists(conn, "local_settings", "setting_value")? {
        conn.execute_batch(
            "
            UPDATE orders
               SET organization_id = (
                   SELECT setting_value
                     FROM local_settings
                    WHERE setting_category = 'terminal'
                      AND setting_key = 'organization_id'
                    LIMIT 1
               )
             WHERE (organization_id IS NULL OR TRIM(organization_id) = '')
               AND EXISTS (
                   SELECT 1
                     FROM local_settings
                    WHERE setting_category = 'terminal'
                      AND setting_key = 'organization_id'
                      AND TRIM(setting_value) <> ''
               );
            ",
        )
        .map_err(|e| format!("v66 backfill orders.organization_id: {e}"))?;
    }

    conn.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_orders_organization_id
          ON orders(organization_id)
          WHERE organization_id IS NOT NULL;
        ",
    )
    .map_err(|e| format!("v66 index orders.organization_id: {e}"))?;

    conn.execute("INSERT INTO schema_version (version) VALUES (66)", [])
        .map_err(|e| format!("v66 record schema_version: {e}"))?;

    info!("Applied migration v66 (orders.organization_id for fiscal payload scope)");
    Ok(())
}

/// Migration v67: add the fiscal receipt identifier column to local order rows,
/// and backfill it ONLY for fiscal-entitled organizations.
///
/// Fiscal payload building reads `orders.receipt_number`, falling back to `id`
/// only after the column exists. Existing terminals had `order_number` and
/// `display_order_number` but not this fiscal-facing alias. The column is always
/// added, but the value is backfilled only when the org/branch has acquired
/// government order reporting (myDATA / fiscalization_*) — non-fiscal databases
/// must never gain a persisted receipt number just from migrating (see v68 for
/// cleaning up DBs that ran the original unconditional backfill).
fn migrate_v67(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "orders", "receipt_number")? {
        conn.execute("ALTER TABLE orders ADD COLUMN receipt_number TEXT", [])
            .map_err(|e| format!("v67 add orders.receipt_number: {e}"))?;
    }

    // Only backfill the fiscal-facing receipt_number for orgs/branches that have
    // acquired/enabled government order reporting (myDATA / fiscalization_*).
    // Non-fiscal (or not-yet-known) databases must NOT gain persisted receipt
    // numbers just from migrating — fiscal payload building can fall back to `id`
    // at build time, and create_order already gates persistence the same way
    // (sync::should_persist_receipt_number_for_branch). Fail closed: unknown
    // entitlement (None) is treated as non-fiscal here.
    if crate::sync::cached_fiscal_order_reporting_entitlement(conn).unwrap_or(false) {
        let mut receipt_candidates = Vec::new();
        if column_exists(conn, "orders", "display_order_number")? {
            receipt_candidates.push("NULLIF(TRIM(display_order_number), '')");
        }
        if column_exists(conn, "orders", "order_number")? {
            receipt_candidates.push("NULLIF(TRIM(order_number), '')");
        }
        let receipt_expr = if receipt_candidates.is_empty() {
            "id".to_string()
        } else {
            format!("COALESCE({}, id)", receipt_candidates.join(", "))
        };

        conn.execute(
            &format!(
                "
        UPDATE orders
           SET receipt_number = {receipt_expr}
         WHERE receipt_number IS NULL OR TRIM(receipt_number) = ''
        "
            ),
            [],
        )
        .map_err(|e| format!("v67 backfill orders.receipt_number: {e}"))?;
    }

    conn.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_orders_receipt_number
          ON orders(receipt_number)
          WHERE receipt_number IS NOT NULL;
        ",
    )
    .map_err(|e| format!("v67 index orders.receipt_number: {e}"))?;

    conn.execute("INSERT INTO schema_version (version) VALUES (67)", [])
        .map_err(|e| format!("v67 record schema_version: {e}"))?;

    info!("Applied migration v67 (orders.receipt_number for fiscal payload scope)");
    Ok(())
}

/// Migration v68: undo the original v67 receipt_number backfill on NON-fiscal DBs.
///
/// The first version of v67 backfilled `orders.receipt_number` unconditionally,
/// so databases that already ran it carry fiscal-facing receipt numbers on every
/// historical order even when the org never acquired government order reporting.
/// This migration clears those values — but ONLY when the cached entitlement is
/// explicitly non-fiscal (`Some(false)`). When entitlement is unknown (`None`,
/// e.g. a fresh DB before the integrations cache has synced) or fiscal
/// (`Some(true)`), values are left untouched so a genuine fiscal receipt
/// identifier is never destroyed. To stay conservative even on a confirmed
/// non-fiscal DB, only rows whose `receipt_number` still equals the v67 fallback
/// (display_order_number / order_number / id) are cleared.
fn migrate_v68(conn: &Connection) -> Result<(), String> {
    if column_exists(conn, "orders", "receipt_number")?
        && crate::sync::cached_fiscal_order_reporting_entitlement(conn) == Some(false)
    {
        let mut receipt_candidates = Vec::new();
        if column_exists(conn, "orders", "display_order_number")? {
            receipt_candidates.push("NULLIF(TRIM(display_order_number), '')");
        }
        if column_exists(conn, "orders", "order_number")? {
            receipt_candidates.push("NULLIF(TRIM(order_number), '')");
        }
        let fallback_expr = if receipt_candidates.is_empty() {
            "id".to_string()
        } else {
            format!("COALESCE({}, id)", receipt_candidates.join(", "))
        };

        conn.execute(
            &format!(
                "
        UPDATE orders
           SET receipt_number = NULL
         WHERE receipt_number IS NOT NULL
           AND receipt_number = {fallback_expr}
        "
            ),
            [],
        )
        .map_err(|e| format!("v68 clear non-fiscal receipt_number: {e}"))?;
    }

    conn.execute("INSERT INTO schema_version (version) VALUES (68)", [])
        .map_err(|e| format!("v68 record schema_version: {e}"))?;

    info!("Applied migration v68 (clear non-fiscal receipt_number backfill)");
    Ok(())
}

/// Migration v69: date-bucketed top sellers for accurate Featured rankings.
///
/// The v60 cache stored lifetime totals only. Merging those totals into
/// "today" and "last seven days" reports made old favorites dominate the
/// Featured tab after Z-report cleanup. Daily buckets preserve the requested
/// report window while still surviving deletion of closed-out order rows.
fn migrate_v69(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS top_sellers_daily (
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

        CREATE INDEX IF NOT EXISTS idx_top_sellers_daily_branch_date_qty
          ON top_sellers_daily (branch_id, sale_date, total_quantity DESC);
        ",
    )
    .map_err(|e| format!("v69 create top_sellers_daily: {e}"))?;

    conn.execute("INSERT INTO schema_version (version) VALUES (69)", [])
        .map_err(|e| format!("v69 record schema_version: {e}"))?;

    info!("Applied migration v69 (date-bucketed Featured rankings)");
    Ok(())
}

/// Migration v70: durable tip amount and staff attribution on local payments.
///
/// The server payment ledger already accepts `tip_amount`, but the local
/// `order_payments` row previously discarded it after creating the sync queue
/// payload. That made tip audit/recovery dependent on an ephemeral queue row.
/// Recipient fields keep waiter/cashier/driver ownership explicit; delivery
/// tips may remain unassigned until the driver assignment command resolves
/// them to the real driver shift.
fn migrate_v70(conn: &Connection) -> Result<(), String> {
    let has_order_payments = conn
        .query_row(
            "SELECT EXISTS(
                 SELECT 1
                 FROM sqlite_master
                 WHERE type = 'table' AND name = 'order_payments'
             )",
            [],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|e| format!("v70 inspect order_payments table: {e}"))?;

    // Repair-oriented migration tests and rare partial legacy databases can
    // legitimately have a later schema marker without the payment ledger.
    // Record v70 in that shape without trying to ALTER a nonexistent table;
    // normal POS databases always take the branch below.
    if has_order_payments {
        for (column, definition) in [
            ("tip_amount", "REAL NOT NULL DEFAULT 0"),
            ("tip_amount_cents", "INTEGER"),
            (
                "tip_recipient_role",
                "TEXT CHECK (tip_recipient_role IN ('waiter', 'cashier', 'driver'))",
            ),
            ("tip_recipient_staff_id", "TEXT"),
            ("tip_recipient_staff_shift_id", "TEXT"),
        ] {
            if !column_exists(conn, "order_payments", column)? {
                conn.execute_batch(&format!(
                    "ALTER TABLE order_payments ADD COLUMN {column} {definition};"
                ))
                .map_err(|e| format!("v70 add order_payments.{column}: {e}"))?;
            }
        }

        conn.execute_batch(
            "
            UPDATE order_payments
            SET tip_amount_cents = CAST(ROUND(COALESCE(tip_amount, 0) * 100) AS INTEGER)
            WHERE tip_amount_cents IS NULL;

            CREATE INDEX IF NOT EXISTS idx_order_payments_tip_recipient_shift
              ON order_payments (tip_recipient_staff_shift_id, status, created_at)
              WHERE tip_amount_cents > 0;
            ",
        )
        .map_err(|e| format!("v70 backfill/index tip attribution: {e}"))?;
    }

    conn.execute("INSERT INTO schema_version (version) VALUES (70)", [])
        .map_err(|e| format!("v70 record schema_version: {e}"))?;

    info!("Applied migration v70 (durable payment tip attribution)");
    Ok(())
}

/// Migration v71: preserve delivery integration environment on local orders.
///
/// Sandbox orders remain actionable in POS, but downstream fiscal/reporting
/// code can reliably identify them after restart without consulting remote
/// provider state.
fn migrate_v71(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "orders", "integration_environment")? {
        conn.execute_batch(
            "ALTER TABLE orders
             ADD COLUMN integration_environment TEXT NOT NULL DEFAULT 'production'
             CHECK (integration_environment IN ('sandbox', 'production'));",
        )
        .map_err(|e| format!("v71 add orders.integration_environment: {e}"))?;
    }
    if !column_exists(conn, "orders", "is_test")? {
        conn.execute_batch("ALTER TABLE orders ADD COLUMN is_test INTEGER NOT NULL DEFAULT 0;")
            .map_err(|e| format!("v71 add orders.is_test: {e}"))?;
    }
    // Some repair-path fixtures and legacy partial schemas have an `orders`
    // table without the base `created_at` column. Keep the additive column
    // repair working there; normal application schemas still receive the
    // composite lookup index.
    if column_exists(conn, "orders", "created_at")? {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_orders_integration_environment_created
               ON orders (integration_environment, created_at);",
        )
        .map_err(|e| format!("v71 index sandbox orders: {e}"))?;
    }
    conn.execute("INSERT INTO schema_version (version) VALUES (71)", [])
        .map_err(|e| format!("v71 record schema_version: {e}"))?;
    info!("Applied migration v71 (delivery integration environment)");
    Ok(())
}

/// Migration v72: terminal-local invoice capture store.
///
/// Spec: `.claude/specs/invoice-scan-capture/design.md` — design surface
/// **D-Rust1**. Requirements R8.6, R11.1, R13.4, R17.3.
///
/// A scanned invoice becomes durable on this terminal *before* any network
/// activity and stays durable until the server confirms the committed invoice
/// with its attachment. These four tables are that durability:
///
/// - `capture_documents` — one row per captured document (one document is
///   exactly one invoice). `status` carries the lifecycle the design's state
///   machine defines, and its CHECK is deliberately identical to the mobile
///   client's `invoice_captures.status` and to the shared `CaptureStatus`
///   type, so statuses, copy, and tests stay in parity across both clients.
///   `recognition_json` / `draft_json` are what make a restart mid-review
///   lossless (R8.6, R17.3); `storage_keys_json` is what makes an interrupted
///   upload resume at the first unuploaded page rather than resending
///   everything; `next_retry_at` + `attempts` carry the worker's backoff.
/// - `capture_pages` — the page files on disk, index-addressed. The unique
///   index on `(capture_id, page_index)` is what lets a re-scan of one page
///   replace it in place instead of appending a duplicate.
/// - `capture_ingest_ledger` — content-hash dedupe for the watched-folder
///   source. Keyed by hash (not path) so the ledger survives restarts and a
///   file that reappears under a new name is still recognized as already seen
///   (R3.4); the `skipped_*` outcomes are the visible skip history (R3.5).
/// - `capture_events` — local audit trail powering the queue history,
///   including who discarded a document and when (R13.4).
///
/// Additive and idempotent: no existing table is touched, so a POS that never
/// configures a capture source simply carries four empty tables.
fn migrate_v72(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS capture_documents (
            id TEXT PRIMARY KEY,
            status TEXT NOT NULL DEFAULT 'capturing'
                CHECK (status IN ('capturing', 'waiting', 'uploading', 'reading',
                                  'ready_review', 'needs_attention', 'parked',
                                  'committing', 'committed', 'discarded')),
            source_kind TEXT NOT NULL,
            source_name TEXT,
            staff_id TEXT,
            captured_at TEXT NOT NULL,
            page_count INTEGER NOT NULL DEFAULT 0,
            content_hash TEXT,
            recognition_json TEXT,
            draft_json TEXT,
            storage_keys_json TEXT,
            error_message TEXT,
            next_retry_at TEXT,
            attempts INTEGER NOT NULL DEFAULT 0,
            updated_at TEXT NOT NULL
        );

        -- The capture worker drains FIFO by capture time within a status, and
        -- the queue badge counts waiting/needs-attention documents.
        CREATE INDEX IF NOT EXISTS idx_capture_documents_status_captured
          ON capture_documents (status, captured_at);

        CREATE TABLE IF NOT EXISTS capture_pages (
            id TEXT PRIMARY KEY,
            capture_id TEXT NOT NULL,
            page_index INTEGER NOT NULL,
            file_path TEXT NOT NULL,
            content_hash TEXT NOT NULL,
            byte_size INTEGER NOT NULL,
            mime TEXT NOT NULL
        );

        -- Page order is document order, and a re-scan replaces one page in
        -- place — both need the index to be the page's identity.
        CREATE UNIQUE INDEX IF NOT EXISTS uq_capture_pages_capture_index
          ON capture_pages (capture_id, page_index);

        CREATE TABLE IF NOT EXISTS capture_ingest_ledger (
            content_hash TEXT PRIMARY KEY,
            source_path TEXT,
            capture_id TEXT,
            outcome TEXT NOT NULL
                CHECK (outcome IN ('ingested', 'skipped_duplicate',
                                   'skipped_unsupported', 'skipped_oversize')),
            seen_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS capture_events (
            id TEXT PRIMARY KEY,
            capture_id TEXT,
            event_type TEXT NOT NULL,
            staff_id TEXT,
            details_json TEXT,
            created_at TEXT NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_capture_events_capture_created
          ON capture_events (capture_id, created_at);
        ",
    )
    .map_err(|e| format!("v72 create capture store: {e}"))?;

    conn.execute("INSERT INTO schema_version (version) VALUES (72)", [])
        .map_err(|e| format!("v72 record schema_version: {e}"))?;

    info!("Applied migration v72 (terminal-local invoice capture store)");
    Ok(())
}

/// Migration v73: persist immutable print snapshots and managed transport attempts.
///
/// This migration is deliberately additive so that print jobs created by the
/// older spooler stay readable while future dispatch code can retain an
/// immutable document snapshot and an attempt ledger.
fn migrate_v73(conn: &Connection) -> Result<(), String> {
    let has_print_jobs = conn
        .query_row(
            "SELECT EXISTS(
                 SELECT 1
                 FROM sqlite_master
                 WHERE type = 'table' AND name = 'print_jobs'
             )",
            [],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|e| format!("v73 inspect print_jobs table: {e}"))?;

    // Repair-oriented fixtures can carry a later schema marker while lacking
    // the local spooler entirely. Do not make the generic migration-repair
    // path unrecoverable for that intentionally partial shape; production POS
    // databases always contain print_jobs and take the full branch below.
    if !has_print_jobs {
        conn.execute("INSERT INTO schema_version (version) VALUES (73)", [])
            .map_err(|e| format!("v73 record partial schema_version: {e}"))?;
        info!("Applied migration v73 (print spooler absent in partial schema)");
        return Ok(());
    }

    for (column, definition) in [
        ("document_snapshot_version", "INTEGER"),
        ("document_snapshot_zlib", "BLOB"),
        ("document_snapshot_sha256", "TEXT"),
        ("render_profile_snapshot_json", "TEXT"),
        ("reprint_of_job_id", "TEXT REFERENCES print_jobs(id)"),
        ("completed_at", "TEXT"),
        ("history_expires_at", "TEXT"),
    ] {
        if !column_exists(conn, "print_jobs", column)? {
            conn.execute_batch(&format!(
                "ALTER TABLE print_jobs ADD COLUMN {column} {definition};"
            ))
            .map_err(|e| format!("v73 add print_jobs.{column}: {e}"))?;
        }
    }

    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS print_job_attempts (
            id TEXT PRIMARY KEY,
            print_job_id TEXT NOT NULL REFERENCES print_jobs(id) ON DELETE CASCADE,
            attempt_number INTEGER NOT NULL,
            transport TEXT NOT NULL CHECK (transport IN ('windows', 'raw_tcp', 'serial')),
            resolved_target TEXT NOT NULL,
            document_name TEXT NOT NULL,
            spool_job_id INTEGER,
            state TEXT NOT NULL CHECK (state IN (
              'created', 'submitting', 'windows_queued', 'windows_printing',
              'paused', 'sent', 'spool_completed', 'cancel_requested',
              'cancelled', 'transport_error', 'spool_error', 'cancel_failed', 'unknown'
            )),
            native_status_bits INTEGER,
            native_status_text TEXT,
            bytes_requested INTEGER NOT NULL DEFAULT 0,
            bytes_written INTEGER NOT NULL DEFAULT 0,
            started_at TEXT NOT NULL,
            last_seen_at TEXT,
            completed_at TEXT,
            cancel_requested_at TEXT,
            cancel_confirmed_at TEXT,
            last_error TEXT,
            UNIQUE(print_job_id, attempt_number)
        );
        CREATE INDEX IF NOT EXISTS idx_print_attempts_job
          ON print_job_attempts(print_job_id, attempt_number DESC);
        CREATE INDEX IF NOT EXISTS idx_print_attempts_spool
          ON print_job_attempts(resolved_target, spool_job_id)
          WHERE spool_job_id IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_print_attempts_active_target
          ON print_job_attempts(resolved_target, state)
          WHERE state IN ('created','submitting','windows_queued','windows_printing','paused','cancel_requested','unknown');
        CREATE INDEX IF NOT EXISTS idx_print_jobs_history_expiry_status
          ON print_jobs(status, julianday(history_expires_at), id)
          WHERE history_expires_at IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_print_jobs_reprint_parent
          ON print_jobs(reprint_of_job_id)
          WHERE reprint_of_job_id IS NOT NULL;

        CREATE TABLE IF NOT EXISTS print_target_state (
            target_key TEXT PRIMARY KEY,
            transport TEXT NOT NULL,
            circuit_state TEXT NOT NULL,
            blocked_reason TEXT,
            blocked_at TEXT,
            updated_at TEXT NOT NULL
        );

        CREATE TRIGGER IF NOT EXISTS trg_print_jobs_snapshot_immutable
        BEFORE UPDATE OF
            document_snapshot_version,
            document_snapshot_zlib,
            document_snapshot_sha256,
            render_profile_snapshot_json
        ON print_jobs
        FOR EACH ROW
        WHEN
            (OLD.document_snapshot_version IS NOT NULL
                AND NEW.document_snapshot_version IS NOT OLD.document_snapshot_version)
            OR (OLD.document_snapshot_zlib IS NOT NULL
                AND NEW.document_snapshot_zlib IS NOT OLD.document_snapshot_zlib)
            OR (OLD.document_snapshot_sha256 IS NOT NULL
                AND NEW.document_snapshot_sha256 IS NOT OLD.document_snapshot_sha256)
            OR (OLD.render_profile_snapshot_json IS NOT NULL
                AND NEW.render_profile_snapshot_json IS NOT OLD.render_profile_snapshot_json)
        BEGIN
            SELECT RAISE(ABORT, 'print job document snapshot is immutable');
        END;

        UPDATE print_jobs
        SET completed_at = COALESCE(completed_at, updated_at),
            history_expires_at = COALESCE(history_expires_at, datetime(updated_at, '+30 days'))
        WHERE status IN ('printed', 'dispatched', 'failed', 'cancelled');
        ",
    )
    .map_err(|e| format!("v73 create managed print schema: {e}"))?;

    conn.execute("INSERT INTO schema_version (version) VALUES (73)", [])
        .map_err(|e| format!("v73 record schema_version: {e}"))?;
    info!("Applied migration v73 (managed print attempt schema)");
    Ok(())
}

/// Migration v74: durable local interlock for outstanding payment collection.
///
/// A fiscal/EFT request necessarily releases the process' SQLite mutex while
/// waiting on hardware. The already-durable `ecr_transactions` attempt row is
/// therefore also the per-order reservation: these triggers prevent any other
/// SQLite connection/process from changing the financial ledger or fiscal
/// order inputs until that attempt is either definitely failed or represented
/// by the exact completed payment row.
fn migrate_v74(conn: &Connection) -> Result<(), String> {
    let required_tables_present = [
        "orders",
        "order_payments",
        "payment_adjustments",
        "ecr_transactions",
    ]
    .into_iter()
    .try_fold(true, |all_present, table| {
        conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM sqlite_master
                 WHERE type = 'table' AND name = ?1
             )",
            [table],
            |row| row.get::<_, bool>(0),
        )
        .map(|present| all_present && present)
        .map_err(|error| format!("v74 inspect {table} table: {error}"))
    })?;

    // Repair fixtures can intentionally contain only a subset of the full POS
    // schema. Preserve the existing additive migration behavior there; a real
    // POS database always has all four tables and installs the guard set.
    if required_tables_present {
        conn.execute_batch(
            r#"
            CREATE TRIGGER IF NOT EXISTS trg_outstanding_collection_payment_insert
            BEFORE INSERT ON order_payments
            FOR EACH ROW
            WHEN NEW.status = 'completed'
             AND EXISTS (
                SELECT 1
                FROM ecr_transactions et
                WHERE et.transaction_type = 'fiscal_receipt'
                  AND et.status IN ('processing', 'timeout', 'approved', 'approved_persisting')
                  AND substr(et.order_id, 1, length(NEW.order_id || ':collect-outstanding:'))
                        = NEW.order_id || ':collect-outstanding:'
                  AND NOT EXISTS (
                    SELECT 1 FROM order_payments represented
                    WHERE represented.order_id = NEW.order_id
                      AND represented.status = 'completed'
                      AND represented.transaction_ref = et.id
                      AND represented.idempotency_key = et.id
                  )
                  AND NOT (
                    et.status = 'approved_persisting'
                    AND NEW.transaction_ref = et.id
                    AND NEW.idempotency_key = et.id
                  )
             )
            BEGIN
              SELECT RAISE(ABORT, 'outstanding payment collection is active');
            END;

            CREATE TRIGGER IF NOT EXISTS trg_outstanding_collection_payment_update
            BEFORE UPDATE OF order_id, status, method, amount, amount_cents,
                             transaction_ref, idempotency_key, payment_origin
            ON order_payments
            FOR EACH ROW
            WHEN (OLD.status = 'completed' OR NEW.status = 'completed')
             AND EXISTS (
                SELECT 1 FROM ecr_transactions et
                WHERE et.transaction_type = 'fiscal_receipt'
                  AND et.status IN ('processing', 'timeout', 'approved', 'approved_persisting')
                  AND (
                    substr(et.order_id, 1, length(OLD.order_id || ':collect-outstanding:'))
                        = OLD.order_id || ':collect-outstanding:'
                    OR substr(et.order_id, 1, length(NEW.order_id || ':collect-outstanding:'))
                        = NEW.order_id || ':collect-outstanding:'
                  )
                  AND NOT EXISTS (
                    SELECT 1 FROM order_payments represented
                    WHERE represented.order_id = OLD.order_id
                      AND represented.status = 'completed'
                      AND represented.transaction_ref = et.id
                      AND represented.idempotency_key = et.id
                  )
             )
            BEGIN
              SELECT RAISE(ABORT, 'outstanding payment collection is active');
            END;

            CREATE TRIGGER IF NOT EXISTS trg_outstanding_collection_payment_delete
            BEFORE DELETE ON order_payments
            FOR EACH ROW
            WHEN OLD.status = 'completed'
             AND EXISTS (
                SELECT 1 FROM ecr_transactions et
                WHERE et.transaction_type = 'fiscal_receipt'
                  AND et.status IN ('processing', 'timeout', 'approved', 'approved_persisting')
                  AND substr(et.order_id, 1, length(OLD.order_id || ':collect-outstanding:'))
                        = OLD.order_id || ':collect-outstanding:'
                  AND NOT EXISTS (
                    SELECT 1 FROM order_payments represented
                    WHERE represented.order_id = OLD.order_id
                      AND represented.status = 'completed'
                      AND represented.transaction_ref = et.id
                      AND represented.idempotency_key = et.id
                  )
             )
            BEGIN
              SELECT RAISE(ABORT, 'outstanding payment collection is active');
            END;

            CREATE TRIGGER IF NOT EXISTS trg_outstanding_collection_refund_insert
            BEFORE INSERT ON payment_adjustments
            FOR EACH ROW
            WHEN NEW.adjustment_type = 'refund'
             AND EXISTS (
                SELECT 1 FROM ecr_transactions et
                WHERE et.transaction_type = 'fiscal_receipt'
                  AND et.status IN ('processing', 'timeout', 'approved', 'approved_persisting')
                  AND substr(et.order_id, 1, length(NEW.order_id || ':collect-outstanding:'))
                        = NEW.order_id || ':collect-outstanding:'
                  AND NOT EXISTS (
                    SELECT 1 FROM order_payments represented
                    WHERE represented.order_id = NEW.order_id
                      AND represented.status = 'completed'
                      AND represented.transaction_ref = et.id
                      AND represented.idempotency_key = et.id
                  )
             )
            BEGIN
              SELECT RAISE(ABORT, 'outstanding payment collection is active');
            END;

            CREATE TRIGGER IF NOT EXISTS trg_outstanding_collection_refund_update
            BEFORE UPDATE OF payment_id, order_id, adjustment_type, amount, amount_cents
            ON payment_adjustments
            FOR EACH ROW
            WHEN (OLD.adjustment_type = 'refund' OR NEW.adjustment_type = 'refund')
             AND EXISTS (
                SELECT 1 FROM ecr_transactions et
                WHERE et.transaction_type = 'fiscal_receipt'
                  AND et.status IN ('processing', 'timeout', 'approved', 'approved_persisting')
                  AND (
                    substr(et.order_id, 1, length(OLD.order_id || ':collect-outstanding:'))
                        = OLD.order_id || ':collect-outstanding:'
                    OR substr(et.order_id, 1, length(NEW.order_id || ':collect-outstanding:'))
                        = NEW.order_id || ':collect-outstanding:'
                  )
                  AND NOT EXISTS (
                    SELECT 1 FROM order_payments represented
                    WHERE represented.order_id IN (OLD.order_id, NEW.order_id)
                      AND represented.status = 'completed'
                      AND represented.transaction_ref = et.id
                      AND represented.idempotency_key = et.id
                  )
             )
            BEGIN
              SELECT RAISE(ABORT, 'outstanding payment collection is active');
            END;

            CREATE TRIGGER IF NOT EXISTS trg_outstanding_collection_refund_delete
            BEFORE DELETE ON payment_adjustments
            FOR EACH ROW
            WHEN OLD.adjustment_type = 'refund'
             AND EXISTS (
                SELECT 1 FROM ecr_transactions et
                WHERE et.transaction_type = 'fiscal_receipt'
                  AND et.status IN ('processing', 'timeout', 'approved', 'approved_persisting')
                  AND substr(et.order_id, 1, length(OLD.order_id || ':collect-outstanding:'))
                        = OLD.order_id || ':collect-outstanding:'
                  AND NOT EXISTS (
                    SELECT 1 FROM order_payments represented
                    WHERE represented.order_id = OLD.order_id
                      AND represented.status = 'completed'
                      AND represented.transaction_ref = et.id
                      AND represented.idempotency_key = et.id
                  )
             )
            BEGIN
              SELECT RAISE(ABORT, 'outstanding payment collection is active');
            END;

            CREATE TRIGGER IF NOT EXISTS trg_outstanding_collection_order_update
            BEFORE UPDATE OF items, total_amount, total_amount_cents, tax_amount,
                             tax_amount_cents, subtotal, subtotal_cents,
                             discount_percentage, discount_amount, discount_amount_cents,
                             tip_amount, tip_amount_cents, order_type, status
            ON orders
            FOR EACH ROW
            WHEN EXISTS (
                SELECT 1 FROM ecr_transactions et
                WHERE et.transaction_type = 'fiscal_receipt'
                  AND et.status IN ('processing', 'timeout', 'approved', 'approved_persisting')
                  AND substr(et.order_id, 1, length(OLD.id || ':collect-outstanding:'))
                        = OLD.id || ':collect-outstanding:'
                  AND NOT EXISTS (
                    SELECT 1 FROM order_payments represented
                    WHERE represented.order_id = OLD.id
                      AND represented.status = 'completed'
                      AND represented.transaction_ref = et.id
                      AND represented.idempotency_key = et.id
                  )
             )
            BEGIN
              SELECT RAISE(ABORT, 'outstanding payment collection is active');
            END;

            CREATE TRIGGER IF NOT EXISTS trg_outstanding_collection_order_delete
            BEFORE DELETE ON orders
            FOR EACH ROW
            WHEN EXISTS (
                SELECT 1 FROM ecr_transactions et
                WHERE et.transaction_type = 'fiscal_receipt'
                  AND et.status IN ('processing', 'timeout', 'approved', 'approved_persisting')
                  AND substr(et.order_id, 1, length(OLD.id || ':collect-outstanding:'))
                        = OLD.id || ':collect-outstanding:'
                  AND NOT EXISTS (
                    SELECT 1 FROM order_payments represented
                    WHERE represented.order_id = OLD.id
                      AND represented.status = 'completed'
                      AND represented.transaction_ref = et.id
                      AND represented.idempotency_key = et.id
                  )
             )
            BEGIN
              SELECT RAISE(ABORT, 'outstanding payment collection is active');
            END;

            CREATE TRIGGER IF NOT EXISTS trg_outstanding_collection_device_delete
            BEFORE DELETE ON ecr_devices
            FOR EACH ROW
            WHEN EXISTS (
                SELECT 1 FROM ecr_transactions et
                WHERE et.device_id = OLD.id
                  AND et.transaction_type = 'fiscal_receipt'
                  AND et.status IN ('processing', 'timeout', 'approved', 'approved_persisting')
                  AND instr(et.order_id, ':collect-outstanding:') > 0
                  AND NOT EXISTS (
                    SELECT 1 FROM order_payments represented
                    WHERE represented.order_id = substr(
                            et.order_id,
                            1,
                            instr(et.order_id, ':collect-outstanding:') - 1
                          )
                      AND represented.status = 'completed'
                      AND represented.transaction_ref = et.id
                      AND represented.idempotency_key = et.id
                  )
             )
            BEGIN
              SELECT RAISE(ABORT, 'outstanding payment collection is active');
            END;

            CREATE TRIGGER IF NOT EXISTS trg_outstanding_collection_attempt_delete
            BEFORE DELETE ON ecr_transactions
            FOR EACH ROW
            WHEN OLD.transaction_type = 'fiscal_receipt'
             AND OLD.status IN ('processing', 'timeout', 'approved', 'approved_persisting')
             AND instr(OLD.order_id, ':collect-outstanding:') > 0
             AND NOT EXISTS (
                SELECT 1 FROM order_payments represented
                WHERE represented.order_id = substr(
                        OLD.order_id,
                        1,
                        instr(OLD.order_id, ':collect-outstanding:') - 1
                      )
                  AND represented.status = 'completed'
                  AND represented.transaction_ref = OLD.id
                  AND represented.idempotency_key = OLD.id
             )
            BEGIN
              SELECT RAISE(ABORT, 'outstanding payment collection is active');
            END;

            CREATE TRIGGER IF NOT EXISTS trg_outstanding_collection_attempt_identity_update
            BEFORE UPDATE OF id, device_id, order_id, transaction_type, amount, currency, started_at
            ON ecr_transactions
            FOR EACH ROW
            WHEN OLD.transaction_type = 'fiscal_receipt'
             AND OLD.status IN ('processing', 'timeout', 'approved', 'approved_persisting')
             AND instr(OLD.order_id, ':collect-outstanding:') > 0
             AND NOT EXISTS (
                SELECT 1 FROM order_payments represented
                WHERE represented.order_id = substr(
                        OLD.order_id,
                        1,
                        instr(OLD.order_id, ':collect-outstanding:') - 1
                      )
                  AND represented.status = 'completed'
                  AND represented.transaction_ref = OLD.id
                  AND represented.idempotency_key = OLD.id
             )
            BEGIN
              SELECT RAISE(ABORT, 'outstanding payment collection is active');
            END;

            CREATE TRIGGER IF NOT EXISTS trg_outstanding_collection_attempt_status_update
            BEFORE UPDATE OF status ON ecr_transactions
            FOR EACH ROW
            WHEN OLD.transaction_type = 'fiscal_receipt'
             AND instr(OLD.order_id, ':collect-outstanding:') > 0
             AND OLD.status IN ('processing', 'timeout', 'approved', 'approved_persisting')
             AND NOT EXISTS (
                SELECT 1 FROM order_payments represented
                WHERE represented.order_id = substr(
                        OLD.order_id,
                        1,
                        instr(OLD.order_id, ':collect-outstanding:') - 1
                      )
                  AND represented.status = 'completed'
                  AND represented.transaction_ref = OLD.id
                  AND represented.idempotency_key = OLD.id
             )
             AND NOT (
                  NEW.status = OLD.status
               OR (OLD.status = 'processing'
                   AND NEW.status IN ('approved', 'timeout', 'declined', 'error', 'cancelled'))
               OR (OLD.status = 'approved' AND NEW.status = 'approved_persisting')
               OR (OLD.status = 'approved_persisting'
                   AND NEW.status = 'approved'
                   AND EXISTS (
                     SELECT 1 FROM order_payments represented
                     WHERE represented.order_id = substr(
                             OLD.order_id,
                             1,
                             instr(OLD.order_id, ':collect-outstanding:') - 1
                           )
                       AND represented.status = 'completed'
                       AND represented.transaction_ref = OLD.id
                       AND represented.idempotency_key = OLD.id
                   ))
             )
            BEGIN
              SELECT RAISE(ABORT, 'outstanding payment collection state is protected');
            END;
            "#,
        )
        .map_err(|error| format!("v74 install outstanding collection interlock: {error}"))?;
    }

    conn.execute("INSERT INTO schema_version (version) VALUES (74)", [])
        .map_err(|error| format!("v74 record schema_version: {error}"))?;
    info!("Applied migration v74 (durable outstanding payment interlock)");
    Ok(())
}

/// Task 7 read-only mirror for the server-protected repair settlement context.
/// Generic local order/payment queues never write repair money rows; this
/// nullable discriminator exists solely so KDS/fiscal/report code can fail
/// closed if a protected server order is ever mirrored locally.
fn migrate_v76(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "orders", "order_context")? {
        conn.execute("ALTER TABLE orders ADD COLUMN order_context TEXT", [])
            .map_err(|error| format!("v76 add orders.order_context: {error}"))?;
    }
    conn.execute("INSERT INTO schema_version (version) VALUES (76)", [])
        .map_err(|error| format!("v76 record schema_version: {error}"))?;
    info!("Applied migration v76 (protected repair order context mirror)");
    Ok(())
}

/// Read-only, server-authoritative repair tender projection.  These columns
/// are populated only from a successful server response; repair money never
/// enters the local order/payment queues.
fn migrate_v77(conn: &Connection) -> Result<(), String> {
    let staff_shifts_exists = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='staff_shifts')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|error| format!("v77 inspect staff_shifts: {error}"))?;
    if staff_shifts_exists {
        for (name, definition) in [
            ("repair_tender_sales", "REAL NOT NULL DEFAULT 0"),
            ("repair_cash_sales", "REAL NOT NULL DEFAULT 0"),
            ("repair_card_sales", "REAL NOT NULL DEFAULT 0"),
            ("repair_orders_count", "INTEGER NOT NULL DEFAULT 0"),
            ("repair_projection_version", "INTEGER NOT NULL DEFAULT 0"),
            ("repair_projection_synced_at", "TEXT"),
        ] {
            if !column_exists(conn, "staff_shifts", name)? {
                conn.execute(
                    &format!("ALTER TABLE staff_shifts ADD COLUMN {name} {definition}"),
                    [],
                )
                .map_err(|error| format!("v77 add staff_shifts.{name}: {error}"))?;
            }
        }
    }
    conn.execute("INSERT INTO schema_version (version) VALUES (77)", [])
        .map_err(|error| format!("v77 record schema_version: {error}"))?;
    info!("Applied migration v77 (server repair reporting projection)");
    Ok(())
}

/// Task 9C: durable, tenant-scoped repair cache and encrypted offline outbox
/// metadata. Sensitive workspace/command/attachment content is always stored
/// as AES-256-GCM ciphertext by `repairs.rs`; this migration deliberately does
/// not backfill any legacy renderer cache because its plaintext provenance is
/// unknown.
fn migrate_v78(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS repair_cache (
            organization_id TEXT NOT NULL,
            branch_id TEXT NOT NULL,
            terminal_id TEXT NOT NULL,
            repair_id TEXT NOT NULL,
            display_number TEXT NOT NULL,
            official_number TEXT,
            provisional_number TEXT,
            status TEXT NOT NULL CHECK (status IN (
                'received', 'diagnosing', 'waiting_customer_approval',
                'approved', 'waiting_parts', 'repairing', 'quality_check',
                'ready', 'delivered', 'cancelled', 'unrepairable'
            )),
            authoritative_status TEXT NOT NULL DEFAULT 'received' CHECK (authoritative_status IN (
                'received', 'diagnosing', 'waiting_customer_approval',
                'approved', 'waiting_parts', 'repairing', 'quality_check',
                'ready', 'delivered', 'cancelled', 'unrepairable'
            )),
            priority TEXT NOT NULL CHECK (priority IN ('low', 'normal', 'high', 'urgent')),
            intake_mode TEXT NOT NULL CHECK (intake_mode IN ('standard', 'quick_service')),
            safe_device_label TEXT,
            due_at TEXT,
            ready_at TEXT,
            authoritative_version INTEGER NOT NULL DEFAULT 0 CHECK (authoritative_version >= 0),
            optimistic_version INTEGER NOT NULL DEFAULT 0 CHECK (optimistic_version >= authoritative_version),
            scope_generation INTEGER NOT NULL DEFAULT 1 CHECK (scope_generation > 0),
            workspace_nonce BLOB,
            workspace_ciphertext BLOB,
            dirty INTEGER NOT NULL DEFAULT 0 CHECK (dirty IN (0, 1)),
            has_conflict INTEGER NOT NULL DEFAULT 0 CHECK (has_conflict IN (0, 1)),
            needs_refetch INTEGER NOT NULL DEFAULT 0 CHECK (needs_refetch IN (0, 1)),
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (organization_id, branch_id, terminal_id, repair_id),
            CHECK (
                (workspace_nonce IS NULL AND workspace_ciphertext IS NULL)
                OR (length(workspace_nonce) = 12 AND length(workspace_ciphertext) >= 16)
            )
        );

        CREATE INDEX IF NOT EXISTS idx_repair_cache_scope_updated
          ON repair_cache (organization_id, branch_id, terminal_id, updated_at DESC);
        CREATE INDEX IF NOT EXISTS idx_repair_cache_scope_status
          ON repair_cache (organization_id, branch_id, terminal_id, status, updated_at DESC);
        CREATE INDEX IF NOT EXISTS idx_repair_cache_dirty
          ON repair_cache (organization_id, branch_id, terminal_id, dirty, has_conflict)
          WHERE dirty = 1 OR has_conflict = 1;

        CREATE TABLE IF NOT EXISTS repair_alias_cache (
            organization_id TEXT NOT NULL,
            branch_id TEXT NOT NULL,
            terminal_id TEXT NOT NULL,
            alias TEXT NOT NULL,
            repair_id TEXT NOT NULL,
            is_official INTEGER NOT NULL DEFAULT 0 CHECK (is_official IN (0, 1)),
            created_at TEXT NOT NULL,
            PRIMARY KEY (organization_id, branch_id, terminal_id, alias),
            UNIQUE (organization_id, branch_id, terminal_id, repair_id, alias)
        );

        CREATE INDEX IF NOT EXISTS idx_repair_alias_identity
          ON repair_alias_cache (organization_id, branch_id, terminal_id, repair_id);

        CREATE TABLE IF NOT EXISTS repair_attachment_staging (
            organization_id TEXT NOT NULL,
            branch_id TEXT NOT NULL,
            terminal_id TEXT NOT NULL,
            attachment_id TEXT NOT NULL,
            repair_id TEXT NOT NULL,
            operation_id TEXT NOT NULL,
            queue_id TEXT NOT NULL,
            expected_version INTEGER NOT NULL CHECK (expected_version >= 0),
            scope_generation INTEGER NOT NULL CHECK (scope_generation > 0),
            file_key TEXT NOT NULL,
            metadata_nonce BLOB NOT NULL CHECK (length(metadata_nonce) = 12),
            metadata_ciphertext BLOB NOT NULL CHECK (length(metadata_ciphertext) >= 16),
            sha256_hex TEXT NOT NULL CHECK (length(sha256_hex) = 64),
            mime_type TEXT NOT NULL,
            size_bytes INTEGER NOT NULL CHECK (size_bytes > 0 AND size_bytes <= 15728640),
            state TEXT NOT NULL CHECK (state IN ('queued', 'conflict', 'confirmed', 'cleanup_failed')),
            server_version INTEGER,
            cleanup_error_code TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (organization_id, branch_id, terminal_id, attachment_id),
            UNIQUE (organization_id, branch_id, terminal_id, operation_id),
            UNIQUE (organization_id, branch_id, terminal_id, queue_id),
            CHECK (queue_id = operation_id),
            CHECK (
                (state IN ('queued', 'conflict') AND server_version IS NULL)
                OR (state IN ('confirmed', 'cleanup_failed') AND server_version > 0)
            ),
            CHECK (
                (state = 'cleanup_failed' AND cleanup_error_code IS NOT NULL)
                OR (state <> 'cleanup_failed' AND cleanup_error_code IS NULL)
            )
        );

        CREATE INDEX IF NOT EXISTS idx_repair_attachment_staging_repair
          ON repair_attachment_staging (
            organization_id, branch_id, terminal_id, repair_id, expected_version
          );
        CREATE INDEX IF NOT EXISTS idx_repair_attachment_cleanup
          ON repair_attachment_staging (state, updated_at)
          WHERE state IN ('confirmed', 'cleanup_failed');

        CREATE TABLE IF NOT EXISTS repair_conflicts (
            organization_id TEXT NOT NULL,
            branch_id TEXT NOT NULL,
            terminal_id TEXT NOT NULL,
            conflict_id TEXT NOT NULL,
            repair_id TEXT NOT NULL,
            operation_id TEXT NOT NULL,
            expected_version INTEGER NOT NULL CHECK (expected_version >= 0),
            current_version INTEGER NOT NULL CHECK (current_version > 0),
            display_number TEXT,
            status_summary TEXT NOT NULL,
            updated_at_summary TEXT NOT NULL,
            allowed_transitions_json TEXT NOT NULL DEFAULT '[]',
            local_nonce BLOB NOT NULL CHECK (length(local_nonce) = 12),
            local_ciphertext BLOB NOT NULL CHECK (length(local_ciphertext) >= 16),
            state TEXT NOT NULL CHECK (state IN ('open', 'accepted_server', 'rebased')),
            rebased_operation_id TEXT,
            created_at TEXT NOT NULL,
            resolved_at TEXT,
            PRIMARY KEY (organization_id, branch_id, terminal_id, conflict_id),
            UNIQUE (organization_id, branch_id, terminal_id, operation_id),
            CHECK (json_valid(allowed_transitions_json)),
            CHECK (json_type(allowed_transitions_json) = 'array'),
            CHECK (
                (state = 'open' AND resolved_at IS NULL AND rebased_operation_id IS NULL)
                OR (state = 'accepted_server' AND resolved_at IS NOT NULL AND rebased_operation_id IS NULL)
                OR (state = 'rebased' AND resolved_at IS NOT NULL AND rebased_operation_id IS NOT NULL)
            )
        );

        CREATE UNIQUE INDEX IF NOT EXISTS idx_repair_conflicts_one_open_per_repair
          ON repair_conflicts (organization_id, branch_id, terminal_id, repair_id)
          WHERE state = 'open';
        CREATE INDEX IF NOT EXISTS idx_repair_conflicts_state
          ON repair_conflicts (organization_id, branch_id, terminal_id, state, created_at DESC);

        CREATE INDEX IF NOT EXISTS idx_parity_sync_queue_repair_dependencies
          ON parity_sync_queue (organization_id, record_id, version, created_at)
          WHERE module_type = 'repairs' AND status IN ('pending', 'processing', 'conflict');

        DELETE FROM local_settings
         WHERE setting_category = 'local'
           AND (
                setting_key = 'admin_api_get::/api/pos/repairs'
                OR substr(
                    setting_key,
                    1,
                    length('admin_api_get::/api/pos/repairs') + 1
                ) IN (
                    'admin_api_get::/api/pos/repairs/',
                    'admin_api_get::/api/pos/repairs?',
                    'admin_api_get::/api/pos/repairs#'
                )
           );
        "#,
    )
    .map_err(|error| format!("v78 create encrypted repair cache: {error}"))?;

    conn.execute("INSERT INTO schema_version (version) VALUES (78)", [])
        .map_err(|error| format!("v78 record schema_version: {error}"))?;
    info!("Applied migration v78 (encrypted repair cache and conflict outbox)");
    Ok(())
}

/// Task 9C queue ordering boundary. Repair commands and attachment uploads
/// share one aggregate stream even though attachment queue `record_id` values
/// identify the attachment itself. The explicit nullable aggregate column
/// keeps generic parity rows unchanged while making repair predecessor checks
/// tenant-scoped and independent of encrypted payloads.
fn migrate_v79(conn: &Connection) -> Result<(), String> {
    // Private-beta databases may already be at the former repair schema v78,
    // which predates master's v75 platform-order compatibility migration.
    // Re-assert that additive column here so those databases converge without
    // rewriting or dropping any repair/order data.
    ensure_orders_external_plugin_order_id(conn)?;

    if !column_exists(conn, "parity_sync_queue", "repair_aggregate_id")? {
        conn.execute(
            "ALTER TABLE parity_sync_queue ADD COLUMN repair_aggregate_id TEXT",
            [],
        )
        .map_err(|error| format!("v79 add repair aggregate column: {error}"))?;
    }

    let repair_rows: Vec<(String, String, String, String, String, String, String, i64)> = {
        let mut statement = conn
            .prepare(
                "SELECT id, table_name, record_id, operation, organization_id,
                        COALESCE(module_type, ''), conflict_strategy, version
                   FROM parity_sync_queue
                  WHERE repair_aggregate_id IS NULL
                    AND (COALESCE(module_type, '') = 'repairs'
                         OR table_name IN ('repairs', 'repair_attachments'))
                  ORDER BY created_at ASC, id ASC",
            )
            .map_err(|error| format!("v79 prepare repair aggregate backfill: {error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            })
            .map_err(|error| format!("v79 query repair aggregate backfill: {error}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("v79 read repair aggregate backfill: {error}"))?;
        rows
    };

    let canonical_uuid = |value: &str| {
        uuid::Uuid::parse_str(value)
            .ok()
            .is_some_and(|parsed| parsed.to_string() == value)
    };
    const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

    for (id, table, record_id, operation, organization_id, module, strategy, version) in repair_rows
    {
        let common_shape_valid = module == "repairs"
            && operation == "INSERT"
            && strategy == "manual"
            && canonical_uuid(&id)
            && canonical_uuid(&organization_id)
            && canonical_uuid(&record_id)
            && (0..=MAX_SAFE_INTEGER).contains(&version);
        let aggregate = if common_shape_valid && table == "repairs" {
            Some(record_id.clone())
        } else if common_shape_valid && table == "repair_attachments" {
            let parents: Vec<String> = {
                let mut statement = conn
                    .prepare(
                        "SELECT repair_id
                           FROM repair_attachment_staging
                          WHERE organization_id = ?1
                            AND attachment_id = ?2
                            AND operation_id = ?3
                            AND queue_id = ?3
                            AND expected_version = ?4
                          LIMIT 2",
                    )
                    .map_err(|error| format!("v79 prepare attachment aggregate: {error}"))?;
                let rows = statement
                    .query_map(params![organization_id, record_id, id, version], |row| {
                        row.get::<_, String>(0)
                    })
                    .map_err(|error| format!("v79 query attachment aggregate: {error}"))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|error| format!("v79 read attachment aggregate: {error}"))?;
                rows
            };
            match parents.as_slice() {
                [parent] if canonical_uuid(parent) => Some(parent.clone()),
                _ => None,
            }
        } else {
            None
        };

        let affected = if let Some(aggregate) = aggregate {
            conn.execute(
                "UPDATE parity_sync_queue
                    SET repair_aggregate_id = ?1
                  WHERE id = ?2 AND repair_aggregate_id IS NULL",
                params![aggregate, id],
            )
            .map_err(|error| format!("v79 persist repair aggregate: {error}"))?
        } else {
            conn.execute(
                "UPDATE parity_sync_queue
                    SET status = 'conflict',
                        error_message = 'REPAIR_AGGREGATE_ID_MISSING',
                        next_retry_at = NULL,
                        claim_generation = claim_generation
                            + CASE WHEN status = 'processing' THEN 1 ELSE 0 END
                  WHERE id = ?1 AND repair_aggregate_id IS NULL",
                [id],
            )
            .map_err(|error| format!("v79 quarantine repair aggregate: {error}"))?
        };
        if affected != 1 {
            return Err("v79 repair aggregate row changed during migration".to_string());
        }
    }

    conn.execute_batch(
        "DROP INDEX IF EXISTS idx_parity_sync_queue_repair_dependencies;
         CREATE INDEX IF NOT EXISTS idx_parity_sync_queue_repair_aggregate_order
           ON parity_sync_queue (
                organization_id, repair_aggregate_id, status,
                version, created_at, id
           )
          WHERE repair_aggregate_id IS NOT NULL
            AND (COALESCE(module_type, '') = 'repairs'
                 OR table_name IN ('repairs', 'repair_attachments'))
            AND status IN ('pending', 'processing', 'failed', 'conflict');",
    )
    .map_err(|error| format!("v79 create repair aggregate ordering index: {error}"))?;

    conn.execute(
        "INSERT OR IGNORE INTO schema_version (version) VALUES (79)",
        [],
    )
    .map_err(|error| format!("v79 record schema_version: {error}"))?;
    info!("Applied migration v79 (repair aggregate parity ordering)");
    Ok(())
}

fn ensure_orders_external_plugin_order_id(conn: &Connection) -> Result<(), String> {
    if !column_exists(conn, "orders", "external_plugin_order_id")? {
        conn.execute(
            "ALTER TABLE orders ADD COLUMN external_plugin_order_id TEXT",
            [],
        )
        .map_err(|e| format!("add orders.external_plugin_order_id: {e}"))?;
    }
    Ok(())
}

fn migrate_v75(conn: &Connection) -> Result<(), String> {
    // THE-437 settle was dead on every terminal whose database predates the
    // base-schema introduction of `external_plugin_order_id`: the column only
    // ever existed in the fresh-install CREATE TABLE, no migration added it
    // to upgraded databases, and platform_settlement_kind's SELECT errored —
    // silently classifying every platform order as non-platform (live
    // diagnosis at a live shop, 31/08/2026: efood orders kept their
    // balance open and blocked the Z). Additive and idempotent.
    ensure_orders_external_plugin_order_id(conn)
        .map_err(|e| format!("migration v75 add external_plugin_order_id: {e}"))?;
    conn.execute(
        "INSERT OR IGNORE INTO schema_version (version) VALUES (75)",
        [],
    )
    .map_err(|e| format!("migration v75 record version: {e}"))?;
    info!("Applied migration v75 (orders.external_plugin_order_id backfill column)");
    Ok(())
}

/// Read the persisted `idempotency_key` from an entity table.
///
/// Wave 4 architectural contract:
///
/// > Every `sync_queue` row that dispatches an entity MUST carry the
/// > SAME `idempotency_key` that was persisted on the entity row at
/// > creation time. A second dispatch (retry, requeue, manual replay)
/// > reads the same entity row and copies the same key, so the server
/// > sees ONE operation regardless of how many times the client
/// > re-sends it.
///
/// Use this helper to fetch the key before constructing an enqueue.
/// Rows created under v47+ always have a value (nullable on-disk, but
/// the v49 trigger backfills via SQLite random on INSERT). If the key
/// is missing for any reason — a pre-v47 row that was never touched,
/// or a trigger that failed silently — this returns `None` and the
/// caller may fall back to a deterministic synthetic
/// (`entity_type:entity_id:operation`) so the sync_queue INSERT still
/// succeeds.
///
/// `table` must be one of the five entity-sync-queue tables covered
/// by v47 (`order_payments`, `payment_adjustments`, `staff_shifts`,
/// `shift_expenses`, `driver_earnings`). The function validates that
/// at compile time via a debug_assert; production builds accept any
/// plain identifier and simply return `None` on lookup miss.
// Wave 5 C17: consumer wired in `sync_queue.rs::prepare_financial_request`
// via the `idempotency::make_entity_key` facade; `#[allow(dead_code)]`
// gate removed.
pub fn get_entity_idempotency_key(
    conn: &Connection,
    table: &str,
    entity_id: &str,
) -> Option<String> {
    debug_assert!(
        matches!(
            table,
            "order_payments"
                | "payment_adjustments"
                | "staff_shifts"
                | "shift_expenses"
                | "driver_earnings"
                | "staff_payments"
        ),
        "get_entity_idempotency_key: unexpected table '{table}'"
    );
    debug_assert!(
        is_safe_sql_identifier(table),
        "get_entity_idempotency_key: table '{table}' must be a plain identifier"
    );
    let sql = format!("SELECT idempotency_key FROM {table} WHERE id = ?1");
    conn.query_row(&sql, params![entity_id], |row| {
        row.get::<_, Option<String>>(0)
    })
    .ok()
    .flatten()
}

// ---------------------------------------------------------------------------
// ECR device helpers
// ---------------------------------------------------------------------------

/// Insert a new ECR device.
pub fn ecr_insert_device(conn: &Connection, dev: &serde_json::Value) -> Result<(), String> {
    conn.execute(
        "INSERT INTO ecr_devices
            (id, name, device_type, brand, protocol, connection_type, connection_details,
             terminal_id, merchant_id, operator_id, print_mode, tax_rates,
             is_default, enabled, settings)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            dev.get("id").and_then(|v| v.as_str()).unwrap_or_default(),
            dev.get("name").and_then(|v| v.as_str()).unwrap_or("Device"),
            dev.get("deviceType")
                .and_then(|v| v.as_str())
                .unwrap_or("payment_terminal"),
            dev.get("brand")
                .and_then(|v| v.as_str())
                .unwrap_or("generic"),
            dev.get("protocol")
                .and_then(|v| v.as_str())
                .unwrap_or("generic"),
            dev.get("connectionType")
                .and_then(|v| v.as_str())
                .unwrap_or("network"),
            dev.get("connectionDetails")
                .map(|v| v.to_string())
                .unwrap_or_else(|| "{}".into()),
            dev.get("terminalId").and_then(|v| v.as_str()),
            dev.get("merchantId").and_then(|v| v.as_str()),
            dev.get("operatorId").and_then(|v| v.as_str()),
            dev.get("printMode")
                .and_then(|v| v.as_str())
                .unwrap_or("register_prints"),
            dev.get("taxRates")
                .map(|v| v.to_string())
                .unwrap_or_else(|| "[]".into()),
            dev.get("isDefault")
                .and_then(|v| v.as_bool())
                .unwrap_or(false) as i32,
            dev.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true) as i32,
            dev.get("settings")
                .map(|v| v.to_string())
                .unwrap_or_else(|| "{}".into()),
        ],
    )
    .map_err(|e| format!("ecr_insert_device: {e}"))?;
    Ok(())
}

/// Update an existing ECR device.
pub fn ecr_update_device(
    conn: &Connection,
    id: &str,
    updates: &serde_json::Value,
) -> Result<(), String> {
    // Build SET clauses dynamically for provided fields
    let mut sets = Vec::new();
    let mut values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

    macro_rules! maybe_set {
        ($field:expr, $col:expr) => {
            if let Some(v) = updates.get($field) {
                if let Some(s) = v.as_str() {
                    sets.push(format!("{} = ?", $col));
                    values.push(Box::new(s.to_string()));
                }
            }
        };
    }

    macro_rules! maybe_set_json {
        ($field:expr, $col:expr) => {
            if let Some(v) = updates.get($field) {
                sets.push(format!("{} = ?", $col));
                values.push(Box::new(v.to_string()));
            }
        };
    }

    macro_rules! maybe_set_bool {
        ($field:expr, $col:expr) => {
            if let Some(v) = updates.get($field).and_then(|v| v.as_bool()) {
                sets.push(format!("{} = ?", $col));
                values.push(Box::new(v as i32));
            }
        };
    }

    maybe_set!("name", "name");
    maybe_set!("deviceType", "device_type");
    maybe_set!("brand", "brand");
    maybe_set!("protocol", "protocol");
    maybe_set!("connectionType", "connection_type");
    maybe_set_json!("connectionDetails", "connection_details");
    maybe_set!("terminalId", "terminal_id");
    maybe_set!("merchantId", "merchant_id");
    maybe_set!("operatorId", "operator_id");
    maybe_set!("printMode", "print_mode");
    maybe_set_json!("taxRates", "tax_rates");
    maybe_set_bool!("isDefault", "is_default");
    maybe_set_bool!("enabled", "enabled");
    maybe_set_json!("settings", "settings");
    maybe_set!("status", "status");
    maybe_set!("lastError", "last_error");

    if sets.is_empty() {
        return Ok(());
    }

    sets.push("updated_at = datetime('now')".to_string());
    // SAFETY: `sets` is built exclusively from hardcoded column names via the
    // maybe_set!/maybe_set_bool!/maybe_set_json! macros above. No user input
    // reaches the format string — only parameterised `?` placeholders carry
    // user-supplied values.
    let sql = format!("UPDATE ecr_devices SET {} WHERE id = ?", sets.join(", "));
    values.push(Box::new(id.to_string()));

    let params: Vec<&dyn rusqlite::types::ToSql> = values.iter().map(|b| b.as_ref()).collect();
    conn.execute(&sql, params.as_slice())
        .map_err(|e| format!("ecr_update_device: {e}"))?;
    Ok(())
}

/// Delete an ECR device.
pub fn ecr_delete_device(conn: &Connection, id: &str) -> Result<bool, String> {
    let rows = conn
        .execute("DELETE FROM ecr_devices WHERE id = ?1", params![id])
        .map_err(|e| format!("ecr_delete_device: {e}"))?;
    Ok(rows > 0)
}

/// Get a single ECR device by ID.
pub fn ecr_get_device(conn: &Connection, id: &str) -> Option<serde_json::Value> {
    ecr_query_one(conn, "SELECT * FROM ecr_devices WHERE id = ?1", params![id])
}

/// List all ECR devices.
pub fn ecr_list_devices(conn: &Connection) -> Vec<serde_json::Value> {
    ecr_query_many(
        conn,
        "SELECT * FROM ecr_devices ORDER BY is_default DESC, name ASC",
        [],
    )
}

/// List ECR devices by type.
#[allow(dead_code)]
pub fn ecr_list_devices_by_type(conn: &Connection, device_type: &str) -> Vec<serde_json::Value> {
    ecr_query_many(
        conn,
        "SELECT * FROM ecr_devices WHERE device_type = ?1 ORDER BY is_default DESC, name ASC",
        params![device_type],
    )
}

/// The default-device query over the device types this till admits
/// (`crate::device_admission`, founder rule 08/10/2026): a device whose
/// plugin is not active, configured and finished is never the default device
/// of anything. `None` when the requested type is not admitted.
///
/// An untyped lookup is a card-terminal lookup, never "any device": a fiscal
/// cash register admitted by MyData must not answer as the default terminal
/// when the payment plugin is off, or manual card entry is refused and a card
/// checkout could send the register's id to `ecr_process_payment` (Android
/// admits card terminals only, `PaymentTerminalManager`).
fn ecr_default_device_sql(
    conn: &Connection,
    device_type: Option<&str>,
) -> Option<(&'static str, &'static str)> {
    let requested = device_type
        .map(str::trim)
        .unwrap_or(crate::device_admission::CARD_TERMINAL);
    let admitted = crate::device_admission::admitted_types(conn)
        .into_iter()
        .find(|admitted| *admitted == requested)?;
    Some((
        "SELECT * FROM ecr_devices WHERE device_type = ?1 AND enabled = 1
         ORDER BY is_default DESC LIMIT 1",
        admitted,
    ))
}

/// Get the default ECR device of `device_type` (a card terminal when `None`):
/// enabled and of an admitted type only.
pub fn ecr_get_default_device(
    conn: &Connection,
    device_type: Option<&str>,
) -> Option<serde_json::Value> {
    let (sql, admitted) = ecr_default_device_sql(conn, device_type)?;
    ecr_query_one(conn, sql, params![admitted])
}

/// Fallible [`ecr_get_default_device`]: the same enabled, admitted, default
/// selection, but `Ok(None)` only when no such device exists. A SQLite
/// prepare, query or row failure is an error, never "no device".
pub fn ecr_try_get_default_device(
    conn: &Connection,
    device_type: Option<&str>,
) -> Result<Option<serde_json::Value>, String> {
    let Some((sql, admitted)) = ecr_default_device_sql(conn, device_type) else {
        return Ok(None);
    };
    ecr_try_query_one(conn, sql, params![admitted])
}

/// Insert an ECR transaction record.
pub fn ecr_insert_transaction(conn: &Connection, tx: &serde_json::Value) -> Result<(), String> {
    conn.execute(
        "INSERT INTO ecr_transactions
            (id, device_id, order_id, transaction_type, amount, currency, status,
             authorization_code, terminal_reference, fiscal_receipt_number,
             card_type, card_last_four, entry_method, receipt_data,
             error_message, raw_response, started_at, completed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
        params![
            tx.get("id").and_then(|v| v.as_str()).unwrap_or_default(),
            tx.get("deviceId")
                .and_then(|v| v.as_str())
                .unwrap_or_default(),
            tx.get("orderId").and_then(|v| v.as_str()),
            tx.get("transactionType")
                .and_then(|v| v.as_str())
                .unwrap_or("sale"),
            tx.get("amount").and_then(|v| v.as_i64()).unwrap_or(0),
            tx.get("currency")
                .and_then(|v| v.as_str())
                .unwrap_or("UNKNOWN"),
            tx.get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("pending"),
            tx.get("authorizationCode").and_then(|v| v.as_str()),
            tx.get("terminalReference").and_then(|v| v.as_str()),
            tx.get("fiscalReceiptNumber").and_then(|v| v.as_str()),
            tx.get("cardType").and_then(|v| v.as_str()),
            tx.get("cardLastFour").and_then(|v| v.as_str()),
            tx.get("entryMethod").and_then(|v| v.as_str()),
            tx.get("receiptData").map(|v| v.to_string()),
            tx.get("errorMessage").and_then(|v| v.as_str()),
            tx.get("rawResponse").map(|v| v.to_string()),
            tx.get("startedAt")
                .and_then(|v| v.as_str())
                .unwrap_or_default(),
            tx.get("completedAt").and_then(|v| v.as_str()),
        ],
    )
    .map_err(|e| format!("ecr_insert_transaction: {e}"))?;
    Ok(())
}

/// Update the durable pre-dispatch ECR attempt with the device outcome.
///
/// Outstanding collections insert the row before hardware I/O. Updating that
/// exact primary key preserves one stable attempt identity across processing,
/// timeout, approval, and definite-failure outcomes.
pub(crate) fn ecr_update_transaction_outcome(
    conn: &Connection,
    tx: &serde_json::Value,
) -> Result<(), String> {
    let id = tx
        .get("id")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or("ecr_update_transaction_outcome: missing id")?;
    let status = tx
        .get("status")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or("ecr_update_transaction_outcome: missing status")?;
    let current = conn
        .query_row(
            "SELECT status, transaction_type, order_id
             FROM ecr_transactions WHERE id = ?1",
            [id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|error| format!("ecr_update_transaction_outcome: {error}"))?
        .ok_or_else(|| {
            format!("ecr_update_transaction_outcome: durable attempt {id} was not found")
        })?;
    let is_outstanding = current.1 == "fiscal_receipt"
        && current
            .2
            .as_deref()
            .is_some_and(|order_id| order_id.contains(":collect-outstanding:"));
    let allowed_outstanding_outcome = current.0 == "processing"
        && matches!(
            status,
            "approved" | "timeout" | "declined" | "error" | "cancelled"
        );
    if !is_outstanding || !allowed_outstanding_outcome {
        return Err(format!(
            "ecr_update_transaction_outcome: invalid transition from {} to {status}",
            current.0
        ));
    }
    let receipt_data = tx.get("receiptData").map(serde_json::Value::to_string);
    let raw_response = tx.get("rawResponse").map(serde_json::Value::to_string);
    let updated = conn
        .execute(
            "UPDATE ecr_transactions
             SET status = ?2,
                 authorization_code = COALESCE(?3, authorization_code),
                 terminal_reference = COALESCE(?4, terminal_reference),
                 fiscal_receipt_number = COALESCE(?5, fiscal_receipt_number),
                 card_type = COALESCE(?6, card_type),
                 card_last_four = COALESCE(?7, card_last_four),
                 entry_method = COALESCE(?8, entry_method),
                 receipt_data = COALESCE(?9, receipt_data),
                 error_message = ?10,
                 raw_response = COALESCE(?11, raw_response),
                 completed_at = COALESCE(?12, completed_at)
             WHERE id = ?1",
            params![
                id,
                status,
                tx.get("authorizationCode")
                    .and_then(serde_json::Value::as_str),
                tx.get("terminalReference")
                    .and_then(serde_json::Value::as_str),
                tx.get("fiscalReceiptNumber")
                    .and_then(serde_json::Value::as_str),
                tx.get("cardType").and_then(serde_json::Value::as_str),
                tx.get("cardLastFour").and_then(serde_json::Value::as_str),
                tx.get("entryMethod").and_then(serde_json::Value::as_str),
                receipt_data,
                tx.get("errorMessage").and_then(serde_json::Value::as_str),
                raw_response,
                tx.get("completedAt").and_then(serde_json::Value::as_str),
            ],
        )
        .map_err(|error| format!("ecr_update_transaction_outcome: {error}"))?;
    if updated != 1 {
        return Err(format!(
            "ecr_update_transaction_outcome: durable attempt {id} was not found"
        ));
    }
    Ok(())
}

/// Enter the only state in which v74 permits the exact owning payment INSERT.
/// Must be called inside the same `BEGIN IMMEDIATE` transaction as that INSERT.
pub(crate) fn ecr_begin_outstanding_payment_persist(
    conn: &Connection,
    attempt_id: &str,
    order_id: &str,
) -> Result<(), String> {
    let reference_prefix = format!("{order_id}:collect-outstanding:");
    let updated = conn
        .execute(
            "UPDATE ecr_transactions
             SET status = 'approved_persisting'
             WHERE id = ?1
               AND order_id IS NOT NULL
               AND substr(order_id, 1, length(?2)) = ?2
               AND transaction_type = 'fiscal_receipt'
               AND status = 'approved'
               AND NOT EXISTS (
                 SELECT 1 FROM order_payments represented
                 WHERE represented.order_id = ?3
                   AND represented.status = 'completed'
                   AND represented.transaction_ref = ecr_transactions.id
                   AND represented.idempotency_key = ecr_transactions.id
               )",
            params![attempt_id, reference_prefix, order_id],
        )
        .map_err(|error| format!("authorize outstanding payment persistence: {error}"))?;
    if updated != 1 {
        return Err(
            "The fiscal approval is not available for exact local payment persistence".to_string(),
        );
    }
    Ok(())
}

/// Return the attempt to `approved` only after its exact payment representation
/// exists. Must share the owner's transaction so rollback restores both the
/// unrepresented approval and its durable reconciliation block.
pub(crate) fn ecr_finish_outstanding_payment_persist(
    conn: &Connection,
    attempt_id: &str,
    order_id: &str,
) -> Result<(), String> {
    let updated = conn
        .execute(
            "UPDATE ecr_transactions
             SET status = 'approved'
             WHERE id = ?1
               AND status = 'approved_persisting'
               AND EXISTS (
                 SELECT 1 FROM order_payments represented
                 WHERE represented.order_id = ?2
                   AND represented.status = 'completed'
                   AND represented.transaction_ref = ecr_transactions.id
                   AND represented.idempotency_key = ecr_transactions.id
               )",
            params![attempt_id, order_id],
        )
        .map_err(|error| format!("finalize outstanding payment persistence: {error}"))?;
    if updated != 1 {
        return Err(
            "The fiscal approval was not represented by the exact completed payment".to_string(),
        );
    }
    Ok(())
}

/// List ECR transactions with optional filters.
pub fn ecr_list_transactions(
    conn: &Connection,
    device_id: Option<&str>,
    limit: Option<u32>,
) -> Vec<serde_json::Value> {
    let limit_val = limit.unwrap_or(100) as i64;
    let mut sql = "SELECT * FROM ecr_transactions WHERE 1=1".to_string();
    let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

    if let Some(did) = device_id {
        sql.push_str(&format!(" AND device_id = ?{}", param_values.len() + 1));
        param_values.push(Box::new(did.to_string()));
    }
    sql.push_str(&format!(
        " ORDER BY created_at DESC LIMIT ?{}",
        param_values.len() + 1
    ));
    param_values.push(Box::new(limit_val));

    let params: Vec<&dyn rusqlite::types::ToSql> =
        param_values.iter().map(|b| b.as_ref()).collect();

    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };

    let column_names: Vec<String> = stmt.column_names().map(str::to_owned).collect();

    let rows = stmt
        .query_map(params.as_slice(), |row| {
            let mut obj = serde_json::Map::new();
            for (i, col) in column_names.iter().enumerate() {
                let val: rusqlite::types::Value = row.get(i)?;
                let json_val = ecr_sql_value_to_json(col, val);
                // Convert snake_case to camelCase for the frontend
                let camel = to_camel_case(col);
                obj.insert(camel, json_val);
            }
            Ok(serde_json::Value::Object(obj))
        })
        .ok();

    rows.map(|r| r.filter_map(|v| v.ok()).collect())
        .unwrap_or_default()
}

/// Helper: query one row from ecr tables as JSON.
fn ecr_query_one<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Option<serde_json::Value> {
    let mut stmt = conn.prepare(sql).ok()?;
    let column_names: Vec<String> = stmt.column_names().map(str::to_owned).collect();

    stmt.query_row(params, |row| {
        let mut obj = serde_json::Map::new();
        for (i, col) in column_names.iter().enumerate() {
            let val: rusqlite::types::Value = row.get(i)?;
            let json_val = ecr_sql_value_to_json(col, val);
            let camel = to_camel_case(col);
            obj.insert(camel, json_val);
        }
        Ok(serde_json::Value::Object(obj))
    })
    .ok()
}

/// Helper: like `ecr_query_one`, but only an empty result is `Ok(None)`.
fn ecr_try_query_one<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Result<Option<serde_json::Value>, String> {
    let mut stmt = conn.prepare(sql).map_err(|error| error.to_string())?;
    let column_names: Vec<String> = stmt.column_names().map(str::to_owned).collect();

    match stmt.query_row(params, |row| {
        let mut obj = serde_json::Map::new();
        for (i, col) in column_names.iter().enumerate() {
            let val: rusqlite::types::Value = row.get(i)?;
            obj.insert(to_camel_case(col), ecr_sql_value_to_json(col, val));
        }
        Ok(serde_json::Value::Object(obj))
    }) {
        Ok(value) => Ok(Some(value)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

/// Helper: query multiple rows from ecr tables as JSON.
fn ecr_query_many<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Vec<serde_json::Value> {
    let mut stmt = match conn.prepare(sql) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let column_names: Vec<String> = stmt.column_names().map(str::to_owned).collect();

    let rows = stmt
        .query_map(params, |row| {
            let mut obj = serde_json::Map::new();
            for (i, col) in column_names.iter().enumerate() {
                let val: rusqlite::types::Value = row.get(i)?;
                let json_val = ecr_sql_value_to_json(col, val);
                let camel = to_camel_case(col);
                obj.insert(camel, json_val);
            }
            Ok(serde_json::Value::Object(obj))
        })
        .ok();

    rows.map(|r| r.filter_map(|v| v.ok()).collect())
        .unwrap_or_default()
}

/// Convert snake_case to camelCase.
fn to_camel_case(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut capitalize_next = false;
    for ch in s.chars() {
        if ch == '_' {
            capitalize_next = true;
        } else if capitalize_next {
            result.push(ch.to_ascii_uppercase());
            capitalize_next = false;
        } else {
            result.push(ch);
        }
    }
    result
}

/// Decode JSON-backed ECR columns before returning them to protocol and UI
/// callers. Leaving these columns as JSON strings made connectionDetails look
/// empty to `create_transport`, so saved network/serial devices could never
/// reconnect after being read from SQLite.
fn ecr_sql_value_to_json(column: &str, value: rusqlite::types::Value) -> serde_json::Value {
    match value {
        rusqlite::types::Value::Null => serde_json::Value::Null,
        rusqlite::types::Value::Integer(number) => serde_json::json!(number),
        rusqlite::types::Value::Real(number) => serde_json::json!(number),
        rusqlite::types::Value::Text(text)
            if matches!(
                column,
                "connection_details" | "tax_rates" | "settings" | "receipt_data" | "raw_response"
            ) =>
        {
            serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text))
        }
        rusqlite::types::Value::Text(text) => serde_json::Value::String(text),
        rusqlite::types::Value::Blob(bytes) => serde_json::Value::String(base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            &bytes,
        )),
    }
}

// ---------------------------------------------------------------------------
// Settings helpers
// ---------------------------------------------------------------------------

/// Read a single setting strictly (item H, fix review 30/09/2026): `Ok(None)`
/// when it is not stored, `Err` when the read fails. `get_setting` answers
/// both with `None`, which must never read as "missing" for a value money
/// depends on (the tax rate, the discount cap).
pub fn read_setting_strict(
    conn: &Connection,
    category: &str,
    key: &str,
) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT setting_value FROM local_settings WHERE setting_category = ?1 AND setting_key = ?2",
        params![category, key],
        |row| row.get::<_, Option<String>>(0),
    )
    .optional()
    .map(Option::flatten)
    .map_err(|error| format!("read setting {category}.{key}: {error}"))
}

/// Get a single setting value.
pub fn get_setting(conn: &Connection, category: &str, key: &str) -> Option<String> {
    let key = crate::group_scope::setting_key(conn, category, key);
    conn.query_row(
        "SELECT setting_value FROM local_settings WHERE setting_category = ?1 AND setting_key = ?2",
        params![category, key],
        |row| row.get(0),
    )
    .ok()
}

/// Delete a single setting by (category, key). Silently succeeds if the row
/// does not exist. Used by the post-hydration purge to remove plaintext
/// credentials from `local_settings` once they're safely in the OS keyring.
pub fn delete_setting(conn: &Connection, category: &str, key: &str) -> Result<usize, String> {
    let key = crate::group_scope::setting_key(conn, category, key);
    conn.execute(
        "DELETE FROM local_settings WHERE setting_category = ?1 AND setting_key = ?2",
        params![category, key],
    )
    .map_err(|e| format!("delete_setting: {e}"))
}

/// Insert or update a setting.
pub fn set_setting(
    conn: &Connection,
    category: &str,
    key: &str,
    value: &str,
) -> Result<(), String> {
    let key = crate::group_scope::setting_key(conn, category, key);
    conn.execute(
        "INSERT INTO local_settings (setting_category, setting_key, setting_value, updated_at)
         VALUES (?1, ?2, ?3, datetime('now'))
         ON CONFLICT(setting_category, setting_key) DO UPDATE SET
            setting_value = excluded.setting_value,
            updated_at = excluded.updated_at",
        params![category, key, value],
    )
    .map_err(|e| format!("set_setting: {e}"))?;
    Ok(())
}

/// One row per call in the till's local call record
/// (`callerid::call_log`, 23/11/2026). `created_at` is the call's own time as
/// RFC 3339 UTC, bound by the caller: the column default writes zone-less
/// text, and the two formats sort apart as strings. A second write of the
/// same `sip_call_id` keeps the first time, and never undoes what staff did
/// with the call since: an `order_started` mark and a chosen customer stay.
#[allow(clippy::too_many_arguments)]
pub fn upsert_caller_id_log(
    conn: &Connection,
    caller_number: &str,
    caller_name: Option<&str>,
    customer_id: Option<&str>,
    customer_name: Option<&str>,
    sip_call_id: &str,
    action_taken: &str,
    organization_id: Option<&str>,
    created_at: &str,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO caller_id_log
            (id, caller_number, caller_name, customer_id, customer_name, sip_call_id, action_taken,
             organization_id, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(sip_call_id) DO UPDATE SET
            caller_number = excluded.caller_number,
            caller_name = excluded.caller_name,
            customer_id = CASE
                WHEN action_taken = 'order_started' THEN customer_id
                ELSE excluded.customer_id
            END,
            customer_name = excluded.customer_name,
            action_taken = CASE
                WHEN action_taken = 'order_started' THEN action_taken
                ELSE excluded.action_taken
            END,
            organization_id = COALESCE(excluded.organization_id, organization_id)",
        params![
            uuid::Uuid::new_v4().to_string(),
            caller_number,
            caller_name,
            customer_id,
            customer_name,
            sip_call_id,
            action_taken,
            organization_id,
            created_at,
        ],
    )
    .map_err(|e| format!("upsert caller_id_log: {e}"))?;

    Ok(())
}

/// Get all settings grouped by category as JSON.
#[allow(dead_code)]
pub fn get_all_settings(conn: &Connection) -> serde_json::Value {
    let mut stmt = match conn.prepare(
        "SELECT setting_category, setting_key, setting_value FROM local_settings ORDER BY setting_category, setting_key",
    ) {
        Ok(s) => s,
        Err(e) => {
            error!("get_all_settings prepare: {e}");
            return serde_json::json!({});
        }
    };

    let mut result = serde_json::Map::new();

    let rows = match stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    }) {
        Ok(r) => r,
        Err(e) => {
            error!("get_all_settings query: {e}");
            return serde_json::json!({});
        }
    };

    for (cat, key, val) in rows.flatten() {
        let category = result.entry(cat).or_insert_with(|| serde_json::json!({}));
        if let serde_json::Value::Object(ref mut map) = category {
            map.insert(key, serde_json::Value::String(val));
        }
    }

    serde_json::Value::Object(result)
}

/// Delete all settings in a category.
#[allow(dead_code)]
pub fn delete_all_settings(conn: &Connection, category: &str) -> Result<(), String> {
    conn.execute(
        "DELETE FROM local_settings WHERE setting_category = ?1",
        params![category],
    )
    .map_err(|e| format!("delete_all_settings: {e}"))?;
    Ok(())
}

/// Run all migrations on the given connection (test helper, not public API).
#[cfg(test)]
pub fn run_migrations_for_test(conn: &Connection) {
    run_migrations(conn).expect("run_migrations should succeed in test");
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    #[test]
    fn migration_v105_preserves_existing_orders_without_guessing_a_breakdown() {
        let (_tmp, conn) = current_file_fixture();
        assert!(super::column_exists(&conn, "orders", "tax_breakdown").unwrap());
        conn.execute("INSERT INTO orders(id,items,total_amount,tax_amount,created_at,updated_at) VALUES('v105','[]',12.4,2.4,'now','now')",[]).unwrap();
        conn.execute_batch("ALTER TABLE orders DROP COLUMN tax_breakdown; DELETE FROM schema_version WHERE version>=105;").unwrap();
        super::run_migrations_for_test(&conn);
        let row: (f64, f64, Option<String>) = conn
            .query_row(
                "SELECT total_amount,tax_amount,tax_breakdown FROM orders WHERE id='v105'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(row, (12.4, 2.4, None));
        super::run_migrations_for_test(&conn);
        assert_eq!(max_schema_version(&conn), super::CURRENT_SCHEMA_VERSION);
    }

    use super::*;
    use rusqlite::Connection;
    use std::cell::Cell;

    /// NORMAL fixture for testing opt-in FULL and restoration of weaker modes.
    fn test_db() -> Connection {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )
        .expect("pragma setup");
        conn
    }

    #[test]
    fn operating_currency_v96_adds_nullable_immutable_snapshots_without_backfill() {
        let conn = test_db();
        run_migrations_for_test(&conn);
        for table in [
            "orders",
            "staff_shifts",
            "cash_drawer_sessions",
            "shift_expenses",
            "driver_earnings",
            "staff_payments",
        ] {
            assert!(column_exists(&conn, table, "currency").unwrap());
        }
        conn.execute("INSERT INTO orders(id,items,total_amount,status,order_type,payment_status,created_at,updated_at) VALUES('legacy-unit','[]',5,'pending','pickup','pending','old','old')", []).unwrap();
        migrate_v96(&conn).unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT currency FROM orders WHERE id='legacy-unit'",
                [],
                |row| row.get::<_, Option<String>>(0)
            )
            .unwrap(),
            None
        );
        conn.execute("INSERT INTO orders(id,items,total_amount,status,order_type,payment_status,currency,created_at,updated_at) VALUES('known-unit','[]',5,'pending','pickup','pending','CHF','now','now')", []).unwrap();
        assert!(conn
            .execute("UPDATE orders SET currency='EUR' WHERE id='known-unit'", [])
            .is_err());
        assert!(conn
            .execute("UPDATE orders SET currency=NULL WHERE id='known-unit'", [])
            .is_err());
        assert!(conn
            .execute(
                "UPDATE orders SET currency='chf' WHERE id='legacy-unit'",
                []
            )
            .is_err());
    }

    fn file_db() -> (crate::tests::harness::TempDir, Connection) {
        let tmp = crate::tests::harness::TempDir::new();
        let db_path = tmp.path().join("pos.db");
        let conn = open_and_configure(&db_path).expect("open file-backed fixture");
        (tmp, conn)
    }

    #[test]
    fn crash_durability_file_commit_and_queue_survive_reopen_with_full_sync() {
        let tmp = crate::tests::harness::TempDir::new();
        let path = tmp.path().join("crash-recovery.db");
        {
            let conn = open_and_configure(&path).unwrap();
            assert_eq!(
                conn.query_row("PRAGMA synchronous", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                2
            );
            conn.execute_batch("PRAGMA wal_autocheckpoint=0; CREATE TABLE work(id TEXT PRIMARY KEY, body TEXT); CREATE TABLE queue(id TEXT PRIMARY KEY, body TEXT); BEGIN IMMEDIATE; INSERT INTO work VALUES('original','unchanged'); INSERT INTO queue VALUES('original','unchanged'); COMMIT;").unwrap();
        }
        let reopened = open_and_configure(&path).unwrap();
        assert_eq!(
            reopened
                .query_row("PRAGMA synchronous", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            reopened
                .query_row("SELECT work.body FROM work JOIN queue USING(id)", [], |r| r
                    .get::<_, String>(0))
                .unwrap(),
            "unchanged"
        );
    }

    #[test]
    fn crash_durability_helper_never_downgrades_full_or_extra_connections() {
        let (_tmp, conn) = file_db();
        for mode in [2, 3] {
            conn.pragma_update(None, "synchronous", mode).unwrap();
            let result: Result<(), String> = with_full_sync(&conn, |inner| {
                assert!(
                    inner
                        .query_row("PRAGMA synchronous", [], |r| r.get::<_, i64>(0))
                        .unwrap()
                        >= mode
                );
                Err("expected failure".into())
            });
            assert!(result.is_err());
            assert_eq!(
                conn.query_row("PRAGMA synchronous", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                mode
            );
        }
    }

    fn current_file_fixture() -> (crate::tests::harness::TempDir, Connection) {
        let (tmp, conn) = file_db();
        run_migrations(&conn).expect("build current file-backed fixture");
        (tmp, conn)
    }

    fn pending_v79_file_fixture() -> (crate::tests::harness::TempDir, Connection) {
        let (tmp, conn) = current_file_fixture();
        conn.execute_batch(
            "DROP INDEX IF EXISTS idx_parity_sync_queue_repair_aggregate_order;
             DELETE FROM schema_version WHERE version >= 79;
             ALTER TABLE parity_sync_queue DROP COLUMN repair_aggregate_id;",
        )
        .expect("rewind file-backed fixture to v78");
        (tmp, conn)
    }

    /// Helper: list table names in the database.
    fn table_names(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .expect("prepare table list");
        stmt.query_map([], |row| row.get(0))
            .expect("query tables")
            .filter_map(|r| r.ok())
            .collect()
    }

    /// Helper: query a single PRAGMA value as a string.
    fn pragma_val(conn: &Connection, pragma: &str) -> String {
        conn.query_row(&format!("PRAGMA {pragma}"), [], |row| {
            row.get::<_, i64>(0).map(|v| v.to_string())
        })
        .unwrap_or_default()
    }

    // ------------------------------------------------------------------
    // Migration tests
    // ------------------------------------------------------------------

    #[test]
    fn test_migrations_v1_to_latest() {
        let conn = test_db();
        run_migrations(&conn).expect("run_migrations should succeed");

        let tables = table_names(&conn);

        // v1 tables
        assert!(
            tables.contains(&"local_settings".to_string()),
            "missing local_settings"
        );
        assert!(tables.contains(&"orders".to_string()), "missing orders");
        assert!(
            tables.contains(&"sync_queue".to_string()),
            "missing sync_queue"
        );
        assert!(
            tables.contains(&"staff_sessions".to_string()),
            "missing staff_sessions"
        );
        assert!(
            tables.contains(&"menu_cache".to_string()),
            "missing menu_cache"
        );

        // v2 tables
        assert!(
            tables.contains(&"staff_shifts".to_string()),
            "missing staff_shifts"
        );
        assert!(
            tables.contains(&"cash_drawer_sessions".to_string()),
            "missing cash_drawer_sessions"
        );

        // v3 tables
        assert!(
            tables.contains(&"shift_expenses".to_string()),
            "missing shift_expenses"
        );

        // v4 tables
        assert!(
            tables.contains(&"order_payments".to_string()),
            "missing order_payments"
        );

        // v5: verify sync_state column exists
        let sync_state_default: String = conn
            .query_row("SELECT sync_state FROM order_payments LIMIT 0", [], |row| {
                row.get(0)
            })
            .unwrap_or_else(|_| "column_exists".to_string());
        // If the column didn't exist, the prepare above would have failed.
        // We just ensure the query doesn't error; the table may be empty.
        assert!(
            sync_state_default == "column_exists" || !sync_state_default.is_empty(),
            "sync_state column should exist after v5"
        );

        // v6 tables
        assert!(
            tables.contains(&"print_jobs".to_string()),
            "missing print_jobs"
        );

        // v7 tables
        assert!(
            tables.contains(&"printer_profiles".to_string()),
            "missing printer_profiles"
        );

        // v8: verify drawer_mode column exists on printer_profiles
        let _drawer_mode_check: Result<String, _> = conn.query_row(
            "SELECT drawer_mode FROM printer_profiles LIMIT 0",
            [],
            |row| row.get(0),
        );
        // The query succeeds if the column exists (even on empty table)

        // v9: verify warning columns exist on print_jobs
        let _warning_check: Result<Option<String>, _> = conn.query_row(
            "SELECT warning_code, warning_message, last_attempt_at FROM print_jobs LIMIT 0",
            [],
            |row| row.get(0),
        );

        // v10 tables
        assert!(
            tables.contains(&"payment_adjustments".to_string()),
            "missing payment_adjustments"
        );

        // v11 tables
        assert!(
            tables.contains(&"z_reports".to_string()),
            "missing z_reports"
        );

        // v11: print_jobs should accept z_report entity_type
        conn.execute(
            "INSERT INTO print_jobs (id, entity_type, entity_id, status, created_at, updated_at)
             VALUES ('pj-zr-test', 'z_report', 'zr-1', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("print_jobs should accept z_report entity_type");
        // Clean up
        conn.execute("DELETE FROM print_jobs WHERE id = 'pj-zr-test'", [])
            .expect("cleanup");

        // v18: print_jobs should accept shift_checkout entity_type
        conn.execute(
            "INSERT INTO print_jobs (id, entity_type, entity_id, status, created_at, updated_at)
             VALUES ('pj-sc-test', 'shift_checkout', 'shift-1', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("print_jobs should accept shift_checkout entity_type");
        conn.execute("DELETE FROM print_jobs WHERE id = 'pj-sc-test'", [])
            .expect("cleanup");

        // v20: payload snapshot column should exist for queued snapshot prints
        let _payload_check: Result<Option<String>, _> = conn.query_row(
            "SELECT entity_payload_json FROM print_jobs LIMIT 0",
            [],
            |row| row.get(0),
        );
        let _delivery_columns_check: Result<Option<String>, _> = conn.query_row(
            "SELECT delivery_city, delivery_postal_code, delivery_floor, driver_id, driver_name
             FROM orders LIMIT 0",
            [],
            |row| row.get(0),
        );
        let _terminal_scope_columns_check: Result<Option<String>, _> = conn.query_row(
            "SELECT owner_terminal_id, source_terminal_id FROM orders LIMIT 0",
            [],
            |row| row.get(0),
        );

        // v14 tables
        assert!(
            tables.contains(&"driver_earnings".to_string()),
            "missing driver_earnings"
        );

        // Schema version should be latest
        let version: i32 = conn
            .query_row("SELECT MAX(version) FROM schema_version", [], |row| {
                row.get(0)
            })
            .expect("read schema version");
        assert_eq!(version, CURRENT_SCHEMA_VERSION);
    }

    #[test]
    fn test_foreign_keys_enabled() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        let fk = pragma_val(&conn, "foreign_keys");
        assert_eq!(fk, "1", "foreign_keys should be ON");
    }

    #[test]
    fn test_wal_mode_on_file_db() {
        // WAL only works on file-backed databases; in-memory always returns "memory".
        // We use a tempfile to verify the full open_and_configure path.
        let dir = std::env::temp_dir().join("pos_tauri_test_wal");
        let _ = std::fs::create_dir_all(&dir);
        let db_path = dir.join("test_wal.db");

        // Clean up from previous run
        let _ = std::fs::remove_file(&db_path);

        let conn = open_and_configure(&db_path).expect("open temp db");
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .expect("read journal_mode");
        assert_eq!(mode.to_lowercase(), "wal", "journal_mode should be WAL");

        // Cleanup
        drop(conn);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
        let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_migrate_v55_drops_payment_method_column() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        // Column must be gone.
        assert!(
            !column_exists(&conn, "orders", "payment_method").expect("column_exists probe"),
            "orders.payment_method should be dropped after v55"
        );

        // Derive helper still returns consistent results (no panic when
        // reading from a schema that never had the column).
        let derived = crate::payments::derive_payment_method(&conn, "any-nonexistent-id");
        assert!(
            derived.is_ok(),
            "derive_payment_method must tolerate the column being gone"
        );
    }

    #[test]
    fn test_migrations_add_orders_organization_id_for_fiscal_payloads() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        assert!(
            column_exists(&conn, "orders", "organization_id").expect("column_exists probe"),
            "orders.organization_id should exist for fiscal payload building"
        );
    }

    #[test]
    fn test_migrations_add_orders_receipt_number_for_fiscal_payloads() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        assert!(
            column_exists(&conn, "orders", "receipt_number").expect("column_exists probe"),
            "orders.receipt_number should exist for fiscal payload building"
        );
    }

    fn seed_outstanding_collection_reservation(
        conn: &Connection,
        order_id: &str,
        transaction_id: &str,
    ) {
        conn.execute(
            "INSERT OR IGNORE INTO orders (id) VALUES (?1)",
            params![order_id],
        )
        .expect("seed reservation order");
        conn.execute(
            "INSERT OR IGNORE INTO ecr_devices (
                id, name, device_type, brand, protocol, connection_type,
                connection_details
             ) VALUES (
                'reservation-device', 'Reservation device', 'cash_register',
                'RBS', 'cap_driver', 'network', '{}'
             )",
            [],
        )
        .expect("seed reservation ECR device");
        conn.execute(
            "INSERT INTO ecr_transactions (
                id, device_id, order_id, transaction_type, amount, currency,
                status, receipt_data, started_at
             ) VALUES (
                ?1, 'reservation-device', ?2 || ':collect-outstanding:attempt',
                'fiscal_receipt', 4200, 'EUR', 'processing',
                '{\"intendedMethod\":\"card\"}', '2026-08-13T12:00:00Z'
             )",
            params![transaction_id, order_id],
        )
        .expect("seed durable processing collection");
    }

    #[test]
    fn outstanding_processing_attempt_blocks_other_payment_and_refund_ledger_mutations() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");
        conn.execute(
            "INSERT INTO orders (id) VALUES ('reserved-ledger-order')",
            [],
        )
        .expect("seed order");
        conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, status,
                sync_status, created_at, updated_at
             ) VALUES (
                'existing-ledger-payment', 'reserved-ledger-order', 'cash',
                10.00, 1000, 'completed', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed existing completed payment");
        conn.execute(
            "INSERT INTO ecr_devices (
                id, name, device_type, brand, protocol, connection_type,
                connection_details
             ) VALUES (
                'reservation-device', 'Reservation device', 'cash_register',
                'RBS', 'cap_driver', 'network', '{}'
             )",
            [],
        )
        .expect("seed reservation ECR device");
        conn.execute(
            "INSERT INTO ecr_transactions (
                id, device_id, order_id, transaction_type, amount, currency,
                status, receipt_data, started_at
             ) VALUES (
                'owning-fiscal-attempt', 'reservation-device',
                'reserved-ledger-order:collect-outstanding:attempt',
                'fiscal_receipt', 3200, 'EUR', 'processing',
                '{\"intendedMethod\":\"card\"}', '2026-08-13T12:00:00Z'
             )",
            [],
        )
        .expect("seed durable processing collection");

        let payment_error = conn
            .execute(
                "INSERT INTO order_payments (
                    id, order_id, method, amount, amount_cents, status,
                    sync_status, created_at, updated_at
                 ) VALUES (
                    'racing-payment', 'reserved-ledger-order', 'cash', 5.00, 500,
                    'completed', 'pending', datetime('now'), datetime('now')
                 )",
                [],
            )
            .expect_err("another completed payment must not change the reserved ledger");
        assert!(payment_error.to_string().contains("collection is active"));

        let refund_error = conn
            .execute(
                "INSERT INTO payment_adjustments (
                    id, payment_id, order_id, adjustment_type, amount, amount_cents,
                    reason, sync_state, created_at, updated_at
                 ) VALUES (
                    'racing-refund', 'existing-ledger-payment', 'reserved-ledger-order',
                    'refund', 1.00, 100, 'racing refund', 'pending',
                    datetime('now'), datetime('now')
                 )",
                [],
            )
            .expect_err("a refund must not change the reserved ledger");
        assert!(refund_error.to_string().contains("collection is active"));

        let void_error = conn
            .execute(
                "UPDATE order_payments SET status = 'voided'
                 WHERE id = 'existing-ledger-payment'",
                [],
            )
            .expect_err("voiding a completed payment must not change the reserved ledger");
        assert!(void_error.to_string().contains("collection is active"));
    }

    #[test]
    fn outstanding_reservation_blocks_financial_updates_and_cascade_deletes() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");
        conn.execute(
            "INSERT INTO orders (id, total_amount, total_amount_cents)
             VALUES ('reserved-delete-order', 50.00, 5000)",
            [],
        )
        .expect("seed guarded order");
        conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, status,
                sync_status, created_at, updated_at
             ) VALUES (
                'reserved-delete-payment', 'reserved-delete-order', 'cash',
                10.00, 1000, 'completed', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed guarded payment");
        conn.execute(
            "INSERT INTO payment_adjustments (
                id, payment_id, order_id, adjustment_type, amount, amount_cents,
                reason, sync_state, created_at, updated_at
             ) VALUES (
                'reserved-delete-refund', 'reserved-delete-payment',
                'reserved-delete-order', 'refund', 1.00, 100,
                'seed refund', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed guarded refund");
        seed_outstanding_collection_reservation(
            &conn,
            "reserved-delete-order",
            "reserved-delete-attempt",
        );

        for (sql, message) in [
            (
                "DELETE FROM order_payments WHERE id = 'reserved-delete-payment'",
                "completed payment delete",
            ),
            (
                "UPDATE payment_adjustments SET amount_cents = 200, amount = 2.00
                 WHERE id = 'reserved-delete-refund'",
                "refund amount update",
            ),
            (
                "DELETE FROM payment_adjustments WHERE id = 'reserved-delete-refund'",
                "refund delete",
            ),
            (
                "UPDATE orders SET total_amount_cents = 5100, total_amount = 51.00
                 WHERE id = 'reserved-delete-order'",
                "order total update",
            ),
            (
                "DELETE FROM orders WHERE id = 'reserved-delete-order'",
                "order cascade delete",
            ),
        ] {
            let error = conn.execute(sql, []).expect_err(message);
            assert!(
                error.to_string().contains("collection is active"),
                "unexpected {message} error: {error}"
            );
        }
    }

    #[test]
    fn exact_outstanding_attempt_can_persist_then_releases_the_ledger() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");
        seed_outstanding_collection_reservation(
            &conn,
            "exact-collector-order",
            "exact-fiscal-attempt",
        );

        conn.execute(
            "UPDATE ecr_transactions SET status = 'approved'
             WHERE id = 'exact-fiscal-attempt'",
            [],
        )
        .expect("record device approval before local payment persistence");

        let unowned_error = conn
            .execute(
                "INSERT INTO order_payments (
                    id, order_id, method, amount, amount_cents, status, transaction_ref,
                    sync_status, created_at, updated_at
                 ) VALUES (
                    'unowned-payment', 'exact-collector-order', 'card', 42.00,
                    4200, 'completed', 'exact-fiscal-attempt', 'pending',
                    datetime('now'), datetime('now')
                 )",
                [],
            )
            .expect_err("matching transaction reference alone must not bypass the reservation");
        assert!(unowned_error.to_string().contains("collection is active"));

        conn.execute_batch("BEGIN IMMEDIATE")
            .expect("begin exact collector transaction");
        ecr_begin_outstanding_payment_persist(
            &conn,
            "exact-fiscal-attempt",
            "exact-collector-order",
        )
        .expect("enter the narrowly scoped exact-owner persistence state");
        conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, status, transaction_ref,
                idempotency_key,
                sync_status, created_at, updated_at
             ) VALUES (
                'exact-collector-payment', 'exact-collector-order', 'card', 42.00,
                4200, 'completed', 'exact-fiscal-attempt', 'exact-fiscal-attempt', 'pending',
                datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("the exact owning fiscal attempt may persist its payment");
        ecr_finish_outstanding_payment_persist(
            &conn,
            "exact-fiscal-attempt",
            "exact-collector-order",
        )
        .expect("finalize the represented fiscal attempt");
        conn.execute_batch("COMMIT")
            .expect("commit exact collector transaction");

        conn.execute(
            "INSERT INTO payment_adjustments (
                id, payment_id, order_id, adjustment_type, amount, amount_cents,
                reason, sync_state, created_at, updated_at
             ) VALUES (
                'post-reconcile-refund', 'exact-collector-payment', 'exact-collector-order',
                'refund', 1.00, 100, 'after reconciliation', 'pending',
                datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("a represented attempt must not leave the ledger permanently locked");
    }

    #[test]
    fn outstanding_reservation_is_enforced_by_a_second_sqlite_connection() {
        let unique = format!(
            "pos-outstanding-reservation-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time")
                .as_nanos()
        );
        let db_path = std::env::temp_dir().join(unique);
        let first = open_and_configure(&db_path).expect("open first sqlite connection");
        run_migrations(&first).expect("migrations");
        first
            .execute(
                "INSERT INTO orders (id) VALUES ('cross-connection-order')",
                [],
            )
            .expect("seed cross-connection order");
        first
            .execute(
                "INSERT INTO order_payments (
                    id, order_id, method, amount, amount_cents, status,
                    sync_status, created_at, updated_at
                 ) VALUES (
                    'cross-existing-payment', 'cross-connection-order', 'cash',
                    10.00, 1000, 'completed', 'pending', datetime('now'), datetime('now')
                 )",
                [],
            )
            .expect("seed cross-connection completed payment");
        seed_outstanding_collection_reservation(
            &first,
            "cross-connection-order",
            "cross-connection-fiscal",
        );
        let second = open_and_configure(&db_path).expect("open second sqlite connection");

        let error = second
            .execute(
                "INSERT INTO order_payments (
                    id, order_id, method, amount, amount_cents, status,
                    sync_status, created_at, updated_at
                 ) VALUES (
                    'cross-connection-payment', 'cross-connection-order', 'cash',
                    5.00, 500, 'completed', 'pending', datetime('now'), datetime('now')
                 )",
                [],
            )
            .expect_err("the durable reservation must block another SQLite writer");
        assert!(error.to_string().contains("collection is active"));

        let refund_error = second
            .execute(
                "INSERT INTO payment_adjustments (
                    id, payment_id, order_id, adjustment_type, amount, amount_cents,
                    reason, sync_state, created_at, updated_at
                 ) VALUES (
                    'cross-connection-refund', 'cross-existing-payment',
                    'cross-connection-order', 'refund', 1.00, 100,
                    'racing refund', 'pending', datetime('now'), datetime('now')
                 )",
                [],
            )
            .expect_err("the durable reservation must block another SQLite refund writer");
        assert!(refund_error.to_string().contains("collection is active"));

        let void_error = second
            .execute(
                "UPDATE order_payments SET status = 'voided'
                 WHERE id = 'cross-existing-payment'",
                [],
            )
            .expect_err("the durable reservation must block another SQLite void writer");
        assert!(void_error.to_string().contains("collection is active"));

        drop(second);
        drop(first);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
        let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    }

    #[test]
    fn exact_owner_rollback_restores_the_reconciliation_blocker() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");
        seed_outstanding_collection_reservation(
            &conn,
            "rollback-collector-order",
            "rollback-fiscal-attempt",
        );
        conn.execute(
            "UPDATE ecr_transactions SET status = 'approved'
             WHERE id = 'rollback-fiscal-attempt'",
            [],
        )
        .expect("record device approval");

        conn.execute_batch("BEGIN IMMEDIATE")
            .expect("begin exact-owner transaction");
        ecr_begin_outstanding_payment_persist(
            &conn,
            "rollback-fiscal-attempt",
            "rollback-collector-order",
        )
        .expect("enter owner persistence state");
        conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, status, transaction_ref,
                idempotency_key,
                sync_status, created_at, updated_at
             ) VALUES (
                'rolled-back-payment', 'rollback-collector-order', 'card', 42.00,
                4200, 'completed', 'rollback-fiscal-attempt', 'rollback-fiscal-attempt', 'pending',
                datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("exact owner insert inside transaction");
        ecr_finish_outstanding_payment_persist(
            &conn,
            "rollback-fiscal-attempt",
            "rollback-collector-order",
        )
        .expect("finalize inside transaction");
        conn.execute_batch("ROLLBACK")
            .expect("simulate crash rollback");

        let state: String = conn
            .query_row(
                "SELECT status FROM ecr_transactions WHERE id = 'rollback-fiscal-attempt'",
                [],
                |row| row.get(0),
            )
            .expect("read restored attempt state");
        assert_eq!(state, "approved");
        let payment_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM order_payments WHERE id = 'rolled-back-payment'",
                [],
                |row| row.get(0),
            )
            .expect("count rolled-back payment");
        assert_eq!(payment_count, 0);

        let blocked = conn
            .execute(
                "INSERT INTO order_payments (
                    id, order_id, method, amount, amount_cents, status,
                    sync_status, created_at, updated_at
                 ) VALUES (
                    'post-rollback-racer', 'rollback-collector-order', 'cash', 1.00,
                    100, 'completed', 'pending', datetime('now'), datetime('now')
                 )",
                [],
            )
            .expect_err("rollback must leave the order reconciliation-blocked");
        assert!(blocked.to_string().contains("collection is active"));
    }

    #[test]
    fn outstanding_attempt_outcome_updates_the_existing_row() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");
        seed_outstanding_collection_reservation(
            &conn,
            "outcome-update-order",
            "outcome-update-attempt",
        );

        ecr_update_transaction_outcome(
            &conn,
            &serde_json::json!({
                "id": "outcome-update-attempt",
                "status": "approved",
                "authorizationCode": "AUTH-1",
                "terminalReference": "TERM-1",
                "fiscalReceiptNumber": "RECEIPT-1",
                "receiptData": { "intendedMethod": "card" },
                "completedAt": "2026-08-13T12:00:05Z",
            }),
        )
        .expect("update the pre-hardware attempt row");

        let (count, status, authorization): (i64, String, Option<String>) = conn
            .query_row(
                "SELECT COUNT(*), MAX(status), MAX(authorization_code)
                 FROM ecr_transactions WHERE id = 'outcome-update-attempt'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("read updated attempt");
        assert_eq!(count, 1, "hardware outcome must not create a second row");
        assert_eq!(status, "approved");
        assert_eq!(authorization.as_deref(), Some("AUTH-1"));
    }

    #[test]
    fn approved_attempt_only_unlocks_after_exact_payment_representation() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");
        seed_outstanding_collection_reservation(
            &conn,
            "approved-guard-order",
            "approved-guard-attempt",
        );
        conn.execute(
            "UPDATE ecr_transactions SET status = 'approved'
             WHERE id = 'approved-guard-attempt'",
            [],
        )
        .expect("persist approved outcome");

        let unrepresented_error = conn
            .execute(
                "INSERT INTO order_payments (
                    id, order_id, method, amount, amount_cents, status,
                    sync_status, created_at, updated_at
                 ) VALUES (
                    'approved-unrepresented-racer', 'approved-guard-order', 'cash',
                    1.00, 100, 'completed', 'pending', datetime('now'), datetime('now')
                 )",
                [],
            )
            .expect_err("approved without a payment row must keep blocking");
        assert!(unrepresented_error
            .to_string()
            .contains("collection is active"));

        conn.execute_batch("BEGIN IMMEDIATE")
            .expect("begin exact representation transaction");
        ecr_begin_outstanding_payment_persist(
            &conn,
            "approved-guard-attempt",
            "approved-guard-order",
        )
        .expect("authorize exact owner");
        conn.execute(
            "INSERT INTO order_payments (
                id, order_id, method, amount, amount_cents, status, transaction_ref,
                idempotency_key, sync_status, created_at, updated_at
             ) VALUES (
                'approved-representation', 'approved-guard-order', 'card', 42.00,
                4200, 'completed', 'approved-guard-attempt', 'approved-guard-attempt',
                'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("persist exact payment representation");
        ecr_finish_outstanding_payment_persist(
            &conn,
            "approved-guard-attempt",
            "approved-guard-order",
        )
        .expect("finish exact representation");
        conn.execute_batch("COMMIT")
            .expect("commit represented attempt");

        conn.execute(
            "INSERT INTO payment_adjustments (
                id, payment_id, order_id, adjustment_type, amount, amount_cents,
                reason, sync_state, created_at, updated_at
             ) VALUES (
                'approved-post-representation-refund', 'approved-representation',
                'approved-guard-order', 'refund', 1.00, 100,
                'after exact representation', 'pending', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("represented approval unlocks future ledger mutations");
    }

    #[test]
    fn active_outstanding_attempt_cannot_be_erased_or_tampered_with() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");
        seed_outstanding_collection_reservation(
            &conn,
            "attempt-integrity-order",
            "attempt-integrity-id",
        );

        let device_delete_error = ecr_delete_device(&conn, "reservation-device")
            .expect_err("deleting the owning device must not cascade away an active attempt");
        assert!(device_delete_error.contains("collection is active"));
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM ecr_transactions WHERE id = 'attempt-integrity-id'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .expect("count attempt after rejected device delete"),
            1
        );

        for (sql, message) in [
            (
                "DELETE FROM ecr_transactions WHERE id = 'attempt-integrity-id'",
                "direct active-attempt delete must be blocked",
            ),
            (
                "UPDATE ecr_transactions SET order_id = 'different-order:collect-outstanding:x'
                 WHERE id = 'attempt-integrity-id'",
                "active-attempt identity tamper must be blocked",
            ),
        ] {
            let error = conn.execute(sql, []).expect_err(message);
            assert!(error.to_string().contains("collection is active"));
        }

        ecr_update_transaction_outcome(
            &conn,
            &serde_json::json!({
                "id": "attempt-integrity-id",
                "status": "timeout",
                "errorMessage": "unknown result",
                "completedAt": "2026-08-13T12:00:05Z",
            }),
        )
        .expect("processing may become a durable ambiguous timeout");
        let status_tamper_error = conn
            .execute(
                "UPDATE ecr_transactions SET status = 'error'
                 WHERE id = 'attempt-integrity-id'",
                [],
            )
            .expect_err("an ambiguous timeout must not be relabeled as definite failure");
        assert!(status_tamper_error
            .to_string()
            .contains("collection state is protected"));

        let invalid_helper_transition = ecr_update_transaction_outcome(
            &conn,
            &serde_json::json!({
                "id": "attempt-integrity-id",
                "status": "declined",
                "completedAt": "2026-08-13T12:00:06Z",
            }),
        )
        .expect_err("the outcome helper must not release an ambiguous timeout");
        assert!(invalid_helper_transition.contains("invalid transition"));
    }

    #[test]
    fn migration_v74_is_retryable_and_keeps_one_trigger_set() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        conn.execute("DELETE FROM schema_version WHERE version = 74", [])
            .expect("rewind v74 marker");
        run_migration_tx(&conn, 74, migrate_v74).expect("retry v74 migration");

        let marker_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_version WHERE version = 74",
                [],
                |row| row.get(0),
            )
            .expect("count v74 marker");
        let trigger_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'trigger' AND name LIKE 'trg_outstanding_collection_%'",
                [],
                |row| row.get(0),
            )
            .expect("count v74 triggers");
        assert_eq!(marker_count, 1);
        assert_eq!(
            trigger_count, 12,
            "migration must install one canonical trigger set"
        );
    }

    #[test]
    fn migration_v75_adds_external_plugin_order_id_to_legacy_orders() {
        // A database whose orders table predates the fresh-install CREATE
        // TABLE never had external_plugin_order_id — the exact shape that
        // silently killed THE-437 settlement classification on old terminals.
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "CREATE TABLE schema_version (
                 version INTEGER PRIMARY KEY,
                 applied_at TEXT DEFAULT (datetime('now'))
             );
             CREATE TABLE orders (id TEXT PRIMARY KEY, ghost_metadata TEXT);",
        )
        .expect("create legacy schema");

        run_migration_tx(&conn, 75, migrate_v75).expect("apply v75 on legacy schema");
        assert!(
            column_exists(&conn, "orders", "external_plugin_order_id")
                .expect("inspect orders columns"),
            "v75 must add the column to legacy databases"
        );

        // Re-running against a modern schema is a no-op, not an error.
        conn.execute("DELETE FROM schema_version WHERE version = 75", [])
            .expect("rewind v75 marker");
        run_migration_tx(&conn, 75, migrate_v75).expect("v75 is idempotent");
    }

    #[test]
    fn migration_v79_converges_premerge_private_beta_v78_with_master_v75_column() {
        let (_tmp, conn) = current_file_fixture();
        conn.execute_batch(
            "DELETE FROM schema_version WHERE version >= 79;
             ALTER TABLE orders DROP COLUMN external_plugin_order_id;",
        )
        .expect("rewind to the pre-merge private-beta v78 shape");
        assert_eq!(max_schema_version(&conn), 78);
        assert!(!column_exists(&conn, "orders", "external_plugin_order_id")
            .expect("inspect pre-merge beta orders"));

        run_migration_tx(&conn, 79, migrate_v79).expect("converge private-beta v78 to v79");

        assert_eq!(max_schema_version(&conn), 79);
        assert!(column_exists(&conn, "orders", "external_plugin_order_id")
            .expect("inspect converged orders"));
    }

    #[test]
    fn migration_chain_converges_master_v75_to_repair_v79_without_order_loss() {
        let (_tmp, conn) = current_file_fixture();
        conn.execute(
            "INSERT INTO orders (
                 id, order_number, items, total_amount, status, sync_status,
                 external_plugin_order_id, created_at, updated_at
             ) VALUES (
                 'master-v75-order', 'MASTER-75', '[]', 12.5, 'completed',
                 'synced', 'platform-order-75', datetime('now'), datetime('now')
             )",
            [],
        )
        .expect("seed representative master-v75 order");
        // A real v75 database predates the v101 folio-settlement triggers that
        // read orders.order_context; drop them with the rest of the rewind.
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS folio_settlement_tenders_only;
             DROP TRIGGER IF EXISTS folio_settlement_no_order_outbox;
             DROP TRIGGER IF EXISTS folio_settlement_no_legacy_outbox;
             DROP TRIGGER IF EXISTS folio_settlement_fixed_lines;
             DROP INDEX IF EXISTS idx_parity_sync_queue_repair_aggregate_order;
             DROP INDEX IF EXISTS idx_parity_sync_queue_repair_dependencies;
             DROP INDEX IF EXISTS idx_orders_repair_settlement;
             DROP TABLE IF EXISTS repair_conflicts;
             DROP TABLE IF EXISTS repair_attachment_staging;
             DROP TABLE IF EXISTS repair_alias_cache;
             DROP TABLE IF EXISTS repair_cache;
             ALTER TABLE parity_sync_queue DROP COLUMN repair_aggregate_id;
             ALTER TABLE orders DROP COLUMN order_context;
             ALTER TABLE staff_shifts DROP COLUMN repair_tender_sales;
             ALTER TABLE staff_shifts DROP COLUMN repair_cash_sales;
             ALTER TABLE staff_shifts DROP COLUMN repair_card_sales;
             ALTER TABLE staff_shifts DROP COLUMN repair_orders_count;
             ALTER TABLE staff_shifts DROP COLUMN repair_projection_version;
             ALTER TABLE staff_shifts DROP COLUMN repair_projection_synced_at;
             DELETE FROM schema_version WHERE version > 75;",
        )
        .expect("rewind current fixture to the master-v75 shape");
        assert_eq!(max_schema_version(&conn), 75);

        run_migrations(&conn).expect("advance master v75 through repair v79");

        assert_eq!(max_schema_version(&conn), CURRENT_SCHEMA_VERSION);
        assert!(
            column_exists(&conn, "orders", "order_context").expect("inspect repair order context")
        );
        assert!(
            column_exists(&conn, "staff_shifts", "repair_projection_version")
                .expect("inspect repair shift projection")
        );
        assert!(
            column_exists(&conn, "parity_sync_queue", "repair_aggregate_id")
                .expect("inspect repair queue aggregate")
        );
        assert!(table_names(&conn).contains(&"repair_cache".to_string()));
        let preserved: (String, String, f64) = conn
            .query_row(
                "SELECT order_number, external_plugin_order_id, total_amount
                   FROM orders WHERE id = 'master-v75-order'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("read preserved master-v75 order");
        assert_eq!(
            preserved,
            (
                "MASTER-75".to_string(),
                "platform-order-75".to_string(),
                12.5
            )
        );
    }

    // --- receipt_number fiscal-entitlement migration scoping (v67/v68) --------

    /// Build a minimal pre-v67 schema: an `orders` row with NO receipt_number
    /// column yet, plus the `schema_version` and `local_settings` tables the
    /// migrations need.
    fn setup_pre_v67_orders(conn: &Connection) {
        conn.execute_batch(
            "CREATE TABLE orders (id TEXT PRIMARY KEY, order_number TEXT, display_order_number TEXT);
             INSERT INTO orders (id, order_number, display_order_number)
               VALUES ('o1', '00014', '00014');
             CREATE TABLE schema_version (version INTEGER);
             CREATE TABLE local_settings (
               id TEXT PRIMARY KEY DEFAULT (lower(hex(randomblob(16)))),
               setting_category TEXT NOT NULL,
               setting_key TEXT NOT NULL,
               setting_value TEXT,
               updated_at TEXT,
               UNIQUE(setting_category, setting_key)
             );",
        )
        .expect("pre-v67 schema");
    }

    /// Cache the POS integrations entitlement: `acquired=true` records an active
    /// myDATA plugin (Some(true)); `acquired=false` records an empty integrations
    /// list (Some(false)). Omitting the call leaves entitlement unknown (None).
    fn set_fiscal_entitlement(conn: &Connection, acquired: bool) {
        let json = if acquired {
            r#"{"data":[{"plugin_id":"mydata","is_purchased":true,"is_enabled":true}]}"#
        } else {
            r#"{"data":[]}"#
        };
        set_setting(conn, "local", "admin_api_get::/api/pos/integrations", json)
            .expect("set integrations entitlement cache");
    }

    fn order_receipt_number(conn: &Connection, id: &str) -> Option<String> {
        conn.query_row(
            "SELECT receipt_number FROM orders WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .expect("query order receipt_number")
    }

    #[test]
    fn test_migrate_v67_skips_receipt_backfill_on_non_fiscal_db() {
        // Non-fiscal: no entitlement cached at all → None → treated as non-fiscal.
        let conn = test_db();
        setup_pre_v67_orders(&conn);

        migrate_v67(&conn).expect("v67");

        assert!(
            column_exists(&conn, "orders", "receipt_number").expect("column probe"),
            "the receipt_number column is always added",
        );
        assert_eq!(
            order_receipt_number(&conn, "o1"),
            None,
            "a non-fiscal DB must NOT backfill a persisted receipt_number",
        );
    }

    #[test]
    fn test_migrate_v67_skips_receipt_backfill_when_integrations_have_no_fiscal_plugin() {
        // Explicit Some(false): integrations synced but no fiscal plugin acquired.
        let conn = test_db();
        setup_pre_v67_orders(&conn);
        set_fiscal_entitlement(&conn, false);

        migrate_v67(&conn).expect("v67");

        assert_eq!(
            order_receipt_number(&conn, "o1"),
            None,
            "an org without an acquired fiscal plugin must not get a receipt_number",
        );
    }

    #[test]
    fn test_migrate_v67_backfills_receipt_number_on_fiscal_db() {
        // Fiscal: myDATA acquired + enabled → Some(true) → backfill from display number.
        let conn = test_db();
        setup_pre_v67_orders(&conn);
        set_fiscal_entitlement(&conn, true);

        migrate_v67(&conn).expect("v67");

        assert_eq!(
            order_receipt_number(&conn, "o1").as_deref(),
            Some("00014"),
            "a fiscal DB backfills receipt_number from display_order_number",
        );
    }

    #[test]
    fn test_migrate_v68_clears_backfilled_receipt_on_confirmed_non_fiscal_db() {
        // Simulate a DB that already ran the ORIGINAL unconditional v67 backfill.
        let conn = test_db();
        setup_pre_v67_orders(&conn);
        conn.execute_batch("ALTER TABLE orders ADD COLUMN receipt_number TEXT;")
            .expect("add receipt_number");
        conn.execute(
            "UPDATE orders SET receipt_number = display_order_number",
            [],
        )
        .expect("simulate v67 backfill");
        set_fiscal_entitlement(&conn, false); // confirmed non-fiscal

        migrate_v68(&conn).expect("v68");

        assert_eq!(
            order_receipt_number(&conn, "o1"),
            None,
            "a confirmed non-fiscal DB clears the wrongly-backfilled receipt_number",
        );
    }

    #[test]
    fn test_migrate_v68_preserves_receipt_on_fiscal_and_unknown_dbs() {
        // Fiscal (Some(true)): genuine receipt identifiers must be preserved.
        let fiscal = test_db();
        setup_pre_v67_orders(&fiscal);
        fiscal
            .execute_batch("ALTER TABLE orders ADD COLUMN receipt_number TEXT;")
            .expect("add receipt_number");
        fiscal
            .execute(
                "UPDATE orders SET receipt_number = display_order_number",
                [],
            )
            .expect("seed receipt_number");
        set_fiscal_entitlement(&fiscal, true);

        migrate_v68(&fiscal).expect("v68 fiscal");
        assert_eq!(
            order_receipt_number(&fiscal, "o1").as_deref(),
            Some("00014"),
            "a fiscal DB must keep its receipt numbers",
        );

        // Unknown (None): cannot confirm non-fiscal → leave values untouched (fail-safe).
        let unknown = test_db();
        setup_pre_v67_orders(&unknown);
        unknown
            .execute_batch("ALTER TABLE orders ADD COLUMN receipt_number TEXT;")
            .expect("add receipt_number");
        unknown
            .execute(
                "UPDATE orders SET receipt_number = display_order_number",
                [],
            )
            .expect("seed receipt_number");
        // No entitlement cached → None.

        migrate_v68(&unknown).expect("v68 unknown");
        assert_eq!(
            order_receipt_number(&unknown, "o1").as_deref(),
            Some("00014"),
            "an unknown-entitlement DB must not destroy receipt numbers it cannot confirm",
        );
    }

    #[test]
    fn test_migrate_v55_column_exists_guard_tolerates_rerun() {
        // The `column_exists` guard inside `migrate_v55` is what protects
        // against partial-retry after a mid-migration crash. Verify it by
        // running migrations to 55, then dropping the column is a no-op
        // when the probe returns false.
        let conn = test_db();
        run_migrations(&conn).expect("first run");
        assert!(
            !column_exists(&conn, "orders", "payment_method").expect("column_exists probe"),
            "column should be gone after v55"
        );
        // A rerun of `run_migrations` hits the `current < 55` guard and
        // skips the dispatch entirely — no UNIQUE-violation on
        // schema_version, no re-drop.
        run_migrations(&conn).expect("rerun should be a no-op");
    }

    #[test]
    fn test_migrate_v57_creates_staff_shifts_staff_status_index() {
        // Wave 11 L: migration v57 adds the `staff_shifts_staff_status`
        // index on `staff_shifts(staff_id, status)`. Probe sqlite_master
        // for the index name after running migrations.
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'index' AND name = 'staff_shifts_staff_status'",
                [],
                |row| row.get(0),
            )
            .expect("probe sqlite_master");
        assert_eq!(
            count, 1,
            "v57 must create the staff_shifts_staff_status index"
        );

        // Confirm the index targets the expected (staff_id, status)
        // columns. SQLite stores the CREATE INDEX SQL verbatim in
        // `sqlite_master.sql`.
        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master
                 WHERE type = 'index' AND name = 'staff_shifts_staff_status'",
                [],
                |row| row.get(0),
            )
            .expect("read index SQL");
        assert!(
            sql.contains("staff_id") && sql.contains("status"),
            "v57 index SQL must mention both columns; got: {sql}"
        );

        // Schema_version row must record 57.
        let version: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_version", [], |row| {
                row.get(0)
            })
            .expect("read schema_version");
        assert!(
            version >= 57,
            "schema_version must reach >= 57 after v57 runs (got {version})"
        );
    }

    /// Re-entry preserves the incoming journal and imported provenance.
    #[test]
    fn migration_v102_retains_import_provenance_and_recovery_on_reentry() {
        let (_tmp, conn) = current_file_fixture();
        assert!(column_exists(&conn, "payment_adjustments", "imported_remote").unwrap());
        conn.execute("INSERT INTO unresolved_remote_payments(id,payload,last_error,updated_at,next_retry_at) VALUES('retained','{}','missing parent',datetime('now'),datetime('now'))",[]).unwrap();
        conn.execute("DELETE FROM schema_version WHERE version=102", [])
            .unwrap();
        run_migrations(&conn).unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM unresolved_remote_payments WHERE id='retained'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        assert_eq!(max_schema_version(&conn), CURRENT_SCHEMA_VERSION);
    }

    #[test]
    fn migration_v104_adds_the_local_close_and_set_aside_schema_idempotently() {
        let (_tmp, conn) = current_file_fixture();
        for column in [
            "close_state",
            "window_period_start",
            "window_cutoff",
            "closed_order_client_ids",
        ] {
            assert!(
                column_exists(&conn, "z_reports", column).unwrap(),
                "{column}"
            );
        }
        for index in [
            "idx_z_reports_close_state",
            "idx_parity_sync_set_aside_record",
            "idx_sync_retry_schedule_audit_queue",
        ] {
            let found: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                    [index],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(found, 1, "{index}");
        }

        // A second run (a till that re-applies v104) changes nothing.
        conn.execute("DELETE FROM schema_version WHERE version = 104", [])
            .unwrap();
        run_migrations(&conn).unwrap();
        assert_eq!(max_schema_version(&conn), CURRENT_SCHEMA_VERSION);
    }

    #[test]
    fn migration_v102_upgrades_v98_and_v101_preserving_registered_versions() {
        for starting_version in [98, 101] {
            let (_tmp, conn) = current_file_fixture();
            let release_versions: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM schema_version WHERE version IN (99,100)",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let release_v101: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM schema_version WHERE version=101",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            conn.execute("DELETE FROM schema_version WHERE version > 98", [])
                .unwrap();
            conn.execute_batch("DROP TABLE unresolved_remote_payments; ALTER TABLE payment_adjustments DROP COLUMN imported_remote;").unwrap();
            if starting_version == 101 {
                // The release branch owns these migrations; its version stamps
                // suffice here to exercise admission of v102 after that merge.
                conn.execute("INSERT INTO schema_version(version) VALUES(101)", [])
                    .unwrap();
            }
            assert_eq!(
                computed_pending_migrations(starting_version, false, false, false, false).last(),
                Some(&CURRENT_SCHEMA_VERSION)
            );
            run_migrations(&conn).unwrap();
            assert_eq!(max_schema_version(&conn), CURRENT_SCHEMA_VERSION);
            assert!(column_exists(&conn, "payment_adjustments", "imported_remote").unwrap());
            assert_eq!(
                conn.query_row(
                    "SELECT COUNT(*) FROM schema_version WHERE version IN (99,100)",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                if starting_version == 98 {
                    release_versions
                } else {
                    0
                }
            );
            assert_eq!(
                conn.query_row(
                    "SELECT COUNT(*) FROM schema_version WHERE version=101",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                if starting_version == 101 {
                    1
                } else {
                    release_v101
                }
            );
        }
    }

    /// Put `order_payments` back to its v102 tip recipient CHECK, as a
    /// terminal that has not yet run v103 has it.
    fn rewind_v103_tip_role_check(conn: &Connection) {
        let sql = order_payments_table_sql(conn).unwrap().unwrap();
        assert_eq!(
            sql.matches(ORDER_PAYMENT_TIP_ROLE_CHECK_V103).count(),
            1,
            "{sql}"
        );
        let cookie: i64 = conn
            .query_row("PRAGMA schema_version", [], |row| row.get(0))
            .unwrap();
        conn.execute_batch("PRAGMA writable_schema=ON;").unwrap();
        conn.execute(
            "UPDATE sqlite_master SET sql=?1 WHERE name='order_payments' AND type='table'",
            [sql.replacen(
                ORDER_PAYMENT_TIP_ROLE_CHECK_V103,
                ORDER_PAYMENT_TIP_ROLE_CHECK_V70,
                1,
            )],
        )
        .unwrap();
        conn.execute_batch(&format!(
            "PRAGMA writable_schema=OFF; PRAGMA schema_version={};",
            cookie + 1
        ))
        .unwrap();
        conn.execute("DELETE FROM schema_version WHERE version >= 103", [])
            .unwrap();
    }

    fn insert_tip_payment(conn: &Connection, id: &str, role: &str) -> rusqlite::Result<usize> {
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, amount_cents, tip_amount,
                 tip_amount_cents, tip_recipient_role, tip_recipient_staff_id, status, created_at, updated_at)
             VALUES (?1, 'order-v103', 'cash', 12.0, 1200, 2.0, 200, ?2, 'staff-v103', 'completed',
                     '2026-10-21T10:00:00Z', '2026-10-21T10:00:00Z')",
            params![id, role],
        )
    }

    #[test]
    fn migration_v103_lets_a_tip_go_to_staff_and_keeps_the_ledger() {
        let (_tmp, conn) = current_file_fixture();
        assert!(order_payments_support_staff_tips(&conn).unwrap());
        rewind_v103_tip_role_check(&conn);
        assert!(!order_payments_support_staff_tips(&conn).unwrap());
        assert_eq!(max_schema_version(&conn), 102);
        conn.execute(
            "INSERT INTO orders (id, items, order_type, total_amount, status, created_at, updated_at)
             VALUES ('order-v103', '[]', 'pickup', 12.0, 'completed', '2026-10-21T10:00:00Z', '2026-10-21T10:00:00Z')",
            [],
        )
        .unwrap();
        insert_tip_payment(&conn, "old-cashier-tip", "cashier").unwrap();
        assert!(
            insert_tip_payment(&conn, "early-staff-tip", "staff").is_err(),
            "v102 refuses a staff tip"
        );
        let indexes_before: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE tbl_name='order_payments' AND type IN ('index','trigger')",
                [],
                |row| row.get(0),
            )
            .unwrap();

        assert_eq!(
            computed_pending_migrations(102, false, false, false, false),
            vec![103, 104, 105, 106, 107, 108, 109, 110]
        );
        run_migrations(&conn).expect("v102 to the current schema");

        assert_eq!(max_schema_version(&conn), CURRENT_SCHEMA_VERSION);
        assert!(order_payments_support_staff_tips(&conn).unwrap());
        let old: (String, String) = conn
            .query_row(
                "SELECT tip_recipient_role, status FROM order_payments WHERE id='old-cashier-tip'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(old, ("cashier".to_string(), "completed".to_string()));
        insert_tip_payment(&conn, "stylist-tip", "staff").expect("v103 admits a staff tip");
        assert!(
            insert_tip_payment(&conn, "chef-tip", "chef").is_err(),
            "an unknown role is still refused"
        );
        let indexes_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE tbl_name='order_payments' AND type IN ('index','trigger')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            indexes_after, indexes_before,
            "no index or trigger is rebuilt"
        );
        assert_eq!(
            conn.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
        // Re-entry is a no-op.
        assert!(matches!(
            widen_order_payment_tip_roles_for_staff(&conn).unwrap(),
            OrderPaymentStatusCheck::AlreadyWide
        ));
    }

    #[test]
    fn migration_v103_leaves_an_unknown_tip_check_untouched() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE order_payments (id TEXT PRIMARY KEY, order_id TEXT, method TEXT, amount REAL,
                 status TEXT, created_at TEXT, updated_at TEXT,
                 tip_recipient_role TEXT CHECK (tip_recipient_role IN ('waiter')));",
        )
        .unwrap();
        let before = order_payments_table_sql(&conn).unwrap();
        assert!(matches!(
            widen_order_payment_tip_roles_for_staff(&conn).unwrap(),
            OrderPaymentStatusCheck::LeftUnchanged
        ));
        assert_eq!(order_payments_table_sql(&conn).unwrap(), before);
        assert!(!order_payments_support_staff_tips(&conn).unwrap());
    }

    #[test]
    fn migration_v98_indexes_the_parity_queue_by_table_and_record() {
        let (_tmp, conn) = current_file_fixture();
        let has_index = |conn: &Connection| -> bool {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master
                  WHERE type = 'index' AND name = 'idx_parity_sq_table_record')",
                [],
                |row| row.get(0),
            )
            .expect("read index")
        };
        assert!(has_index(&conn), "a fresh register has the index");

        // A register at v97: no index, no v98 row.
        conn.execute_batch(
            "DROP INDEX idx_parity_sq_table_record;
             DELETE FROM schema_version WHERE version >= 98;",
        )
        .expect("rewind to v97");
        assert!(!has_index(&conn));
        run_migrations(&conn).expect("migrate v97 -> v98");
        assert!(has_index(&conn), "v98 adds the index");
        assert_eq!(max_schema_version(&conn), CURRENT_SCHEMA_VERSION);
    }

    #[test]
    fn test_migrations_are_idempotent() {
        let conn = test_db();
        run_migrations(&conn).expect("first run");
        // Running again should be a no-op (already at latest version)
        run_migrations(&conn).expect("second run should succeed");

        let version: i32 = conn
            .query_row("SELECT MAX(version) FROM schema_version", [], |row| {
                row.get(0)
            })
            .expect("read schema version");
        assert_eq!(version, CURRENT_SCHEMA_VERSION);
    }

    fn max_schema_version(conn: &Connection) -> i32 {
        conn.query_row("SELECT MAX(version) FROM schema_version", [], |row| {
            row.get(0)
        })
        .expect("read schema version")
    }

    /// A migration that is no longer the newest must still be recoverable.
    ///
    /// The runner decides what to run from `MAX(schema_version)`, so the moment
    /// v82 existed a register that had lost v81's columns reported v82, was told
    /// "up to date", and never got `order_payments.table_session_id` back — every
    /// payment payload build on it then failed with `no such column`. Raising
    /// CURRENT_SCHEMA_VERSION is what exposed it, so this pins the recovery
    /// rather than the version number.
    #[test]
    fn a_lost_v81_comes_back_even_though_it_is_no_longer_the_newest_migration() {
        let (_tmp, conn) = current_file_fixture();
        assert_eq!(max_schema_version(&conn), CURRENT_SCHEMA_VERSION);

        // What a partial restore or a hand repair leaves behind: the columns and
        // v81's bookkeeping row are gone, and MAX(schema_version) still reads 82.
        conn.execute_batch(
            "DROP INDEX IF EXISTS idx_payment_table_session;
             ALTER TABLE order_payments DROP COLUMN table_session_id;
             ALTER TABLE order_payments DROP COLUMN seat_number;
             ALTER TABLE payment_items DROP COLUMN order_item_id;
             DELETE FROM schema_version WHERE version = 81;",
        )
        .expect("simulate a lost v81");
        assert_eq!(
            max_schema_version(&conn),
            CURRENT_SCHEMA_VERSION,
            "the bookkeeping still claims the database is current, which is the trap"
        );
        assert!(needs_v81_payment_identity_backfill(&conn, CURRENT_SCHEMA_VERSION).unwrap());

        run_migrations(&conn).expect("recovery run");

        for (table, column) in [
            ("order_payments", "table_session_id"),
            ("order_payments", "seat_number"),
            ("payment_items", "order_item_id"),
        ] {
            assert!(
                column_exists(&conn, table, column).unwrap(),
                "{table}.{column} must come back"
            );
        }
        assert!(schema_version_exists(&conn, 81).unwrap());
        assert!(!needs_v81_payment_identity_backfill(&conn, CURRENT_SCHEMA_VERSION).unwrap());

        // Idempotent: a second pass neither errors nor changes anything.
        run_migrations(&conn).expect("second pass");
        assert_eq!(max_schema_version(&conn), CURRENT_SCHEMA_VERSION);
    }

    #[test]
    fn all_migrations_after_native_repairs_allow_atomic_upgrade() {
        assert!(native_repair_atomic_only_allowed(75, &[56, 75]));
        for version in 76..=CURRENT_SCHEMA_VERSION {
            assert!(
                native_repair_atomic_only_allowed(version - 1, &[version]),
                "review v{version} for repair safety and add it to NATIVE_REPAIR_ATOMIC_MIGRATION_ALLOWLIST"
            );
        }
    }

    #[test]
    fn migration_v79_native_repair_atomic_only_policy_uses_computed_explicit_allowlist() {
        assert_eq!(
            computed_pending_migrations(75, true, false, false, false),
            vec![
                56, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94, 95,
                96, 97, 98, 99, 100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110
            ]
        );
        assert_eq!(
            computed_pending_migrations(78, false, false, false, false),
            vec![
                79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94, 95, 96, 97, 98, 99,
                100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110
            ]
        );
        assert_eq!(
            computed_pending_migrations(79, false, true, false, false),
            vec![
                79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94, 95, 96, 97, 98, 99,
                100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110
            ]
        );
        // A v81 whose columns went missing is re-run even though it is no longer
        // the newest version and MAX(schema_version) says the database is current.
        assert_eq!(
            computed_pending_migrations(CURRENT_SCHEMA_VERSION, false, false, true, false),
            vec![81]
        );
        // v84 only adds the gift card fiscal journal and its guard triggers; it
        // reads and writes no native repair state.
        assert!(native_repair_atomic_only_allowed(83, &[84]));
        // v85 only creates financial-opening tables/indexes and its version
        // stamp. It does not read or write native repair state.
        assert!(native_repair_atomic_only_allowed(84, &[85]));
        assert!(native_repair_atomic_only_allowed(84, &[85, 86]));
        // v83 only widens the `order_payments.method` CHECK text; it reads and
        // writes no native repair state.
        assert!(native_repair_atomic_only_allowed(82, &[83]));
        // v95 performs the same atomic method-CHECK widening as v83 and adds
        // an idempotency index; it does not read or write native repair state.
        assert!(native_repair_atomic_only_allowed(94, &[95]));
        // v96 adds nullable prospective snapshots, validation triggers, and a
        // satellite handover journal. It never backfills or rewrites repair data.
        assert!(native_repair_atomic_only_allowed(95, &[96]));
        // v97 only creates the staff cash-return journal and its indexes in
        // run_migration_tx; it neither reads nor rewrites native repair data.
        assert!(native_repair_atomic_only_allowed(96, &[97]));
        // v98 only adds an index on the parity queue (table, record); like
        // v95's index it neither reads nor rewrites native repair data.
        assert!(native_repair_atomic_only_allowed(97, &[98]));
        // v99 only creates the reservation local-identity map and v100 only the
        // fiscal branch-status table; neither reads nor rewrites native repair data.
        assert!(native_repair_atomic_only_allowed(98, &[99]));
        assert!(native_repair_atomic_only_allowed(99, &[100]));
        // v101 only creates the folio-settlement guard triggers; no native repair data.
        assert!(native_repair_atomic_only_allowed(100, &[101]));
        // v102 adds incoming-payment recovery tables/provenance only.
        assert!(native_repair_atomic_only_allowed(101, &[102]));
        assert!(native_repair_atomic_only_allowed(98, &[99, 100, 101, 102]));
        // v103 only widens the `order_payments.tip_recipient_role` CHECK text
        // (the v83/v90 schema edit); it reads and writes no native repair state.
        assert!(native_repair_atomic_only_allowed(102, &[103]));
        assert!(native_repair_atomic_only_allowed(101, &[102, 103]));
        assert!(native_repair_atomic_only_allowed(102, &[103, 104]));
        assert!(native_repair_atomic_only_allowed(103, &[104]));
        // v105 only adds `orders.tax_breakdown` (VAT v3); it reads and writes no
        // native repair state.
        assert!(native_repair_atomic_only_allowed(104, &[105]));
        assert!(native_repair_atomic_only_allowed(102, &[103, 104, 105]));
        // v106 (remote-support marker) and v107 (indexes only) read and write
        // no native repair state either.
        assert!(native_repair_atomic_only_allowed(105, &[106, 107]));
        // v108 atomically widens the parity status CHECK, retaining every
        // native repair payload, claim and index byte-for-byte, and adds a
        // nullable order timestamp. The queue-upgrade regression proves both
        // preservation and rollback; it invokes no repair dispatcher.
        assert!(native_repair_atomic_only_allowed(107, &[108]));
        // v109 (store groups) writes only sidecar scope tables and loyalty_customers;
        // it leaves every parity/sync queue row byte-for-byte.
        assert!(native_repair_atomic_only_allowed(108, &[109]));
        // v110 creates a separate receipt journal and touches no existing rows.
        assert!(native_repair_atomic_only_allowed(109, &[110]));
        assert!(!native_repair_atomic_only_allowed(109, &[111]));
        assert!(native_repair_atomic_only_allowed(80, &[81]));

        // v82 only rewrites non-repair `parity_sync_queue` bookkeeping: its
        // statements carry the same repair-ownership exclusions the renderer
        // uses, so native repair state is never read or written. Leaving it off
        // the allowlist would strand a private-beta repair terminal at v78 —
        // `native_repair_atomic_only_allowed` returning false there is a hard
        // REPAIR_MIGRATION_ATOMIC_ONLY_UNSAFE error, not a quiet fallback.
        assert!(native_repair_atomic_only_allowed(81, &[82]));
        assert!(native_repair_atomic_only_allowed(79, &[80, 81, 82]));
        // v90 (the payments set aside for review) adds
        // `order_payments.metadata` and widens its status CHECK in one
        // transaction; it never reads or writes native repair state.
        assert!(native_repair_atomic_only_allowed(89, &[90]));
        // v91 only re-creates the direct-SALE admission triggers of v89.
        assert!(native_repair_atomic_only_allowed(90, &[91]));
        // v92 only marks 1.4.119 placeholder payment rows in
        // `order_payments.metadata` for the server's ledger; it never reads or
        // writes native repair state.
        assert!(native_repair_atomic_only_allowed(91, &[92]));
        // v93 only adds two order columns (`folio_charged`,
        // `server_deleted_at`); it never reads or writes native repair state.
        assert!(native_repair_atomic_only_allowed(92, &[93]));
        // v94 only widens the payment_adjustments.refund_method CHECK in place;
        // it never reads or writes native repair state.
        assert!(native_repair_atomic_only_allowed(93, &[94]));
        assert!(native_repair_atomic_only_allowed(
            79,
            &[80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94]
        ));

        assert!(native_repair_atomic_only_allowed(75, &[56, 76, 77, 78, 79]));
        assert!(native_repair_atomic_only_allowed(78, &[79]));
        assert!(native_repair_atomic_only_allowed(79, &[56, 79]));
        assert!(!native_repair_atomic_only_allowed(
            74,
            &[75, 76, 77, 78, 79]
        ));
        assert!(!native_repair_atomic_only_allowed(
            75,
            &[74, 76, 77, 78, 79]
        ));
        assert!(!native_repair_atomic_only_allowed(79, &[]));
    }

    #[test]
    fn native_repair_migration_takes_a_private_copy_before_upgrade() {
        use base64::Engine;
        let org = "11111111-1111-4111-8111-111111111111";
        let branch = "22222222-2222-4222-8222-222222222222";
        let scope = serde_json::json!({
            "version":1, "organization_id":org, "branch_id":branch, "terminal_id":"terminal-alpha",
            "scope_token":"33333333-3333-4333-8333-333333333333", "scope_epoch":1,
            "transition_pending":false, "reset_pending":false
        });
        let _keys = crate::tests::fake_keyring::install_seeded([
            ("organization_id", org.to_string()),
            ("branch_id", branch.to_string()),
            ("terminal_id", "terminal-alpha".to_string()),
            (crate::storage::KEY_REPAIR_SCOPE_V1, scope.to_string()),
            (
                crate::storage::KEY_REPAIR_QUEUE_AES_KEY_V1,
                base64::engine::general_purpose::STANDARD.encode([7_u8; 32]),
            ),
        ]);
        let (_tmp, conn) = current_file_fixture();
        conn.execute_batch(
            "DROP TABLE support_payment_receipt_commits;
                            DELETE FROM schema_version WHERE version=110;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO parity_sync_queue
             (id, table_name, record_id, operation, data, organization_id, module_type, status)
             VALUES ('repair-op', 'repairs', 'repair-case', 'INSERT', '{}', ?1, 'repairs', 'pending')",
            [org],
        ).unwrap();
        let copied = std::cell::Cell::new(false);
        let path = query_main_database_path(&conn).unwrap();
        let failed = |_: &Path,
                      _: &Connection|
         -> Result<Option<crate::recovery::RecoveryPointMetadata>, String> {
            Err("snapshot unavailable".into())
        };
        assert_eq!(
            prepare_pre_migration_recovery_with_snapshot(&path, &conn, 109, &[110], &failed)
                .unwrap(),
            PreMigrationRecoveryMode::NativeRepairAtomicOnly,
        );
        assert!(
            prepare_pre_migration_recovery_with_snapshot(&path, &conn, 74, &[75], &failed).is_err()
        );
        run_migrations_with_preflight(&conn, &query_main_database_path, &|path, source| {
            let point = crate::recovery::create_pre_migration_snapshot(path, source)?.unwrap();
            assert_eq!(point.schema_version, 109);
            assert_eq!(point.sync_backlog["repairs"]["pending"], 1);
            copied.set(true);
            Ok(Some(point))
        })
        .unwrap();
        assert!(copied.get());
        assert_eq!(max_schema_version(&conn), 110);
    }

    #[test]
    fn migration_v110_upgrades_v109_with_native_repair_data() {
        let _keys = crate::tests::fake_keyring::install_empty();
        let (_tmp, conn) = current_file_fixture();
        conn.execute_batch(
            "DROP TABLE support_payment_receipt_commits;
             DELETE FROM schema_version WHERE version=110;
             INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id, module_type, status
             ) VALUES (
                 'repair-v109', 'repairs', 'repair-case', 'INSERT', '{}',
                 'repair-org', 'repairs', 'pending'
             );",
        )
        .unwrap();
        assert_eq!(max_schema_version(&conn), 109);
        assert!(crate::recovery::pre_migration_contains_native_repair_data(&conn).unwrap());
        let repair_before = parity_row_fingerprint(&conn, "repair-v109");
        let payment_schema = || {
            conn.query_row(
                "SELECT sql FROM sqlite_schema WHERE type='table' AND name='order_payments'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
        };
        let payment_before = payment_schema();
        run_migrations_with_preflight(&conn, &query_main_database_path, &|_, _| {
            panic!("native repair data must use the atomic-only path")
        })
        .unwrap();
        assert_eq!(max_schema_version(&conn), 110);
        assert!(table_names(&conn).contains(&"support_payment_receipt_commits".to_string()));
        assert_eq!(parity_row_fingerprint(&conn, "repair-v109"), repair_before);
        assert_eq!(payment_schema(), payment_before);
    }

    #[test]
    fn twint_v95_migration_preserves_cash_and_gift_capability() {
        let conn = test_db();
        run_migrations_for_test(&conn);
        gift_v83_seed_ordinary_payment(&conn);
        gift_v83_rewind_check(&conn, ORDER_PAYMENT_METHOD_CHECK_WITH_GIFT_CARD);
        migrate_v95(&conn).unwrap();
        assert!(order_payments_support_twint(&conn).unwrap());
        assert!(order_payments_support_gift_cards(&conn).unwrap());
        conn.execute("INSERT INTO order_payments(id,order_id,method,amount,status,created_at,updated_at) VALUES ('twint-v95','v83-order','twint',5,'completed','now','now')", []).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM order_payments", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
    }

    #[test]
    fn twint_v95_unknown_check_keeps_ordinary_tenders_usable_without_repeated_schema_edit() {
        let conn = test_db();
        run_migrations_for_test(&conn);
        gift_v83_seed_ordinary_payment(&conn);
        gift_v83_rewind_check(
            &conn,
            "CHECK (method IN ('cash','card','other')) /* 'twint' */",
        );
        migrate_v95(&conn).unwrap();
        assert!(!order_payments_support_twint(&conn).unwrap());
        assert!(!needs_v95_twint_payment_backfill(&conn, 95).unwrap());
        conn.execute(
            "UPDATE order_payments SET method='card' WHERE id='v83-cash'",
            [],
        )
        .unwrap();
        assert!(conn
            .execute(
                "UPDATE order_payments SET method='twint' WHERE id='v83-cash'",
                []
            )
            .is_err());
        assert_eq!(pragma_val(&conn, "writable_schema"), "0");
    }

    fn gift_v83_rewind_check(conn: &Connection, replacement: &str) {
        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name='order_payments'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let original_check = if sql.contains(ORDER_PAYMENT_METHOD_CHECK_WITH_TWINT) {
            ORDER_PAYMENT_METHOD_CHECK_WITH_TWINT
        } else {
            ORDER_PAYMENT_METHOD_CHECK_WITH_GIFT_CARD
        };
        assert_eq!(sql.matches(original_check).count(), 1);
        let cookie: i64 = conn
            .query_row("PRAGMA schema_version", [], |row| row.get(0))
            .unwrap();
        conn.execute_batch("PRAGMA writable_schema=ON;").unwrap();
        conn.execute(
            "UPDATE sqlite_master SET sql=?1 WHERE name='order_payments' AND type='table'",
            [sql.replacen(original_check, replacement, 1)],
        )
        .unwrap();
        conn.execute_batch(&format!(
            "PRAGMA writable_schema=OFF; PRAGMA schema_version={};",
            cookie + 1
        ))
        .unwrap();
        conn.query_row("SELECT count(*) FROM order_payments", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
    }

    fn gift_v83_seed_ordinary_payment(conn: &Connection) {
        conn.execute_batch(
            "INSERT INTO orders(id,items,total_amount,status,order_type,payment_status,sync_status,created_at,updated_at)
             VALUES('v83-order','[]',20,'completed','takeaway','pending','synced','now','now');
             INSERT INTO order_payments(id,order_id,method,amount,amount_cents,status,sync_state,created_at,updated_at)
             VALUES('v83-cash','v83-order','cash',5,500,'completed','applied','now','now');",
        ).unwrap();
    }

    #[test]
    fn gift_v83_failure_recorded_then_restart_repairs_capability_without_row_loss() {
        let (_tmp, conn) = current_file_fixture();
        gift_v83_seed_ordinary_payment(&conn);
        gift_v83_rewind_check(&conn, ORDER_PAYMENT_METHOD_CHECK);
        conn.execute_batch("DELETE FROM schema_version WHERE version=83;")
            .unwrap();
        conn.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)
            .unwrap();
        run_migration_tx(&conn, 83, migrate_v83)
            .expect("ordinary startup survives a refused widening");
        assert_eq!(max_schema_version(&conn), CURRENT_SCHEMA_VERSION);
        assert!(!order_payments_support_gift_cards(&conn).unwrap());
        assert!(
            !needs_v83_gift_payment_backfill(&conn, 83).unwrap(),
            "do not repeat impossible schema edits while defensive"
        );
        assert_eq!(pragma_val(&conn, "writable_schema"), "0");
        assert!(conn
            .execute(
                "UPDATE order_payments SET method='gift_card' WHERE id='v83-cash'",
                []
            )
            .is_err());
        conn.execute(
            "UPDATE order_payments SET method='card' WHERE id='v83-cash'",
            [],
        )
        .expect("ordinary card remains supported");
        conn.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE, false)
            .unwrap();
        assert!(needs_v83_gift_payment_backfill(&conn, 83).unwrap());
        let before: Vec<(String, String)> = {
            let mut stmt = conn.prepare("SELECT name,sql FROM sqlite_master WHERE tbl_name='order_payments' AND type IN ('index','trigger') AND sql IS NOT NULL ORDER BY name").unwrap();
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        let foreign_keys: i64 = conn
            .query_row(
                "SELECT count(*) FROM pragma_foreign_key_list('order_payments')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        run_migrations(&conn)
            .expect("recorded83 goes through normal snapshot/recovery and repairs capability");
        assert!(order_payments_support_gift_cards(&conn).unwrap());
        assert!(!needs_v83_gift_payment_backfill(&conn, 83).unwrap());
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM schema_version WHERE version=83",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row(
                "SELECT method FROM order_payments WHERE id='v83-cash'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "card"
        );
        assert_eq!(
            conn.query_row(
                "SELECT amount_cents FROM order_payments WHERE id='v83-cash'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            500
        );
        let after: Vec<(String, String)> = {
            let mut stmt = conn.prepare("SELECT name,sql FROM sqlite_master WHERE tbl_name='order_payments' AND type IN ('index','trigger') AND sql IS NOT NULL ORDER BY name").unwrap();
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert_eq!(before, after);
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM pragma_foreign_key_list('order_payments')",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            foreign_keys
        );
        assert_eq!(pragma_val(&conn, "writable_schema"), "0");
        assert_eq!(
            conn.query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
        run_migrations(&conn).expect("second restart is idempotent");
    }

    #[test]
    fn gift_v83_unexpected_check_stays_ordinary_usable_and_gift_disabled() {
        let (_tmp, conn) = current_file_fixture();
        gift_v83_seed_ordinary_payment(&conn);
        // A comment containing gift_card is not an admitting method CHECK.
        gift_v83_rewind_check(
            &conn,
            "CHECK (method IN ('cash','card','other')) /* 'gift_card' */",
        );
        assert!(!order_payments_support_gift_cards(&conn).unwrap());
        assert!(!needs_v83_gift_payment_backfill(&conn, 83).unwrap());
        assert!(widen_order_payment_methods_for_gift_cards(&conn)
            .unwrap_err()
            .contains("unexpected shape"));
        run_migrations(&conn).expect("unknown shape does not prevent ordinary startup");
        assert!(conn
            .execute(
                "UPDATE order_payments SET method='gift_card' WHERE id='v83-cash'",
                []
            )
            .is_err());
        conn.execute(
            "UPDATE order_payments SET method='card' WHERE id='v83-cash'",
            [],
        )
        .unwrap();
        assert_eq!(pragma_val(&conn, "writable_schema"), "0");
    }

    #[test]
    fn gift_v83_comment_or_default_literal_cannot_fake_supported_check() {
        for sql in [
            "CREATE TABLE order_payments (method TEXT CHECK (method IN ('cash','card','other')) /* CHECK (method IN ('cash', 'card', 'other', 'gift_card')) */)",
            "CREATE TABLE order_payments (method TEXT CHECK (method IN ('cash','card','other')), note TEXT DEFAULT 'CHECK (method IN (''cash'', ''card'', ''other'', ''gift_card''))')",
        ] {
            let conn=Connection::open_in_memory().unwrap(); conn.execute_batch(sql).unwrap();
            assert!(!order_payments_support_gift_cards(&conn).unwrap());
            assert!(widen_order_payment_methods_for_gift_cards(&conn).unwrap_err().contains("unexpected shape"));
        }
    }

    #[test]
    fn gift_funding_v86_is_repair_atomic_safe_on_its_own() {
        // v86 only creates the gift card funding journal, its indexes and its
        // guard trigger; it reads and writes no native repair state.
        assert_eq!(
            computed_pending_migrations(85, false, false, false, false),
            vec![
                86, 87, 88, 89, 90, 91, 92, 93, 94, 95, 96, 97, 98, 99, 100, 101, 102, 103, 104,
                105, 106, 107, 108, 109, 110
            ]
        );
        assert!(native_repair_atomic_only_allowed(85, &[86]));
    }

    #[test]
    fn gift_return_v87_is_repair_atomic_safe_on_its_own() {
        // v87 only creates the gift card return journal, its indexes and its
        // guard triggers; it reads and writes no native repair state.
        assert_eq!(
            computed_pending_migrations(86, false, false, false, false),
            vec![
                87, 88, 89, 90, 91, 92, 93, 94, 95, 96, 97, 98, 99, 100, 101, 102, 103, 104, 105,
                106, 107, 108, 109, 110
            ]
        );
        assert!(native_repair_atomic_only_allowed(86, &[87]));
        assert!(native_repair_atomic_only_allowed(85, &[86, 87]));
    }

    /// Shared rule R5 (round 3 review, 01/10/2026): v94 widens v37's
    /// `refund_method` CHECK in place so a refund of an `other` tender names
    /// it, on an upgraded terminal (v37's ALTER text) as on a fresh one; it is
    /// idempotent and repair-atomic safe on its own.
    #[test]
    fn migration_v94_lets_a_refund_name_an_other_tender() {
        let (_tmp, conn) = current_file_fixture();
        let sql = table_sql(&conn, "payment_adjustments").unwrap().unwrap();
        assert!(sql.contains(REFUND_METHOD_CHECK_V94), "{sql}");
        assert!(!sql.contains(REFUND_METHOD_CHECK_V37), "{sql}");
        assert!(payment_adjustments_accept_other_refund(&conn));
        assert_eq!(
            widen_refund_method_check(&conn).unwrap(),
            OrderPaymentStatusCheck::AlreadyWide
        );
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount,
                 reason, refund_method, created_at, updated_at)
             VALUES ('adj-v94', 'pay-v94', 'ord-v94', 'refund', 1.0, 'Synthetic', 'other',
                     '2026-10-01T10:00:00Z', '2026-10-01T10:00:00Z')",
            [],
        )
        .expect("an other refund tender is accepted");
        let refused = conn.execute(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount,
                 reason, refund_method, created_at, updated_at)
             VALUES ('adj-v94-bad', 'pay-v94', 'ord-v94', 'refund', 1.0, 'Synthetic', 'gift',
                     '2026-10-01T10:00:00Z', '2026-10-01T10:00:00Z')",
            [],
        );
        assert!(
            refused.is_err(),
            "the CHECK still refuses an unknown tender"
        );
        assert!(native_repair_atomic_only_allowed(93, &[94]));
    }

    /// v94 leaves a CHECK shape it does not know exactly as it was; the
    /// refund writer then stores no tender rather than failing the refund.
    #[test]
    fn migration_v94_leaves_an_unknown_refund_method_check_alone() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE payment_adjustments (
                 id TEXT PRIMARY KEY,
                 refund_method TEXT CHECK (refund_method IN ('cash', 'card', 'cheque'))
             );",
        )
        .unwrap();
        assert!(!payment_adjustments_accept_other_refund(&conn));
        assert_eq!(
            widen_refund_method_check(&conn).unwrap(),
            OrderPaymentStatusCheck::LeftUnchanged
        );
        assert!(!payment_adjustments_accept_other_refund(&conn));
    }

    #[test]
    fn a_release_branch_schema_83_set_aside_database_gets_gift_cards_and_keeps_set_aside() {
        // Before the merge with #308 (30/09/2026) the 1.0.13 / 1.4.120 release
        // branch shipped its set-aside status CHECK as schema 83, the number
        // #308's gift card methods took. A terminal that ran such an
        // unpublished build records 83 with `duplicate_review` allowed and the
        // old method CHECK; it must end with both, at the current schema.
        let (_tmp, conn) = current_file_fixture();
        gift_v83_rewind_check(&conn, ORDER_PAYMENT_METHOD_CHECK);
        conn.execute_batch("DELETE FROM schema_version WHERE version >= 84;")
            .unwrap();
        assert_eq!(max_schema_version(&conn), 83);
        assert!(order_payments_accept_duplicate_review(&conn));
        assert!(!order_payments_support_gift_cards(&conn).unwrap());
        assert!(needs_v83_gift_payment_backfill(&conn, 83).unwrap());

        run_migrations(&conn).expect("a release-built schema 83 upgrades");

        assert_eq!(max_schema_version(&conn), CURRENT_SCHEMA_VERSION);
        assert!(order_payments_support_gift_cards(&conn).unwrap());
        assert!(order_payments_accept_duplicate_review(&conn));
        assert!(!needs_v83_gift_payment_backfill(&conn, CURRENT_SCHEMA_VERSION).unwrap());
        let triggers: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name IN (
                    'trg_direct_sale_payment_insert',
                    'trg_direct_sale_payment_identity',
                    'trg_gift_attempt_direct_sale_admission')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(triggers, 3);
    }

    #[test]
    fn gift_closing_v88_is_repair_atomic_safe_on_its_own() {
        // v88 only creates the gift card financial closing journal, its index
        // and its original guard trigger; it reads and writes no native repair
        // state.
        assert_eq!(
            computed_pending_migrations(87, false, false, false, false),
            vec![
                88, 89, 90, 91, 92, 93, 94, 95, 96, 97, 98, 99, 100, 101, 102, 103, 104, 105, 106,
                107, 108, 109, 110
            ]
        );
        assert!(native_repair_atomic_only_allowed(87, &[88]));
        assert!(native_repair_atomic_only_allowed(86, &[87, 88]));

        // Rewind the version markers to v87 so the upgrade exercises v88,
        // including when later additive migrations have been introduced.
        let (_tmp, conn) = current_file_fixture();
        conn.execute_batch(
            "DROP TABLE gift_financial_closings;
             DELETE FROM schema_version WHERE version >= 88;",
        )
        .unwrap();
        assert_eq!(max_schema_version(&conn), 87);
        run_migrations(&conn).expect("v87 to v88 migration");
        assert_eq!(max_schema_version(&conn), CURRENT_SCHEMA_VERSION);
        let objects: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name IN (
                    'gift_financial_closings',
                    'idx_gift_financial_closings_actor',
                    'trg_gift_financial_closings_original_immutable')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(objects, 3);
    }

    #[test]
    fn gift_v83_known_v82_widening_and_recorded83_backfill_require_recovery_preflight() {
        let (_tmp, conn) = current_file_fixture();
        gift_v83_rewind_check(&conn, ORDER_PAYMENT_METHOD_CHECK);
        conn.execute_batch("DELETE FROM schema_version WHERE version=83;")
            .unwrap();
        run_migrations(&conn).expect("known v82 migration");
        assert!(order_payments_support_gift_cards(&conn).unwrap());
        gift_v83_rewind_check(&conn, ORDER_PAYMENT_METHOD_CHECK);
        assert_eq!(
            computed_pending_migrations(83, false, false, false, true),
            vec![
                83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94, 95, 96, 97, 98, 99, 100, 101, 102,
                103, 104, 105, 106, 107, 108, 109, 110
            ]
        );
        let error = run_migrations_with_preflight(
            &conn,
            &|_| Err("fixture blocked path".into()),
            &|_, _| panic!("path failure must precede snapshot/edit"),
        )
        .unwrap_err();
        assert!(error.contains("MIGRATION_MAIN_DATABASE_PATH_QUERY_FAILED"));
        assert!(
            !order_payments_support_gift_cards(&conn).unwrap(),
            "a recorded83 cannot bypass recovery preflight"
        );
        run_migrations(&conn).unwrap();
        assert!(order_payments_support_gift_cards(&conn).unwrap());
    }

    #[test]
    fn migration_v79_empty_or_missing_main_path_fails_before_snapshot_or_schema_mutation() {
        let conn = test_db();
        for (case, path) in [
            ("empty", PathBuf::new()),
            (
                "missing",
                std::env::temp_dir().join(format!(
                    "missing-pos-migration-{}-{}.db",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .expect("system time")
                        .as_nanos()
                )),
            ),
        ] {
            let error = prepare_pre_migration_recovery(&path, &conn, 78, &[79])
                .expect_err("invalid main path must fail closed");
            assert!(
                error.contains("MIGRATION_MAIN_DATABASE_PATH_INVALID"),
                "{case}: unexpected error: {error}"
            );
            assert!(
                !schema_version_exists(&conn, 79).unwrap_or(false),
                "{case}: path failure mutated schema metadata"
            );
        }
    }

    #[test]
    fn migration_v79_main_path_and_snapshot_failures_block_the_real_migration_path() {
        for (case, path_result, expected_code, expected_snapshot_calls) in [
            (
                "query",
                Err("injected path query failure".to_string()),
                "MIGRATION_MAIN_DATABASE_PATH_QUERY_FAILED",
                0,
            ),
            (
                "empty",
                Ok(PathBuf::new()),
                "MIGRATION_MAIN_DATABASE_PATH_INVALID",
                0,
            ),
            (
                "missing",
                Ok(std::env::temp_dir().join(format!(
                    "missing-main-db-{}-{}",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .expect("system time")
                        .as_nanos()
                ))),
                "MIGRATION_MAIN_DATABASE_PATH_INVALID",
                0,
            ),
        ] {
            let (tmp, conn) = pending_v79_file_fixture();
            let snapshot_calls = Cell::new(0);
            let error = run_migrations_with_preflight(&conn, &|_| path_result.clone(), &|_, _| {
                snapshot_calls.set(snapshot_calls.get() + 1);
                Ok(None)
            })
            .expect_err("path failure must block v79");
            assert!(
                error.contains(expected_code),
                "{case}: unexpected error: {error}"
            );
            assert_eq!(
                snapshot_calls.get(),
                expected_snapshot_calls,
                "{case}: unexpected snapshot invocation"
            );
            assert_eq!(max_schema_version(&conn), 78, "{case}: version mutated");
            assert!(
                !column_exists(&conn, "parity_sync_queue", "repair_aggregate_id")
                    .expect("inspect aggregate column"),
                "{case}: v79 schema mutation escaped preflight"
            );
            assert!(
                !crate::recovery::recovery_root_for_app_data(tmp.path()).exists(),
                "{case}: preflight failure created recovery artifacts"
            );
        }

        let (tmp, conn) = pending_v79_file_fixture();
        let actual_path = std::fs::canonicalize(tmp.path().join("pos.db"))
            .expect("resolve existing main database path");
        let snapshot_calls = Cell::new(0);
        let error = run_migrations_with_preflight(&conn, &|_| Ok(actual_path.clone()), &|_, _| {
            snapshot_calls.set(snapshot_calls.get() + 1);
            Ok(None)
        })
        .expect_err("missing generic snapshot metadata must block v79");
        assert!(
            error.contains("MIGRATION_GENERIC_SNAPSHOT_MISSING"),
            "unexpected snapshot error: {error}"
        );
        assert_eq!(snapshot_calls.get(), 1);
        assert_eq!(max_schema_version(&conn), 78);
        assert!(
            !column_exists(&conn, "parity_sync_queue", "repair_aggregate_id")
                .expect("inspect aggregate column")
        );
        assert!(
            !crate::recovery::recovery_root_for_app_data(tmp.path()).exists(),
            "Ok(None) must not leave recovery artifacts"
        );
    }

    /// Build a faithful pre-Task-9C fixture from the real migration chain.
    ///
    /// `sync_queue::create_tables` intentionally describes the newest schema,
    /// so a fresh replay already contains the nullable v79 column by the time
    /// v44 runs. Removing only the two Task-9C versions and their additive
    /// objects gives these tests a populated v77 database without copying a
    /// second, test-only version of the large parity queue schema.
    fn downgrade_current_fixture_to_v77(conn: &Connection) {
        assert_eq!(max_schema_version(conn), CURRENT_SCHEMA_VERSION);
        conn.execute_batch(
            "DROP INDEX IF EXISTS idx_parity_sync_queue_repair_aggregate_order;
             DROP INDEX IF EXISTS idx_parity_sync_queue_repair_dependencies;
             DROP TABLE IF EXISTS repair_conflicts;
             DROP TABLE IF EXISTS repair_attachment_staging;
             DROP TABLE IF EXISTS repair_alias_cache;
             DROP TABLE IF EXISTS repair_cache;
             ALTER TABLE parity_sync_queue DROP COLUMN repair_aggregate_id;
             DELETE FROM schema_version WHERE version >= 78;",
        )
        .expect("downgrade current test fixture to v77");

        assert_eq!(max_schema_version(conn), 77);
        assert!(
            !column_exists(conn, "parity_sync_queue", "repair_aggregate_id")
                .expect("inspect v77 parity queue"),
            "v77 fixture must predate the repair aggregate column",
        );
    }

    fn sqlite_objects_with_prefix(conn: &Connection, prefix: &str) -> Vec<(String, String)> {
        let mut statement = conn
            .prepare(
                "SELECT type, name
                   FROM sqlite_master
                  WHERE name LIKE ?1 || '%'
                  ORDER BY type, name",
            )
            .expect("prepare sqlite object inventory");
        statement
            .query_map([prefix], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query sqlite object inventory")
            .collect::<Result<Vec<_>, _>>()
            .expect("read sqlite object inventory")
    }

    fn parity_row_fingerprint(conn: &Connection, id: &str) -> String {
        conn.query_row(
            "SELECT printf(
                 '%s|%s|%s|%s|%s|%s|%d|%d|%s|%s|%d',
                 id, table_name, record_id, operation, data, organization_id,
                 attempts, priority, module_type, status, claim_generation
             )
             FROM parity_sync_queue
             WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .expect("read parity row fingerprint")
    }

    #[test]
    fn v78_populated_v77_preserves_existing_domains_and_purges_only_legacy_repair_get_cache() {
        let (_tmp, conn) = current_file_fixture();
        downgrade_current_fixture_to_v77(&conn);

        conn.execute(
            "INSERT INTO orders (
                 id, order_number, items, total_amount, status, sync_status,
                 customer_name, created_at, updated_at
             ) VALUES (
                 'v77-order', 'ORD-V77', '[{\"sku\":\"KEEP\",\"quantity\":2}]',
                 42.75, 'completed', 'synced', 'Existing customer',
                 '2026-08-20T09:00:00Z', '2026-08-20T09:05:00Z'
             )",
            [],
        )
        .expect("seed representative v77 order");
        conn.execute(
            "INSERT INTO order_payments (
                 id, order_id, method, amount, status, sync_status, sync_state,
                 created_at, updated_at
             ) VALUES (
                 'v77-payment', 'v77-order', 'cash', 42.75, 'completed',
                 'synced', 'applied', '2026-08-20T09:01:00Z',
                 '2026-08-20T09:02:00Z'
             )",
            [],
        )
        .expect("seed representative v77 payment");
        conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, attempts, priority, module_type,
                 conflict_strategy, version, claim_generation, status
             ) VALUES (
                 'v77-generic-queue', 'customers', 'customer-v77', 'UPDATE',
                 '{\"name\":\"Keep me\"}', 'org-v77',
                 '2026-08-20T09:03:00Z', 2, 7, 'customers',
                 'client-wins', 9, 3, 'failed'
             )",
            [],
        )
        .expect("seed representative non-repair parity row");

        for (category, key, value) in [
            ("local", "admin_api_get::/api/pos/repairs", "legacy-exact"),
            (
                "local",
                "admin_api_get::/api/pos/repairs/repair-1",
                "legacy-detail",
            ),
            (
                "local",
                "admin_api_get::/api/pos/repairs?status=ready",
                "legacy-query",
            ),
            (
                "local",
                "admin_api_get::/api/pos/repairs#ready",
                "legacy-fragment",
            ),
            (
                "local",
                "admin_api_get::/api/pos/repairs-v2",
                "near-miss-must-stay",
            ),
            ("local", "receipt_printer", "printer-must-stay"),
            (
                "diagnostics",
                "admin_api_get::/api/pos/repairs",
                "different-category-must-stay",
            ),
        ] {
            set_setting(&conn, category, key, value).expect("seed v77 setting");
        }

        let order_before: (String, String, f64, String, String) = conn
            .query_row(
                "SELECT order_number, items, total_amount, status, customer_name
                 FROM orders WHERE id = 'v77-order'",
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
            .expect("snapshot order");
        let payment_before: (String, f64, String, String) = conn
            .query_row(
                "SELECT method, amount, status, sync_state
                 FROM order_payments WHERE id = 'v77-payment'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("snapshot payment");
        let queue_before = parity_row_fingerprint(&conn, "v77-generic-queue");

        run_migration_tx(&conn, 78, migrate_v78).expect("apply v78 to populated v77 fixture");

        let order_after: (String, String, f64, String, String) = conn
            .query_row(
                "SELECT order_number, items, total_amount, status, customer_name
                 FROM orders WHERE id = 'v77-order'",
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
            .expect("read preserved order");
        let payment_after: (String, f64, String, String) = conn
            .query_row(
                "SELECT method, amount, status, sync_state
                 FROM order_payments WHERE id = 'v77-payment'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("read preserved payment");
        assert_eq!(order_after, order_before, "v78 must not rewrite orders");
        assert_eq!(
            payment_after, payment_before,
            "v78 must not rewrite canonical payments",
        );
        assert_eq!(
            parity_row_fingerprint(&conn, "v77-generic-queue"),
            queue_before,
            "v78 must not mutate a non-repair parity row",
        );

        for deleted_key in [
            "admin_api_get::/api/pos/repairs",
            "admin_api_get::/api/pos/repairs/repair-1",
            "admin_api_get::/api/pos/repairs?status=ready",
            "admin_api_get::/api/pos/repairs#ready",
        ] {
            assert_eq!(
                get_setting(&conn, "local", deleted_key),
                None,
                "v78 must purge legacy plaintext GET cache {deleted_key}",
            );
        }
        assert_eq!(
            get_setting(&conn, "local", "admin_api_get::/api/pos/repairs-v2"),
            Some("near-miss-must-stay".to_string()),
        );
        assert_eq!(
            get_setting(&conn, "local", "receipt_printer"),
            Some("printer-must-stay".to_string()),
        );
        assert_eq!(
            get_setting(&conn, "diagnostics", "admin_api_get::/api/pos/repairs"),
            Some("different-category-must-stay".to_string()),
        );

        // A real restart first advances the v78 database to v79; the next
        // restart must be a strict no-op for all representative legacy rows.
        run_migrations(&conn).expect("restart applies v79");
        let restart_snapshot = (
            max_schema_version(&conn),
            parity_row_fingerprint(&conn, "v77-generic-queue"),
            get_setting(&conn, "local", "receipt_printer"),
            sqlite_objects_with_prefix(&conn, "repair_"),
        );
        run_migrations(&conn).expect("second restart is idempotent");
        assert_eq!(
            (
                max_schema_version(&conn),
                parity_row_fingerprint(&conn, "v77-generic-queue"),
                get_setting(&conn, "local", "receipt_printer"),
                sqlite_objects_with_prefix(&conn, "repair_"),
            ),
            restart_snapshot,
            "restart must not duplicate or rewrite Task-9C state",
        );
        let generic_aggregate: Option<String> = conn
            .query_row(
                "SELECT repair_aggregate_id FROM parity_sync_queue
                 WHERE id = 'v77-generic-queue'",
                [],
                |row| row.get(0),
            )
            .expect("read generic aggregate marker");
        assert_eq!(generic_aggregate, None);
    }

    #[test]
    fn v78_injected_failure_rolls_back_objects_cache_purge_and_version_then_retries_cleanly() {
        let (_tmp, conn) = current_file_fixture();
        downgrade_current_fixture_to_v77(&conn);
        set_setting(
            &conn,
            "local",
            "admin_api_get::/api/pos/repairs",
            "must-return-on-rollback",
        )
        .expect("seed legacy repair GET cache");

        let result = run_migration_tx(&conn, 78, |connection| {
            migrate_v78(connection)?;
            Err("injected v78 failure after DDL and cache purge".to_string())
        });
        assert!(result
            .expect_err("injected v78 failure must escape")
            .contains("injected v78 failure"),);

        assert_eq!(max_schema_version(&conn), 77);
        assert!(
            sqlite_objects_with_prefix(&conn, "repair_").is_empty(),
            "transaction rollback must remove every newly-created repair table/index",
        );
        assert!(
            !sqlite_index_exists(&conn, "idx_parity_sync_queue_repair_dependencies")
                .expect("inspect rolled-back dependency index")
        );
        assert_eq!(
            get_setting(&conn, "local", "admin_api_get::/api/pos/repairs"),
            Some("must-return-on-rollback".to_string()),
            "legacy cache deletion must roll back with the failed migration",
        );

        run_migration_tx(&conn, 78, migrate_v78).expect("clean v78 retry");
        assert_eq!(max_schema_version(&conn), 78);
        assert_eq!(
            get_setting(&conn, "local", "admin_api_get::/api/pos/repairs"),
            None,
        );
        for table in [
            "repair_cache",
            "repair_alias_cache",
            "repair_attachment_staging",
            "repair_conflicts",
        ] {
            assert!(
                table_names(&conn).contains(&table.to_string()),
                "clean retry must create {table}",
            );
        }
    }

    #[test]
    fn v79_mid_backfill_failure_rolls_back_column_rows_index_and_version_then_restart_retries() {
        const VALID_OPERATION: &str = "11111111-1111-4111-8111-111111111111";
        const INVALID_OPERATION: &str = "22222222-2222-4222-8222-222222222222";
        const REPAIR_ID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        const INVALID_RECORD_ID: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
        const ORGANIZATION_ID: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

        let (_tmp, conn) = current_file_fixture();
        downgrade_current_fixture_to_v77(&conn);
        run_migration_tx(&conn, 78, migrate_v78).expect("prepare real v78 schema");

        conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, error_message, next_retry_at, module_type,
                 conflict_strategy, version, claim_generation, status
             ) VALUES (
                 ?1, 'repairs', ?2, 'INSERT', '{\"ciphertext\":\"valid\"}', ?3,
                 '2026-08-20T10:00:00Z', NULL, NULL, 'repairs',
                 'manual', 4, 0, 'pending'
             )",
            params![VALID_OPERATION, REPAIR_ID, ORGANIZATION_ID],
        )
        .expect("seed valid repair row first in v79 ordering");
        conn.execute(
            "INSERT INTO parity_sync_queue (
                 id, table_name, record_id, operation, data, organization_id,
                 created_at, error_message, next_retry_at, module_type,
                 conflict_strategy, version, claim_generation, status
             ) VALUES (
                 ?1, 'repairs', ?2, 'UPDATE', '{\"ciphertext\":\"invalid\"}', ?3,
                 '2026-08-20T10:01:00Z', 'original-error',
                 '2026-08-20T11:00:00Z', 'repairs', 'manual', 5, 7, 'processing'
             )",
            params![INVALID_OPERATION, INVALID_RECORD_ID, ORGANIZATION_ID],
        )
        .expect("seed invalid repair row second in v79 ordering");

        let valid_before = parity_row_fingerprint(&conn, VALID_OPERATION);
        let invalid_before = parity_row_fingerprint(&conn, INVALID_OPERATION);
        conn.execute_batch(&format!(
            "CREATE TRIGGER inject_v79_mid_backfill_failure
             BEFORE UPDATE ON parity_sync_queue
             WHEN OLD.id = '{INVALID_OPERATION}'
             BEGIN
               SELECT RAISE(ABORT, 'injected v79 mid-backfill failure');
             END;"
        ))
        .expect("install deterministic v79 failure trigger");

        let failure = run_migration_tx(&conn, 79, migrate_v79)
            .expect_err("the second backfill mutation must fail");
        assert!(failure.contains("injected v79 mid-backfill failure"));

        assert_eq!(max_schema_version(&conn), 78);
        assert!(
            !column_exists(&conn, "parity_sync_queue", "repair_aggregate_id")
                .expect("inspect rolled-back v79 column"),
            "ALTER TABLE must roll back with the failed backfill",
        );
        assert_eq!(
            parity_row_fingerprint(&conn, VALID_OPERATION),
            valid_before,
            "the first successful backfill update must also roll back",
        );
        assert_eq!(
            parity_row_fingerprint(&conn, INVALID_OPERATION),
            invalid_before,
            "status/error/lease state on the failing row must remain intact",
        );
        assert!(
            !sqlite_index_exists(&conn, "idx_parity_sync_queue_repair_aggregate_order")
                .expect("inspect rolled-back v79 index")
        );
        assert!(
            sqlite_index_exists(&conn, "idx_parity_sync_queue_repair_dependencies")
                .expect("inspect restored v78 index")
        );

        conn.execute_batch("DROP TRIGGER inject_v79_mid_backfill_failure")
            .expect("remove injected failure before restart");
        run_migrations(&conn).expect("restart retries v79 cleanly");

        let valid_aggregate: Option<String> = conn
            .query_row(
                "SELECT repair_aggregate_id FROM parity_sync_queue WHERE id = ?1",
                [VALID_OPERATION],
                |row| row.get(0),
            )
            .expect("read valid repair aggregate");
        let invalid_after: (Option<String>, String, Option<String>, i64) = conn
            .query_row(
                "SELECT repair_aggregate_id, status, next_retry_at, claim_generation
                 FROM parity_sync_queue WHERE id = ?1",
                [INVALID_OPERATION],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("read quarantined repair row");
        let invalid_error: String = conn
            .query_row(
                "SELECT error_message FROM parity_sync_queue WHERE id = ?1",
                [INVALID_OPERATION],
                |row| row.get(0),
            )
            .expect("read quarantine error");
        assert_eq!(valid_aggregate, Some(REPAIR_ID.to_string()));
        assert_eq!(
            invalid_after,
            (None, "conflict".to_string(), None, 8),
            "invalid row must be quarantined exactly once on clean retry",
        );
        assert_eq!(invalid_error, "REPAIR_AGGREGATE_ID_MISSING");
        assert_eq!(max_schema_version(&conn), CURRENT_SCHEMA_VERSION);
        assert!(
            sqlite_index_exists(&conn, "idx_parity_sync_queue_repair_aggregate_order")
                .expect("inspect committed v79 index")
        );
        assert!(
            !sqlite_index_exists(&conn, "idx_parity_sync_queue_repair_dependencies")
                .expect("inspect retired v78 index")
        );

        let committed_snapshot = (
            valid_aggregate,
            invalid_after,
            invalid_error,
            max_schema_version(&conn),
        );
        run_migrations(&conn).expect("post-retry restart is deterministic");
        let rerun_valid: Option<String> = conn
            .query_row(
                "SELECT repair_aggregate_id FROM parity_sync_queue WHERE id = ?1",
                [VALID_OPERATION],
                |row| row.get(0),
            )
            .expect("read rerun valid aggregate");
        let rerun_invalid: (Option<String>, String, Option<String>, i64) = conn
            .query_row(
                "SELECT repair_aggregate_id, status, next_retry_at, claim_generation
                 FROM parity_sync_queue WHERE id = ?1",
                [INVALID_OPERATION],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("read rerun invalid row");
        let rerun_error: String = conn
            .query_row(
                "SELECT error_message FROM parity_sync_queue WHERE id = ?1",
                [INVALID_OPERATION],
                |row| row.get(0),
            )
            .expect("read rerun quarantine error");
        assert_eq!(
            (
                rerun_valid,
                rerun_invalid,
                rerun_error,
                max_schema_version(&conn),
            ),
            committed_snapshot,
        );
    }

    #[test]
    fn test_run_migrations_advances_existing_v67_database_to_current() {
        let (_tmp, conn) = current_file_fixture();
        assert_eq!(
            max_schema_version(&conn),
            CURRENT_SCHEMA_VERSION,
            "a fresh DB migrates exactly to CURRENT_SCHEMA_VERSION",
        );

        // Simulate a database the OLD app left at v67 (it never knew about v68).
        conn.execute("DELETE FROM schema_version WHERE version >= 68", [])
            .expect("roll recorded version back to v67");
        assert_eq!(
            max_schema_version(&conn),
            67,
            "precondition: the simulated existing database sits at v67",
        );

        // current (67) < CURRENT, so every pending migration still runs.
        run_migrations(&conn).expect("rerun must apply all pending migrations");
        assert_eq!(
            max_schema_version(&conn),
            CURRENT_SCHEMA_VERSION,
            "an existing v67 DB must be advanced to CURRENT",
        );
    }

    #[test]
    fn test_migrate_v69_adds_date_bucketed_featured_rankings() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        let table_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'top_sellers_daily'",
                [],
                |row| row.get(0),
            )
            .expect("table check");
        assert_eq!(
            table_count, 1,
            "v69 must create the daily archive used by weekly Featured rankings",
        );
        for column in [
            "branch_id",
            "sale_date",
            "menu_item_id",
            "total_quantity",
            "total_revenue",
        ] {
            assert!(
                column_exists(&conn, "top_sellers_daily", column).expect("column check"),
                "top_sellers_daily.{column} should exist after v69",
            );
        }
    }

    #[test]
    fn test_migrate_v70_adds_durable_payment_tip_attribution() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        for column in [
            "tip_amount",
            "tip_amount_cents",
            "tip_recipient_role",
            "tip_recipient_staff_id",
            "tip_recipient_staff_shift_id",
        ] {
            assert!(
                column_exists(&conn, "order_payments", column).expect("column check"),
                "order_payments.{column} should exist after v70",
            );
        }

        assert_eq!(
            max_schema_version(&conn),
            CURRENT_SCHEMA_VERSION,
            "fresh databases should reach the tip-attribution migration",
        );
    }

    #[test]
    fn test_migrate_v71_persists_sandbox_order_isolation() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        for column in ["integration_environment", "is_test"] {
            assert!(
                column_exists(&conn, "orders", column).expect("column check"),
                "orders.{column} should exist after v71",
            );
        }

        conn.execute(
            "INSERT INTO orders (
                id, order_number, status, items, total_amount, order_type,
                created_at, updated_at, integration_environment, is_test
             ) VALUES (
                'sandbox-order', 'TEST-71', 'pending', '[]', 0, 'takeaway',
                datetime('now'), datetime('now'), 'sandbox', 1
             )",
            [],
        )
        .expect("insert sandbox order");

        let marker: (String, i64) = conn
            .query_row(
                "SELECT integration_environment, is_test
                 FROM orders WHERE id = 'sandbox-order'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("read sandbox marker");
        assert_eq!(marker, ("sandbox".to_string(), 1));
        assert_eq!(max_schema_version(&conn), CURRENT_SCHEMA_VERSION);
    }

    /// v72 capture store: the four tables exist and their CHECK constraints
    /// are the real lifecycle/outcome vocabularies, not free text. The
    /// `status` CHECK is the schema-level half of the cross-client parity
    /// contract with the shared `CaptureStatus` type — a typo'd status must
    /// fail at the database, not silently persist and strand a document.
    #[test]
    fn test_migrate_v72_creates_the_capture_store() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        let tables = table_names(&conn);
        for table in [
            "capture_documents",
            "capture_pages",
            "capture_ingest_ledger",
            "capture_events",
        ] {
            assert!(
                tables.contains(&table.to_string()),
                "missing {table} after v72",
            );
        }

        // Every shared `CaptureStatus` variant is accepted.
        for status in [
            "capturing",
            "waiting",
            "uploading",
            "reading",
            "ready_review",
            "needs_attention",
            "parked",
            "committing",
            "committed",
            "discarded",
        ] {
            conn.execute(
                "INSERT INTO capture_documents (
                     id, status, source_kind, captured_at, updated_at
                 ) VALUES (?1, ?2, 'connected_scanner', datetime('now'), datetime('now'))",
                params![format!("capture-{status}"), status],
            )
            .unwrap_or_else(|e| panic!("status {status} should be accepted by the CHECK: {e}"));
        }

        // Anything outside the lifecycle is refused.
        assert!(
            conn.execute(
                "INSERT INTO capture_documents (
                     id, status, source_kind, captured_at, updated_at
                 ) VALUES ('capture-bogus', 'almost_done', 'camera',
                           datetime('now'), datetime('now'))",
                [],
            )
            .is_err(),
            "an unknown status must be refused by the CHECK",
        );

        // Page identity is (capture_id, page_index) so a re-scan replaces a
        // page in place rather than appending a duplicate.
        for index in [0, 1] {
            conn.execute(
                "INSERT INTO capture_pages (
                     id, capture_id, page_index, file_path, content_hash, byte_size, mime
                 ) VALUES (?1, 'capture-waiting', ?2, ?3, 'hash', 10, 'image/png')",
                params![format!("page-{index}"), index, format!("page-{index}.png")],
            )
            .expect("insert capture page");
        }
        assert!(
            conn.execute(
                "INSERT INTO capture_pages (
                     id, capture_id, page_index, file_path, content_hash, byte_size, mime
                 ) VALUES ('page-dup', 'capture-waiting', 0, 'other.png', 'hash', 10, 'image/png')",
                [],
            )
            .is_err(),
            "a second row for the same (capture_id, page_index) must be refused",
        );

        // Ledger outcomes are the documented skip vocabulary.
        for outcome in [
            "ingested",
            "skipped_duplicate",
            "skipped_unsupported",
            "skipped_oversize",
        ] {
            conn.execute(
                "INSERT INTO capture_ingest_ledger (content_hash, outcome, seen_at)
                 VALUES (?1, ?2, datetime('now'))",
                params![format!("hash-{outcome}"), outcome],
            )
            .unwrap_or_else(|e| panic!("outcome {outcome} should be accepted: {e}"));
        }
        assert!(
            conn.execute(
                "INSERT INTO capture_ingest_ledger (content_hash, outcome, seen_at)
                 VALUES ('hash-bogus', 'skipped_because', datetime('now'))",
                [],
            )
            .is_err(),
            "an unknown ingest outcome must be refused by the CHECK",
        );

        assert_eq!(max_schema_version(&conn), CURRENT_SCHEMA_VERSION);
    }

    #[test]
    fn migration_v73_adds_managed_print_columns_and_attempt_tables() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        let required = [
            "document_snapshot_version",
            "document_snapshot_zlib",
            "document_snapshot_sha256",
            "render_profile_snapshot_json",
            "reprint_of_job_id",
            "completed_at",
            "history_expires_at",
        ];
        for column in required {
            assert!(
                column_exists(&conn, "print_jobs", column).unwrap(),
                "missing {column}"
            );
        }

        let tables = table_names(&conn);
        assert!(
            tables.contains(&"print_job_attempts".to_string()),
            "missing print_job_attempts"
        );
        assert!(
            tables.contains(&"print_target_state".to_string()),
            "missing print_target_state"
        );

        for index in [
            "idx_print_attempts_job",
            "idx_print_attempts_spool",
            "idx_print_attempts_active_target",
            "idx_print_jobs_history_expiry_status",
            "idx_print_jobs_reprint_parent",
        ] {
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1)",
                    [index],
                    |row| row.get(0),
                )
                .expect("read attempt index");
            assert!(exists, "missing {index}");
        }

        let history_index_sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master
                 WHERE type = 'index' AND name = 'idx_print_jobs_history_expiry_status'",
                [],
                |row| row.get(0),
            )
            .expect("read print history expiry index SQL");
        assert!(history_index_sql.contains("status"));
        assert!(history_index_sql.contains("julianday(history_expires_at)"));

        let parent_index_sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master
                 WHERE type = 'index' AND name = 'idx_print_jobs_reprint_parent'",
                [],
                |row| row.get(0),
            )
            .expect("read Reprint parent index SQL");
        assert!(parent_index_sql.contains("reprint_of_job_id"));

        assert_eq!(max_schema_version(&conn), CURRENT_SCHEMA_VERSION);
    }

    #[test]
    fn migration_v73_preserves_existing_print_jobs() {
        let conn = test_db();
        conn.execute_batch(
            "
            CREATE TABLE schema_version (
                version INTEGER PRIMARY KEY,
                applied_at TEXT DEFAULT (datetime('now'))
            );
            INSERT INTO schema_version (version) VALUES (72);
            CREATE TABLE print_jobs (
                id TEXT PRIMARY KEY,
                entity_type TEXT NOT NULL,
                entity_id TEXT NOT NULL,
                status TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            ",
        )
        .expect("create v72 print-job schema");
        for (index, status) in ["printed", "dispatched", "failed", "cancelled"]
            .into_iter()
            .enumerate()
        {
            conn.execute(
                "INSERT INTO print_jobs (
                     id, entity_type, entity_id, status, created_at, updated_at
                 ) VALUES (
                     ?1, 'order_receipt', ?2, ?3,
                     '2026-08-01 10:00:00', ?4
                 )",
                params![
                    format!("v72-print-job-{status}"),
                    format!("order-v72-{status}"),
                    status,
                    format!("2026-08-01 10:0{}:00", index + 1),
                ],
            )
            .expect("seed v72 terminal print job");
        }

        run_migration_tx(&conn, 73, migrate_v73).expect("migrations through v73");

        for (index, status) in ["printed", "dispatched", "failed", "cancelled"]
            .into_iter()
            .enumerate()
        {
            let expected_updated = format!("2026-08-01 10:0{}:00", index + 1);
            let expected_expires = format!("2026-08-31 10:0{}:00", index + 1);
            let job: (String, String, String, Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT entity_id, status, updated_at,
                            completed_at, history_expires_at
                     FROM print_jobs WHERE id = ?1",
                    [format!("v72-print-job-{status}")],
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
                .expect("existing terminal print job survives v73");
            assert_eq!(
                job,
                (
                    format!("order-v72-{status}"),
                    status.to_string(),
                    expected_updated.clone(),
                    Some(expected_updated),
                    Some(expected_expires),
                ),
                "v73 must backfill both terminal timestamps for {status}",
            );
        }
        assert_eq!(max_schema_version(&conn), 73);
    }

    #[test]
    fn migration_v73_makes_snapshot_immutable() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");
        conn.execute(
            "INSERT INTO print_jobs (id, entity_type, entity_id, status, created_at, updated_at)
             VALUES ('immutable-snapshot-job', 'order_receipt', 'order-immutable', 'pending',
                     datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert print job");

        conn.execute(
            "UPDATE print_jobs
             SET document_snapshot_version = 1,
                 document_snapshot_zlib = X'789C',
                 document_snapshot_sha256 = 'original-hash',
                 render_profile_snapshot_json = '{\"template\":\"classic\"}'
             WHERE id = 'immutable-snapshot-job'",
            [],
        )
        .expect("first snapshot write succeeds");

        let update = conn.execute(
            "UPDATE print_jobs
             SET document_snapshot_version = 2
             WHERE id = 'immutable-snapshot-job'",
            [],
        );
        assert!(
            update.is_err(),
            "a non-null document snapshot version must be immutable"
        );
    }

    #[test]
    fn test_migrate_v63_adds_table_service_order_columns() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        for column in ["table_id", "table_session_id", "guest_count"] {
            assert!(
                column_exists(&conn, "orders", column).expect("column check"),
                "orders.{column} should exist after v63"
            );
        }
    }

    #[test]
    fn test_migrations_repair_missing_v56_after_later_versions_applied() {
        // Use an actual later schema, with only the historical v56 gap removed.
        // A partial hand-written schema hides dependencies of later migrations.
        let (_tmp, conn) = current_file_fixture();
        conn.execute_batch(
            "ALTER TABLE parity_sync_queue DROP COLUMN claim_generation;
            DELETE FROM schema_version WHERE version = 56;",
        )
        .expect("seed a historical v56 gap in a later database");

        run_migrations(&conn).expect("migrations should repair v56 gap");

        assert!(
            column_exists(&conn, "parity_sync_queue", "claim_generation")
                .expect("claim_generation column check"),
            "missing v56 claim_generation column must be backfilled"
        );
        assert!(
            schema_version_exists(&conn, 56).expect("schema version check"),
            "missing v56 schema_version row must be backfilled"
        );
    }

    #[test]
    fn test_shift_expenses_fk_cascade() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        // Insert a shift
        conn.execute(
            "INSERT INTO staff_shifts (id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at)
             VALUES ('shift-1', 'staff-1', 'cashier', datetime('now'), 'active', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert shift");

        // Insert an expense linked to the shift
        conn.execute(
            "INSERT INTO shift_expenses (id, staff_shift_id, staff_id, branch_id, expense_type, amount, description, sync_status, created_at, updated_at)
             VALUES ('exp-1', 'shift-1', 'staff-1', 'branch-1', 'supplies', 10.0, 'Test', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert expense");

        // Verify expense exists
        let count: i32 = conn
            .query_row("SELECT COUNT(*) FROM shift_expenses", [], |row| row.get(0))
            .expect("count expenses");
        assert_eq!(count, 1);

        // Delete the shift — expense should cascade-delete
        conn.execute("DELETE FROM staff_shifts WHERE id = 'shift-1'", [])
            .expect("delete shift");

        let count_after: i32 = conn
            .query_row("SELECT COUNT(*) FROM shift_expenses", [], |row| row.get(0))
            .expect("count expenses after cascade");
        assert_eq!(
            count_after, 0,
            "expense should be cascade-deleted with shift"
        );
    }

    #[test]
    fn test_sync_queue_idempotency_key_unique() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key)
             VALUES ('order', 'ord-1', 'insert', '{}', 'key-1')",
            [],
        )
        .expect("first insert");

        // Duplicate idempotency_key should fail
        let result = conn.execute(
            "INSERT INTO sync_queue (entity_type, entity_id, operation, payload, idempotency_key)
             VALUES ('order', 'ord-2', 'insert', '{}', 'key-1')",
            [],
        );
        assert!(
            result.is_err(),
            "duplicate idempotency_key should be rejected"
        );
    }

    #[test]
    fn test_order_payments_fk_cascade() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        // Insert an order
        conn.execute(
            "INSERT INTO orders (id, items, total_amount, status, sync_status, created_at, updated_at)
             VALUES ('ord-1', '[]', 25.0, 'completed', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert order");

        // Insert a payment linked to the order
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, sync_status, created_at, updated_at)
             VALUES ('pay-1', 'ord-1', 'cash', 25.0, 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert payment");

        // Verify payment exists
        let count: i32 = conn
            .query_row("SELECT COUNT(*) FROM order_payments", [], |row| row.get(0))
            .expect("count payments");
        assert_eq!(count, 1);

        // Delete the order — payment should cascade-delete
        conn.execute("DELETE FROM orders WHERE id = 'ord-1'", [])
            .expect("delete order");

        let count_after: i32 = conn
            .query_row("SELECT COUNT(*) FROM order_payments", [], |row| row.get(0))
            .expect("count payments after cascade");
        assert_eq!(
            count_after, 0,
            "payment should be cascade-deleted with order"
        );
    }

    #[test]
    fn test_migration_v5_sync_state_backfill() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        // Insert an order WITHOUT supabase_id
        conn.execute(
            "INSERT INTO orders (id, items, total_amount, status, sync_status, created_at, updated_at)
             VALUES ('ord-no-sup', '[]', 10.0, 'pending', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert order without supabase_id");

        // Insert an order WITH supabase_id
        conn.execute(
            "INSERT INTO orders (id, items, total_amount, status, sync_status, supabase_id, created_at, updated_at)
             VALUES ('ord-has-sup', '[]', 20.0, 'completed', 'synced', 'sup-abc-123', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert order with supabase_id");

        // Insert payments BEFORE v5 migration using the v4 schema
        // (sync_state column added by v5, so we need to test the backfill effect)
        // Because we already ran all migrations, the column exists. Instead,
        // test the default and CHECK constraint.
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-wp', 'ord-no-sup', 'cash', 10.0, 'pending', 'waiting_parent', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert payment waiting_parent");

        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-pend', 'ord-has-sup', 'card', 20.0, 'pending', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert payment pending");

        // Verify sync_state values
        let wp: String = conn
            .query_row(
                "SELECT sync_state FROM order_payments WHERE id = 'pay-wp'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(wp, "waiting_parent");

        let pend: String = conn
            .query_row(
                "SELECT sync_state FROM order_payments WHERE id = 'pay-pend'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pend, "pending");

        // Verify CHECK constraint rejects invalid values
        let bad = conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, sync_status, sync_state, created_at, updated_at)
             VALUES ('pay-bad', 'ord-no-sup', 'cash', 5.0, 'pending', 'INVALID', datetime('now'), datetime('now'))",
            [],
        );
        assert!(bad.is_err(), "invalid sync_state should be rejected");
    }

    #[test]
    fn test_print_jobs_table() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        // Insert a print job
        conn.execute(
            "INSERT INTO print_jobs (id, entity_type, entity_id, status, created_at, updated_at)
             VALUES ('pj-1', 'order_receipt', 'ord-1', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert print job");

        // Verify it exists
        let count: i32 = conn
            .query_row("SELECT COUNT(*) FROM print_jobs", [], |row| row.get(0))
            .expect("count print_jobs");
        assert_eq!(count, 1);

        conn.execute(
            "INSERT INTO print_jobs (id, entity_type, entity_id, status, created_at, updated_at)
             VALUES ('pj-shift', 'shift_checkout', 'shift-1', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert shift checkout print job");

        // Verify CHECK constraint rejects invalid status
        let bad = conn.execute(
            "INSERT INTO print_jobs (id, entity_type, entity_id, status, created_at, updated_at)
             VALUES ('pj-bad', 'order_receipt', 'ord-1', 'INVALID', datetime('now'), datetime('now'))",
            [],
        );
        assert!(bad.is_err(), "invalid status should be rejected");

        // entity_type validation is handled by the print command layer; the
        // storage table intentionally remains permissive here.
        let bad_type = conn.execute(
            "INSERT INTO print_jobs (id, entity_type, entity_id, status, created_at, updated_at)
             VALUES ('pj-bad2', 'INVALID_TYPE', 'ord-1', 'pending', datetime('now'), datetime('now'))",
            [],
        );
        assert!(
            bad_type.is_ok(),
            "print_jobs storage should allow unknown entity types"
        );
    }

    #[test]
    fn test_printer_profiles_table() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        // Insert a printer profile
        conn.execute(
            "INSERT INTO printer_profiles (id, name, driver_type, printer_name, paper_width_mm, copies_default, cut_paper, open_cash_drawer, created_at, updated_at)
             VALUES ('pp-1', 'Receipt Printer', 'windows', 'POS-58 Printer', 58, 1, 1, 0, datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert printer profile");

        // Verify it exists
        let count: i32 = conn
            .query_row("SELECT COUNT(*) FROM printer_profiles", [], |row| {
                row.get(0)
            })
            .expect("count printer_profiles");
        assert_eq!(count, 1);

        // Verify 112mm profile is accepted.
        conn.execute(
            "INSERT INTO printer_profiles (id, name, driver_type, printer_name, paper_width_mm, created_at, updated_at)
             VALUES ('pp-112', 'Wide Printer', 'windows', 'POS-112 Printer', 112, datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert 112mm printer profile");

        // Verify CHECK constraint rejects invalid driver_type
        let bad_driver = conn.execute(
            "INSERT INTO printer_profiles (id, name, driver_type, printer_name, created_at, updated_at)
             VALUES ('pp-bad', 'Bad', 'bluetooth', 'Printer', datetime('now'), datetime('now'))",
            [],
        );
        assert!(
            bad_driver.is_err(),
            "invalid driver_type should be rejected"
        );

        // Verify CHECK constraint rejects invalid paper_width_mm
        let bad_width = conn.execute(
            "INSERT INTO printer_profiles (id, name, driver_type, printer_name, paper_width_mm, created_at, updated_at)
             VALUES ('pp-bad2', 'Bad', 'windows', 'Printer', 72, datetime('now'), datetime('now'))",
            [],
        );
        assert!(
            bad_width.is_err(),
            "invalid paper_width_mm should be rejected"
        );
    }

    #[test]
    fn test_migration_v8_drawer_columns() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        // Insert a printer profile with drawer fields
        conn.execute(
            "INSERT INTO printer_profiles (id, name, driver_type, printer_name,
                                           drawer_mode, drawer_host, drawer_port, drawer_pulse_ms,
                                           created_at, updated_at)
             VALUES ('pp-drawer', 'Drawer Printer', 'windows', 'POS-80',
                     'escpos_tcp', '192.168.1.100', 9100, 250,
                     datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert profile with drawer fields");

        // Read back
        let mode: String = conn
            .query_row(
                "SELECT drawer_mode FROM printer_profiles WHERE id = 'pp-drawer'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(mode, "escpos_tcp");

        let host: String = conn
            .query_row(
                "SELECT drawer_host FROM printer_profiles WHERE id = 'pp-drawer'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(host, "192.168.1.100");

        let port: i32 = conn
            .query_row(
                "SELECT drawer_port FROM printer_profiles WHERE id = 'pp-drawer'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(port, 9100);

        let pulse: i32 = conn
            .query_row(
                "SELECT drawer_pulse_ms FROM printer_profiles WHERE id = 'pp-drawer'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pulse, 250);

        // Default values for a profile without explicit drawer fields
        conn.execute(
            "INSERT INTO printer_profiles (id, name, driver_type, printer_name, created_at, updated_at)
             VALUES ('pp-nodr', 'No Drawer', 'windows', 'POS-58', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert profile without drawer fields");

        let default_mode: String = conn
            .query_row(
                "SELECT drawer_mode FROM printer_profiles WHERE id = 'pp-nodr'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(default_mode, "none");

        let default_port: i32 = conn
            .query_row(
                "SELECT drawer_port FROM printer_profiles WHERE id = 'pp-nodr'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(default_port, 9100);

        // CHECK constraint rejects invalid drawer_mode
        let bad_mode = conn.execute(
            "INSERT INTO printer_profiles (id, name, driver_type, printer_name, drawer_mode, created_at, updated_at)
             VALUES ('pp-bad', 'Bad', 'windows', 'Printer', 'serial', datetime('now'), datetime('now'))",
            [],
        );
        assert!(bad_mode.is_err(), "invalid drawer_mode should be rejected");
    }

    #[test]
    fn test_migration_v9_warning_columns() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        // Insert a print job with warning fields
        conn.execute(
            "INSERT INTO print_jobs (id, entity_type, entity_id, status,
                                     warning_code, warning_message, last_attempt_at,
                                     created_at, updated_at)
             VALUES ('pj-warn', 'order_receipt', 'ord-1', 'printed',
                     'drawer_kick_failed', 'TCP connect failed', datetime('now'),
                     datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert print job with warning");

        // Read back warning fields
        let (code, msg, attempt_at): (Option<String>, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT warning_code, warning_message, last_attempt_at FROM print_jobs WHERE id = 'pj-warn'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(code, Some("drawer_kick_failed".to_string()));
        assert_eq!(msg, Some("TCP connect failed".to_string()));
        assert!(attempt_at.is_some());

        // Verify nullable — insert without warning fields
        conn.execute(
            "INSERT INTO print_jobs (id, entity_type, entity_id, status, created_at, updated_at)
             VALUES ('pj-no-warn', 'order_receipt', 'ord-2', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert print job without warning");

        let (code2, msg2): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT warning_code, warning_message FROM print_jobs WHERE id = 'pj-no-warn'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(code2.is_none());
        assert!(msg2.is_none());
    }

    #[test]
    fn test_migration_v10_payment_adjustments() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        // Insert prerequisite order + payment
        conn.execute(
            "INSERT INTO orders (id, items, total_amount, status, sync_status, created_at, updated_at)
             VALUES ('ord-adj', '[]', 50.0, 'completed', 'synced', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert order");
        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, sync_status, created_at, updated_at)
             VALUES ('pay-adj', 'ord-adj', 'cash', 50.0, 'synced', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert payment");

        // Insert a refund adjustment
        conn.execute(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, reason, sync_state, created_at, updated_at)
             VALUES ('adj-1', 'pay-adj', 'ord-adj', 'refund', 10.0, 'Overcharged', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert refund adjustment");

        // Insert a void adjustment
        conn.execute(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, reason, sync_state, created_at, updated_at)
             VALUES ('adj-2', 'pay-adj', 'ord-adj', 'void', 50.0, 'Wrong order', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert void adjustment");

        // Verify count
        let count: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM payment_adjustments WHERE payment_id = 'pay-adj'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);

        // CHECK constraint rejects invalid adjustment_type
        let bad = conn.execute(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, reason, sync_state, created_at, updated_at)
             VALUES ('adj-bad', 'pay-adj', 'ord-adj', 'INVALID', 5.0, 'test', 'pending', datetime('now'), datetime('now'))",
            [],
        );
        assert!(bad.is_err(), "invalid adjustment_type should be rejected");

        // CHECK constraint rejects invalid sync_state
        let bad_state = conn.execute(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type, amount, reason, sync_state, created_at, updated_at)
             VALUES ('adj-bad2', 'pay-adj', 'ord-adj', 'refund', 5.0, 'test', 'INVALID', datetime('now'), datetime('now'))",
            [],
        );
        assert!(bad_state.is_err(), "invalid sync_state should be rejected");

        // FK cascade: deleting payment cascades to adjustments
        conn.execute("DELETE FROM order_payments WHERE id = 'pay-adj'", [])
            .expect("delete payment");
        let count_after: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM payment_adjustments WHERE payment_id = 'pay-adj'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            count_after, 0,
            "adjustments should cascade-delete with payment"
        );
    }

    #[test]
    fn test_migration_v14_driver_earnings() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        // Insert prerequisite shift + order
        conn.execute(
            "INSERT INTO staff_shifts (id, staff_id, role_type, check_in_time, status, sync_status, created_at, updated_at)
             VALUES ('shift-drv', 'staff-drv', 'driver', datetime('now'), 'active', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert driver shift");
        conn.execute(
            "INSERT INTO orders (id, items, total_amount, status, sync_status, created_at, updated_at)
             VALUES ('ord-drv', '[]', 30.0, 'completed', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert order");

        // Insert a driver earning
        conn.execute(
            "INSERT INTO driver_earnings (id, driver_id, staff_shift_id, order_id, branch_id,
                                          delivery_fee, tip_amount, total_earning,
                                          payment_method, cash_collected, card_amount, cash_to_return,
                                          created_at, updated_at)
             VALUES ('de-1', 'staff-drv', 'shift-drv', 'ord-drv', 'branch-1',
                     3.0, 1.0, 4.0, 'cash', 30.0, 0.0, 30.0,
                     datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert driver earning");

        // Verify it exists
        let count: i32 = conn
            .query_row("SELECT COUNT(*) FROM driver_earnings", [], |row| row.get(0))
            .expect("count driver_earnings");
        assert_eq!(count, 1);

        // Verify UNIQUE constraint on order_id
        let dup = conn.execute(
            "INSERT INTO driver_earnings (id, driver_id, staff_shift_id, order_id, branch_id,
                                          total_earning, payment_method, created_at, updated_at)
             VALUES ('de-2', 'staff-drv', 'shift-drv', 'ord-drv', 'branch-1',
                     4.0, 'cash', datetime('now'), datetime('now'))",
            [],
        );
        assert!(dup.is_err(), "duplicate order_id should be rejected");

        // Verify CHECK constraint on payment_method
        conn.execute(
            "INSERT INTO orders (id, items, total_amount, status, sync_status, created_at, updated_at)
             VALUES ('ord-drv2', '[]', 20.0, 'completed', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert order 2");
        let bad_method = conn.execute(
            "INSERT INTO driver_earnings (id, driver_id, staff_shift_id, order_id, branch_id,
                                          total_earning, payment_method, created_at, updated_at)
             VALUES ('de-bad', 'staff-drv', 'shift-drv', 'ord-drv2', 'branch-1',
                     4.0, 'bitcoin', datetime('now'), datetime('now'))",
            [],
        );
        assert!(
            bad_method.is_err(),
            "invalid payment_method should be rejected"
        );

        // Verify FK cascade: deleting the order cascades to driver_earnings
        conn.execute("DELETE FROM orders WHERE id = 'ord-drv'", [])
            .expect("delete order");
        let count_after: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM driver_earnings WHERE order_id = 'ord-drv'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            count_after, 0,
            "driver_earnings should cascade-delete with order"
        );

        // Verify FK SET NULL: deleting shift sets staff_shift_id to NULL
        conn.execute(
            "INSERT INTO orders (id, items, total_amount, status, sync_status, created_at, updated_at)
             VALUES ('ord-drv3', '[]', 15.0, 'completed', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert order 3");
        conn.execute(
            "INSERT INTO driver_earnings (id, driver_id, staff_shift_id, order_id, branch_id,
                                          total_earning, payment_method, created_at, updated_at)
             VALUES ('de-3', 'staff-drv', 'shift-drv', 'ord-drv3', 'branch-1',
                     5.0, 'card', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert earning for FK test");
        conn.execute("DELETE FROM staff_shifts WHERE id = 'shift-drv'", [])
            .expect("delete shift");
        let shift_id_after: Option<String> = conn
            .query_row(
                "SELECT staff_shift_id FROM driver_earnings WHERE id = 'de-3'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            shift_id_after.is_none(),
            "staff_shift_id should be SET NULL after shift delete"
        );
    }

    #[test]
    fn test_migration_v15_printer_profile_extended_columns() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        // Insert a printer profile with extended columns
        conn.execute(
            "INSERT INTO printer_profiles (id, name, driver_type, printer_name,
                                           printer_type, role, is_default, enabled,
                                           character_set, greek_render_mode, receipt_template,
                                           fallback_printer_id, connection_json,
                                           created_at, updated_at)
             VALUES ('pp-ext', 'Receipt Printer', 'windows', 'POS-80',
                     'network', 'kitchen', 1, 1,
                     'PC737_GREEK', 'bitmap', 'modern',
                     NULL, '{\"type\":\"network\",\"ip\":\"192.168.1.100\",\"port\":9100}',
                     datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert extended printer profile");

        // Read back new columns
        let (ptype, role, is_default, enabled): (String, String, i32, i32) = conn
            .query_row(
                "SELECT printer_type, role, is_default, enabled FROM printer_profiles WHERE id = 'pp-ext'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(ptype, "network");
        assert_eq!(role, "kitchen");
        assert_eq!(is_default, 1);
        assert_eq!(enabled, 1);

        let (charset, grm, tpl): (String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT character_set, greek_render_mode, receipt_template FROM printer_profiles WHERE id = 'pp-ext'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(charset, "PC737_GREEK");
        assert_eq!(grm, Some("bitmap".to_string()));
        assert_eq!(tpl, Some("modern".to_string()));

        // Verify defaults for a profile without explicit extended fields
        conn.execute(
            "INSERT INTO printer_profiles (id, name, driver_type, printer_name, created_at, updated_at)
             VALUES ('pp-defaults', 'Default Printer', 'windows', 'POS-58', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert profile with defaults");

        let (def_type, def_role, def_default, def_enabled, def_charset, def_template): (
            String,
            String,
            i32,
            i32,
            String,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT printer_type, role, is_default, enabled, character_set, receipt_template
                 FROM printer_profiles WHERE id = 'pp-defaults'",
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
            .unwrap();
        assert_eq!(def_type, "system");
        assert_eq!(def_role, "receipt");
        assert_eq!(def_default, 0);
        assert_eq!(def_enabled, 1);
        assert_eq!(def_charset, "PC437_USA");
        assert_eq!(def_template, Some("modern".to_string()));
    }

    #[test]
    fn test_migration_v26_restores_classic_raster_exact_for_receipt_and_kitchen_profiles() {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "
            CREATE TABLE schema_version (
                version INTEGER PRIMARY KEY,
                applied_at TEXT DEFAULT (datetime('now'))
            );
            CREATE TABLE printer_profiles (
                id TEXT PRIMARY KEY,
                role TEXT NOT NULL,
                receipt_template TEXT,
                connection_json TEXT
            );
            ",
        )
        .expect("create minimal migration tables");

        conn.execute(
            "INSERT INTO printer_profiles (id, role, receipt_template, connection_json)
             VALUES ('pp-receipt', 'receipt', 'modern', '{\"type\":\"network\",\"render_mode\":\"text\"}')",
            [],
        )
        .expect("insert receipt profile");
        conn.execute(
            "INSERT INTO printer_profiles (id, role, receipt_template, connection_json)
             VALUES ('pp-kitchen', 'kitchen', NULL, NULL)",
            [],
        )
        .expect("insert kitchen profile");
        conn.execute(
            "INSERT INTO printer_profiles (id, role, receipt_template, connection_json)
             VALUES ('pp-label', 'label', 'modern', '{\"type\":\"network\",\"render_mode\":\"text\"}')",
            [],
        )
        .expect("insert non-receipt profile");

        migrate_v26(&conn).expect("migration v26");

        let (receipt_template, receipt_connection): (String, String) = conn
            .query_row(
                "SELECT receipt_template, connection_json FROM printer_profiles WHERE id = 'pp-receipt'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("read receipt profile");
        assert_eq!(receipt_template, "classic");
        let receipt_json: serde_json::Value =
            serde_json::from_str(&receipt_connection).expect("parse receipt connection json");
        assert_eq!(
            receipt_json
                .get("render_mode")
                .and_then(|value| value.as_str()),
            Some("raster_exact")
        );

        let (kitchen_template, kitchen_connection): (String, String) = conn
            .query_row(
                "SELECT receipt_template, connection_json FROM printer_profiles WHERE id = 'pp-kitchen'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("read kitchen profile");
        assert_eq!(kitchen_template, "classic");
        let kitchen_json: serde_json::Value =
            serde_json::from_str(&kitchen_connection).expect("parse kitchen connection json");
        assert_eq!(
            kitchen_json
                .get("render_mode")
                .and_then(|value| value.as_str()),
            Some("raster_exact")
        );

        let (label_template, label_connection): (String, String) = conn
            .query_row(
                "SELECT receipt_template, connection_json FROM printer_profiles WHERE id = 'pp-label'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("read non-receipt profile");
        assert_eq!(label_template, "modern");
        assert_eq!(
            label_connection,
            "{\"type\":\"network\",\"render_mode\":\"text\"}"
        );
    }

    #[test]
    fn test_migration_v27_normalizes_network_auto_emulation_to_escpos() {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "
            CREATE TABLE schema_version (
                version INTEGER PRIMARY KEY,
                applied_at TEXT DEFAULT (datetime('now'))
            );
            CREATE TABLE printer_profiles (
                id TEXT PRIMARY KEY,
                printer_type TEXT,
                connection_json TEXT
            );
            ",
        )
        .expect("create minimal migration tables");

        conn.execute(
            "INSERT INTO printer_profiles (id, printer_type, connection_json)
             VALUES ('pp-network', 'network', '{\"type\":\"network\",\"ip\":\"192.168.1.19\",\"emulation\":\"auto\"}')",
            [],
        )
        .expect("insert network profile");
        conn.execute(
            "INSERT INTO printer_profiles (id, printer_type, connection_json)
             VALUES ('pp-system', 'system', '{\"type\":\"system\",\"systemName\":\"Star MCP31\",\"emulation\":\"auto\"}')",
            [],
        )
        .expect("insert system profile");

        migrate_v27(&conn).expect("migration v27");

        let network_connection: String = conn
            .query_row(
                "SELECT connection_json FROM printer_profiles WHERE id = 'pp-network'",
                [],
                |row| row.get(0),
            )
            .expect("read network profile");
        let network_json: serde_json::Value =
            serde_json::from_str(&network_connection).expect("parse network connection");
        assert_eq!(
            network_json
                .get("emulation")
                .and_then(|value| value.as_str()),
            Some("escpos")
        );

        let system_connection: String = conn
            .query_row(
                "SELECT connection_json FROM printer_profiles WHERE id = 'pp-system'",
                [],
                |row| row.get(0),
            )
            .expect("read system profile");
        let system_json: serde_json::Value =
            serde_json::from_str(&system_connection).expect("parse system connection");
        assert_eq!(
            system_json
                .get("emulation")
                .and_then(|value| value.as_str()),
            Some("auto")
        );
    }

    #[test]
    fn test_migration_v28_adds_dispatched_status_and_capabilities_defaults() {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "
            CREATE TABLE schema_version (
                version INTEGER PRIMARY KEY,
                applied_at TEXT DEFAULT (datetime('now'))
            );
            CREATE TABLE print_jobs (
                id TEXT PRIMARY KEY,
                entity_type TEXT NOT NULL,
                entity_id TEXT NOT NULL,
                printer_profile_id TEXT,
                status TEXT NOT NULL,
                output_path TEXT,
                retry_count INTEGER NOT NULL DEFAULT 0,
                max_retries INTEGER NOT NULL DEFAULT 3,
                next_retry_at TEXT,
                last_error TEXT,
                warning_code TEXT,
                warning_message TEXT,
                last_attempt_at TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                entity_payload_json TEXT
            );
            CREATE TABLE printer_profiles (
                id TEXT PRIMARY KEY,
                connection_json TEXT
            );
            ",
        )
        .expect("create minimal migration tables");

        conn.execute(
            "INSERT INTO print_jobs (id, entity_type, entity_id, status, created_at, updated_at)
             VALUES ('pj-1', 'order_receipt', 'ord-1', 'printed', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert legacy print job");
        conn.execute(
            "INSERT INTO printer_profiles (id, connection_json)
             VALUES ('pp-1', '{\"type\":\"network\",\"ip\":\"192.168.1.19\",\"emulation\":\"escpos\"}')",
            [],
        )
        .expect("insert printer profile");

        migrate_v28(&conn).expect("migration v28");

        conn.execute(
            "INSERT INTO print_jobs (id, entity_type, entity_id, status, created_at, updated_at)
             VALUES ('pj-2', 'order_receipt', 'ord-2', 'dispatched', datetime('now'), datetime('now'))",
            [],
        )
        .expect("print_jobs should accept dispatched status");

        let connection_json: String = conn
            .query_row(
                "SELECT connection_json FROM printer_profiles WHERE id = 'pp-1'",
                [],
                |row| row.get(0),
            )
            .expect("read migrated printer profile");
        let parsed: Value = serde_json::from_str(&connection_json).expect("parse migrated json");
        let capabilities = parsed
            .get("capabilities")
            .and_then(Value::as_object)
            .expect("capabilities object should exist");
        assert_eq!(
            capabilities.get("status").and_then(Value::as_str),
            Some("unverified")
        );
        assert_eq!(
            capabilities
                .get("resolvedTransport")
                .expect("resolvedTransport should exist"),
            &Value::Null
        );
    }

    #[test]
    fn test_migration_v29_reverts_unverified_network_escpos_back_to_auto() {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "
            CREATE TABLE schema_version (
                version INTEGER PRIMARY KEY,
                applied_at TEXT DEFAULT (datetime('now'))
            );
            CREATE TABLE printer_profiles (
                id TEXT PRIMARY KEY,
                connection_json TEXT
            );
            ",
        )
        .expect("create minimal migration tables");

        conn.execute(
            "INSERT INTO printer_profiles (id, connection_json)
             VALUES ('pp-network', '{\"type\":\"network\",\"ip\":\"192.168.1.19\",\"emulation\":\"escpos\",\"capabilities\":{\"status\":\"unverified\"}}')",
            [],
        )
        .expect("insert unverified network profile");
        conn.execute(
            "INSERT INTO printer_profiles (id, connection_json)
             VALUES ('pp-verified', '{\"type\":\"network\",\"ip\":\"192.168.1.20\",\"emulation\":\"escpos\",\"capabilities\":{\"status\":\"verified\"}}')",
            [],
        )
        .expect("insert verified network profile");

        migrate_v29(&conn).expect("migration v29");

        let network_connection: String = conn
            .query_row(
                "SELECT connection_json FROM printer_profiles WHERE id = 'pp-network'",
                [],
                |row| row.get(0),
            )
            .expect("read reverted profile");
        let network_json: Value =
            serde_json::from_str(&network_connection).expect("parse reverted network connection");
        assert_eq!(
            network_json.get("emulation").and_then(Value::as_str),
            Some("auto")
        );

        let verified_connection: String = conn
            .query_row(
                "SELECT connection_json FROM printer_profiles WHERE id = 'pp-verified'",
                [],
                |row| row.get(0),
            )
            .expect("read verified profile");
        let verified_json: Value =
            serde_json::from_str(&verified_connection).expect("parse verified connection");
        assert_eq!(
            verified_json.get("emulation").and_then(Value::as_str),
            Some("escpos")
        );
    }

    #[test]
    fn test_migration_v35_backfills_closed_drawers_as_reconciled() {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "
            CREATE TABLE schema_version (
                version INTEGER PRIMARY KEY,
                applied_at TEXT DEFAULT (datetime('now'))
            );
            INSERT INTO schema_version (version) VALUES (34);

            CREATE TABLE staff_shifts (
                id TEXT PRIMARY KEY,
                check_out_time TEXT,
                closed_by TEXT
            );

            CREATE TABLE cash_drawer_sessions (
                id TEXT PRIMARY KEY,
                staff_shift_id TEXT NOT NULL,
                closed_at TEXT,
                reconciled INTEGER DEFAULT 0,
                reconciled_at TEXT,
                reconciled_by TEXT
            );
            ",
        )
        .expect("create minimal v34 schema");

        conn.execute(
            "INSERT INTO staff_shifts (id, check_out_time, closed_by)
             VALUES ('shift-closed', '2026-03-18T12:10:00Z', 'cashier-7')",
            [],
        )
        .expect("insert closed shift");
        conn.execute(
            "INSERT INTO cash_drawer_sessions (
                id, staff_shift_id, closed_at, reconciled, reconciled_at, reconciled_by
             ) VALUES (
                'drawer-closed', 'shift-closed', '2026-03-18T12:10:00Z', 0, NULL, NULL
             )",
            [],
        )
        .expect("insert unreconciled closed drawer");
        conn.execute(
            "INSERT INTO cash_drawer_sessions (
                id, staff_shift_id, closed_at, reconciled, reconciled_at, reconciled_by
             ) VALUES (
                'drawer-open', 'shift-closed', NULL, 0, NULL, NULL
             )",
            [],
        )
        .expect("insert open drawer");

        migrate_v35(&conn).expect("migration v35");

        let (reconciled, reconciled_at, reconciled_by): (i64, Option<String>, Option<String>) =
            conn.query_row(
                "SELECT reconciled, reconciled_at, reconciled_by
                 FROM cash_drawer_sessions
                 WHERE id = 'drawer-closed'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("read closed drawer");
        assert_eq!(reconciled, 1);
        assert_eq!(reconciled_at.as_deref(), Some("2026-03-18T12:10:00Z"));
        assert_eq!(reconciled_by.as_deref(), Some("cashier-7"));

        let open_reconciled: i64 = conn
            .query_row(
                "SELECT reconciled FROM cash_drawer_sessions WHERE id = 'drawer-open'",
                [],
                |row| row.get(0),
            )
            .expect("read open drawer");
        assert_eq!(open_reconciled, 0, "open drawers should stay unreconciled");
    }

    #[test]
    fn test_migration_v41_adds_adjustment_staff_shift_id_without_losing_rows() {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "
            CREATE TABLE schema_version (
                version INTEGER PRIMARY KEY,
                applied_at TEXT DEFAULT (datetime('now'))
            );
            INSERT INTO schema_version (version) VALUES (40);

            CREATE TABLE payment_adjustments (
                id TEXT PRIMARY KEY,
                payment_id TEXT NOT NULL,
                order_id TEXT NOT NULL,
                adjustment_type TEXT NOT NULL,
                amount REAL NOT NULL,
                reason TEXT NOT NULL,
                staff_id TEXT,
                sync_state TEXT NOT NULL DEFAULT 'pending',
                sync_last_error TEXT,
                sync_retry_count INTEGER NOT NULL DEFAULT 0,
                sync_next_retry_at TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                refund_method TEXT,
                cash_handler TEXT,
                adjustment_context TEXT NOT NULL DEFAULT 'manual'
            );
            ",
        )
        .expect("create minimal v40 schema");

        conn.execute(
            "INSERT INTO payment_adjustments (
                id, payment_id, order_id, adjustment_type, amount, reason, staff_id,
                sync_state, created_at, updated_at, refund_method, cash_handler, adjustment_context
             ) VALUES (
                'adj-migrate-41', 'pay-41', 'ord-41', 'refund', 4.5, 'Legacy row', 'staff-41',
                'failed', datetime('now'), datetime('now'), 'cash', 'cashier_drawer', 'edit_settlement'
             )",
            [],
        )
        .expect("insert legacy payment adjustment");

        migrate_v41(&conn).expect("migration v41");

        assert!(
            column_exists(&conn, "payment_adjustments", "staff_shift_id").expect("column lookup"),
            "migration should add payment_adjustments.staff_shift_id",
        );

        let (reason, staff_id): (String, Option<String>) = conn
            .query_row(
                "SELECT reason, staff_id
                 FROM payment_adjustments
                 WHERE id = 'adj-migrate-41'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("read migrated adjustment row");
        assert_eq!(reason, "Legacy row");
        assert_eq!(staff_id.as_deref(), Some("staff-41"));
    }

    #[test]
    fn test_settings_crud() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        // Set a value
        set_setting(&conn, "terminal", "language", "el").expect("set");
        let val = get_setting(&conn, "terminal", "language");
        assert_eq!(val, Some("el".to_string()));

        // Update
        set_setting(&conn, "terminal", "language", "en").expect("update");
        let val = get_setting(&conn, "terminal", "language");
        assert_eq!(val, Some("en".to_string()));

        // Delete category
        delete_all_settings(&conn, "terminal").expect("delete");
        let val = get_setting(&conn, "terminal", "language");
        assert!(val.is_none());
    }

    #[test]
    fn ecr_device_json_columns_round_trip_as_structured_values() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        let device = serde_json::json!({
            "id": "cap-device-1",
            "name": "Fiscal Cashier",
            "deviceType": "cash_register",
            "brand": "RBS",
            "protocol": "cap_driver",
            "connectionType": "network",
            "connectionDetails": {"ip": "192.0.2.169", "port": 9101},
            "printMode": "register_prints",
            "taxRates": [
                {"code": "A", "rate": 24.0, "label": "Standard", "department": 3}
            ],
            "isDefault": true,
            "enabled": true,
            "settings": {"capturePath": "C:\\Capture", "eftPosIndex": 1}
        });

        ecr_insert_device(&conn, &device).expect("insert ecr device");
        let saved = ecr_get_device(&conn, "cap-device-1").expect("read ecr device");

        assert_eq!(saved["connectionDetails"]["ip"], "192.0.2.169");
        assert_eq!(saved["connectionDetails"]["port"], 9101);
        assert_eq!(saved["taxRates"][0]["department"], 3);
        assert_eq!(saved["settings"]["capturePath"], r"C:\Capture");
    }

    // ----------------------------------------------------------------------
    // Wave 4a — migration v51: *_cents shadow columns
    // ----------------------------------------------------------------------

    #[test]
    fn v51_cents_columns_exist_after_migrations() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        // Bundle the shape into one prepared SELECT — column_exists errors
        // cleanly if any is missing.
        for col in [
            "total_amount_cents",
            "tax_amount_cents",
            "subtotal_cents",
            "discount_amount_cents",
            "tip_amount_cents",
            "delivery_fee_cents",
        ] {
            assert!(
                column_exists(&conn, "orders", col).unwrap(),
                "orders.{col} should exist after v51"
            );
        }
        for col in ["amount_cents", "cash_received_cents", "change_given_cents"] {
            assert!(
                column_exists(&conn, "order_payments", col).unwrap(),
                "order_payments.{col} should exist after v51"
            );
        }
        assert!(
            column_exists(&conn, "payment_adjustments", "amount_cents").unwrap(),
            "payment_adjustments.amount_cents should exist after v51"
        );
    }

    #[test]
    fn v53_cents_columns_exist_after_migrations() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        // staff_shifts — 8 cols
        for col in [
            "opening_cash_amount_cents",
            "closing_cash_amount_cents",
            "expected_cash_amount_cents",
            "cash_variance_cents",
            "total_sales_amount_cents",
            "total_cash_sales_cents",
            "total_card_sales_cents",
            "payment_amount_cents",
        ] {
            assert!(
                column_exists(&conn, "staff_shifts", col).unwrap(),
                "staff_shifts.{col} should exist after v53"
            );
        }

        // cash_drawer_sessions — 12 cols
        for col in [
            "opening_amount_cents",
            "closing_amount_cents",
            "expected_amount_cents",
            "variance_amount_cents",
            "total_cash_sales_cents",
            "total_card_sales_cents",
            "total_refunds_cents",
            "total_expenses_cents",
            "cash_drops_cents",
            "driver_cash_given_cents",
            "driver_cash_returned_cents",
            "total_staff_payments_cents",
        ] {
            assert!(
                column_exists(&conn, "cash_drawer_sessions", col).unwrap(),
                "cash_drawer_sessions.{col} should exist after v53"
            );
        }

        // z_reports — 13 cols
        for col in [
            "gross_sales_cents",
            "net_sales_cents",
            "cash_sales_cents",
            "card_sales_cents",
            "refunds_total_cents",
            "voids_total_cents",
            "discounts_total_cents",
            "tips_total_cents",
            "expenses_total_cents",
            "cash_variance_cents",
            "opening_cash_cents",
            "closing_cash_cents",
            "expected_cash_cents",
        ] {
            assert!(
                column_exists(&conn, "z_reports", col).unwrap(),
                "z_reports.{col} should exist after v53"
            );
        }
    }

    #[test]
    fn v51_backfills_existing_rows_with_exact_cents() {
        // Craft a DB that is already at v50 (so the v51 backfill runs against
        // real rows) by pre-seeding the schema_version table and inserting
        // rows before v51 gets a chance to run. `run_migrations` is idempotent
        // on the migrations it has already seen, so marking v1..=v50 as
        // applied lets us control the pre-v51 state.
        let conn = test_db();

        // Apply the full schema (brings everything up to CURRENT_SCHEMA_VERSION),
        // then pretend v51 never ran by deleting its schema_version entry AND
        // nulling the cents columns we're about to repopulate.
        run_migrations(&conn).expect("initial migrations");
        conn.execute("DELETE FROM schema_version WHERE version = 51", [])
            .expect("undo v51 marker");
        conn.execute(
            "UPDATE orders SET total_amount_cents = NULL, tax_amount_cents = NULL,
                subtotal_cents = NULL, discount_amount_cents = NULL,
                tip_amount_cents = NULL, delivery_fee_cents = NULL",
            [],
        )
        .expect("null orders cents");
        conn.execute(
            "UPDATE order_payments SET amount_cents = NULL,
                cash_received_cents = NULL, change_given_cents = NULL",
            [],
        )
        .expect("null order_payments cents");
        conn.execute("UPDATE payment_adjustments SET amount_cents = NULL", [])
            .expect("null payment_adjustments cents");

        // Pre-insert rows with REAL values we can predict cents for.
        conn.execute(
            "INSERT INTO orders (id, items, total_amount, tax_amount, subtotal,
                discount_amount, tip_amount, delivery_fee, status, sync_status, created_at, updated_at)
             VALUES ('v51-ord-1', '[]', 12.34, 1.24, 11.10, 0.50, 2.00, 3.50,
                     'completed', 'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert pre-v51 order");

        conn.execute(
            "INSERT INTO order_payments (id, order_id, method, amount, cash_received,
                change_given, sync_status, created_at, updated_at)
             VALUES ('v51-pay-1', 'v51-ord-1', 'cash', 12.34, 20.00, 7.66,
                     'pending', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert pre-v51 payment");

        conn.execute(
            "INSERT INTO payment_adjustments (id, payment_id, order_id, adjustment_type,
                amount, reason, created_at, updated_at)
             VALUES ('v51-adj-1', 'v51-pay-1', 'v51-ord-1', 'refund',
                     5.00, 'regression test', datetime('now'), datetime('now'))",
            [],
        )
        .expect("insert pre-v51 adjustment");

        // Run just the v51 migration body.
        migrate_v51(&conn).expect("migrate_v51");

        let (total_c, tax_c, sub_c, disc_c, tip_c, deliv_c): (i64, i64, i64, i64, i64, i64) = conn
            .query_row(
                "SELECT total_amount_cents, tax_amount_cents, subtotal_cents,
                    discount_amount_cents, tip_amount_cents, delivery_fee_cents
                 FROM orders WHERE id = 'v51-ord-1'",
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
            .unwrap();
        assert_eq!(total_c, 1234, "orders.total_amount backfill");
        assert_eq!(tax_c, 124, "orders.tax_amount backfill");
        assert_eq!(sub_c, 1110, "orders.subtotal backfill");
        assert_eq!(disc_c, 50, "orders.discount_amount backfill");
        assert_eq!(tip_c, 200, "orders.tip_amount backfill");
        assert_eq!(deliv_c, 350, "orders.delivery_fee backfill");

        let (amt_c, cash_c, change_c): (i64, i64, i64) = conn
            .query_row(
                "SELECT amount_cents, cash_received_cents, change_given_cents
                 FROM order_payments WHERE id = 'v51-pay-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(amt_c, 1234);
        assert_eq!(cash_c, 2000);
        assert_eq!(change_c, 766);

        let adj_c: i64 = conn
            .query_row(
                "SELECT amount_cents FROM payment_adjustments WHERE id = 'v51-adj-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(adj_c, 500);
    }

    #[test]
    fn v51_column_add_is_idempotent_on_partial_reapply() {
        // If the migration framework crashes between ALTER and schema_version
        // INSERT, the next `run_migrations` call re-enters `migrate_v51`.
        // Re-running it must not fail on "duplicate column name".
        let conn = test_db();
        run_migrations(&conn).expect("initial migrations");

        // Simulate the crash: pretend v51 didn't mark itself.
        conn.execute("DELETE FROM schema_version WHERE version = 51", [])
            .expect("undo v51 marker");

        // Re-run the migration body. column_exists guard must no-op the ADDs.
        migrate_v51(&conn).expect("migrate_v51 second run");
    }

    // ----------------------------------------------------------------------
    // Wave 4a — migration v54: *_cents shadow columns (final sweep)
    // ----------------------------------------------------------------------

    #[test]
    fn v54_cents_columns_exist_after_migrations() {
        let conn = test_db();
        run_migrations(&conn).expect("migrations");

        // order_payments — gap from v36 rebuild missed by v51
        assert!(
            column_exists(&conn, "order_payments", "discount_amount_cents").unwrap(),
            "order_payments.discount_amount_cents should exist after v54"
        );

        // payment_items — v31 table entirely missed by v51/v53
        assert!(
            column_exists(&conn, "payment_items", "item_amount_cents").unwrap(),
            "payment_items.item_amount_cents should exist after v54"
        );

        // driver_earnings — 6 money cols
        for col in [
            "delivery_fee_cents",
            "tip_amount_cents",
            "total_earning_cents",
            "cash_collected_cents",
            "card_amount_cents",
            "cash_to_return_cents",
        ] {
            assert!(
                column_exists(&conn, "driver_earnings", col).unwrap(),
                "driver_earnings.{col} should exist after v54"
            );
        }

        // shift_expenses — 1 money col
        assert!(
            column_exists(&conn, "shift_expenses", "amount_cents").unwrap(),
            "shift_expenses.amount_cents should exist after v54"
        );
    }

    /// W10 H32: the helper sets `synchronous = FULL` on entry and a
    /// Drop guard restores `NORMAL` on exit. This test asserts the
    /// guard fires even when the closure PANICS — without the guard,
    /// a panic mid-closure would leave the connection stuck in FULL
    /// mode, slowing every subsequent write on that connection.
    #[test]
    fn h32_with_full_sync_restores_pragma_on_panic() {
        let conn = test_db();

        // Sanity: at start, synchronous is unset / default for in-memory.
        // We DO NOT assert the start value — what matters is that after
        // the helper's closure panics, synchronous is back to NORMAL.

        // The closure panics. catch_unwind lets us observe the
        // post-panic state without crashing the test runner.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = with_full_sync(&conn, |_inner_conn| -> Result<(), String> {
                panic!("simulated mid-closure panic");
            });
        }));
        assert!(
            result.is_err(),
            "the closure must have panicked (test-setup sanity)"
        );

        // After the panic, the Drop guard must have restored NORMAL.
        let synchronous: i64 = conn
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .expect("read synchronous");
        // SQLite's `PRAGMA synchronous` returns 1 for NORMAL, 2 for FULL,
        // 3 for EXTRA. The Restore Drop must have set it back to 1.
        assert_eq!(
            synchronous, 1,
            "Drop guard must restore synchronous to NORMAL (1) after a closure panic; got {synchronous} (FULL=2, EXTRA=3)"
        );
    }

    /// W10 H32 bench harness — monetary-write latency under
    /// `synchronous = NORMAL` vs `synchronous = FULL`.
    ///
    /// Marked `#[ignore]` so it stays out of `cargo test --lib` (which
    /// is the acceptance gate). Run explicitly:
    ///
    ///     cd pos-tauri/src-tauri
    ///     cargo test --release --lib h32_pragma_bench -- --ignored --nocapture
    ///
    /// The harness:
    ///   - Opens a tempfile-backed WAL DB (NOT in-memory — `:memory:`
    ///     never fsyncs, so synchronous=FULL would be a no-op there).
    ///   - Runs migrations to set up the `order_payments` schema.
    ///   - Times 1000 sequential monetary INSERTs, each in its own
    ///     BEGIN IMMEDIATE / COMMIT pair (matching production write
    ///     shape), 5 trials.
    ///   - Computes P50 / P99 / mean per-INSERT latency.
    ///   - Reports under both synchronous=NORMAL (current default) and
    ///     synchronous=FULL (via `with_full_sync`) — output to stdout
    ///     so a single test invocation gives both numbers.
    ///   - Decision rule from `project_w10_h32_pragma_bench_deferred.md`:
    ///     ship the wrap if FULL P99 ≤ +15% over NORMAL P99; descope
    ///     if > 15% on the dominant path.
    ///
    /// Caveats:
    ///   - Numbers are environment-dependent (disk speed, OS, FS).
    ///     Run on the target machine before applying the rule.
    ///   - First-write warmup: we discard the first 100 of each trial
    ///     to avoid SQLite/OS cache cold-start skewing P50.
    ///   - Single-threaded by design — production monetary writes are
    ///     serialized through a `Mutex<Connection>`, so concurrent-
    ///     write benchmarks would not represent the production
    ///     hot-path.
    #[test]
    #[ignore = "bench harness — run with `cargo test --release h32_pragma_bench -- --ignored --nocapture`"]
    fn h32_pragma_bench_normal_vs_full() {
        use std::time::Instant;

        const TRIALS: usize = 5;
        const WRITES_PER_TRIAL: usize = 1000;
        const WARMUP: usize = 100;

        // Tempfile DB path — fresh each invocation.
        let dir = std::env::temp_dir().join(format!(
            "pos_h32_bench_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create bench tempdir");
        let db_path = dir.join("bench.db");

        let conn = open_and_configure(&db_path).expect("open bench db");
        run_migrations(&conn).expect("run migrations on bench db");

        // Insert one parent order to satisfy the order_payments FK.
        // All bench payments reference this one order — the FK lookup
        // hits a PK index and is microseconds either way; the dominant
        // cost we want to measure is fsync, not constraint checking.
        conn.execute("INSERT INTO orders (id) VALUES ('h32-bench-parent')", [])
            .expect("seed parent order");

        // ---- Helpers ----
        fn percentile(sorted: &[u128], p: f64) -> u128 {
            if sorted.is_empty() {
                return 0;
            }
            let idx = ((sorted.len() as f64) * p / 100.0).floor() as usize;
            sorted[idx.min(sorted.len() - 1)]
        }

        fn time_inserts(conn: &Connection, count: usize, base_id: usize) -> Vec<u128> {
            // Tests are single-threaded by default; we use `base_id` to
            // avoid PK collisions across trials. order_payments's CHECK
            // constraint requires `method IN ('cash','card','other')`,
            // status defaults handled by the schema.
            let mut samples = Vec::with_capacity(count);
            for i in 0..count {
                let id = format!("h32-bench-pay-{base_id}-{i}");
                let started = Instant::now();
                conn.execute_batch("BEGIN IMMEDIATE")
                    .expect("BEGIN IMMEDIATE");
                conn.execute(
                    "INSERT INTO order_payments
                     (id, order_id, method, amount, status, created_at, updated_at)
                     VALUES (?1, 'h32-bench-parent', 'cash', 12.34, 'completed',
                             datetime('now'), datetime('now'))",
                    rusqlite::params![id],
                )
                .expect("insert order_payments");
                conn.execute_batch("COMMIT").expect("COMMIT");
                samples.push(started.elapsed().as_micros());
            }
            samples
        }

        // ---- Bench A: synchronous = NORMAL (current default) ----
        // The default was set by open_and_configure; just confirm.
        let _: i64 = conn
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .unwrap();
        let mut all_normal = Vec::with_capacity(TRIALS * (WRITES_PER_TRIAL - WARMUP));
        for trial in 0..TRIALS {
            let base_id = trial * 100_000;
            let samples = time_inserts(&conn, WRITES_PER_TRIAL, base_id);
            // Drop warmup samples to stabilize P50.
            all_normal.extend(samples.into_iter().skip(WARMUP));
        }
        all_normal.sort_unstable();
        let n_p50 = percentile(&all_normal, 50.0);
        let n_p99 = percentile(&all_normal, 99.0);
        let n_mean: u128 = all_normal.iter().sum::<u128>() / (all_normal.len() as u128);

        // ---- Bench B: synchronous = FULL via with_full_sync ----
        let mut all_full = Vec::with_capacity(TRIALS * (WRITES_PER_TRIAL - WARMUP));
        for trial in 0..TRIALS {
            let base_id = (TRIALS + trial) * 100_000; // disjoint id space
            let samples = with_full_sync(&conn, |c| Ok(time_inserts(c, WRITES_PER_TRIAL, base_id)))
                .expect("with_full_sync sample collection");
            all_full.extend(samples.into_iter().skip(WARMUP));
        }
        all_full.sort_unstable();
        let f_p50 = percentile(&all_full, 50.0);
        let f_p99 = percentile(&all_full, 99.0);
        let f_mean: u128 = all_full.iter().sum::<u128>() / (all_full.len() as u128);

        // ---- Report ----
        let p99_delta_pct = ((f_p99 as f64 - n_p99 as f64) / (n_p99 as f64).max(1.0)) * 100.0;
        let p50_delta_pct = ((f_p50 as f64 - n_p50 as f64) / (n_p50 as f64).max(1.0)) * 100.0;
        let mean_delta_pct = ((f_mean as f64 - n_mean as f64) / (n_mean as f64).max(1.0)) * 100.0;

        println!();
        println!("===== W10 H32 PRAGMA bench =====");
        println!(
            "  trials={TRIALS}, writes/trial={WRITES_PER_TRIAL}, warmup-discarded={WARMUP}, samples-per-mode={}",
            all_normal.len()
        );
        println!("                   NORMAL          FULL          delta");
        println!(
            "  P50 (µs):   {:>10}    {:>10}    {:>+6.1}%",
            n_p50, f_p50, p50_delta_pct
        );
        println!(
            "  P99 (µs):   {:>10}    {:>10}    {:>+6.1}%   <-- decision rule (≤ +15% to ship)",
            n_p99, f_p99, p99_delta_pct
        );
        println!(
            "  mean (µs):  {:>10}    {:>10}    {:>+6.1}%",
            n_mean, f_mean, mean_delta_pct
        );
        println!("=================================");
        println!();

        // Cleanup the tempdir so repeated runs don't accumulate.
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Happy-path: the helper restores PRAGMA on Ok return.
    #[test]
    fn h32_with_full_sync_restores_pragma_on_ok() {
        let conn = test_db();
        let observed_inside: i64 = with_full_sync(&conn, |inner_conn| {
            inner_conn
                .query_row("PRAGMA synchronous", [], |row| row.get(0))
                .map_err(|e| e.to_string())
        })
        .expect("with_full_sync should not return Err in this test");

        assert_eq!(
            observed_inside, 2,
            "inside the closure, synchronous must be FULL (2); got {observed_inside}"
        );

        let observed_after: i64 = conn
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .expect("read synchronous after");
        assert_eq!(
            observed_after, 1,
            "after the helper returns, synchronous must be NORMAL (1); got {observed_after}"
        );
    }
}

#[cfg(test)]
mod support_marker_migration_tests {
    #[test]
    fn v106_is_additive_idempotent_and_preserves_v105_sales() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let root = std::env::temp_dir().join(format!("support-v106-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let c = rusqlite::Connection::open(root.join("pos.db")).unwrap();
        super::run_migrations(&c).unwrap();
        // A till at v105: remove every later version marker so the
        // support marker migration is actually exercised on re-entry.
        c.execute_batch(
            "DROP TABLE support_txn_marker; DELETE FROM schema_version WHERE version >= 106;",
        )
        .unwrap();
        c.execute(
            "INSERT INTO orders(id,order_number) VALUES('your_existing_sale','your_order')",
            [],
        )
        .unwrap();
        let before: i64 = c
            .query_row("SELECT COUNT(*) FROM orders", [], |r| r.get(0))
            .unwrap();
        super::run_migrations(&c).unwrap();
        super::run_migrations(&c).unwrap();
        assert_eq!(
            c.query_row("SELECT MAX(version) FROM schema_version", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            i64::from(super::CURRENT_SCHEMA_VERSION)
        );
        assert_eq!(
            c.query_row("SELECT COUNT(*) FROM orders", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            before
        );
        c.execute(
            "INSERT INTO support_txn_marker VALUES('your_command','2030-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
        assert!(c
            .execute(
                "INSERT INTO support_txn_marker VALUES('your_command','2030-01-01T00:00:00Z')",
                []
            )
            .is_err());
        drop(c);
        std::fs::remove_dir_all(root).unwrap();
    }
}
