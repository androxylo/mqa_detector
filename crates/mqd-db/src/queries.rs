// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Database queries, upserts, incremental freshness checks, and stale-record purging.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use mqd_core::scoring::{DimensionScores, ScoreResult, ScoringInput};
use mqd_core::types::{DetectionRecord, DetectorVerdict, FileIdentity, QualityGrade, TrackAnalysis};
use mqd_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION, RANKING_VERSION};
use rusqlite::{OptionalExtension, params};

use crate::Database;
use crate::models::{
    DbStatus, FileFreshness, FileRecord, FullFileView, PurgeReport, RecommendationRow, RootRole,
    RootRow, StoredFingerprint, StoredScore,
};
use crate::schema::DB_SCHEMA_VERSION;

/// Filesystem mtime tolerance (seconds) for incremental skip checks (matches FAT/SMB/NTFS rounding).
const MTIME_TOLERANCE_SECS: i64 = 2;

/// Format a Unix epoch second timestamp as RFC 3339 UTC (`YYYY-MM-DDTHH:MM:SSZ`).
/// Uses Howard Hinnant's exact civil-from-days algorithm (zero external dependencies).
pub fn format_unix_rfc3339(epoch_secs: i64) -> String {
    let days = epoch_secs.div_euclid(86_400);
    let secs_of_day = epoch_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

pub fn now_utc_rfc3339_and_epoch() -> (String, i64) {
    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (format_unix_rfc3339(epoch), epoch)
}

/// Normalize a relative path to POSIX `/` separators for cross-platform DB consistency.
pub fn normalize_rel_path(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_string()
}

impl Database {
    /// Register or fetch a library root (`primary` or `alternative`), updating its role if changed.
    pub fn upsert_root(&self, canonical_path: &str, role: RootRole) -> rusqlite::Result<RootRow> {
        let (now_str, _) = now_utc_rfc3339_and_epoch();
        self.conn.execute(
            "INSERT INTO roots (path, role, created_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(path) DO UPDATE SET role = excluded.role",
            params![canonical_path, role.as_str(), now_str],
        )?;
        self.conn.query_row(
            "SELECT id, path, role, created_at FROM roots WHERE path = ?1",
            params![canonical_path],
            |r| {
                let role_str: String = r.get(2)?;
                Ok(RootRow {
                    id: r.get(0)?,
                    path: r.get(1)?,
                    role: RootRole::parse(&role_str).unwrap_or(RootRole::Primary),
                    created_at: r.get(3)?,
                })
            },
        )
    }

    pub fn list_roots(&self) -> rusqlite::Result<Vec<RootRow>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, path, role, created_at FROM roots ORDER BY id ASC")?;
        let rows = stmt.query_map([], |r| {
            let role_str: String = r.get(2)?;
            Ok(RootRow {
                id: r.get(0)?,
                path: r.get(1)?,
                role: RootRole::parse(&role_str).unwrap_or(RootRole::Primary),
                created_at: r.get(3)?,
            })
        })?;
        rows.collect()
    }

    pub fn start_run(&self, mode: &str, args: &str, extra_json: &str) -> rusqlite::Result<i64> {
        let (now_str, _) = now_utc_rfc3339_and_epoch();
        self.conn.execute(
            "INSERT INTO runs (started_at, mode, args, detector_version, code_checksum, extra_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![now_str, mode, args, DETECTOR_VERSION, CURRENT_CODE_CHECKSUM, extra_json],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn finish_run(
        &self,
        run_id: i64,
        files_scanned: usize,
        files_skipped: usize,
        stale_purged: usize,
        errors: usize,
    ) -> rusqlite::Result<()> {
        let (now_str, _) = now_utc_rfc3339_and_epoch();
        self.conn.execute(
            "UPDATE runs
             SET finished_at = ?1, files_scanned = ?2, files_skipped = ?3,
                 stale_purged = ?4, errors = ?5
             WHERE id = ?6",
            params![
                now_str,
                files_scanned as i64,
                files_skipped as i64,
                stale_purged as i64,
                errors as i64,
                run_id
            ],
        )?;
        Ok(())
    }

    /// Check whether `(root_id, rel_path)` is already up to date with the current code checksum.
    pub fn check_file_freshness(
        &self,
        root_id: i64,
        rel_path: &str,
        disk_size: u64,
        disk_mtime: i64,
        detector_version: u32,
        code_checksum: &str,
    ) -> rusqlite::Result<FileFreshness> {
        let rel = normalize_rel_path(rel_path);
        let row: Option<(i64, i64, i64, String, u32, String)> = self
            .conn
            .query_row(
                "SELECT id, size, mtime, file_sha256, detector_version, code_checksum
                 FROM files WHERE root_id = ?1 AND rel_path = ?2",
                params![root_id, rel],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .optional()?;

        let Some((id, stored_size, stored_mtime, stored_sha, stored_ver, stored_code)) = row else {
            return Ok(FileFreshness::StaleOrMissing);
        };

        if stored_ver != detector_version || stored_code != code_checksum {
            return Ok(FileFreshness::StaleOrMissing);
        }

        if stored_size as u64 == disk_size
            && (stored_mtime - disk_mtime).abs() <= MTIME_TOLERANCE_SECS
        {
            Ok(FileFreshness::UpToDate {
                file_id: id,
                file_sha256: stored_sha,
            })
        } else {
            Ok(FileFreshness::NeedsChecksumVerify {
                file_id: id,
                stored_sha256: stored_sha,
            })
        }
    }

    /// Fast path when a file's mtime changed (or it was touched) but `file_sha256` is identical.
    pub fn update_file_stat(&self, file_id: i64, size: u64, mtime: i64) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE files SET size = ?1, mtime = ?2 WHERE id = ?3",
            params![size as i64, mtime, file_id],
        )?;
        Ok(())
    }

    /// Attempt to re-key an already-fresh moved/renamed file within the same root by exact `file_sha256`.
    /// Returns `Ok(Some(file_id))` if relocated without re-decoding.
    pub fn try_rekey_moved_file(
        &self,
        root_id: i64,
        new_rel_path: &str,
        identity: &FileIdentity,
        detector_version: u32,
        code_checksum: &str,
        present_rel_paths: &HashSet<String>,
    ) -> rusqlite::Result<Option<i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, rel_path FROM files
             WHERE root_id = ?1 AND file_sha256 = ?2
               AND detector_version = ?3 AND code_checksum = ?4",
        )?;
        let candidates: Vec<(i64, String)> = stmt
            .query_map(
                params![root_id, identity.file_sha256, detector_version, code_checksum],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let new_rel = normalize_rel_path(new_rel_path);
        for (id, old_rel) in candidates {
            if !present_rel_paths.contains(&old_rel) {
                self.conn.execute(
                    "UPDATE files SET rel_path = ?1, size = ?2, mtime = ?3 WHERE id = ?4",
                    params![new_rel, identity.size as i64, identity.mtime, id],
                )?;
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    /// Store a complete track analysis (with timestamp, file SHA-256, audio MD5, code checksum,
    /// tags, metrics, detections, and optional Chromaprint fingerprint) atomically.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_track_analysis(
        &mut self,
        root_id: i64,
        rel_path: &str,
        identity: &FileIdentity,
        analysis: &TrackAnalysis,
        fingerprint_bytes: Option<(&str, &[u8])>,
        run_id: Option<i64>,
        detector_version: u32,
        code_checksum: &str,
    ) -> rusqlite::Result<i64> {
        let (analyzed_at, analyzed_at_epoch) = now_utc_rfc3339_and_epoch();
        let rel = normalize_rel_path(rel_path);
        let status = if analysis.decode_error.is_some() {
            "error"
        } else {
            "ok"
        };

        let tx = self.conn.transaction()?;

        // Delete any existing record for `(root_id, rel_path)` so ON DELETE CASCADE purges
        // all stale tags, metrics, detections, fingerprints, scores, and recommendations cleanly.
        tx.execute(
            "DELETE FROM files WHERE root_id = ?1 AND rel_path = ?2",
            params![root_id, rel],
        )?;

        tx.execute(
            "INSERT INTO files (
                root_id, rel_path, size, mtime, file_sha256, streaminfo_md5, audio_md5, head_hash,
                channels, channel_mask, sample_rate, bits_per_sample, total_samples, duration_s,
                analyzed_at, analyzed_at_epoch, detector_version, code_checksum, run_id,
                status, error_message
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                ?9, ?10, ?11, ?12, ?13, ?14,
                ?15, ?16, ?17, ?18, ?19,
                ?20, ?21
             )",
            params![
                root_id,
                rel,
                identity.size as i64,
                identity.mtime,
                identity.file_sha256,
                analysis.header.streaminfo_md5,
                analysis.audio_md5,
                identity.head_hash,
                i64::from(analysis.header.channels),
                i64::from(analysis.header.channel_mask),
                i64::from(analysis.header.sample_rate),
                i64::from(analysis.header.bits_per_sample),
                analysis.decoded_frames as i64,
                analysis.duration_s,
                analyzed_at,
                analyzed_at_epoch,
                detector_version,
                code_checksum,
                run_id,
                status,
                analysis.decode_error,
            ],
        )?;
        let file_id = tx.last_insert_rowid();

        {
            let mut stmt = tx.prepare("INSERT INTO tags (file_id, key, value) VALUES (?1, ?2, ?3)")?;
            for (k, v) in &analysis.header.tags {
                stmt.execute(params![file_id, k, v])?;
            }
        }

        {
            let mut stmt =
                tx.prepare("INSERT INTO metrics (file_id, name, value) VALUES (?1, ?2, ?3)")?;
            for (name, val) in &analysis.metrics {
                if val.is_finite() {
                    stmt.execute(params![file_id, name, val])?;
                }
            }
        }

        {
            let mut stmt = tx.prepare(
                "INSERT INTO detections (file_id, detector, verdict, confidence, detail_json)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for det in &analysis.detections {
                let detail_json = serde_json::to_string(&det.detail).unwrap_or_else(|_| "{}".into());
                stmt.execute(params![
                    file_id,
                    det.detector,
                    det.verdict.as_str(),
                    det.confidence,
                    detail_json
                ])?;
            }
        }

        if let Some((algo, fp_data)) = fingerprint_bytes {
            let env_json =
                serde_json::to_string(&analysis.loudness_envelope_db).unwrap_or_else(|_| "[]".into());
            tx.execute(
                "INSERT INTO fingerprints (file_id, algo, duration_s, data, envelope_json)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![file_id, algo, analysis.duration_s, fp_data, env_json],
            )?;
        }

        tx.commit()?;
        Ok(file_id)
    }

    /// Record a fatal parse/open error for an unreadable/corrupt FLAC file so it is still tracked
    /// with its checksum, timestamp, and code checksum.
    pub fn upsert_failed_file(
        &mut self,
        root_id: i64,
        rel_path: &str,
        identity: &FileIdentity,
        error_message: &str,
        run_id: Option<i64>,
        detector_version: u32,
        code_checksum: &str,
    ) -> rusqlite::Result<i64> {
        let (analyzed_at, analyzed_at_epoch) = now_utc_rfc3339_and_epoch();
        let rel = normalize_rel_path(rel_path);
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM files WHERE root_id = ?1 AND rel_path = ?2",
            params![root_id, rel],
        )?;
        tx.execute(
            "INSERT INTO files (
                root_id, rel_path, size, mtime, file_sha256, streaminfo_md5, audio_md5, head_hash,
                channels, channel_mask, sample_rate, bits_per_sample, total_samples, duration_s,
                analyzed_at, analyzed_at_epoch, detector_version, code_checksum, run_id,
                status, error_message
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, NULL, NULL, ?6,
                0, 0, 0, 0, 0, 0.0,
                ?7, ?8, ?9, ?10, ?11,
                'error', ?12
             )",
            params![
                root_id,
                rel,
                identity.size as i64,
                identity.mtime,
                identity.file_sha256,
                identity.head_hash,
                analyzed_at,
                analyzed_at_epoch,
                detector_version,
                code_checksum,
                run_id,
                error_message,
            ],
        )?;
        let file_id = tx.last_insert_rowid();
        let detail = serde_json::json!({ "decode_error": error_message }).to_string();
        tx.execute(
            "INSERT INTO detections (file_id, detector, verdict, confidence, detail_json)
             VALUES (?1, 'integrity_error', 'positive', 1.0, ?2)",
            params![file_id, detail],
        )?;
        tx.commit()?;
        Ok(file_id)
    }

    /// Purge all file records whose `detector_version` or `code_checksum` does not match the
    /// currently running build. Dependent rows cascade automatically via foreign keys.
    pub fn purge_stale_code_records(
        &self,
        detector_version: u32,
        code_checksum: &str,
        dry_run: bool,
    ) -> rusqlite::Result<PurgeReport> {
        let stale_code_files: usize = self.conn.query_row(
            "SELECT COUNT(*) FROM files WHERE detector_version != ?1 OR code_checksum != ?2",
            params![detector_version, code_checksum],
            |r| r.get::<_, i64>(0),
        )? as usize;

        let stale_scores: usize = self.conn.query_row(
            "SELECT COUNT(*) FROM scores WHERE ranking_version != ?1",
            params![RANKING_VERSION],
            |r| r.get::<_, i64>(0),
        )? as usize;

        let mut orphaned_recordings = 0usize;
        if !dry_run {
            if stale_code_files > 0 {
                self.conn.execute(
                    "DELETE FROM files WHERE detector_version != ?1 OR code_checksum != ?2",
                    params![detector_version, code_checksum],
                )?;
            }
            if stale_scores > 0 {
                self.conn.execute(
                    "DELETE FROM scores WHERE ranking_version != ?1",
                    params![RANKING_VERSION],
                )?;
            }
            orphaned_recordings = self.purge_orphaned_recordings()?;
        }

        Ok(PurgeReport {
            dry_run,
            stale_code_files,
            missing_files: 0,
            expired_files: 0,
            stale_scores,
            orphaned_recordings,
            total_files_removed: stale_code_files,
        })
    }

    /// Purge DB file rows under `root_id` that are no longer in `present_rel_paths`.
    pub fn purge_missing_in_root(
        &self,
        root_id: i64,
        present_rel_paths: &HashSet<String>,
        dry_run: bool,
    ) -> rusqlite::Result<usize> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, rel_path FROM files WHERE root_id = ?1")?;
        let rows: Vec<(i64, String)> = stmt
            .query_map(params![root_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let missing_ids: Vec<i64> = rows
            .into_iter()
            .filter(|(_, rel)| !present_rel_paths.contains(rel))
            .map(|(id, _)| id)
            .collect();

        if !dry_run {
            for id in &missing_ids {
                self.conn.execute("DELETE FROM files WHERE id = ?1", params![id])?;
            }
            let _ = self.purge_orphaned_recordings()?;
        }
        Ok(missing_ids.len())
    }

    /// Check all tracked files across all roots against disk and purge any that no longer exist.
    pub fn purge_missing_on_disk(&self, dry_run: bool) -> rusqlite::Result<usize> {
        let files = self.list_all_files()?;
        let missing_ids: Vec<i64> = files
            .into_iter()
            .filter(|f| !Path::new(&f.root_path).join(&f.rel_path).exists())
            .map(|f| f.id)
            .collect();

        if !dry_run {
            for id in &missing_ids {
                self.conn.execute("DELETE FROM files WHERE id = ?1", params![id])?;
            }
            let _ = self.purge_orphaned_recordings()?;
        }
        Ok(missing_ids.len())
    }

    /// Purge all file records analyzed more than `max_age_secs` seconds ago.
    pub fn purge_older_than(&self, max_age_secs: i64, dry_run: bool) -> rusqlite::Result<usize> {
        let (_, now_epoch) = now_utc_rfc3339_and_epoch();
        let cutoff = now_epoch - max_age_secs.max(0);
        let count: usize = self.conn.query_row(
            "SELECT COUNT(*) FROM files WHERE analyzed_at_epoch < ?1",
            params![cutoff],
            |r| r.get::<_, i64>(0),
        )? as usize;

        if !dry_run && count > 0 {
            self.conn
                .execute("DELETE FROM files WHERE analyzed_at_epoch < ?1", params![cutoff])?;
            let _ = self.purge_orphaned_recordings()?;
        }
        Ok(count)
    }

    /// Purge ALL analyzed files (full reset while keeping root registrations).
    pub fn purge_all_files(&self, dry_run: bool) -> rusqlite::Result<usize> {
        let count: usize = self
            .conn
            .query_row("SELECT COUNT(*) FROM files", [], |r| r.get::<_, i64>(0))?
            as usize;
        if !dry_run && count > 0 {
            self.conn.execute("DELETE FROM files", [])?;
            self.conn.execute("DELETE FROM recordings", [])?;
        }
        Ok(count)
    }

    /// Delete any `recordings` rows that no longer have any members in `recording_members`.
    pub fn purge_orphaned_recordings(&self) -> rusqlite::Result<usize> {
        let deleted = self.conn.execute(
            "DELETE FROM recordings
             WHERE id NOT IN (SELECT DISTINCT recording_id FROM recording_members)",
            [],
        )?;
        Ok(deleted)
    }

    /// Purge stale scores/recommendations from older ranking versions.
    pub fn purge_stale_ranking(&self, ranking_version: u32) -> rusqlite::Result<(usize, usize)> {
        let s = self.conn.execute(
            "DELETE FROM scores WHERE ranking_version != ?1",
            params![ranking_version],
        )?;
        let r = self.conn.execute(
            "DELETE FROM recommendations WHERE ranking_version != ?1",
            params![ranking_version],
        )?;
        Ok((s, r))
    }

    /// Save computed score for a file (replaces existing score for `ranking_version`).
    pub fn upsert_score(
        &self,
        file_id: i64,
        ranking_version: u32,
        score: &ScoreResult,
    ) -> rusqlite::Result<()> {
        let (now_str, _) = now_utc_rfc3339_and_epoch();
        let dims_json = serde_json::to_string(&score.dims).unwrap_or_else(|_| "{}".into());
        self.conn.execute(
            "INSERT OR REPLACE INTO scores (
                file_id, ranking_version, score, grade, hard_gate, dims_json, explanation, computed_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                file_id,
                ranking_version,
                score.score,
                score.grade.as_str(),
                score.hard_gate,
                dims_json,
                score.explanation,
                now_str,
            ],
        )?;
        Ok(())
    }

    pub fn list_all_files(&self) -> rusqlite::Result<Vec<FileRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT f.id, f.root_id, r.path, r.role, f.rel_path, f.size, f.mtime,
                    f.file_sha256, f.streaminfo_md5, f.audio_md5, f.head_hash,
                    f.channels, f.channel_mask, f.sample_rate, f.bits_per_sample,
                    f.total_samples, f.duration_s, f.analyzed_at, f.analyzed_at_epoch,
                    f.detector_version, f.code_checksum, f.status, f.error_message
             FROM files f
             JOIN roots r ON r.id = f.root_id
             ORDER BY r.role ASC, f.rel_path ASC",
        )?;
        let rows = stmt.query_map([], map_file_record)?;
        rows.collect()
    }

    pub fn load_scoring_input(&self, file: &FileRecord) -> rusqlite::Result<ScoringInput> {
        let metrics = self.load_metrics(file.id)?;
        let detections = self.load_detections(file.id)?;
        Ok(ScoringInput {
            channels: file.channels,
            sample_rate: file.sample_rate,
            bits_per_sample: file.bits_per_sample,
            metrics,
            detections,
        })
    }

    pub fn load_tags(&self, file_id: i64) -> rusqlite::Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT key, value FROM tags WHERE file_id = ?1")?;
        let rows = stmt.query_map(params![file_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    }

    pub fn load_metrics(&self, file_id: i64) -> rusqlite::Result<BTreeMap<String, f64>> {
        let mut stmt = self
            .conn
            .prepare("SELECT name, value FROM metrics WHERE file_id = ?1")?;
        let mut map = BTreeMap::new();
        let rows = stmt.query_map(params![file_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)))?;
        for row in rows {
            let (k, v) = row?;
            map.insert(k, v);
        }
        Ok(map)
    }

    pub fn load_detections(&self, file_id: i64) -> rusqlite::Result<Vec<DetectionRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT detector, verdict, confidence, detail_json FROM detections WHERE file_id = ?1 ORDER BY detector",
        )?;
        let rows = stmt.query_map(params![file_id], |r| {
            let det: String = r.get(0)?;
            let verd: String = r.get(1)?;
            let conf: f64 = r.get(2)?;
            let detail_str: String = r.get(3)?;
            let detail = serde_json::from_str(&detail_str).unwrap_or(serde_json::Value::Null);
            Ok(DetectionRecord {
                detector: det,
                verdict: DetectorVerdict::from_str_lossy(&verd),
                confidence: conf,
                detail,
            })
        })?;
        rows.collect()
    }

    pub fn load_score(&self, file_id: i64, ranking_version: u32) -> rusqlite::Result<Option<StoredScore>> {
        self.conn
            .query_row(
                "SELECT file_id, ranking_version, score, grade, hard_gate, dims_json, explanation, computed_at
                 FROM scores WHERE file_id = ?1 AND ranking_version = ?2",
                params![file_id, ranking_version],
                |r| {
                    let grade_s: String = r.get(3)?;
                    let dims_s: String = r.get(5)?;
                    let dims: DimensionScores = serde_json::from_str(&dims_s).unwrap_or(DimensionScores {
                        source_authenticity: 0.0,
                        dynamics: 0.0,
                        mastering_defects: 0.0,
                        channel_authenticity: 0.0,
                        resolution: 0.0,
                    });
                    Ok(StoredScore {
                        file_id: r.get(0)?,
                        ranking_version: r.get(1)?,
                        score: r.get(2)?,
                        grade: QualityGrade::from_str_lossy(&grade_s),
                        hard_gate: r.get(4)?,
                        dims,
                        explanation: r.get(6)?,
                        computed_at: r.get(7)?,
                    })
                },
            )
            .optional()
    }

    pub fn load_fingerprint(&self, file_id: i64, algo: &str) -> rusqlite::Result<Option<StoredFingerprint>> {
        self.conn
            .query_row(
                "SELECT file_id, algo, duration_s, data, envelope_json
                 FROM fingerprints WHERE file_id = ?1 AND algo = ?2",
                params![file_id, algo],
                |r| {
                    let env_s: String = r.get(4)?;
                    let envelope_db: Vec<f32> = serde_json::from_str(&env_s).unwrap_or_default();
                    Ok(StoredFingerprint {
                        file_id: r.get(0)?,
                        algo: r.get(1)?,
                        duration_s: r.get(2)?,
                        data: r.get(3)?,
                        envelope_db,
                    })
                },
            )
            .optional()
    }

    pub fn load_full_view(&self, file: FileRecord, ranking_version: u32) -> rusqlite::Result<FullFileView> {
        let tags = self.load_tags(file.id)?;
        let metrics = self.load_metrics(file.id)?;
        let detections = self.load_detections(file.id)?;
        let score = self.load_score(file.id, ranking_version)?;
        let fingerprint = self.load_fingerprint(file.id, "chromaprint_v2")?;
        Ok(FullFileView {
            file,
            tags,
            metrics,
            detections,
            score,
            fingerprint,
        })
    }

    /// Find a file by exact absolute path, suffix/relative path, or file_sha256 prefix.
    pub fn find_file_by_query(&self, query: &str) -> rusqlite::Result<Option<FileRecord>> {
        let q_norm = query.trim().replace('\\', "/");
        let files = self.list_all_files()?;
        for f in &files {
            let full = Path::new(&f.root_path)
                .join(&f.rel_path)
                .to_string_lossy()
                .replace('\\', "/");
            if full.eq_ignore_ascii_case(&q_norm)
                || f.rel_path.eq_ignore_ascii_case(&q_norm)
                || f.file_sha256.starts_with(&q_norm.to_ascii_lowercase())
            {
                return Ok(Some(f.clone()));
            }
        }
        // Fallback: substring match on relative path
        let q_lower = q_norm.to_ascii_lowercase();
        Ok(files
            .into_iter()
            .find(|f| f.rel_path.to_ascii_lowercase().contains(&q_lower)))
    }

    /// Replace all recordings & recommendations for a given `ranking_version`.
    pub fn clear_comparisons(&self, ranking_version: u32) -> rusqlite::Result<()> {
        self.conn.execute(
            "DELETE FROM recommendations WHERE ranking_version = ?1",
            params![ranking_version],
        )?;
        self.conn.execute("DELETE FROM recording_members", [])?;
        self.conn.execute("DELETE FROM recordings", [])?;
        Ok(())
    }

    pub fn insert_recording(
        &self,
        mbid: Option<&str>,
        isrc: Option<&str>,
        norm_artist: &str,
        norm_title: &str,
    ) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO recordings (mbid, isrc, norm_artist, norm_title) VALUES (?1, ?2, ?3, ?4)",
            params![mbid, isrc, norm_artist, norm_title],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn insert_recording_member(
        &self,
        recording_id: i64,
        file_id: i64,
        match_method: &str,
        match_confidence: f64,
        master_group: i32,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO recording_members
                (recording_id, file_id, match_method, match_confidence, master_group)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![recording_id, file_id, match_method, match_confidence, master_group],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_recommendation(
        &self,
        current_file_id: i64,
        candidate_file_id: i64,
        ranking_version: u32,
        delta: f64,
        same_master: bool,
        reason: &str,
        album_level: bool,
    ) -> rusqlite::Result<i64> {
        let (now_str, _) = now_utc_rfc3339_and_epoch();
        self.conn.execute(
            "INSERT INTO recommendations (
                current_file_id, candidate_file_id, ranking_version, delta,
                same_master, reason, album_level, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                current_file_id,
                candidate_file_id,
                ranking_version,
                delta,
                i32::from(same_master),
                reason,
                i32::from(album_level),
                now_str,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn list_recommendations(&self, ranking_version: u32) -> rusqlite::Result<Vec<RecommendationRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT rec.id, rec.current_file_id, r1.path || '/' || f1.rel_path,
                    rec.candidate_file_id, r2.path || '/' || f2.rel_path,
                    rec.ranking_version, rec.delta, rec.same_master, rec.reason,
                    rec.album_level, rec.created_at
             FROM recommendations rec
             JOIN files f1 ON f1.id = rec.current_file_id
             JOIN roots r1 ON r1.id = f1.root_id
             JOIN files f2 ON f2.id = rec.candidate_file_id
             JOIN roots r2 ON r2.id = f2.root_id
             WHERE rec.ranking_version = ?1
             ORDER BY rec.album_level DESC, rec.delta DESC",
        )?;
        let rows = stmt.query_map(params![ranking_version], |r| {
            Ok(RecommendationRow {
                id: r.get(0)?,
                current_file_id: r.get(1)?,
                current_path: r.get(2)?,
                candidate_file_id: r.get(3)?,
                candidate_path: r.get(4)?,
                ranking_version: r.get(5)?,
                delta: r.get(6)?,
                same_master: r.get::<_, i32>(7)? != 0,
                reason: r.get(8)?,
                album_level: r.get::<_, i32>(9)? != 0,
                created_at: r.get(10)?,
            })
        })?;
        rows.collect()
    }

    /// Inspect DB health, current vs stored code checksums, and timestamp range.
    pub fn status(&self) -> rusqlite::Result<DbStatus> {
        let roots = self.list_roots()?;
        let total_files: usize = self
            .conn
            .query_row("SELECT COUNT(*) FROM files", [], |r| r.get::<_, i64>(0))?
            as usize;
        let fresh_files: usize = self.conn.query_row(
            "SELECT COUNT(*) FROM files WHERE detector_version = ?1 AND code_checksum = ?2",
            params![DETECTOR_VERSION, CURRENT_CODE_CHECKSUM],
            |r| r.get::<_, i64>(0),
        )? as usize;
        let stale_code_files = total_files.saturating_sub(fresh_files);
        let scored_files: usize = self.conn.query_row(
            "SELECT COUNT(*) FROM scores WHERE ranking_version = ?1",
            params![RANKING_VERSION],
            |r| r.get::<_, i64>(0),
        )? as usize;
        let recommendations_count: usize = self.conn.query_row(
            "SELECT COUNT(*) FROM recommendations WHERE ranking_version = ?1",
            params![RANKING_VERSION],
            |r| r.get::<_, i64>(0),
        )? as usize;
        let oldest_analyzed_at: Option<String> = self
            .conn
            .query_row("SELECT MIN(analyzed_at) FROM files", [], |r| r.get(0))
            .optional()?
            .flatten();
        let newest_analyzed_at: Option<String> = self
            .conn
            .query_row("SELECT MAX(analyzed_at) FROM files", [], |r| r.get(0))
            .optional()?
            .flatten();

        Ok(DbStatus {
            schema_version: DB_SCHEMA_VERSION,
            current_detector_version: DETECTOR_VERSION,
            current_code_checksum: CURRENT_CODE_CHECKSUM.to_string(),
            current_ranking_version: RANKING_VERSION,
            roots,
            total_files,
            fresh_files,
            stale_code_files,
            scored_files,
            recommendations_count,
            oldest_analyzed_at,
            newest_analyzed_at,
        })
    }
}

fn map_file_record(r: &rusqlite::Row<'_>) -> rusqlite::Result<FileRecord> {
    let role_str: String = r.get(3)?;
    Ok(FileRecord {
        id: r.get(0)?,
        root_id: r.get(1)?,
        root_path: r.get(2)?,
        root_role: RootRole::parse(&role_str).unwrap_or(RootRole::Primary),
        rel_path: r.get(4)?,
        size: r.get::<_, i64>(5)? as u64,
        mtime: r.get(6)?,
        file_sha256: r.get(7)?,
        streaminfo_md5: r.get(8)?,
        audio_md5: r.get(9)?,
        head_hash: r.get(10)?,
        channels: r.get::<_, i64>(11)? as u8,
        channel_mask: r.get::<_, i64>(12)? as u32,
        sample_rate: r.get::<_, i64>(13)? as u32,
        bits_per_sample: r.get::<_, i64>(14)? as u16,
        total_samples: r.get::<_, i64>(15)? as u64,
        duration_s: r.get(16)?,
        analyzed_at: r.get(17)?,
        analyzed_at_epoch: r.get(18)?,
        detector_version: r.get(19)?,
        code_checksum: r.get(20)?,
        status: r.get(21)?,
        error_message: r.get(22)?,
    })
}
