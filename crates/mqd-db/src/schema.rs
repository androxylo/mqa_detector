// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Extensible SQLite schema definition and versioned migration runner.
//!
//! ## Evolution Policy
//! - Early bootstrap versions (`schema_version < MIN_MIGRATABLE_SCHEMA_VERSION`) may drop and
//!   recreate the database cleanly rather than carrying throwaway prototype migrations.
//! - Once settled (`schema_version >= MIN_MIGRATABLE_SCHEMA_VERSION`), every schema bump adds an
//!   ordered transactional forward migration in [`run_forward_migrations`] preserving user data,
//!   roots, and scan history, recorded in `schema_migrations`.
//! - Opening a database created by a *newer* schema version (`stored > DB_SCHEMA_VERSION`) fails
//!   safely with an actionable error instead of dropping or corrupting data.
//! - Tables carry `extra_json` columns and EAV tables (`metrics`, `detections`, `tags`, `meta`)
//!   so new detectors, metrics, and metadata fields rarely require DDL changes at all.

use rusqlite::{Connection, OptionalExtension, params};

use crate::queries::now_utc_rfc3339_and_epoch;

/// Current SQLite schema version.
pub const DB_SCHEMA_VERSION: u32 = 2;

/// Lowest schema version that migrates forward in place rather than dropping & recreating.
/// Versions `< 2` (initial prototype v1) are recreated cleanly; v2+ migrate forward in place.
pub const MIN_MIGRATABLE_SCHEMA_VERSION: u32 = 2;

/// Outcome returned by [`init_schema`] for diagnostics/logging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaInitOutcome {
    CreatedFresh { version: u32 },
    UpToDate { version: u32 },
    RecreatedFromEarlyVersion { from_version: u32, to_version: u32 },
    MigratedForward { from_version: u32, to_version: u32 },
}

pub const SCHEMA_V2_SQL: &str = r#"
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

CREATE INDEX IF NOT EXISTS idx_files_root_rel ON files(root_id, rel_path);
CREATE INDEX IF NOT EXISTS idx_files_sha256 ON files(file_sha256);
CREATE INDEX IF NOT EXISTS idx_files_streaminfo_md5 ON files(streaminfo_md5);
CREATE INDEX IF NOT EXISTS idx_files_code_ver ON files(detector_version, code_checksum);
CREATE INDEX IF NOT EXISTS idx_files_analyzed_epoch ON files(analyzed_at_epoch);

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
"#;

const DROP_ALL_TABLES_SQL: &str = r#"
PRAGMA foreign_keys = OFF;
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
PRAGMA foreign_keys = ON;
"#;

pub fn init_schema(conn: &mut Connection) -> Result<SchemaInitOutcome, String> {
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;",
    )
    .map_err(|e| format!("failed to configure SQLite PRAGMAs: {e}"))?;

    let meta_exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta')",
            [],
            |r| r.get(0),
        )
        .map_err(|e| format!("failed to inspect sqlite_master: {e}"))?;

    if !meta_exists {
        create_fresh_v2(conn)?;
        return Ok(SchemaInitOutcome::CreatedFresh {
            version: DB_SCHEMA_VERSION,
        });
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

    let Some(cur_ver) = stored_ver else {
        // Corrupt or unversioned early DB -> recreate cleanly.
        conn.execute_batch(DROP_ALL_TABLES_SQL)
            .map_err(|e| format!("failed to drop unversioned DB: {e}"))?;
        create_fresh_v2(conn)?;
        return Ok(SchemaInitOutcome::RecreatedFromEarlyVersion {
            from_version: 0,
            to_version: DB_SCHEMA_VERSION,
        });
    };

    if cur_ver > DB_SCHEMA_VERSION {
        return Err(format!(
            "database schema version {cur_ver} is newer than this binary supports (v{DB_SCHEMA_VERSION}); upgrade mqa-detector rather than downgrading the database"
        ));
    }

    if cur_ver == DB_SCHEMA_VERSION {
        // Ensure any new idempotent indexes exist without touching data.
        conn.execute_batch(SCHEMA_V2_SQL)
            .map_err(|e| format!("failed to verify schema v{DB_SCHEMA_VERSION}: {e}"))?;
        return Ok(SchemaInitOutcome::UpToDate { version: cur_ver });
    }

    if cur_ver < MIN_MIGRATABLE_SCHEMA_VERSION {
        // Early bootstrap version: dropping and recreating is explicitly allowed.
        conn.execute_batch(DROP_ALL_TABLES_SQL)
            .map_err(|e| format!("failed to drop early schema v{cur_ver}: {e}"))?;
        create_fresh_v2(conn)?;
        return Ok(SchemaInitOutcome::RecreatedFromEarlyVersion {
            from_version: cur_ver,
            to_version: DB_SCHEMA_VERSION,
        });
    }

    // Settled version (cur_ver >= MIN_MIGRATABLE_SCHEMA_VERSION): run forward migrations in place.
    run_forward_migrations(conn, cur_ver, DB_SCHEMA_VERSION)?;
    Ok(SchemaInitOutcome::MigratedForward {
        from_version: cur_ver,
        to_version: DB_SCHEMA_VERSION,
    })
}

fn create_fresh_v2(conn: &mut Connection) -> Result<(), String> {
    let (now_str, _) = now_utc_rfc3339_and_epoch();
    let tx = conn
        .transaction()
        .map_err(|e| format!("failed to start schema creation tx: {e}"))?;
    tx.execute_batch(SCHEMA_V2_SQL)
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
            "Extensible v2 baseline with extra_json columns, weights_hash, run mode, and migration audit",
            now_str
        ],
    )
    .map_err(|e| format!("{e}"))?;
    tx.commit()
        .map_err(|e| format!("failed to commit schema creation: {e}"))?;
    Ok(())
}

type MigrationStep = (u32, &'static str, fn(&rusqlite::Transaction<'_>) -> Result<(), String>);

/// Ordered transactional forward migration steps for settled schema versions (`>= v2`).
/// Each entry upgrades `from_version -> from_version + 1` in place without dropping user data.
const FORWARD_MIGRATIONS: &[MigrationStep] = &[
    // Example for future v2 -> v3:
    // (2, "Add album_groups table", |tx| { tx.execute_batch("...").map_err(|e| e.to_string()) }),
];

fn run_forward_migrations(
    conn: &mut Connection,
    from_version: u32,
    to_version: u32,
) -> Result<(), String> {
    let mut ver = from_version;
    while ver < to_version {
        let next = ver + 1;
        let Some((_, desc, apply_fn)) = FORWARD_MIGRATIONS.iter().find(|(v, _, _)| *v == ver) else {
            return Err(format!(
                "missing forward migration handler from schema v{ver} to v{next}"
            ));
        };
        let (now_str, _) = now_utc_rfc3339_and_epoch();
        let tx = conn
            .transaction()
            .map_err(|e| format!("failed to start migration v{ver}->v{next}: {e}"))?;
        apply_fn(&tx)?;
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
        tx.commit()
            .map_err(|e| format!("failed to commit migration v{ver}->v{next}: {e}"))?;
        ver = next;
    }
    Ok(())
}
