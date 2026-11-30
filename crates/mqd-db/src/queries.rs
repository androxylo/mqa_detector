// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Database queries, batched transactional upserts, incremental freshness checks,
//! STREAMINFO MD5 move/retag re-keying, safe stale-record purging, and paged search.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use mqd_core::scoring::{DimensionScores, ScoreResult, ScoringInput, ScoringWeights};
use mqd_core::types::{DetectionRecord, DetectorVerdict, FileIdentity, QualityGrade, TrackAnalysis};
use mqd_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION, RANKING_VERSION};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

use crate::Database;
use crate::models::{
    DbStatus, FileFreshness, FileRecord, FullFileView, PurgeReport, RecommendationRow, RootRole,
    RootRow, StoredFingerprint, StoredScore, TrackSearchFilter,
};
use crate::schema::DB_SCHEMA_VERSION;

/// Filesystem mtime tolerance (seconds) for incremental skip checks (matches FAT/SMB/NTFS rounding).
const MTIME_TOLERANCE_SECS: i64 = 2;

/// Safety threshold (H5): refuse automatic missing-file purge if more than 20% of a root's
/// tracked files disappeared (when >= 10 tracked files) unless `--force` is passed.
const MAX_AUTO_PURGE_FRACTION: f64 = 0.20;
const MIN_FILES_FOR_PURGE_GUARD: usize = 10;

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
/// Preserves leading/trailing spaces inside path components (only strips leading `./` or `/`).
pub fn normalize_rel_path(raw: &str) -> String {
    let mut s = raw.replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    while let Some(rest) = s.strip_prefix('/') {
        s = rest.to_string();
    }
    s
}

/// One analyzed or failed file queued for batched transactional DB persistence (H1).
pub enum BatchWriteItem {
    Analyzed {
        rel_path: String,
        identity: FileIdentity,
        analysis: TrackAnalysis,
        fingerprint: Option<(String, Vec<u8>)>,
        score: Option<(u32, String, ScoreResult)>,
    },
    Failed {
        rel_path: String,
        identity: FileIdentity,
        error_message: String,
        score: Option<(u32, String, ScoreResult)>,
    },
}

/// Structured comparison output written atomically in a single transaction.
pub struct ComparisonWriteRecord {
    pub mbid: Option<String>,
    pub isrc: Option<String>,
    pub norm_artist: String,
    pub norm_title: String,
    pub primary_file_id: i64,
    pub candidate_file_id: i64,
    pub match_method: String,
    pub match_confidence: f64,
    pub master_group: i32,
}

pub struct RecommendationWriteItem {
    pub current_file_id: i64,
    pub candidate_file_id: i64,
    pub delta: f64,
    pub same_master: Option<bool>,
    pub reason: String,
    pub album_level: bool,
    pub partial_album: bool,
}

impl Database {
    /// Register or fetch a library root (`primary` or `alternative`).
    /// M2: Refuses to silently change an existing root's role unless `reassign_role == true`.
    pub fn upsert_root(
        &self,
        canonical_path: &str,
        role: RootRole,
        reassign_role: bool,
    ) -> Result<RootRow, String> {
        let existing: Option<RootRow> = self
            .conn
            .query_row(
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
            .optional()
            .map_err(|e| format!("failed to query roots: {e}"))?;

        if let Some(row) = existing {
            if row.role != role {
                if !reassign_role {
                    return Err(format!(
                        "root '{}' is already registered with role '{}'; pass --reassign-role to change it to '{}'",
                        row.path,
                        row.role.as_str(),
                        role.as_str()
                    ));
                }
                self.conn
                    .execute(
                        "UPDATE roots SET role = ?1 WHERE id = ?2",
                        params![role.as_str(), row.id],
                    )
                    .map_err(|e| format!("failed to update root role: {e}"))?;
                return Ok(RootRow { role, ..row });
            }
            return Ok(row);
        }

        let (now_str, _) = now_utc_rfc3339_and_epoch();
        self.conn
            .execute(
                "INSERT INTO roots (path, role, created_at) VALUES (?1, ?2, ?3)",
                params![canonical_path, role.as_str(), now_str],
            )
            .map_err(|e| format!("failed to insert root: {e}"))?;
        let id = self.conn.last_insert_rowid();
        Ok(RootRow {
            id,
            path: canonical_path.to_string(),
            role,
            created_at: now_str,
        })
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

    /// Persist active scoring weights + deterministic hash in `meta` (M5).
    pub fn save_active_weights(&self, weights: &ScoringWeights) -> Result<String, String> {
        let json = serde_json::to_string(weights)
            .map_err(|e| format!("failed to serialize weights: {e}"))?;
        let hash = weights.weights_hash();
        self.conn
            .execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('active_weights_json', ?1)",
                params![json],
            )
            .map_err(|e| format!("failed to save active_weights_json: {e}"))?;
        self.conn
            .execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('active_weights_hash', ?1)",
                params![hash],
            )
            .map_err(|e| format!("failed to save active_weights_hash: {e}"))?;
        Ok(hash)
    }

    /// Load persisted scoring weights from `meta`, or fall back to defaults (M5).
    pub fn load_active_weights(&self) -> (ScoringWeights, String) {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'active_weights_json'",
                [],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        if let Some(json) = raw {
            if let Ok(w) = serde_json::from_str::<ScoringWeights>(&json) {
                if w.validate().is_ok() {
                    let h = w.weights_hash();
                    return (w, h);
                }
            }
        }
        let w = ScoringWeights::default();
        let h = w.weights_hash();
        (w, h)
    }

