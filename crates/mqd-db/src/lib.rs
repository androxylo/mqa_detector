// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! `mqd-db`: SQLite storage layer with per-track timestamps, file & code checksums,
//! incremental scan lookups, transactional forward migrations, and safe cascading purging.

pub mod models;
pub mod queries;
pub mod schema;
pub mod stats;
pub mod trends;

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

pub struct Database {
    pub(crate) conn: Connection,
    pub schema_outcome: schema::SchemaInitOutcome,
    read_only: bool,
}

impl Database {
    /// Open (or create) the SQLite database at `path` for read/write, ensuring parent dirs exist.
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    format!("failed to create DB directory '{}': {e}", parent.display())
                })?;
            }
        }
        let mut conn = Connection::open(path)
            .map_err(|e| format!("failed to open SQLite DB '{}': {e}", path.display()))?;
        let schema_outcome = schema::init_schema(&mut conn)?;
        Ok(Self {
            conn,
            schema_outcome,
            read_only: false,
        })
    }

    /// Open an existing SQLite database strictly read-only. Never creates a missing file or
    /// runs schema migrations (ideal for `status`, `stats`, `report`, `explain`, and `mcp`).
    pub fn open_readonly(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Err(format!(
                "database '{}' does not exist (run `mqa-detector scan` first)",
                path.display()
            ));
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)
            .map_err(|e| format!("failed to open SQLite DB '{}' read-only: {e}", path.display()))?;
        let schema_outcome = schema::verify_readonly_schema(&conn)?;
        Ok(Self {
            conn,
            schema_outcome,
            read_only: true,
        })
    }

    /// Open an in-memory SQLite database (useful for tests).
    pub fn open_in_memory() -> Result<Self, String> {
        let mut conn = Connection::open_in_memory()
            .map_err(|e| format!("failed to open in-memory DB: {e}"))?;
        let schema_outcome = schema::init_schema(&mut conn)?;
        Ok(Self {
            conn,
            schema_outcome,
            read_only: false,
        })
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Default OS-standard database location outside any music folder:
    /// - Windows: `%APPDATA%\mqa_detector\library.db`
    /// - Unix/macOS: `$XDG_DATA_HOME/mqa_detector/library.db` or `$HOME/.local/share/mqa_detector/library.db`
    pub fn default_db_path() -> PathBuf {
        #[cfg(windows)]
        {
            if let Ok(appdata) = std::env::var("APPDATA") {
                return PathBuf::from(appdata).join("mqa_detector").join("library.db");
            }
        }
        #[cfg(not(windows))]
        {
            if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
                return PathBuf::from(xdg).join("mqa_detector").join("library.db");
            }
            if let Ok(home) = std::env::var("HOME") {
                return PathBuf::from(home)
                    .join(".local")
                    .join("share")
                    .join("mqa_detector")
                    .join("library.db");
            }
        }
        std::env::temp_dir().join("mqa_detector").join("library.db")
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashSet};

    use mqd_core::types::{
        DetectionRecord, DetectorVerdict, FileIdentity, FlacHeaderInfo, TrackAnalysis,
    };
    use mqd_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION};

    use super::*;
    use crate::models::{FileFreshness, RootRole};

    fn dummy_analysis() -> TrackAnalysis {
        let mut metrics = BTreeMap::new();
        metrics.insert("dr".into(), 12.5);
        TrackAnalysis {
            header: FlacHeaderInfo {
                channels: 2,
                channel_mask: 3,
                sample_rate: 44_100,
                bits_per_sample: 16,
                total_samples: Some(44_100 * 60),
                streaminfo_md5: Some("0123456789abcdef0123456789abcdef".into()),
                tags: vec![("TITLE".into(), "Track 1".into())],
                cuesheet_pre_emphasis: false,
            },
            decoded_frames: 44_100 * 60,
            duration_s: 60.0,
            audio_md5: Some("0123456789abcdef0123456789abcdef".into()),
            md5_matches: Some(true),
            decode_error: None,
            metrics,
            detections: vec![DetectionRecord::new(
                "mqa_signal",
                DetectorVerdict::Negative,
                0.99,
                serde_json::json!({"sync_hits": 0}),
            )],
            loudness_envelope_db: vec![-18.0, -16.0],
            chromaprint_pcm_11025: Vec::new(),
        }
    }

    #[test]
    fn rfc3339_utc_formatter_is_exact() {
        assert_eq!(queries::format_unix_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            queries::format_unix_rfc3339(1_700_000_000),
            "2023-11-14T22:13:20Z"
        );
        assert_eq!(
            queries::format_unix_rfc3339(1_796_050_800),
            "2026-11-30T15:00:00Z"
        );
    }

    #[test]
    fn schema_evolution_recreates_v1_migrates_v2_and_guards_foreign_and_downgrade() {
        // 1. Pre-settled v1 DB cleanly drops & recreates to current v3
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO meta VALUES ('schema_version', '1');
             CREATE TABLE legacy_dummy (x INT);",
        )
        .unwrap();
        let outcome = schema::init_schema(&mut conn).unwrap();
        assert_eq!(
            outcome,
            schema::SchemaInitOutcome::RecreatedFromEarlyVersion {
                from_version: 1,
                to_version: schema::DB_SCHEMA_VERSION,
            }
        );

        // 2. Settled v2 DB migrates forward in place to v4 preserving roots/rows, adding FK indexes and file_created_at!
        let mut conn2 = Connection::open_in_memory().unwrap();
        let v2_sql = schema::SCHEMA_LATEST_SQL
            .replace("    file_created_at INTEGER,\n", "")
            .replace("CREATE INDEX IF NOT EXISTS idx_files_created_at ON files(file_created_at);\n", "");
        conn2.execute_batch(&v2_sql).unwrap();
        conn2
            .execute_batch(
                "DROP INDEX IF EXISTS idx_rec_candidate;
                 DROP INDEX IF EXISTS idx_rec_members_file;
                 INSERT INTO meta VALUES ('schema_version', '2');
                 INSERT INTO roots (path, role, created_at) VALUES ('/music/keep', 'primary', '2026-01-01T00:00:00Z');",
            )
            .unwrap();
        let mig = schema::init_schema(&mut conn2).unwrap();
        assert_eq!(
            mig,
            schema::SchemaInitOutcome::MigratedForward {
                from_version: 2,
                to_version: 4
            }
        );
        let kept: String = conn2
            .query_row("SELECT path FROM roots LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(kept, "/music/keep");
        let idx_exists: bool = conn2
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name='idx_rec_candidate')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(idx_exists);

        // 3. Foreign DB with meta table but no schema_version is refused safely
        let mut foreign = Connection::open_in_memory().unwrap();
        foreign
            .execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        assert!(schema::init_schema(&mut foreign).is_err());

        // 4. Newer schema version refuses to downgrade/clobber
        conn2
            .execute("UPDATE meta SET value = '99' WHERE key = 'schema_version'", [])
            .unwrap();
        let err = schema::init_schema(&mut conn2).unwrap_err();
        assert!(err.contains("newer than this binary supports"));
    }

    #[test]
    fn scoped_stale_purge_role_guard_and_safe_missing_purge() {
        let mut db = Database::open_in_memory().unwrap();
        let root_a = db.upsert_root("/music/primary", RootRole::Primary, false).unwrap();
        let root_b = db.upsert_root("/music/alt", RootRole::Alternative, false).unwrap();

        // M2: Changing role without reassign_role must fail!
        assert!(db.upsert_root("/music/primary", RootRole::Alternative, false).is_err());
        assert!(db.upsert_root("/music/primary", RootRole::Alternative, true).is_ok());
        // Restore to Primary
        db.upsert_root("/music/primary", RootRole::Primary, true).unwrap();

        let id = FileIdentity {
            size: 12_345,
            mtime: 1_700_000_000,
            created_at: Some(1_699_000_000),
            file_sha256: "a".repeat(64),
            head_hash: "b".repeat(32),
        };
        let analysis = dummy_analysis();

        // Insert stale-code records in BOTH roots
        let old_a = db
            .upsert_track_analysis(
                root_a.id,
                "Album/01.flac",
                &id,
                &analysis,
                Some(("chromaprint_v2", &[1, 2, 3, 4])),
                None,
                DETECTOR_VERSION,
                "old_code_checksum_deadbeef",
            )
            .unwrap();
        let _old_b = db
            .upsert_track_analysis(
                root_b.id,
                "Alt/01.flac",
                &id,
                &analysis,
                None,
                None,
                DETECTOR_VERSION,
                "old_code_checksum_deadbeef",
            )
            .unwrap();

        // M1: Scoped purge on root_a must NOT delete root_b!
        let scoped = db
            .purge_stale_code_in_root(root_a.id, DETECTOR_VERSION, CURRENT_CODE_CHECKSUM, false)
            .unwrap();
        assert_eq!(scoped.stale_code_files, 1);
        assert!(db.load_tags(old_a).unwrap().is_empty());
        assert_eq!(db.list_all_files().unwrap().len(), 1);
        assert_eq!(db.list_all_files().unwrap()[0].root_id, root_b.id);

        // Global stale purge removes root_b too
        let global = db
            .purge_stale_code_records(DETECTOR_VERSION, CURRENT_CODE_CHECKSUM, false)
            .unwrap();
        assert_eq!(global.stale_code_files, 1);
        assert!(db.list_all_files().unwrap().is_empty());

        // Re-insert fresh record & verify UpToDate + safe missing purge skipping failed subtrees
        let _fresh_id = db
            .upsert_track_analysis(
                root_a.id,
                "Album/01.flac",
                &id,
                &analysis,
                None,
                None,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        let f2 = db
            .check_file_freshness(
                root_a.id,
                "Album/01.flac",
                id.size,
                id.mtime,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        assert!(matches!(f2, FileFreshness::UpToDate { .. }));

        // H5: If "Album" had a read_dir error, Album/01.flac must NOT be purged!
        let skipped = db
            .purge_missing_in_root_safe(
                root_a.id,
                &HashSet::new(),
                &["Album".to_string()],
                false,
                false,
            )
            .unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(db.list_all_files().unwrap().len(), 1);

        // Without failed prefix, deleting missing file works
        let removed = db
            .purge_missing_in_root_safe(root_a.id, &HashSet::new(), &[], true, false)
            .unwrap();
        assert_eq!(removed, 1);
        assert!(db.list_all_files().unwrap().is_empty());
    }
}
