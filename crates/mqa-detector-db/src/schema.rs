// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Extensible SQLite schema definition and versioned migration runner.
//!
//! ## Evolution Policy
//! - Early bootstrap versions (`schema_version < MIN_MIGRATABLE_SCHEMA_VERSION`) may drop and
//!   recreate the database cleanly rather than carrying throwaway prototype migrations.
//! - Once settled (`schema_version >= MIN_MIGRATABLE_SCHEMA_VERSION`), every schema bump adds an
//!   ordered transactional forward migration in [`FORWARD_MIGRATIONS`] preserving user data,
//!   roots, and scan history, recorded in `schema_migrations`.
//! - Opening a database created by a *newer* schema version (`stored > DB_SCHEMA_VERSION`) fails
//!   safely with an actionable error instead of dropping or corrupting data.
//! - SQLite `PRAGMA application_id = 0x4D514431` (`"MQD1"`) guards against accidentally dropping
//!   tables in an unrelated foreign database that happens to contain a `meta` table.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::queries::now_utc_rfc3339_and_epoch;

/// Current SQLite schema version.
pub const DB_SCHEMA_VERSION: u32 = 4;

/// Lowest schema version that migrates forward in place rather than dropping & recreating.
pub const MIN_MIGRATABLE_SCHEMA_VERSION: u32 = 2;

/// SQLite `PRAGMA application_id` marker (`"MQD1"` = `0x4D514431`).
pub const MQD_APPLICATION_ID: i32 = 0x4D51_4431;

/// Outcome returned by [`init_schema`] for diagnostics/logging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaInitOutcome {
    CreatedFresh { version: u32 },
    UpToDate { version: u32 },
    RecreatedFromEarlyVersion { from_version: u32, to_version: u32 },
    MigratedForward { from_version: u32, to_version: u32 },
    ReadOnly { version: u32 },
}