    pub fn start_run(&self, mode: &str, args: &str, extra_json: &str) -> rusqlite::Result<i64> {
        let (now_str, _) = now_utc_rfc3339_and_epoch();
        self.conn.execute(
            "INSERT INTO runs (started_at, mode, args, detector_version, code_checksum, extra_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                now_str,
                mode,
                args,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
                extra_json
            ],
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
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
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

    /// Preload the sets of existing fresh `file_sha256` and `streaminfo_md5` values under `root_id`
    /// so parallel scanner workers can trigger the M8 move/retag fast path without touching SQLite.
    pub fn load_fresh_identity_sets(
        &self,
        root_id: i64,
        detector_version: u32,
        code_checksum: &str,
    ) -> rusqlite::Result<(HashSet<String>, HashSet<String>)> {
        let mut sha_set = HashSet::new();
        let mut md5_set = HashSet::new();
        let mut stmt = self.conn.prepare(
            "SELECT file_sha256, streaminfo_md5 FROM files
             WHERE root_id = ?1 AND detector_version = ?2 AND code_checksum = ?3 AND status = 'ok'",
        )?;
        let rows = stmt.query_map(params![root_id, detector_version, code_checksum], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        for row in rows {
            let (sha, md5_opt) = row?;
            if !sha.is_empty() {
                sha_set.insert(sha);
            }
            if let Some(md5) = md5_opt {
                if !md5.is_empty() && !md5.chars().all(|c| c == '0') {
                    md5_set.insert(md5);
                }
            }
        }
        Ok((sha_set, md5_set))
    }

    /// Load the set of already-fresh `rel_path`s under `root_id` (used by `--sample-new` so
    /// iterative random sampling waves accumulate brand-new tracks without overlap).
    pub fn load_fresh_rel_paths(
        &self,
        root_id: i64,
        detector_version: u32,
        code_checksum: &str,
    ) -> rusqlite::Result<HashSet<String>> {
        let mut set = HashSet::new();
        let mut stmt = self.conn.prepare(
            "SELECT rel_path FROM files
             WHERE root_id = ?1 AND detector_version = ?2 AND code_checksum = ?3",
        )?;
        let rows = stmt.query_map(params![root_id, detector_version, code_checksum], |r| {
            r.get::<_, String>(0)
        })?;
        for row in rows {
            set.insert(row?);
        }
        Ok(set)
    }

    /// M8: Retag/move fast path.
    /// 1. Matches an unmodified moved file by exact `file_sha256`.
    /// 2. Matches a retagged (or retagged + moved) file by unique non-empty `streaminfo_md5` +
    ///    matching duration (`±0.2 s`), refreshing `rel_path`, `size`, `mtime`, `file_sha256`,
    ///    `head_hash`, and Vorbis `tags` without re-decoding audio.
    #[allow(clippy::too_many_arguments)]
    pub fn try_rekey_moved_or_retagged_file(
        &mut self,
        root_id: i64,
        new_rel_path: &str,
        identity: &FileIdentity,
        streaminfo_md5: Option<&str>,
        duration_s: Option<f64>,
        refreshed_tags: Option<&[(String, String)]>,
        detector_version: u32,
        code_checksum: &str,
        present_rel_paths: &HashSet<String>,
    ) -> rusqlite::Result<Option<i64>> {
        let new_rel = normalize_rel_path(new_rel_path);

        // 1. Exact file_sha256 move match
        {
            let mut stmt = self.conn.prepare(
                "SELECT id, rel_path FROM files
                 WHERE root_id = ?1 AND file_sha256 = ?2
                   AND detector_version = ?3 AND code_checksum = ?4",
            )?;
            let candidates: Vec<(i64, String)> = stmt
                .query_map(
                    params![
                        root_id,
                        identity.file_sha256,
                        detector_version,
                        code_checksum
                    ],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            let unreferenced: Vec<(i64, String)> = candidates
                .into_iter()
                .filter(|(_, old_rel)| !present_rel_paths.contains(old_rel))
                .collect();

            if unreferenced.len() == 1 {
                let id = unreferenced[0].0;
                self.conn.execute(
                    "UPDATE files SET rel_path = ?1, size = ?2, mtime = ?3 WHERE id = ?4",
                    params![new_rel, identity.size as i64, identity.mtime, id],
                )?;
                return Ok(Some(id));
            }
        }

        // 2. Retag (or retag + move) fast path via non-empty STREAMINFO MD5 + duration
        if let (Some(md5), Some(dur)) = (streaminfo_md5, duration_s) {
            if !md5.is_empty() && !md5.chars().all(|c| c == '0') {
                let candidates: Vec<(i64, String, f64)> = {
                    let mut stmt = self.conn.prepare(
                        "SELECT id, rel_path, duration_s FROM files
                         WHERE root_id = ?1 AND streaminfo_md5 = ?2
                           AND detector_version = ?3 AND code_checksum = ?4
                           AND status = 'ok'",
                    )?;
                    let rows = stmt
                        .query_map(
                            params![root_id, md5, detector_version, code_checksum],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    rows
                };

                // Candidate must either be the SAME rel_path (in-place retag) or no longer present on disk (retag + move).
                let matching: Vec<i64> = candidates
                    .into_iter()
                    .filter(|(_, old_rel, old_dur)| {
                        (old_dur - dur).abs() <= 0.2
                            && (*old_rel == new_rel || !present_rel_paths.contains(old_rel))
                    })
                    .map(|(id, _, _)| id)
                    .collect();

                if matching.len() == 1 {
                    let id = matching[0];
                    let tx = self
                        .conn
                        .transaction_with_behavior(TransactionBehavior::Immediate)?;
                    tx.execute(
                        "UPDATE files
                         SET rel_path = ?1, size = ?2, mtime = ?3, file_sha256 = ?4, head_hash = ?5
                         WHERE id = ?6",
                        params![
                            new_rel,
                            identity.size as i64,
                            identity.mtime,
                            identity.file_sha256,
                            identity.head_hash,
                            id
                        ],
                    )?;
                    if let Some(tags) = refreshed_tags {
                        tx.execute("DELETE FROM tags WHERE file_id = ?1", params![id])?;
                        let mut ins =
                            tx.prepare("INSERT INTO tags (file_id, key, value) VALUES (?1, ?2, ?3)")?;
                        for (k, v) in tags {
                            ins.execute(params![id, k, v])?;
                        }
                    }
                    tx.commit()?;
                    return Ok(Some(id));
                }
            }
        }

        Ok(None)
    }

    /// Store a batch of analyzed/failed files inside a single `BEGIN IMMEDIATE` transaction (H1).
    pub fn upsert_track_batch(
        &mut self,
        root_id: i64,
        run_id: Option<i64>,
        detector_version: u32,
        code_checksum: &str,
        items: &[BatchWriteItem],
    ) -> rusqlite::Result<Vec<i64>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let (analyzed_at, analyzed_at_epoch) = now_utc_rfc3339_and_epoch();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut ids = Vec::with_capacity(items.len());

        for item in items {
            match item {
                BatchWriteItem::Analyzed {
                    rel_path,
                    identity,
                    analysis,
                    fingerprint,
                    score,
                } => {
                    let fp_ref = fingerprint
                        .as_ref()
                        .map(|(algo, data)| (algo.as_str(), data.as_slice()));
                    let file_id = insert_analyzed_in_tx(
                        &tx,
                        root_id,
                        rel_path,
                        identity,
                        analysis,
                        fp_ref,
                        run_id,
                        detector_version,
                        code_checksum,
                        &analyzed_at,
                        analyzed_at_epoch,
                    )?;
                    if let Some((rank_ver, w_hash, sc)) = score {
                        insert_score_in_tx(&tx, file_id, *rank_ver, w_hash, sc, &analyzed_at)?;
                    }
                    ids.push(file_id);
                }
                BatchWriteItem::Failed {
                    rel_path,
                    identity,
                    error_message,
                    score,
                } => {
                    let file_id = insert_failed_in_tx(
                        &tx,
                        root_id,
                        rel_path,
                        identity,
                        error_message,
                        run_id,
                        detector_version,
                        code_checksum,
                        &analyzed_at,
                        analyzed_at_epoch,
                    )?;
                    if let Some((rank_ver, w_hash, sc)) = score {
                        insert_score_in_tx(&tx, file_id, *rank_ver, w_hash, sc, &analyzed_at)?;
                    }
                    ids.push(file_id);
                }
            }
        }

        tx.commit()?;
        Ok(ids)
    }

    /// Store a single track analysis atomically (convenience wrapper).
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
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let file_id = insert_analyzed_in_tx(
            &tx,
            root_id,
            rel_path,
            identity,
            analysis,
            fingerprint_bytes,
            run_id,
            detector_version,
            code_checksum,
            &analyzed_at,
            analyzed_at_epoch,
        )?;
        tx.commit()?;
        Ok(file_id)
    }

    /// Record a fatal parse/open error for one unreadable/corrupt FLAC file.
    #[allow(clippy::too_many_arguments)]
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
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let file_id = insert_failed_in_tx(
            &tx,
            root_id,
            rel_path,
            identity,
            error_message,
            run_id,
            detector_version,
            code_checksum,
            &analyzed_at,
            analyzed_at_epoch,
        )?;
        tx.commit()?;
        Ok(file_id)
    }

    /// M1: Purge stale-code records ONLY within `root_id` (used automatically during `scan`).
    pub fn purge_stale_code_in_root(
        &mut self,
        root_id: i64,
        detector_version: u32,
        code_checksum: &str,
        dry_run: bool,
    ) -> rusqlite::Result<PurgeReport> {
        let stale_code_files: usize = self.conn.query_row(
            "SELECT COUNT(*) FROM files
             WHERE root_id = ?1 AND (detector_version != ?2 OR code_checksum != ?3)",
            params![root_id, detector_version, code_checksum],
            |r| r.get::<_, i64>(0),
        )? as usize;

        let stale_scores: usize = self.conn.query_row(
            "SELECT COUNT(*) FROM scores
             WHERE ranking_version != ?1
               AND file_id IN (SELECT id FROM files WHERE root_id = ?2)",
            params![RANKING_VERSION, root_id],
            |r| r.get::<_, i64>(0),
        )? as usize;

        let stale_recs: usize = self.conn.query_row(
            "SELECT COUNT(*) FROM recommendations WHERE ranking_version != ?1",
            params![RANKING_VERSION],
            |r| r.get::<_, i64>(0),
        )? as usize;

        let mut orphaned_recordings = 0usize;
        if !dry_run && (stale_code_files > 0 || stale_scores > 0 || stale_recs > 0) {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            if stale_code_files > 0 {
                tx.execute(
                    "DELETE FROM files
                     WHERE root_id = ?1 AND (detector_version != ?2 OR code_checksum != ?3)",
                    params![root_id, detector_version, code_checksum],
                )?;
            }
            if stale_scores > 0 {
                tx.execute(
                    "DELETE FROM scores
                     WHERE ranking_version != ?1
                       AND file_id IN (SELECT id FROM files WHERE root_id = ?2)",
                    params![RANKING_VERSION, root_id],
                )?;
            }
            if stale_recs > 0 {
                tx.execute(
                    "DELETE FROM recommendations WHERE ranking_version != ?1",
                    params![RANKING_VERSION],
                )?;
            }
            orphaned_recordings = tx.execute(
                "DELETE FROM recordings
                 WHERE id NOT IN (SELECT DISTINCT recording_id FROM recording_members)",
                [],
            )?;
            tx.commit()?;
        }

        Ok(PurgeReport {
            dry_run,
            stale_code_files,
            missing_files: 0,
            expired_files: 0,
            stale_scores,
            stale_recommendations: stale_recs,
            orphaned_recordings,
            total_files_removed: stale_code_files,
            skipped_roots: Vec::new(),
        })
    }

    /// Global stale-code purge across all roots (used by explicit `mqa-detector purge --stale-code`).
    pub fn purge_stale_code_records(
        &mut self,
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

        let stale_recs: usize = self.conn.query_row(
            "SELECT COUNT(*) FROM recommendations WHERE ranking_version != ?1",
            params![RANKING_VERSION],
            |r| r.get::<_, i64>(0),
        )? as usize;

        let mut orphaned_recordings = 0usize;
        if !dry_run && (stale_code_files > 0 || stale_scores > 0 || stale_recs > 0) {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            if stale_code_files > 0 {
                tx.execute(
                    "DELETE FROM files WHERE detector_version != ?1 OR code_checksum != ?2",
                    params![detector_version, code_checksum],
                )?;
            }
            if stale_scores > 0 {
                tx.execute(
                    "DELETE FROM scores WHERE ranking_version != ?1",
                    params![RANKING_VERSION],
                )?;
            }
            if stale_recs > 0 {
                tx.execute(
                    "DELETE FROM recommendations WHERE ranking_version != ?1",
                    params![RANKING_VERSION],
                )?;
            }
            orphaned_recordings = tx.execute(
                "DELETE FROM recordings
                 WHERE id NOT IN (SELECT DISTINCT recording_id FROM recording_members)",
                [],
            )?;
            tx.commit()?;
        }

        Ok(PurgeReport {
            dry_run,
            stale_code_files,
            missing_files: 0,
            expired_files: 0,
            stale_scores,
            stale_recommendations: stale_recs,
            orphaned_recordings,
            total_files_removed: stale_code_files,
            skipped_roots: Vec::new(),
        })
    }

    /// H5: Safely purge DB rows under `root_id` absent from `present_rel_paths`:
    /// - Skips any file under a directory prefix that failed `read_dir` (`failed_prefixes`).
    /// - Refuses to purge if `> 20%` of tracked files (when `>= 10` tracked) would be deleted
    ///   unless `force == true`.
    /// - Executes deletions inside one `TransactionBehavior::Immediate` transaction.
    pub fn purge_missing_in_root_safe(
        &mut self,
        root_id: i64,
        present_rel_paths: &HashSet<String>,
        failed_prefixes: &[String],
        force: bool,
        dry_run: bool,
    ) -> Result<usize, String> {
        // If the root directory itself failed to list (`""` in failed_prefixes), skip purge entirely.
        if failed_prefixes.iter().any(|p| p.is_empty()) {
            return Ok(0);
        }

        let rows: Vec<(i64, String)> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id, rel_path FROM files WHERE root_id = ?1")
                .map_err(|e| format!("{e}"))?;
            let mapped = stmt
                .query_map(params![root_id], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|e| format!("{e}"))?;
            mapped
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| format!("{e}"))?
        };

