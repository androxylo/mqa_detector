// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! `mqd-db`: SQLite storage layer with per-track timestamps, file & code checksums,
//! incremental scan lookups, and cascading stale-record purging.

pub mod models;
pub mod queries;
pub mod schema;

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::Connection;

pub struct Database {
    pub(crate) conn: Connection,
    pub schema_outcome: schema::SchemaInitOutcome,
}

impl Database {
    /// Open (or create) the SQLite database at `path`, ensuring parent directories exist.
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    format!(
                        "failed to create DB directory '{}': {e}",
                        parent.display()
                    )
                })?;
            }
        }
        let mut conn = Connection::open(path)
            .map_err(|e| format!("failed to open SQLite DB '{}': {e}", path.display()))?;
        let schema_outcome = schema::init_schema(&mut conn)?;
        Ok(Self {
            conn,
            schema_outcome,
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
        })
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
        PathBuf::from("mqa_detector.db")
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
        assert_eq!(queries::format_unix_rfc3339(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(queries::format_unix_rfc3339(1_796_050_800), "2026-11-30T15:00:00Z");
    }

    #[test]
    fn schema_evolution_recreates_v1_and_guards_against_downgrade() {
        // 1. Pre-settled v1 DB cleanly drops & recreates to current v2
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
        let mig_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mig_count, 1);

        // 2. Re-opening current v2 is UpToDate without losing data
        let outcome2 = schema::init_schema(&mut conn).unwrap();
        assert_eq!(
            outcome2,
            schema::SchemaInitOutcome::UpToDate {
                version: schema::DB_SCHEMA_VERSION
            }
        );

        // 3. Opening a newer schema version refuses to downgrade/clobber
        conn.execute(
            "UPDATE meta SET value = '99' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        let err = schema::init_schema(&mut conn).unwrap_err();
        assert!(err.contains("newer than this binary supports"), "unexpected err: {err}");
    }

    #[test]
    fn stores_timestamp_checksum_and_purges_stale_code_records_with_cascade() {
        let mut db = Database::open_in_memory().unwrap();
        let root = db.upsert_root("/music/primary", RootRole::Primary).unwrap();
        let id = FileIdentity {
            size: 12_345,
            mtime: 1_700_000_000,
            file_sha256: "a".repeat(64),
            head_hash: "b".repeat(32),
        };
        let analysis = dummy_analysis();

        // Insert record with an OLD code checksum
        let old_file_id = db
            .upsert_track_analysis(
                root.id,
                "Album/01.flac",
                &id,
                &analysis,
                Some(("chromaprint_v2", &[1, 2, 3, 4])),
                None,
                DETECTOR_VERSION,
                "old_code_checksum_deadbeef",
            )
            .unwrap();

        let files = db.list_all_files().unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].file_sha256, id.file_sha256);
        assert!(!files[0].analyzed_at.is_empty());
        assert!(files[0].analyzed_at_epoch > 0);
        assert_eq!(files[0].code_checksum, "old_code_checksum_deadbeef");

        // Freshness check against CURRENT_CODE_CHECKSUM must report StaleOrMissing
        let freshness = db
            .check_file_freshness(
                root.id,
                "Album/01.flac",
                id.size,
                id.mtime,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        assert_eq!(freshness, FileFreshness::StaleOrMissing);

        // Dry-run purge reports 1 stale file without deleting
        let dry = db
            .purge_stale_code_records(DETECTOR_VERSION, CURRENT_CODE_CHECKSUM, true)
            .unwrap();
        assert_eq!(dry.stale_code_files, 1);
        assert_eq!(db.list_all_files().unwrap().len(), 1);

        // Real purge removes the stale file AND cascades to tags, metrics, detections, fingerprints
        let report = db
            .purge_stale_code_records(DETECTOR_VERSION, CURRENT_CODE_CHECKSUM, false)
            .unwrap();
        assert_eq!(report.stale_code_files, 1);
        assert_eq!(db.list_all_files().unwrap().len(), 0);
        assert!(db.load_tags(old_file_id).unwrap().is_empty());
        assert!(db.load_metrics(old_file_id).unwrap().is_empty());
        assert!(db.load_detections(old_file_id).unwrap().is_empty());
        assert!(db.load_fingerprint(old_file_id, "chromaprint_v2").unwrap().is_none());

        // Re-insert with CURRENT_CODE_CHECKSUM -> UpToDate, and missing purge works
        let _fresh_id = db
            .upsert_track_analysis(
                root.id,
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
                root.id,
                "Album/01.flac",
                id.size,
                id.mtime,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        assert!(matches!(f2, FileFreshness::UpToDate { .. }));

        // Purging with empty present set removes deleted file
        let removed = db.purge_missing_in_root(root.id, &HashSet::new(), false).unwrap();
        assert_eq!(removed, 1);
        assert!(db.list_all_files().unwrap().is_empty());
    }
}