pub const SCHEMA_LATEST_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY,
    description TEXT NOT NULL,
    applied_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS roots (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    path TEXT NOT NULL UNIQUE,
    role TEXT NOT NULL CHECK (role IN ('primary', 'alternative')),
    created_at TEXT NOT NULL,
    extra_json TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE IF NOT EXISTS runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    started_at TEXT NOT NULL,
    finished_at TEXT,
    mode TEXT NOT NULL DEFAULT 'full',
    args TEXT NOT NULL,
    detector_version INTEGER NOT NULL,
    code_checksum TEXT NOT NULL,
    files_scanned INTEGER NOT NULL DEFAULT 0,
    files_skipped INTEGER NOT NULL DEFAULT 0,
    stale_purged INTEGER NOT NULL DEFAULT 0,
    errors INTEGER NOT NULL DEFAULT 0,
    extra_json TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE IF NOT EXISTS files (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    root_id INTEGER NOT NULL REFERENCES roots(id) ON DELETE CASCADE,
    rel_path TEXT NOT NULL,
    size INTEGER NOT NULL,
    mtime INTEGER NOT NULL,
    file_created_at INTEGER,
    file_sha256 TEXT NOT NULL,
    streaminfo_md5 TEXT,
    audio_md5 TEXT,
    head_hash TEXT NOT NULL,
    channels INTEGER NOT NULL,
    channel_mask INTEGER NOT NULL DEFAULT 0,
    sample_rate INTEGER NOT NULL,
    bits_per_sample INTEGER NOT NULL,
    total_samples INTEGER NOT NULL,
    duration_s REAL NOT NULL,
    analyzed_at TEXT NOT NULL,
    analyzed_at_epoch INTEGER NOT NULL,
    detector_version INTEGER NOT NULL,
    code_checksum TEXT NOT NULL,
    run_id INTEGER REFERENCES runs(id) ON DELETE SET NULL,
    status TEXT NOT NULL,
    error_message TEXT,
    extra_json TEXT NOT NULL DEFAULT '{}',
    UNIQUE(root_id, rel_path)
);

CREATE INDEX IF NOT EXISTS idx_files_sha256 ON files(file_sha256);
CREATE INDEX IF NOT EXISTS idx_files_streaminfo_md5 ON files(streaminfo_md5);
CREATE INDEX IF NOT EXISTS idx_files_code_ver ON files(detector_version, code_checksum);
CREATE INDEX IF NOT EXISTS idx_files_analyzed_epoch ON files(analyzed_at_epoch);
CREATE INDEX IF NOT EXISTS idx_files_created_at ON files(file_created_at);

CREATE TABLE IF NOT EXISTS tags (
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    key TEXT NOT NULL,
    value TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_tags_file_key ON tags(file_id, key);

CREATE TABLE IF NOT EXISTS metrics (
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    value REAL NOT NULL,
    PRIMARY KEY (file_id, name)
);
CREATE INDEX IF NOT EXISTS idx_metrics_name ON metrics(name);

CREATE TABLE IF NOT EXISTS detections (
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    detector TEXT NOT NULL,
    verdict TEXT NOT NULL,
    confidence REAL NOT NULL,
    detail_json TEXT NOT NULL,
    PRIMARY KEY (file_id, detector)
);
CREATE INDEX IF NOT EXISTS idx_detections_verdict ON detections(detector, verdict);

CREATE TABLE IF NOT EXISTS fingerprints (
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    algo TEXT NOT NULL,
    duration_s REAL NOT NULL,
    data BLOB NOT NULL,
    envelope_json TEXT NOT NULL DEFAULT '[]',
    PRIMARY KEY (file_id, algo)
);

CREATE TABLE IF NOT EXISTS scores (
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    ranking_version INTEGER NOT NULL,
    weights_hash TEXT NOT NULL DEFAULT 'default',
    score REAL NOT NULL,
    grade TEXT NOT NULL,
    hard_gate TEXT,
    dims_json TEXT NOT NULL,
    explanation TEXT NOT NULL,
    computed_at TEXT NOT NULL,
    extra_json TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY (file_id, ranking_version)
);
CREATE INDEX IF NOT EXISTS idx_scores_grade ON scores(ranking_version, grade);

CREATE TABLE IF NOT EXISTS recordings (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    mbid TEXT,
    isrc TEXT,
    norm_artist TEXT NOT NULL,
    norm_title TEXT NOT NULL,
    extra_json TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE IF NOT EXISTS recording_members (
    recording_id INTEGER NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    match_method TEXT NOT NULL,
    match_confidence REAL NOT NULL,
    master_group INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (recording_id, file_id)
);
CREATE INDEX IF NOT EXISTS idx_rec_members_file ON recording_members(file_id);

CREATE TABLE IF NOT EXISTS recommendations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    current_file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    candidate_file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    ranking_version INTEGER NOT NULL,
    delta REAL NOT NULL,
    same_master INTEGER NOT NULL,
    reason TEXT NOT NULL,
    album_level INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    extra_json TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX IF NOT EXISTS idx_rec_current ON recommendations(current_file_id);
CREATE INDEX IF NOT EXISTS idx_rec_candidate ON recommendations(candidate_file_id);
"#;

const DROP_ALL_TABLES_SQL: &str = r#"
DROP TABLE IF EXISTS recommendations;
DROP TABLE IF EXISTS recording_members;
DROP TABLE IF EXISTS recordings;
DROP TABLE IF EXISTS scores;
DROP TABLE IF EXISTS fingerprints;
DROP TABLE IF EXISTS detections;
DROP TABLE IF EXISTS metrics;
DROP TABLE IF EXISTS tags;
DROP TABLE IF EXISTS files;
DROP TABLE IF EXISTS runs;
DROP TABLE IF EXISTS roots;
DROP TABLE IF EXISTS schema_migrations;
DROP TABLE IF EXISTS meta;
"#;

/// Verify an existing database opened strictly read-only without mutating anything.
pub fn verify_readonly_schema(conn: &Connection) -> Result<SchemaInitOutcome, String> {
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| format!("failed to configure read-only PRAGMA: {e}"))?;

    let meta_exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta')",
            [],
            |r| r.get(0),
        )
        .map_err(|e| format!("failed to inspect sqlite_master: {e}"))?;

    if !meta_exists {
        return Err(
            "database is not initialized (missing 'meta' table); run `mqa-detector scan` first"
                .into(),
        );
    }

    let stored_ver: u32 = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| format!("failed to read meta.schema_version: {e}"))?
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| "database is missing a valid 'schema_version' entry".to_string())?;

    if stored_ver > DB_SCHEMA_VERSION {
        return Err(format!(
            "database schema version {stored_ver} is newer than this binary supports (v{DB_SCHEMA_VERSION})"
        ));
    }
    if stored_ver < DB_SCHEMA_VERSION {
        return Err(format!(
            "database schema version {stored_ver} requires migration to v{DB_SCHEMA_VERSION}; run a write command (e.g. `mqa-detector scan` or `rank`) first"
        ));
    }

    Ok(SchemaInitOutcome::ReadOnly {
        version: stored_ver,
    })
}