        let total_tracked = rows.len();
        let missing_ids: Vec<i64> = rows
            .into_iter()
            .filter(|(_, rel)| {
                if present_rel_paths.contains(rel) {
                    return false;
                }
                // Protect any file living under a subtree that had a read_dir error
                !failed_prefixes.iter().any(|pref| {
                    let p_norm = normalize_rel_path(pref);
                    !p_norm.is_empty()
                        && (rel == &p_norm || rel.starts_with(&format!("{p_norm}/")))
                })
            })
            .map(|(id, _)| id)
            .collect();

        if !force
            && total_tracked >= MIN_FILES_FOR_PURGE_GUARD
            && (missing_ids.len() as f64) / (total_tracked as f64) > MAX_AUTO_PURGE_FRACTION
        {
            return Err(format!(
                "refusing to auto-purge {}/{} files ({:.1}%) in root_id={root_id} (>20% safety guard); verify drive is mounted or re-run with --force",
                missing_ids.len(),
                total_tracked,
                100.0 * (missing_ids.len() as f64) / (total_tracked as f64)
            ));
        }

        if !dry_run && !missing_ids.is_empty() {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| format!("{e}"))?;
            for id in &missing_ids {
                tx.execute("DELETE FROM files WHERE id = ?1", params![id])
                    .map_err(|e| format!("{e}"))?;
            }
            tx.execute(
                "DELETE FROM recordings
                 WHERE id NOT IN (SELECT DISTINCT recording_id FROM recording_members)",
                [],
            )
            .map_err(|e| format!("{e}"))?;
            tx.commit().map_err(|e| format!("{e}"))?;
        }
        Ok(missing_ids.len())
    }

    /// H6: Check tracked files against disk using `try_exists()`, skipping any root whose own
    /// directory is unmounted or inaccessible (never wiping an unplugged external drive!).
    pub fn purge_missing_on_disk(&mut self, dry_run: bool) -> Result<(usize, Vec<String>), String> {
        let roots = self.list_roots().map_err(|e| format!("{e}"))?;
        let mut skipped_roots = Vec::new();
        let mut missing_ids = Vec::new();

        for root in roots {
            let root_path = Path::new(&root.path);
            match root_path.try_exists() {
                Ok(true) if root_path.is_dir() => {}
                _ => {
                    skipped_roots.push(root.path);
                    continue;
                }
            }

            let rows: Vec<(i64, String)> = {
                let mut stmt = self
                    .conn
                    .prepare("SELECT id, rel_path FROM files WHERE root_id = ?1")
                    .map_err(|e| format!("{e}"))?;
                let mapped = stmt
                    .query_map(params![root.id], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(|e| format!("{e}"))?;
                mapped
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|e| format!("{e}"))?
            };

            for (id, rel) in rows {
                let full = root_path.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
                if matches!(full.try_exists(), Ok(false)) {
                    missing_ids.push(id);
                }
            }
        }

        if !dry_run && !missing_ids.is_empty() {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| format!("{e}"))?;
            for id in &missing_ids {
                tx.execute("DELETE FROM files WHERE id = ?1", params![id])
                    .map_err(|e| format!("{e}"))?;
            }
            tx.execute(
                "DELETE FROM recordings
                 WHERE id NOT IN (SELECT DISTINCT recording_id FROM recording_members)",
                [],
            )
            .map_err(|e| format!("{e}"))?;
            tx.commit().map_err(|e| format!("{e}"))?;
        }

        Ok((missing_ids.len(), skipped_roots))
    }

    /// Purge all file records analyzed more than `max_age_secs` seconds ago.
    pub fn purge_older_than(&mut self, max_age_secs: i64, dry_run: bool) -> rusqlite::Result<usize> {
        let (_, now_epoch) = now_utc_rfc3339_and_epoch();
        let cutoff = now_epoch - max_age_secs.max(0);
        let count: usize = self.conn.query_row(
            "SELECT COUNT(*) FROM files WHERE analyzed_at_epoch < ?1",
            params![cutoff],
            |r| r.get::<_, i64>(0),
        )? as usize;

        if !dry_run && count > 0 {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "DELETE FROM files WHERE analyzed_at_epoch < ?1",
                params![cutoff],
            )?;
            tx.execute(
                "DELETE FROM recordings
                 WHERE id NOT IN (SELECT DISTINCT recording_id FROM recording_members)",
                [],
            )?;
            tx.commit()?;
        }
        Ok(count)
    }

    /// Purge ALL analyzed files (full reset while keeping root registrations).
    pub fn purge_all_files(&mut self, dry_run: bool) -> rusqlite::Result<usize> {
        let count: usize = self
            .conn
            .query_row("SELECT COUNT(*) FROM files", [], |r| r.get::<_, i64>(0))?
            as usize;
        if !dry_run && count > 0 {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute("DELETE FROM files", [])?;
            tx.execute("DELETE FROM recordings", [])?;
            tx.commit()?;
        }
        Ok(count)
    }

    /// Purge stale scores/recommendations from older ranking versions.
    pub fn purge_stale_ranking(&mut self, ranking_version: u32) -> rusqlite::Result<(usize, usize)> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let s = tx.execute(
            "DELETE FROM scores WHERE ranking_version != ?1",
            params![ranking_version],
        )?;
        let r = tx.execute(
            "DELETE FROM recommendations WHERE ranking_version != ?1",
            params![ranking_version],
        )?;
        tx.commit()?;
        Ok((s, r))
    }

    /// Save computed score for a file (replaces existing score for `ranking_version`).
    pub fn upsert_score(
        &self,
        file_id: i64,
        ranking_version: u32,
        weights_hash: &str,
        score: &ScoreResult,
    ) -> rusqlite::Result<()> {
        let (now_str, _) = now_utc_rfc3339_and_epoch();
        let dims_json = serde_json::to_string(&score.dims).unwrap_or_else(|_| "{}".into());
        self.conn.execute(
            "INSERT OR REPLACE INTO scores (
                file_id, ranking_version, weights_hash, score, grade, hard_gate,
                dims_json, explanation, computed_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                file_id,
                ranking_version,
                weights_hash,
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
            "SELECT f.id, f.root_id, r.path, r.role, f.rel_path, f.size, f.mtime, f.file_created_at,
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

    pub fn list_files_by_role(&self, role: RootRole) -> rusqlite::Result<Vec<FileRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT f.id, f.root_id, r.path, r.role, f.rel_path, f.size, f.mtime, f.file_created_at,
                    f.file_sha256, f.streaminfo_md5, f.audio_md5, f.head_hash,
                    f.channels, f.channel_mask, f.sample_rate, f.bits_per_sample,
                    f.total_samples, f.duration_s, f.analyzed_at, f.analyzed_at_epoch,
                    f.detector_version, f.code_checksum, f.status, f.error_message
             FROM files f
             JOIN roots r ON r.id = f.root_id
             WHERE r.role = ?1
             ORDER BY f.rel_path ASC",
        )?;
        let rows = stmt.query_map(params![role.as_str()], map_file_record)?;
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
        let rows = stmt.query_map(params![file_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
        })?;
        for row in rows {
            let (k, v) = row?;
            map.insert(k, v);
        }
        Ok(map)
    }

    pub fn load_detections(&self, file_id: i64) -> rusqlite::Result<Vec<DetectionRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT detector, verdict, confidence, detail_json
             FROM detections WHERE file_id = ?1 ORDER BY detector",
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

    pub fn load_score(
        &self,
        file_id: i64,
        ranking_version: u32,
    ) -> rusqlite::Result<Option<StoredScore>> {
        self.conn
            .query_row(
                "SELECT file_id, ranking_version, weights_hash, score, grade, hard_gate,
                        dims_json, explanation, computed_at
                 FROM scores WHERE file_id = ?1 AND ranking_version = ?2",
                params![file_id, ranking_version],
                |r| {
                    let grade_s: String = r.get(4)?;
                    let dims_s: String = r.get(6)?;
                    let dims: DimensionScores =
                        serde_json::from_str(&dims_s).unwrap_or(DimensionScores {
                            source_authenticity: 0.0,
                            dynamics: 0.0,
                            mastering_defects: 0.0,
                            channel_authenticity: 0.0,
                            resolution: 0.0,
                        });
                    Ok(StoredScore {
                        file_id: r.get(0)?,
                        ranking_version: r.get(1)?,
                        weights_hash: r.get(2)?,
                        score: r.get(3)?,
                        grade: QualityGrade::from_str_lossy(&grade_s),
                        hard_gate: r.get(5)?,
                        dims,
                        explanation: r.get(7)?,
                        computed_at: r.get(8)?,
                    })
                },
            )
            .optional()
    }

    pub fn load_fingerprint(
        &self,
        file_id: i64,
        algo: &str,
    ) -> rusqlite::Result<Option<StoredFingerprint>> {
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

    pub fn load_full_view(
        &self,
        file: FileRecord,
        ranking_version: u32,
    ) -> rusqlite::Result<FullFileView> {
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

    /// M7: Unambiguous file lookup:
    /// - Rejects empty query
    /// - Checks exact canonicalized path and exact relative path first
    /// - Allows SHA-256 prefix match ONLY for 8+ hexadecimal characters
    /// - Falls back to substring match on `rel_path`
    /// - Returns ALL matches so callers can report ambiguity clearly instead of picking silently.
    pub fn find_files_by_query(&self, query: &str) -> Result<Vec<FileRecord>, String> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Err("file query cannot be empty".into());
        }

        let q_norm = trimmed.replace('\\', "/");
        let q_canon = std::fs::canonicalize(trimmed)
            .ok()
            .map(|p| p.to_string_lossy().replace('\\', "/"));

        let files = self.list_all_files().map_err(|e| format!("{e}"))?;

        // 1. Exact path / canonical path / exact rel_path match
        let exact: Vec<FileRecord> = files
            .iter()
            .filter(|f| {
                let full = join_root_rel_posix(&f.root_path, &f.rel_path);
                full.eq_ignore_ascii_case(&q_norm)
                    || q_canon
                        .as_deref()
                        .is_some_and(|c| full.eq_ignore_ascii_case(c))
                    || f.rel_path.eq_ignore_ascii_case(&q_norm)
            })
            .cloned()
            .collect();
        if !exact.is_empty() {
            return Ok(exact);
        }

        // 2. SHA-256 prefix match ONLY for >= 8 hex chars
        let is_hex_prefix = trimmed.len() >= 8 && trimmed.chars().all(|c| c.is_ascii_hexdigit());
        if is_hex_prefix {
            let hex_lower = trimmed.to_ascii_lowercase();
            let by_hash: Vec<FileRecord> = files
                .iter()
                .filter(|f| f.file_sha256.starts_with(&hex_lower))
                .cloned()
                .collect();
            if !by_hash.is_empty() {
                return Ok(by_hash);
            }
        }

        // 3. Substring fallback on rel_path
        let q_lower = q_norm.to_ascii_lowercase();
        let partial: Vec<FileRecord> = files
            .into_iter()
            .filter(|f| f.rel_path.to_ascii_lowercase().contains(&q_lower))
            .collect();
        Ok(partial)
    }

    /// Compatibility helper returning `Ok(Some)` on unique match, `Ok(None)` on 0 matches, or `Err` on ambiguity.
    pub fn find_file_by_query(&self, query: &str) -> Result<Option<FileRecord>, String> {
        let matches = self.find_files_by_query(query)?;
        match matches.len() {
            0 => Ok(None),
            1 => Ok(matches.into_iter().next()),
            n => {
                let sample: Vec<String> = matches
                    .iter()
                    .take(10)
                    .map(|f| format!("  [{}] {}", f.root_role.as_str(), f.rel_path))
                    .collect();
                Err(format!(
                    "query '{query}' is ambiguous ({n} matches); specify a fuller path or >=8-char SHA-256 prefix:\n{}",
                    sample.join("\n")
                ))
            }
        }
    }

    /// Paginated filtered track search for `mqd-mcp` and CLI queries.
    pub fn search_tracks_paged(
        &self,
        filter: &TrackSearchFilter,
        ranking_version: u32,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<FullFileView>, usize), String> {
        let all = match filter.role {
            Some(r) => self.list_files_by_role(r),
            None => self.list_all_files(),
        }
        .map_err(|e| format!("{e}"))?;

        let mut matched: Vec<FullFileView> = Vec::new();
        let path_sub = filter
            .path_contains
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let text_q = filter
            .query
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let grade_q = filter
            .grade
            .as_deref()
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty());
        let det_q = filter
            .detector
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let verd_q = filter
            .verdict
            .as_deref()
            .map(DetectorVerdict::from_str_lossy)
            .unwrap_or(DetectorVerdict::Positive);

        for f in all {
            if let Some(sub) = &path_sub {
                if !f.rel_path.to_ascii_lowercase().contains(sub) {
                    continue;
                }
            }
            let view = self
                .load_full_view(f, ranking_version)
                .map_err(|e| format!("{e}"))?;

            if let Some(q) = &text_q {
                let in_path = view.file.rel_path.to_ascii_lowercase().contains(q);
                let in_tags = view.tags.iter().any(|(k, v)| {
                    matches!(k.as_str(), "ARTIST" | "ALBUMARTIST" | "ALBUM" | "TITLE")
                        && v.to_ascii_lowercase().contains(q)
                });
                if !in_path && !in_tags {
                    continue;
                }
            }

            if let Some(g) = &grade_q {
                let cur = view
                    .score
                    .as_ref()
                    .map(|s| s.grade.as_str())
                    .unwrap_or("");
                if cur != g {
                    continue;
                }
            }

            if let Some(min_s) = filter.min_score {
                if view.score.as_ref().is_none_or(|s| s.score < min_s) {
                    continue;
                }
            }
            if let Some(max_s) = filter.max_score {
                if view.score.as_ref().is_none_or(|s| s.score > max_s) {
                    continue;
                }
            }

            if let Some(det) = &det_q {
                let hit = view
                    .detections
                    .iter()
                    .any(|d| d.detector.eq_ignore_ascii_case(det) && d.verdict == verd_q);
                if !hit {
                    continue;
                }
            }

            matched.push(view);
        }

        let total = matched.len();
        let page = matched
            .into_iter()
            .skip(offset)
            .take(limit)
            .collect();
        Ok((page, total))
    }

    /// Atomically replace all recordings & recommendations for `ranking_version` in one transaction.
    pub fn replace_comparisons_atomic(
        &mut self,
        ranking_version: u32,
        recordings: &[ComparisonWriteRecord],
        recommendations: &[RecommendationWriteItem],
    ) -> rusqlite::Result<()> {
        let (now_str, _) = now_utc_rfc3339_and_epoch();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        tx.execute(
            "DELETE FROM recommendations WHERE ranking_version = ?1",
            params![ranking_version],
        )?;
        tx.execute("DELETE FROM recording_members", [])?;
        tx.execute("DELETE FROM recordings", [])?;

        for rec in recordings {
            tx.execute(
                "INSERT INTO recordings (mbid, isrc, norm_artist, norm_title)
                 VALUES (?1, ?2, ?3, ?4)",
                params![rec.mbid, rec.isrc, rec.norm_artist, rec.norm_title],
            )?;
            let rec_id = tx.last_insert_rowid();
            tx.execute(
                "INSERT OR REPLACE INTO recording_members
                    (recording_id, file_id, match_method, match_confidence, master_group)
                 VALUES (?1, ?2, 'primary', 1.0, 0)",
                params![rec_id, rec.primary_file_id],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO recording_members
                    (recording_id, file_id, match_method, match_confidence, master_group)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    rec_id,
                    rec.candidate_file_id,
                    rec.match_method,
                    rec.match_confidence,
                    rec.master_group
                ],
            )?;
        }

        for r in recommendations {
            let same_master_int = match r.same_master {
                Some(true) => 1,
                Some(false) => 0,
                None => -1,
            };
            let extra = serde_json::json!({ "partial_album": r.partial_album }).to_string();
            tx.execute(
                "INSERT INTO recommendations (
                    current_file_id, candidate_file_id, ranking_version, delta,
                    same_master, reason, album_level, created_at, extra_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    r.current_file_id,
                    r.candidate_file_id,
                    ranking_version,
                    r.delta,
                    same_master_int,
                    r.reason,
                    i32::from(r.album_level),
                    now_str,
                    extra,
                ],
            )?;
        }

        tx.commit()?;
        Ok(())
    }

    pub fn list_recommendations(
        &self,
        ranking_version: u32,
    ) -> rusqlite::Result<Vec<RecommendationRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT rec.id, rec.current_file_id, r1.path, f1.rel_path,
                    rec.candidate_file_id, r2.path, f2.rel_path,
                    rec.ranking_version, rec.delta, rec.same_master, rec.reason,
                    rec.album_level, rec.created_at, rec.extra_json
             FROM recommendations rec
             JOIN files f1 ON f1.id = rec.current_file_id
             JOIN roots r1 ON r1.id = f1.root_id
             JOIN files f2 ON f2.id = rec.candidate_file_id
             JOIN roots r2 ON r2.id = f2.root_id
             WHERE rec.ranking_version = ?1
             ORDER BY rec.album_level DESC, rec.delta DESC",
        )?;
        let rows = stmt.query_map(params![ranking_version], |r| {
            let r1_path: String = r.get(2)?;
            let f1_rel: String = r.get(3)?;
            let r2_path: String = r.get(5)?;
            let f2_rel: String = r.get(6)?;
            let sm_int: i32 = r.get(9)?;
            let extra_str: String = r.get(13)?;
            let partial_album = serde_json::from_str::<serde_json::Value>(&extra_str)
                .ok()
                .and_then(|v| v.get("partial_album")?.as_bool())
                .unwrap_or(false);
            Ok(RecommendationRow {
                id: r.get(0)?,
                current_file_id: r.get(1)?,
                current_path: join_root_rel_native(&r1_path, &f1_rel),
                candidate_file_id: r.get(4)?,
                candidate_path: join_root_rel_native(&r2_path, &f2_rel),
                ranking_version: r.get(7)?,
                delta: r.get(8)?,
                same_master: match sm_int {
                    1 => Some(true),
                    0 => Some(false),
                    _ => None,
                },
                reason: r.get(10)?,
                album_level: r.get::<_, i32>(11)? != 0,
                partial_album,
                created_at: r.get(12)?,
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

        let schema_version: u32 = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(DB_SCHEMA_VERSION);

        Ok(DbStatus {
            schema_version,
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

#[allow(clippy::too_many_arguments)]
fn insert_analyzed_in_tx(
    tx: &Transaction<'_>,
    root_id: i64,
    rel_path: &str,
    identity: &FileIdentity,
    analysis: &TrackAnalysis,
    fingerprint_bytes: Option<(&str, &[u8])>,
    run_id: Option<i64>,
    detector_version: u32,
    code_checksum: &str,
    analyzed_at: &str,
    analyzed_at_epoch: i64,
) -> rusqlite::Result<i64> {
    let rel = normalize_rel_path(rel_path);
    let status = if analysis.decode_error.is_some() {
        "error"
    } else {
        "ok"
    };

    tx.execute(
        "DELETE FROM files WHERE root_id = ?1 AND rel_path = ?2",
        params![root_id, rel],
    )?;

    tx.execute(
        "INSERT INTO files (
            root_id, rel_path, size, mtime, file_created_at, file_sha256, streaminfo_md5, audio_md5, head_hash,
            channels, channel_mask, sample_rate, bits_per_sample, total_samples, duration_s,
            analyzed_at, analyzed_at_epoch, detector_version, code_checksum, run_id,
            status, error_message
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
            ?10, ?11, ?12, ?13, ?14, ?15,
            ?16, ?17, ?18, ?19, ?20,
            ?21, ?22
         )",
        params![
            root_id,
            rel,
            identity.size as i64,
            identity.mtime,
            identity.created_at,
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

    Ok(file_id)
}

#[allow(clippy::too_many_arguments)]
fn insert_failed_in_tx(
    tx: &Transaction<'_>,
    root_id: i64,
    rel_path: &str,
    identity: &FileIdentity,
    error_message: &str,
    run_id: Option<i64>,
    detector_version: u32,
    code_checksum: &str,
    analyzed_at: &str,
    analyzed_at_epoch: i64,
) -> rusqlite::Result<i64> {
    let rel = normalize_rel_path(rel_path);
    tx.execute(
        "DELETE FROM files WHERE root_id = ?1 AND rel_path = ?2",
        params![root_id, rel],
    )?;
    tx.execute(
        "INSERT INTO files (
            root_id, rel_path, size, mtime, file_created_at, file_sha256, streaminfo_md5, audio_md5, head_hash,
            channels, channel_mask, sample_rate, bits_per_sample, total_samples, duration_s,
            analyzed_at, analyzed_at_epoch, detector_version, code_checksum, run_id,
            status, error_message
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, ?7,
            0, 0, 0, 0, 0, 0.0,
            ?8, ?9, ?10, ?11, ?12,
            'error', ?13
         )",
        params![
            root_id,
            rel,
            identity.size as i64,
            identity.mtime,
            identity.created_at,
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
    Ok(file_id)
}

fn insert_score_in_tx(
    tx: &Transaction<'_>,
    file_id: i64,
    ranking_version: u32,
    weights_hash: &str,
    score: &ScoreResult,
    computed_at: &str,
) -> rusqlite::Result<()> {
    let dims_json = serde_json::to_string(&score.dims).unwrap_or_else(|_| "{}".into());
    tx.execute(
        "INSERT OR REPLACE INTO scores (
            file_id, ranking_version, weights_hash, score, grade, hard_gate,
            dims_json, explanation, computed_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            file_id,
            ranking_version,
            weights_hash,
            score.score,
            score.grade.as_str(),
            score.hard_gate,
            dims_json,
            score.explanation,
            computed_at,
        ],
    )?;
    Ok(())
}

fn join_root_rel_posix(root: &str, rel: &str) -> String {
    let r = root.replace('\\', "/");
    let r = r.trim_end_matches('/');
    let p = rel.trim_start_matches('/');
    format!("{r}/{p}")
}

fn join_root_rel_native(root: &str, rel: &str) -> String {
    Path::new(root)
        .join(rel.replace('/', std::path::MAIN_SEPARATOR_STR))
        .to_string_lossy()
        .to_string()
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
        file_created_at: r.get(7)?,
        file_sha256: r.get(8)?,
        streaminfo_md5: r.get(9)?,
        audio_md5: r.get(10)?,
        head_hash: r.get(11)?,
        channels: r.get::<_, i64>(12)? as u8,
        channel_mask: r.get::<_, i64>(13)? as u32,
        sample_rate: r.get::<_, i64>(14)? as u32,
        bits_per_sample: r.get::<_, i64>(15)? as u16,
        total_samples: r.get::<_, i64>(16)? as u64,
        duration_s: r.get(17)?,
        analyzed_at: r.get(18)?,
        analyzed_at_epoch: r.get(19)?,
        detector_version: r.get(20)?,
        code_checksum: r.get(21)?,
        status: r.get(22)?,
        error_message: r.get(23)?,
    })
}