pub fn init_schema(conn: &mut Connection) -> Result<SchemaInitOutcome, String> {
    // SYS-6: Configure only non-persistent connection-level PRAGMAs first and probe the database
    // read-only before running `PRAGMA journal_mode = WAL`, so foreign SQLite files are left untouched.
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 15000;",
    )
    .map_err(|e| format!("failed to configure SQLite PRAGMAs: {e}"))?;

    let app_id: i32 = conn
        .query_row("PRAGMA application_id", [], |r| r.get(0))
        .unwrap_or(0);

    let probe_tables: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| format!("failed to inspect sqlite_master: {e}"))?;

    if probe_tables > 0 {
        if app_id != 0 && app_id != MQD_APPLICATION_ID {
            return Err(format!(
                "refusing to open foreign SQLite database (application_id=0x{app_id:08X}, expected 0x{MQD_APPLICATION_ID:08X})"
            ));
        }
        let meta_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta')",
                [],
                |r| r.get(0),
            )
            .map_err(|e| format!("failed to inspect sqlite_master: {e}"))?;
        if !meta_exists {
            return Err(
                "refusing to overwrite a non-empty SQLite database that was not created by mqa_detector"
                    .into(),
            );
        }
        let stored_ver: Option<u32> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| format!("failed to read meta.schema_version: {e}"))?
            .and_then(|s| s.parse::<u32>().ok());
        match stored_ver {
            None if app_id != MQD_APPLICATION_ID => {
                return Err(
                    "refusing to overwrite foreign SQLite database with 'meta' table but no mqa_detector schema_version"
                        .into(),
                );
            }
            Some(cur_ver) if cur_ver > DB_SCHEMA_VERSION => {
                return Err(format!(
                    "database schema version {cur_ver} is newer than this binary supports (v{DB_SCHEMA_VERSION}); upgrade mqa-detector rather than downgrading the database"
                ));
            }
            _ => {}
        }
    }

    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;",
    )
    .map_err(|e| format!("failed to configure SQLite journal PRAGMAs: {e}"))?;

    let (outcome, set_app_id) = {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("failed to start schema transaction: {e}"))?;

        let table_count: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| format!("failed to inspect sqlite_master: {e}"))?;

        if table_count == 0 {
            create_fresh_latest(&tx)?;
            let out = SchemaInitOutcome::CreatedFresh {
                version: DB_SCHEMA_VERSION,
            };
            tx.commit()
                .map_err(|e| format!("failed to commit schema creation: {e}"))?;
            (out, true)
        } else {
            let meta_exists: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta')",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| format!("failed to inspect sqlite_master: {e}"))?;

            if !meta_exists {
                return Err(
                    "refusing to overwrite a non-empty SQLite database that was not created by mqa_detector"
                        .into(),
                );
            }

            let stored_ver: Option<u32> = tx
                .query_row(
                    "SELECT value FROM meta WHERE key = 'schema_version'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(|e| format!("failed to read meta.schema_version: {e}"))?
                .and_then(|s| s.parse::<u32>().ok());

            // Guard foreign DBs: if application_id is set to some other app, OR schema_version is absent
            // and application_id != MQD_APPLICATION_ID, refuse to drop tables.
            if app_id != 0 && app_id != MQD_APPLICATION_ID {
                return Err(format!(
                    "refusing to open foreign SQLite database (application_id=0x{app_id:08X}, expected 0x{MQD_APPLICATION_ID:08X})"
                ));
            }
            match stored_ver {
                None => {
                    if app_id != MQD_APPLICATION_ID {
                        return Err(
                            "refusing to overwrite foreign SQLite database with 'meta' table but no mqa_detector schema_version"
                                .into(),
                        );
                    }
                    tx.execute_batch(DROP_ALL_TABLES_SQL)
                        .map_err(|e| format!("failed to drop unversioned DB: {e}"))?;
                    create_fresh_latest(&tx)?;
                    tx.commit()
                        .map_err(|e| format!("failed to commit unversioned DB recreation: {e}"))?;
                    (
                        SchemaInitOutcome::RecreatedFromEarlyVersion {
                            from_version: 0,
                            to_version: DB_SCHEMA_VERSION,
                        },
                        true,
                    )
                }
                Some(cur_ver) if cur_ver > DB_SCHEMA_VERSION => {
                    return Err(format!(
                        "database schema version {cur_ver} is newer than this binary supports (v{DB_SCHEMA_VERSION}); upgrade mqa-detector rather than downgrading the database"
                    ));
                }
                Some(cur_ver) if cur_ver == DB_SCHEMA_VERSION => {
                    tx.execute_batch(SCHEMA_LATEST_SQL).map_err(|e| {
                        format!("failed to verify schema v{DB_SCHEMA_VERSION}: {e}")
                    })?;
                    tx.commit()
                        .map_err(|e| format!("failed to commit schema verification: {e}"))?;
                    (
                        SchemaInitOutcome::UpToDate { version: cur_ver },
                        app_id == 0,
                    )
                }
                Some(cur_ver) if cur_ver < MIN_MIGRATABLE_SCHEMA_VERSION => {
                    tx.execute_batch(DROP_ALL_TABLES_SQL)
                        .map_err(|e| format!("failed to drop early schema v{cur_ver}: {e}"))?;
                    create_fresh_latest(&tx)?;
                    tx.commit()
                        .map_err(|e| format!("failed to commit schema recreation: {e}"))?;
                    (
                        SchemaInitOutcome::RecreatedFromEarlyVersion {
                            from_version: cur_ver,
                            to_version: DB_SCHEMA_VERSION,
                        },
                        true,
                    )
                }
                Some(cur_ver) => {
                    run_forward_migrations(&tx, cur_ver, DB_SCHEMA_VERSION)?;
                    tx.commit()
                        .map_err(|e| format!("failed to commit schema migration: {e}"))?;
                    (
                        SchemaInitOutcome::MigratedForward {
                            from_version: cur_ver,
                            to_version: DB_SCHEMA_VERSION,
                        },
                        true,
                    )
                }
            }
        }
    };

    if set_app_id {
        let _ = conn.execute_batch(&format!("PRAGMA application_id = {MQD_APPLICATION_ID};"));
    }
    Ok(outcome)
}

fn create_fresh_latest(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    let (now_str, _) = now_utc_rfc3339_and_epoch();
    tx.execute_batch(SCHEMA_LATEST_SQL)
        .map_err(|e| format!("failed to apply schema v{DB_SCHEMA_VERSION}: {e}"))?;
    tx.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', ?1)",
        params![DB_SCHEMA_VERSION.to_string()],
    )
    .map_err(|e| format!("{e}"))?;
    tx.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('min_migratable_version', ?1)",
        params![MIN_MIGRATABLE_SCHEMA_VERSION.to_string()],
    )
    .map_err(|e| format!("{e}"))?;
    tx.execute(
        "INSERT OR IGNORE INTO meta (key, value) VALUES ('created_at', ?1)",
        params![now_str],
    )
    .map_err(|e| format!("{e}"))?;
    tx.execute(
        "INSERT OR REPLACE INTO schema_migrations (version, description, applied_at)
         VALUES (?1, ?2, ?3)",
        params![
            DB_SCHEMA_VERSION,
            "Extensible v3 schema with FK cascade indexes, extra_json columns, weights_hash, and application_id",
            now_str
        ],
    )
    .map_err(|e| format!("{e}"))?;
    Ok(())
}

type MigrationStep = (
    u32,
    &'static str,
    fn(&rusqlite::Transaction<'_>) -> Result<(), String>,
);

/// Ordered transactional forward migration steps for settled schema versions (`>= v2`).
const FORWARD_MIGRATIONS: &[MigrationStep] = &[
    (
        2,
        "Add FK cascade indexes on recommendations(candidate_file_id) and recording_members(file_id); drop duplicate idx_files_root_rel",
        |tx| {
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_rec_candidate ON recommendations(candidate_file_id);
                 CREATE INDEX IF NOT EXISTS idx_rec_members_file ON recording_members(file_id);
                 DROP INDEX IF EXISTS idx_files_root_rel;",
            )
            .map_err(|e| format!("v2->v3 DDL failed: {e}"))
        },
    ),
    (
        3,
        "Add files.file_created_at column (OS file creation timestamp) and index for date-cohort trend analysis",
        |tx| {
            tx.execute_batch(
                "ALTER TABLE files ADD COLUMN file_created_at INTEGER;
                 CREATE INDEX IF NOT EXISTS idx_files_created_at ON files(file_created_at);",
            )
            .map_err(|e| format!("v3->v4 DDL failed: {e}"))
        },
    ),
];

fn run_forward_migrations(
    tx: &rusqlite::Transaction<'_>,
    from_version: u32,
    to_version: u32,
) -> Result<(), String> {
    let mut ver = from_version;
    while ver < to_version {
        let next = ver + 1;
        let Some((_, desc, apply_fn)) = FORWARD_MIGRATIONS.iter().find(|(v, _, _)| *v == ver)
        else {
            return Err(format!(
                "missing forward migration handler from schema v{ver} to v{next}"
            ));
        };
        let (now_str, _) = now_utc_rfc3339_and_epoch();
        apply_fn(tx)?;
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', ?1)",
            params![next.to_string()],
        )
        .map_err(|e| format!("{e}"))?;
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('last_migrated_at', ?1)",
            params![now_str],
        )
        .map_err(|e| format!("{e}"))?;
        tx.execute(
            "INSERT OR REPLACE INTO schema_migrations (version, description, applied_at)
             VALUES (?1, ?2, ?3)",
            params![next, desc, now_str],
        )
        .map_err(|e| format!("{e}"))?;
        ver = next;
    }
    Ok(())
}
