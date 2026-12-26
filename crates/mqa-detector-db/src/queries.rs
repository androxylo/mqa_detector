// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Database queries, batched transactional upserts, incremental freshness checks,
//! STREAMINFO MD5 move/retag re-keying, safe stale-record purging, and paged search.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mqa_detector_core::scoring::{DimensionScores, ScoreResult, ScoringInput, ScoringWeights};
use mqa_detector_core::types::{
    DetectionRecord, DetectorVerdict, FileIdentity, QualityGrade, TrackAnalysis,
};
use mqa_detector_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION, RANKING_VERSION};
use rusqlite::types::Value as SqlValue;
use rusqlite::{
    ErrorCode, OptionalExtension, Transaction, TransactionBehavior, params, params_from_iter,
};

use crate::Database;
use crate::models::{
    DbStatus, FileFreshness, FileRecord, FullFileView, PurgeReport, RecommendationRow,
    ReportFileEntry, RootRole, RootRow, StoredFingerprint, StoredScore, TrackSearchFilter,
};
use crate::schema::DB_SCHEMA_VERSION;

/// Filesystem mtime tolerance (seconds) for incremental skip checks (matches FAT/SMB/NTFS rounding).
const MTIME_TOLERANCE_SECS: i64 = 2;

/// Safety threshold (H2 / H5): refuse automatic missing-file purge if more than 20% of a root's
/// tracked files disappeared (when >= 10 tracked files), or if 100% of tracked files disappeared
/// (e.g., an empty mountpoint), unless `--force` is passed.
const MAX_AUTO_PURGE_FRACTION: f64 = 0.20;
const MIN_FILES_FOR_PURGE_GUARD: usize = 10;

/// Retry delays for transient SQLite `SQLITE_BUSY` / `SQLITE_LOCKED` write contention (M14).
const BUSY_RETRY_DELAYS_MS: &[u64] = &[100, 250, 500, 1_000, 2_000, 4_000];

fn is_sqlite_busy(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

fn retry_on_busy<T, F>(mut op: F) -> rusqlite::Result<T>
where
    F: FnMut() -> rusqlite::Result<T>,
{
    let mut attempt = 0usize;
    loop {
        match op() {
            Ok(val) => return Ok(val),
            Err(err) if is_sqlite_busy(&err) && attempt < BUSY_RETRY_DELAYS_MS.len() => {
                std::thread::sleep(Duration::from_millis(BUSY_RETRY_DELAYS_MS[attempt]));
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

fn rel_under_any_prefix(rel: &str, prefixes: &[String]) -> bool {
    prefixes.iter().any(|pref| {
        let p_norm = normalize_rel_path(pref);
        if p_norm.is_empty() {
            return true;
        }
        rel == p_norm || rel.starts_with(&format!("{p_norm}/"))
    })
}

/// Shared safety guard for both `scan` auto-purge and `purge --missing` (H2).
fn check_missing_purge_guard(
    root_label: &str,
    missing_count: usize,
    total_tracked: usize,
    force: bool,
) -> Result<(), String> {
    if force || missing_count == 0 || total_tracked == 0 {
        return Ok(());
    }
    if missing_count == total_tracked {
        return Err(format!(
            "refusing to purge all {missing_count}/{total_tracked} tracked files in '{root_label}' \
(root appears empty or unmounted); verify drive is mounted or re-run with --force"
        ));
    }
    if total_tracked >= MIN_FILES_FOR_PURGE_GUARD
        && (missing_count as f64) / (total_tracked as f64) > MAX_AUTO_PURGE_FRACTION
    {
        return Err(format!(
            "refusing to purge {missing_count}/{total_tracked} files ({:.1}%) in '{root_label}' \
(>20% safety guard); verify drive is mounted or re-run with --force",
            100.0 * (missing_count as f64) / (total_tracked as f64)
        ));
    }
    Ok(())
}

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
/// On Unix, literal `\` characters inside filenames are preserved untouched.
/// Preserves leading/trailing spaces inside path components (only strips leading `./` or `/`).
pub fn normalize_rel_path(raw: &str) -> String {
    normalize_rel_path_impl(raw, cfg!(windows))
}

fn normalize_rel_path_impl(raw: &str, convert_backslashes: bool) -> String {
    let mut s = if convert_backslashes {
        raw.replace('\\', "/")
    } else {
        raw.to_string()
    };
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    while let Some(rest) = s.strip_prefix('/') {
        s = rest.to_string();
    }
    s
}

fn is_old_rel_absent_on_disk(root_dir: &Path, old_rel: &str) -> bool {
    let rel_native = old_rel.replace('/', std::path::MAIN_SEPARATOR_STR);
    let rel_path = Path::new(&rel_native);
    if rel_path.components().any(|c| {
        matches!(
            c,
            std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        )
    }) {
        return false;
    }
    matches!(root_dir.join(rel_path).try_exists(), Ok(false))
}

/// One analyzed or failed file queued for batched transactional DB persistence (H1).
pub enum BatchWriteItem {
    Analyzed {
        rel_path: String,
        identity: FileIdentity,
        analysis: Box<TrackAnalysis>,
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

fn format_file_extra_json(mtime_subsec_ns: u32) -> String {
    if mtime_subsec_ns == 0 || mtime_subsec_ns >= 1_000_000_000 {
        "{}".to_string()
    } else {
        format!("{{\"mtime_subsec_ns\":{mtime_subsec_ns}}}")
    }
}

fn parse_mtime_subsec_ns(extra_json: &str) -> u32 {
    if extra_json.is_empty() || extra_json == "{}" {
        return 0;
    }
    serde_json::from_str::<serde_json::Value>(extra_json)
        .ok()
        .and_then(|v| v.get("mtime_subsec_ns").and_then(|x| x.as_u64()))
        .and_then(|ns| (ns < 1_000_000_000).then_some(ns as u32))
        .unwrap_or(0)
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
        &mut self,
        canonical_path: &str,
        role: RootRole,
        reassign_role: bool,
    ) -> Result<RootRow, String> {
        let outer: rusqlite::Result<Result<RootRow, String>> = retry_on_busy(|| {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing: Option<RootRow> = tx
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
                .optional()?;

            if let Some(row) = existing {
                if row.role != role {
                    if !reassign_role {
                        return Ok(Err(format!(
                            "root '{}' is already registered with role '{}'; pass --reassign-role to change it to '{}'",
                            row.path,
                            row.role.as_str(),
                            role.as_str()
                        )));
                    }
                    tx.execute(
                        "UPDATE roots SET role = ?1 WHERE id = ?2",
                        params![role.as_str(), row.id],
                    )?;
                    tx.commit()?;
                    return Ok(Ok(RootRow { role, ..row }));
                }
                tx.commit()?;
                return Ok(Ok(row));
            }

            let (now_str, _) = now_utc_rfc3339_and_epoch();
            tx.execute(
                "INSERT INTO roots (path, role, created_at) VALUES (?1, ?2, ?3)",
                params![canonical_path, role.as_str(), now_str],
            )?;
            let id = tx.last_insert_rowid();
            tx.commit()?;
            Ok(Ok(RootRow {
                id,
                path: canonical_path.to_string(),
                role,
                created_at: now_str,
            }))
        });
        outer.map_err(|e| format!("failed to upsert root: {e}"))?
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
        if let Some(json) = raw
            && let Ok(w) = serde_json::from_str::<ScoringWeights>(&json)
            && w.validate().is_ok()
        {
            let h = w.weights_hash();
            return (w, h);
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
    /// M16: Rows with `status != 'ok'` (e.g. transient I/O errors) always return `StaleOrMissing`
    /// so they are automatically retried on the next scan instead of sticking as permanent errors.
    pub fn check_file_freshness(
        &self,
        root_id: i64,
        rel_path: &str,
        disk_size: u64,
        disk_mtime: i64,
        detector_version: u32,
        code_checksum: &str,
    ) -> rusqlite::Result<FileFreshness> {
        self.check_file_freshness_ns(
            root_id,
            rel_path,
            disk_size,
            disk_mtime,
            0,
            detector_version,
            code_checksum,
        )
    }

    /// Check freshness using sub-second `mtime_subsec_ns` when both stored and disk timestamps
    /// carry non-zero nanosecond precision; falls back to `±MTIME_TOLERANCE_SECS` otherwise (N8).
    #[allow(clippy::too_many_arguments)]
    pub fn check_file_freshness_ns(
        &self,
        root_id: i64,
        rel_path: &str,
        disk_size: u64,
        disk_mtime: i64,
        disk_mtime_subsec_ns: u32,
        detector_version: u32,
        code_checksum: &str,
    ) -> rusqlite::Result<FileFreshness> {
        let rel = normalize_rel_path(rel_path);
        type FreshnessRow = (i64, i64, i64, String, u32, String, String, String);
        let row: Option<FreshnessRow> = self
            .conn
            .query_row(
                "SELECT id, size, mtime, file_sha256, detector_version, code_checksum, status, extra_json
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
                        r.get(6)?,
                        r.get(7)?,
                    ))
                },
            )
            .optional()?;

        let Some((
            id,
            stored_size,
            stored_mtime,
            stored_sha,
            stored_ver,
            stored_code,
            status,
            extra_json,
        )) = row
        else {
            return Ok(FileFreshness::StaleOrMissing);
        };

        if status != "ok" || stored_ver != detector_version || stored_code != code_checksum {
            return Ok(FileFreshness::StaleOrMissing);
        }

        let stored_subsec_ns = parse_mtime_subsec_ns(&extra_json);
        let mtime_matches = if stored_subsec_ns > 0 && disk_mtime_subsec_ns > 0 {
            stored_mtime == disk_mtime && stored_subsec_ns == disk_mtime_subsec_ns
        } else {
            (stored_mtime - disk_mtime).abs() <= MTIME_TOLERANCE_SECS
        };

        if stored_size as u64 == disk_size && mtime_matches {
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
        self.update_file_stat_ns(file_id, size, mtime, 0)
    }

    /// Fast path updating `size`, `mtime`, and `extra_json` (`mtime_subsec_ns`) when SHA-256 matches.
    pub fn update_file_stat_ns(
        &self,
        file_id: i64,
        size: u64,
        mtime: i64,
        mtime_subsec_ns: u32,
    ) -> rusqlite::Result<()> {
        let extra = format_file_extra_json(mtime_subsec_ns);
        retry_on_busy(|| {
            self.conn.execute(
                "UPDATE files SET size = ?1, mtime = ?2, extra_json = ?3 WHERE id = ?4",
                params![size as i64, mtime, extra, file_id],
            )?;
            Ok(())
        })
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
            if let Some(md5) = md5_opt
                && !md5.is_empty()
                && !md5.chars().all(|c| c == '0')
            {
                md5_set.insert(md5);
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
             WHERE root_id = ?1 AND detector_version = ?2 AND code_checksum = ?3 AND status = 'ok'",
        )?;
        let rows = stmt.query_map(params![root_id, detector_version, code_checksum], |r| {
            r.get::<_, String>(0)
        })?;
        for row in rows {
            set.insert(row?);
        }
        Ok(set)
    }

    /// M8 + H1: Retag/move fast path (atomic with collision cleanup and `SQLITE_BUSY` retry).
    /// 1. Matches an unmodified moved file by exact `file_sha256`.
    /// 2. Matches a retagged (or retagged + moved) file by unique non-empty `streaminfo_md5` +
    ///    matching duration (`±0.2 s`), refreshing `rel_path`, `size`, `mtime`, `file_sha256`,
    ///    `head_hash`, and Vorbis `tags` without re-decoding audio — EXCEPT when detector-relevant
    ///    tags, FLAC vendor string, or sibling `.log`/`.cue` provenance changed, in which case
    ///    `Ok(None)` is returned so the caller falls back to full analysis.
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
        partial_scan_root: Option<&Path>,
    ) -> rusqlite::Result<Option<i64>> {
        self.try_rekey_moved_or_retagged_file_checked(
            root_id,
            new_rel_path,
            identity,
            streaminfo_md5,
            duration_s,
            refreshed_tags,
            None,
            None,
            detector_version,
            code_checksum,
            present_rel_paths,
            partial_scan_root,
        )
    }

    /// Extended retag/move fast path that also verifies FLAC `vendor_string` and sibling
    /// `.log`/`.cue` provenance when moving across directories or retagging.
    #[allow(clippy::too_many_arguments)]
    pub fn try_rekey_moved_or_retagged_file_checked(
        &mut self,
        root_id: i64,
        new_rel_path: &str,
        identity: &FileIdentity,
        streaminfo_md5: Option<&str>,
        duration_s: Option<f64>,
        refreshed_tags: Option<&[(String, String)]>,
        refreshed_vendor: Option<Option<&str>>,
        new_abs_path: Option<&Path>,
        detector_version: u32,
        code_checksum: &str,
        present_rel_paths: &HashSet<String>,
        partial_scan_root: Option<&Path>,
    ) -> rusqlite::Result<Option<i64>> {
        let new_rel = normalize_rel_path(new_rel_path);
        let is_old_rel_absent = |old_rel: &str| -> bool {
            if present_rel_paths.contains(old_rel) {
                return false;
            }
            match partial_scan_root {
                None => true,
                Some(root_dir) => is_old_rel_absent_on_disk(root_dir, old_rel),
            }
        };

        // 1. Exact file_sha256 move match
        {
            let candidates: Vec<(i64, String)> = {
                let mut stmt = self.conn.prepare(
                    "SELECT id, rel_path FROM files
                     WHERE root_id = ?1 AND file_sha256 = ?2
                       AND detector_version = ?3 AND code_checksum = ?4",
                )?;

                stmt.query_map(
                    params![
                        root_id,
                        identity.file_sha256,
                        detector_version,
                        code_checksum
                    ],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?
            };

            let unreferenced: Vec<(i64, String)> = candidates
                .into_iter()
                .filter(|(_, old_rel)| *old_rel != new_rel && is_old_rel_absent(old_rel))
                .collect();

            if unreferenced.len() == 1 {
                let (id, ref old_rel) = unreferenced[0];
                if rel_parent_dir(old_rel) != rel_parent_dir(&new_rel)
                    && let Some(abs_p) = new_abs_path
                    && self.sibling_provenance_changed(id, abs_p)?
                {
                    return Ok(None);
                }
                retry_on_busy(|| {
                    let tx = self
                        .conn
                        .transaction_with_behavior(TransactionBehavior::Immediate)?;
                    // H1: If another row already occupies `(root_id, new_rel)` (e.g. overwritten file),
                    // delete that superseded target row inside the same transaction before renaming.
                    tx.execute(
                        "DELETE FROM files WHERE root_id = ?1 AND rel_path = ?2 AND id != ?3",
                        params![root_id, new_rel, id],
                    )?;
                    let extra = format_file_extra_json(identity.mtime_subsec_ns);
                    tx.execute(
                        "UPDATE files SET rel_path = ?1, size = ?2, mtime = ?3, extra_json = ?4 WHERE id = ?5",
                        params![new_rel, identity.size as i64, identity.mtime, extra, id],
                    )?;
                    tx.commit()?;
                    Ok(())
                })?;
                return Ok(Some(id));
            }
        }

        // 2. Retag (or retag + move) fast path via non-empty STREAMINFO MD5 + duration
        if let (Some(md5), Some(dur)) = (streaminfo_md5, duration_s)
            && !md5.is_empty()
            && !md5.chars().all(|c| c == '0')
        {
            let candidates: Vec<(i64, String, f64)> = {
                let mut stmt = self.conn.prepare(
                    "SELECT id, rel_path, duration_s FROM files
                         WHERE root_id = ?1 AND streaminfo_md5 = ?2
                           AND detector_version = ?3 AND code_checksum = ?4
                           AND status = 'ok'",
                )?;

                stmt.query_map(
                    params![root_id, md5, detector_version, code_checksum],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?
            };

            // Candidate must either be the SAME rel_path (in-place retag) or no longer present on disk (retag + move).
            let matching: Vec<(i64, String)> = candidates
                .into_iter()
                .filter(|(_, old_rel, old_dur)| {
                    (old_dur - dur).abs() <= 0.2
                        && (*old_rel == new_rel || is_old_rel_absent(old_rel))
                })
                .map(|(id, old_rel, _)| (id, old_rel))
                .collect();

            if matching.len() == 1 {
                let (id, ref old_rel) = matching[0];
                // Refuse the retag fast path if any detector-relevant tag, FLAC vendor string,
                // or sibling .log/.cue provenance changed so detections & scores stay accurate.
                if let Some(new_tags) = refreshed_tags {
                    let old_tags = self.load_tags(id)?;
                    if analysis_relevant_tags(&old_tags) != analysis_relevant_tags(new_tags) {
                        return Ok(None);
                    }
                }
                if let Some(new_vendor) = refreshed_vendor
                    && self.vendor_string_changed(id, new_vendor)?
                {
                    return Ok(None);
                }
                if rel_parent_dir(old_rel) != rel_parent_dir(&new_rel)
                    && let Some(abs_p) = new_abs_path
                    && self.sibling_provenance_changed(id, abs_p)?
                {
                    return Ok(None);
                }
                retry_on_busy(|| {
                    let tx = self
                        .conn
                        .transaction_with_behavior(TransactionBehavior::Immediate)?;
                    // H1: Delete any superseded row at `(root_id, new_rel)` so UPDATE never hits UNIQUE conflict.
                    tx.execute(
                        "DELETE FROM files WHERE root_id = ?1 AND rel_path = ?2 AND id != ?3",
                        params![root_id, new_rel, id],
                    )?;
                    let extra = format_file_extra_json(identity.mtime_subsec_ns);
                    tx.execute(
                            "UPDATE files
                             SET rel_path = ?1, size = ?2, mtime = ?3, extra_json = ?4, file_sha256 = ?5, head_hash = ?6
                             WHERE id = ?7",
                            params![
                                new_rel,
                                identity.size as i64,
                                identity.mtime,
                                extra,
                                identity.file_sha256,
                                identity.head_hash,
                                id
                            ],
                        )?;
                    if let Some(tags) = refreshed_tags {
                        tx.execute("DELETE FROM tags WHERE file_id = ?1", params![id])?;
                        let mut ins = tx.prepare(
                            "INSERT INTO tags (file_id, key, value) VALUES (?1, ?2, ?3)",
                        )?;
                        for (k, v) in tags {
                            ins.execute(params![id, k, v])?;
                        }
                    }
                    tx.commit()?;
                    Ok(())
                })?;
                return Ok(Some(id));
            }
        }

        Ok(None)
    }

    fn load_provenance_detail(&self, file_id: i64) -> rusqlite::Result<Option<serde_json::Value>> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT detail_json FROM detections WHERE file_id = ?1 AND detector = 'encoder_provenance'",
                params![file_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(raw.and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok()))
    }

    fn vendor_string_changed(
        &self,
        file_id: i64,
        new_vendor: Option<&str>,
    ) -> rusqlite::Result<bool> {
        let Some(detail) = self.load_provenance_detail(file_id)? else {
            return Ok(false);
        };
        let old_vendor = detail
            .get("vendor_string")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let new_norm = new_vendor.map(str::trim).filter(|s| !s.is_empty());
        Ok(old_vendor != new_norm)
    }

    fn sibling_provenance_changed(
        &self,
        file_id: i64,
        new_abs_path: &Path,
    ) -> rusqlite::Result<bool> {
        let Some(detail) = self.load_provenance_detail(file_id)? else {
            return Ok(false);
        };
        let old_log = detail
            .get("has_log_file")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let old_cue = detail
            .get("has_cue_file")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let mut old_tools: Vec<String> = detail
            .get("rip_log_tools")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        old_tools.sort();
        let (cue_files, log_files, new_tools) =
            mqa_detector_core::detectors::provenance::scan_sibling_provenance(new_abs_path);
        let new_tools_owned: Vec<String> = new_tools.into_iter().map(str::to_string).collect();
        Ok(old_log != !log_files.is_empty()
            || old_cue != !cue_files.is_empty()
            || old_tools != new_tools_owned)
    }

    /// Store a batch of analyzed/failed files inside a single `BEGIN IMMEDIATE` transaction (H1 + M14).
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
        retry_on_busy(|| {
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
        })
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

    /// M1 + M20 + SYS-2: Purge stale-code records ONLY within `root_id`, preserving any rows
    /// under `protected_prefixes` (unreadable, excluded, symlinked, or errored entries). When
    /// `present_rel_paths` is `Some`, only rows present in that set are purged here so absent rows
    /// go through `purge_missing_in_root_safe` and its H2/20% guard.
    #[allow(clippy::too_many_arguments)]
    pub fn purge_stale_code_in_root_protected(
        &mut self,
        root_id: i64,
        detector_version: u32,
        code_checksum: &str,
        protected_prefixes: &[String],
        present_rel_paths: Option<&HashSet<String>>,
        dry_run: bool,
    ) -> rusqlite::Result<PurgeReport> {
        if protected_prefixes.iter().any(|p| p.is_empty()) {
            return Ok(PurgeReport {
                dry_run,
                ..Default::default()
            });
        }

        let stale_rows: Vec<(i64, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, rel_path FROM files
                 WHERE root_id = ?1 AND (detector_version != ?2 OR code_checksum != ?3)",
            )?;

            stmt.query_map(params![root_id, detector_version, code_checksum], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };

        let stale_ids: Vec<i64> = stale_rows
            .into_iter()
            .filter(|(_, rel)| {
                !rel_under_any_prefix(rel, protected_prefixes)
                    && present_rel_paths.is_none_or(|present| present.contains(rel))
            })
            .map(|(id, _)| id)
            .collect();
        let stale_code_files = stale_ids.len();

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
            retry_on_busy(|| {
                let tx = self
                    .conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)?;
                for id in &stale_ids {
                    tx.execute("DELETE FROM files WHERE id = ?1", params![id])?;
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
                Ok(())
            })?;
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

    /// M1: Purge stale-code records ONLY within `root_id`.
    pub fn purge_stale_code_in_root(
        &mut self,
        root_id: i64,
        detector_version: u32,
        code_checksum: &str,
        dry_run: bool,
    ) -> rusqlite::Result<PurgeReport> {
        self.purge_stale_code_in_root_protected(
            root_id,
            detector_version,
            code_checksum,
            &[],
            None,
            dry_run,
        )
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

    /// H2 + H5 + M12: Safely purge DB rows under `root_id` absent from `present_rel_paths`:
    /// - Skips any file under a directory prefix that failed I/O, was excluded via `--exclude-dir`,
    ///   or was a skipped symlink (`protected_prefixes`).
    /// - Refuses to purge if 100% of tracked files disappeared (empty/unmounted root) OR if `> 20%`
    ///   of tracked files (when `>= 10` tracked) would be deleted, unless `force == true`.
    /// - Executes deletions inside one `TransactionBehavior::Immediate` transaction with BUSY retry.
    pub fn purge_missing_in_root_safe(
        &mut self,
        root_id: i64,
        present_rel_paths: &HashSet<String>,
        protected_prefixes: &[String],
        force: bool,
        dry_run: bool,
    ) -> Result<usize, String> {
        // If the root directory itself failed to list (`""` in protected_prefixes), skip purge entirely.
        if protected_prefixes.iter().any(|p| p.is_empty()) {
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
                !present_rel_paths.contains(rel) && !rel_under_any_prefix(rel, protected_prefixes)
            })
            .map(|(id, _)| id)
            .collect();

        check_missing_purge_guard(
            &format!("root_id={root_id}"),
            missing_ids.len(),
            total_tracked,
            force,
        )?;

        if !dry_run && !missing_ids.is_empty() {
            retry_on_busy(|| {
                let tx = self
                    .conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)?;
                for id in &missing_ids {
                    tx.execute("DELETE FROM files WHERE id = ?1", params![id])?;
                }
                tx.execute(
                    "DELETE FROM recordings
                     WHERE id NOT IN (SELECT DISTINCT recording_id FROM recording_members)",
                    [],
                )?;
                tx.commit()?;
                Ok(())
            })
            .map_err(|e| format!("{e}"))?;
        }
        Ok(missing_ids.len())
    }

    /// Shared helper collecting missing file IDs across all accessible roots while applying the H2
    /// empty-mountpoint and >20% safety guard.
    fn collect_missing_ids_on_disk(&self, force: bool) -> Result<(Vec<i64>, Vec<String>), String> {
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
            // If `read_dir` itself fails (e.g., permission denied / stale NFS mount), skip cleanly.
            if std::fs::read_dir(root_path).is_err() {
                skipped_roots.push(root.path);
                continue;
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

            let total_tracked = rows.len();
            let mut root_missing = Vec::new();
            for (id, rel) in rows {
                let full = root_path.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
                if matches!(full.try_exists(), Ok(false)) {
                    root_missing.push(id);
                }
            }

            // H2: Share the exact empty-mountpoint (100% missing) and >20% missing safety guard.
            check_missing_purge_guard(&root.path, root_missing.len(), total_tracked, force)?;
            missing_ids.extend(root_missing);
        }

        Ok((missing_ids, skipped_roots))
    }

    /// H2 + H6: Check tracked files against disk using `try_exists()`, skipping any root whose own
    /// directory is unmounted or unreadable, and applying the shared empty-mountpoint & >20% guard
    /// unless `force == true`.
    pub fn purge_missing_on_disk(
        &mut self,
        force: bool,
        dry_run: bool,
    ) -> Result<(usize, Vec<String>), String> {
        let (missing_ids, skipped_roots) = self.collect_missing_ids_on_disk(force)?;

        if !dry_run && !missing_ids.is_empty() {
            retry_on_busy(|| {
                let tx = self
                    .conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)?;
                for id in &missing_ids {
                    tx.execute("DELETE FROM files WHERE id = ?1", params![id])?;
                }
                tx.execute(
                    "DELETE FROM recordings
                     WHERE id NOT IN (SELECT DISTINCT recording_id FROM recording_members)",
                    [],
                )?;
                tx.commit()?;
                Ok(())
            })
            .map_err(|e| format!("{e}"))?;
        }

        Ok((missing_ids.len(), skipped_roots))
    }

    /// Combined multi-criterion purge that deduplicates `total_files_removed` during `--dry-run`
    /// so files matching multiple criteria (e.g., both stale-code and expired) are never double-counted.
    #[allow(clippy::too_many_arguments)]
    pub fn purge_combined(
        &mut self,
        stale_code: bool,
        missing: bool,
        older_than_secs: Option<i64>,
        detector_version: u32,
        code_checksum: &str,
        force: bool,
        dry_run: bool,
    ) -> Result<PurgeReport, String> {
        let mut report = PurgeReport {
            dry_run,
            ..Default::default()
        };

        if dry_run {
            let mut union_ids: HashSet<i64> = HashSet::new();
            if stale_code {
                let stale_ids: Vec<i64> = {
                    let mut stmt = self
                        .conn
                        .prepare(
                            "SELECT id FROM files WHERE detector_version != ?1 OR code_checksum != ?2",
                        )
                        .map_err(|e| format!("purge stale code failed: {e}"))?;
                    let rows = stmt
                        .query_map(params![detector_version, code_checksum], |r| r.get(0))
                        .map_err(|e| format!("purge stale code failed: {e}"))?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()
                        .map_err(|e| format!("purge stale code failed: {e}"))?
                };
                report.stale_code_files = stale_ids.len();
                union_ids.extend(stale_ids);

                report.stale_scores = self
                    .conn
                    .query_row(
                        "SELECT COUNT(*) FROM scores WHERE ranking_version != ?1",
                        params![RANKING_VERSION],
                        |r| r.get::<_, i64>(0),
                    )
                    .map_err(|e| format!("purge stale code failed: {e}"))?
                    as usize;
                report.stale_recommendations = self
                    .conn
                    .query_row(
                        "SELECT COUNT(*) FROM recommendations WHERE ranking_version != ?1",
                        params![RANKING_VERSION],
                        |r| r.get::<_, i64>(0),
                    )
                    .map_err(|e| format!("purge stale code failed: {e}"))?
                    as usize;
            }
            if missing {
                let (missing_ids, skipped_roots) = self.collect_missing_ids_on_disk(force)?;
                report.missing_files = missing_ids.len();
                report.skipped_roots = skipped_roots;
                union_ids.extend(missing_ids);
            }
            if let Some(secs) = older_than_secs {
                let (_, now_epoch) = now_utc_rfc3339_and_epoch();
                let cutoff = now_epoch - secs.max(0);
                let expired_ids: Vec<i64> = {
                    let mut stmt = self
                        .conn
                        .prepare("SELECT id FROM files WHERE analyzed_at_epoch < ?1")
                        .map_err(|e| format!("purge older-than failed: {e}"))?;
                    let rows = stmt
                        .query_map(params![cutoff], |r| r.get(0))
                        .map_err(|e| format!("purge older-than failed: {e}"))?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()
                        .map_err(|e| format!("purge older-than failed: {e}"))?
                };
                report.expired_files = expired_ids.len();
                union_ids.extend(expired_ids);
            }
            report.total_files_removed = union_ids.len();
            return Ok(report);
        }

        if stale_code {
            let r = self
                .purge_stale_code_records(detector_version, code_checksum, false)
                .map_err(|e| format!("purge stale code failed: {e}"))?;
            report.stale_code_files = r.stale_code_files;
            report.stale_scores = r.stale_scores;
            report.stale_recommendations = r.stale_recommendations;
            report.orphaned_recordings += r.orphaned_recordings;
        }
        if missing {
            let (removed_missing, skipped_roots) = self.purge_missing_on_disk(force, false)?;
            report.missing_files = removed_missing;
            report.skipped_roots = skipped_roots;
        }
        if let Some(secs) = older_than_secs {
            report.expired_files = self
                .purge_older_than(secs, false)
                .map_err(|e| format!("purge older-than failed: {e}"))?;
        }
        report.total_files_removed =
            report.stale_code_files + report.missing_files + report.expired_files;
        Ok(report)
    }

    /// Purge all file records analyzed more than `max_age_secs` seconds ago.
    pub fn purge_older_than(
        &mut self,
        max_age_secs: i64,
        dry_run: bool,
    ) -> rusqlite::Result<usize> {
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
    pub fn purge_stale_ranking(
        &mut self,
        ranking_version: u32,
    ) -> rusqlite::Result<(usize, usize)> {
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
                finite_or(score.score, 0.0),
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
            .prepare("SELECT key, value FROM tags WHERE file_id = ?1 ORDER BY rowid")?;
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
                    let envelope_db: Vec<f32> = serde_json::from_str::<Vec<Option<f32>>>(&env_s)
                        .map(|vals| {
                            vals.into_iter()
                                .map(|opt| opt.filter(|v| v.is_finite()).unwrap_or(-120.0))
                                .collect()
                        })
                        .unwrap_or_default();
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
        self.find_files_by_query_with_fs(query, true)
    }

    /// SYS-9: Same lookup as [`Self::find_files_by_query`], optionally disabling filesystem
    /// canonicalization (used by MCP so untrusted query strings never probe the filesystem or
    /// trigger Windows UNC SMB/NTLM connections).
    pub fn find_files_by_query_with_fs(
        &self,
        query: &str,
        allow_fs_canonicalize: bool,
    ) -> Result<Vec<FileRecord>, String> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Err("file query cannot be empty".into());
        }

        let q_norm = if cfg!(windows) || is_windows_style_path(trimmed) {
            trimmed.replace('\\', "/")
        } else {
            trimmed.to_string()
        };
        let q_cmp = strip_verbatim_prefix(&q_norm);
        let files = self.list_all_files().map_err(|e| format!("{e}"))?;
        let q_canon = if allow_fs_canonicalize && !is_unc_like_path(trimmed) {
            let roots = self.list_roots().map_err(|e| format!("{e}"))?;
            if query_matches_registered_root(trimmed, &q_norm, &roots) {
                std::fs::canonicalize(trimmed).ok().map(|p| {
                    let s = p.to_string_lossy();
                    if cfg!(windows) {
                        s.replace('\\', "/")
                    } else {
                        s.into_owned()
                    }
                })
            } else if cfg!(windows) && is_local_drive_path_without_parent_dir(&q_norm) {
                // On Windows, 8.3 short aliases, junctions, `subst` drives, and directory
                // symlinks may not textually start with the canonicalized root stored by `scan`.
                // Reject `..` traversal and UNC targets, and require the canonicalized path to
                // land under a registered root.
                std::fs::canonicalize(trimmed)
                    .ok()
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .filter(|c| {
                        !c.to_ascii_lowercase().starts_with("//?/unc/")
                            && path_norm_matches_registered_root(strip_verbatim_prefix(c), &roots)
                    })
            } else if cfg!(unix) && is_unix_abs_path_without_parent_dir(trimmed) {
                // On Unix, symlinked ancestor directories (e.g. macOS /var -> /private/var)
                // mean an uncanonicalized absolute query may not textually start with the
                // canonicalized root stored by `scan`. Reject `..` traversal and verify the
                // canonicalized target lands under a registered root.
                std::fs::canonicalize(trimmed)
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
                    .filter(|c| path_norm_matches_registered_root(strip_verbatim_prefix(c), &roots))
            } else {
                None
            }
        } else {
            None
        };

        // 1. Exact path / canonical path / exact rel_path match.
        //    On Unix, prefer exact case-sensitive match first so case-only-different files
        //    (e.g. `Album/Track.flac` vs `album/track.flac`) are never spuriously ambiguous;
        //    fall back to ASCII case-insensitive matching only when no exact match exists.
        //    N6: when `q_norm != trimmed`, also try raw `trimmed` so literal `C:\x.flac` works.
        let try_raw = q_norm != trimmed;
        if !cfg!(windows) {
            let exact_cs: Vec<FileRecord> = files
                .iter()
                .filter(|f| {
                    let full = join_root_rel_posix(&f.root_path, &f.rel_path);
                    let full_cmp = strip_verbatim_prefix(&full);
                    full == q_norm
                        || full_cmp == q_cmp
                        || (try_raw && (full == trimmed || f.rel_path == trimmed))
                        || q_canon.as_deref().is_some_and(|c| {
                            let c_cmp = strip_verbatim_prefix(c);
                            full == c || full_cmp == c_cmp
                        })
                        || f.rel_path == q_norm
                })
                .cloned()
                .collect();
            if !exact_cs.is_empty() {
                return Ok(exact_cs);
            }
        }

        let exact: Vec<FileRecord> = files
            .iter()
            .filter(|f| {
                let full = join_root_rel_posix(&f.root_path, &f.rel_path);
                let full_cmp = strip_verbatim_prefix(&full);
                full.eq_ignore_ascii_case(&q_norm)
                    || full_cmp.eq_ignore_ascii_case(q_cmp)
                    || (try_raw
                        && (full.eq_ignore_ascii_case(trimmed)
                            || f.rel_path.eq_ignore_ascii_case(trimmed)))
                    || q_canon.as_deref().is_some_and(|c| {
                        let c_cmp = strip_verbatim_prefix(c);
                        full.eq_ignore_ascii_case(c) || full_cmp.eq_ignore_ascii_case(c_cmp)
                    })
                    || f.rel_path.eq_ignore_ascii_case(&q_norm)
            })
            .cloned()
            .collect();
        if !exact.is_empty() {
            return Ok(exact);
        }

        // N7: Retry relative Windows-style queries (`Album\01.flac`) on Unix against DBs
        // created on Windows (stored with forward slashes).
        if !cfg!(windows) && trimmed.contains('\\') {
            let q_slash = trimmed.replace('\\', "/");
            if q_slash != q_norm {
                let exact_slash_cs: Vec<FileRecord> = files
                    .iter()
                    .filter(|f| {
                        let full = join_root_rel_posix(&f.root_path, &f.rel_path);
                        f.rel_path == q_slash || full == q_slash
                    })
                    .cloned()
                    .collect();
                if !exact_slash_cs.is_empty() {
                    return Ok(exact_slash_cs);
                }
                let exact_slash: Vec<FileRecord> = files
                    .iter()
                    .filter(|f| {
                        let full = join_root_rel_posix(&f.root_path, &f.rel_path);
                        f.rel_path.eq_ignore_ascii_case(&q_slash)
                            || full.eq_ignore_ascii_case(&q_slash)
                    })
                    .cloned()
                    .collect();
                if !exact_slash.is_empty() {
                    return Ok(exact_slash);
                }
            }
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

        // 3. Substring fallback on rel_path (N6: also check raw `trimmed`; N7: retry `\` -> `/`).
        let q_lower = q_norm.to_ascii_lowercase();
        let raw_lower = try_raw.then(|| trimmed.to_ascii_lowercase());
        let partial: Vec<FileRecord> = files
            .iter()
            .filter(|f| {
                let rel_l = f.rel_path.to_ascii_lowercase();
                rel_l.contains(&q_lower) || raw_lower.as_deref().is_some_and(|r| rel_l.contains(r))
            })
            .cloned()
            .collect();
        if !partial.is_empty() {
            return Ok(partial);
        }
        if !cfg!(windows) && trimmed.contains('\\') {
            let slash_lower = trimmed.replace('\\', "/").to_ascii_lowercase();
            if slash_lower != q_lower {
                let partial_slash: Vec<FileRecord> = files
                    .into_iter()
                    .filter(|f| f.rel_path.to_ascii_lowercase().contains(&slash_lower))
                    .collect();
                return Ok(partial_slash);
            }
        }
        Ok(partial)
    }

    /// Compatibility helper returning `Ok(Some)` on unique match, `Ok(None)` on 0 matches, or `Err` on ambiguity.
    pub fn find_file_by_query(&self, query: &str) -> Result<Option<FileRecord>, String> {
        self.find_file_by_query_inner(query, true)
    }

    /// SYS-9: Same as [`Self::find_file_by_query`] without touching the filesystem.
    pub fn find_file_by_query_no_fs(&self, query: &str) -> Result<Option<FileRecord>, String> {
        self.find_file_by_query_inner(query, false)
    }

    fn find_file_by_query_inner(
        &self,
        query: &str,
        allow_fs_canonicalize: bool,
    ) -> Result<Option<FileRecord>, String> {
        let matches = self.find_files_by_query_with_fs(query, allow_fs_canonicalize)?;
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

    /// M19: Batch-hydrate `tags`, `metrics`, `detections`, and `scores` for `files` in 4 chunked
    /// SQL `IN (...)` queries per chunk (never loading `fingerprints` blobs).
    pub fn load_light_views_for_files(
        &self,
        files: Vec<FileRecord>,
        ranking_version: u32,
    ) -> rusqlite::Result<Vec<FullFileView>> {
        const CHUNK_SIZE: usize = 400;

        if files.is_empty() {
            return Ok(Vec::new());
        }

        let n = files.len();
        let mut idx_by_id: HashMap<i64, usize> = HashMap::with_capacity(n);
        for (i, f) in files.iter().enumerate() {
            idx_by_id.insert(f.id, i);
        }

        let mut tags_vec: Vec<Vec<(String, String)>> = vec![Vec::new(); n];
        let mut metrics_vec: Vec<BTreeMap<String, f64>> = vec![BTreeMap::new(); n];
        let mut detections_vec: Vec<Vec<DetectionRecord>> = vec![Vec::new(); n];
        let mut scores_vec: Vec<Option<StoredScore>> = vec![None; n];

        let all_ids: Vec<i64> = files.iter().map(|f| f.id).collect();
        for chunk in all_ids.chunks(CHUNK_SIZE) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");

            // 1. tags
            {
                let sql = format!(
                    "SELECT file_id, key, value FROM tags WHERE file_id IN ({placeholders}) ORDER BY file_id, rowid"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let rows = stmt.query_map(params_from_iter(chunk.iter().copied()), |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })?;
                for row in rows {
                    let (fid, k, v) = row?;
                    if let Some(&idx) = idx_by_id.get(&fid) {
                        tags_vec[idx].push((k, v));
                    }
                }
            }

            // 2. metrics
            {
                let sql = format!(
                    "SELECT file_id, name, value FROM metrics WHERE file_id IN ({placeholders})"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let rows = stmt.query_map(params_from_iter(chunk.iter().copied()), |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, f64>(2)?,
                    ))
                })?;
                for row in rows {
                    let (fid, name, val) = row?;
                    if let Some(&idx) = idx_by_id.get(&fid) {
                        metrics_vec[idx].insert(name, val);
                    }
                }
            }

            // 3. detections
            {
                let sql = format!(
                    "SELECT file_id, detector, verdict, confidence, detail_json
                     FROM detections WHERE file_id IN ({placeholders}) ORDER BY file_id, detector"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let rows = stmt.query_map(params_from_iter(chunk.iter().copied()), |r| {
                    let fid: i64 = r.get(0)?;
                    let det: String = r.get(1)?;
                    let verd: String = r.get(2)?;
                    let conf: f64 = r.get(3)?;
                    let detail_str: String = r.get(4)?;
                    let detail =
                        serde_json::from_str(&detail_str).unwrap_or(serde_json::Value::Null);
                    Ok((
                        fid,
                        DetectionRecord {
                            detector: det,
                            verdict: DetectorVerdict::from_str_lossy(&verd),
                            confidence: conf,
                            detail,
                        },
                    ))
                })?;
                for row in rows {
                    let (fid, rec) = row?;
                    if let Some(&idx) = idx_by_id.get(&fid) {
                        detections_vec[idx].push(rec);
                    }
                }
            }

            // 4. scores
            {
                let sql = format!(
                    "SELECT file_id, ranking_version, weights_hash, score, grade, hard_gate,
                            dims_json, explanation, computed_at
                     FROM scores WHERE ranking_version = ? AND file_id IN ({placeholders})"
                );
                let mut bind: Vec<SqlValue> = Vec::with_capacity(chunk.len() + 1);
                bind.push(SqlValue::Integer(i64::from(ranking_version)));
                bind.extend(chunk.iter().copied().map(SqlValue::Integer));
                let mut stmt = self.conn.prepare(&sql)?;
                let rows = stmt.query_map(params_from_iter(bind), |r| {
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
                })?;
                for row in rows {
                    let sc = row?;
                    if let Some(&idx) = idx_by_id.get(&sc.file_id) {
                        scores_vec[idx] = Some(sc);
                    }
                }
            }
        }

        let views = files
            .into_iter()
            .zip(tags_vec)
            .zip(metrics_vec)
            .zip(detections_vec)
            .zip(scores_vec)
            .map(
                |((((file, tags), metrics), detections), score)| FullFileView {
                    file,
                    tags,
                    metrics,
                    detections,
                    score,
                    fingerprint: None,
                },
            )
            .collect();
        Ok(views)
    }

    /// M19: SQL-filtered, SQL-paginated track search for `mqa-detector-mcp` and CLI queries.
    /// Hydrates only the returned page via `load_light_views_for_files` (never loads fingerprints).
    pub fn search_tracks_paged(
        &self,
        filter: &TrackSearchFilter,
        ranking_version: u32,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<FullFileView>, usize), String> {
        let mut where_sql = String::from(
            "FROM files f
             JOIN roots r ON r.id = f.root_id
             LEFT JOIN scores s ON s.file_id = f.id AND s.ranking_version = ?
             WHERE 1=1",
        );
        let mut bind: Vec<SqlValue> = vec![SqlValue::Integer(i64::from(ranking_version))];

        if let Some(role) = filter.role {
            where_sql.push_str(" AND r.role = ?");
            bind.push(SqlValue::Text(role.as_str().to_string()));
        }
        if let Some(sub) = filter
            .path_contains
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
        {
            where_sql.push_str(" AND instr(lower(f.rel_path), ?) > 0");
            bind.push(SqlValue::Text(sub));
        }
        if let Some(q) = filter
            .query
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
        {
            where_sql.push_str(
                " AND (instr(lower(f.rel_path), ?) > 0 OR EXISTS (
                    SELECT 1 FROM tags t
                    WHERE t.file_id = f.id
                      AND t.key IN ('ARTIST', 'ALBUMARTIST', 'ALBUM', 'TITLE')
                      AND instr(lower(t.value), ?) > 0
                ))",
            );
            bind.push(SqlValue::Text(q.clone()));
            bind.push(SqlValue::Text(q));
        }
        if let Some(g) = filter
            .grade
            .as_deref()
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty())
        {
            where_sql.push_str(" AND s.grade = ?");
            bind.push(SqlValue::Text(g));
        }
        if let Some(min_s) = filter.min_score {
            where_sql.push_str(" AND s.score >= ?");
            bind.push(SqlValue::Real(min_s));
        }
        if let Some(max_s) = filter.max_score {
            where_sql.push_str(" AND s.score <= ?");
            bind.push(SqlValue::Real(max_s));
        }
        if let Some(det) = filter
            .detector
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
        {
            let verd = filter
                .verdict
                .as_deref()
                .map(DetectorVerdict::from_str_lossy)
                .unwrap_or(DetectorVerdict::Positive)
                .as_str()
                .to_string();
            where_sql.push_str(
                " AND EXISTS (
                    SELECT 1 FROM detections d
                    WHERE d.file_id = f.id AND lower(d.detector) = ? AND d.verdict = ?
                )",
            );
            bind.push(SqlValue::Text(det));
            bind.push(SqlValue::Text(verd));
        }

        let count_sql = format!("SELECT COUNT(*) {where_sql}");
        let total: usize = self
            .conn
            .query_row(&count_sql, params_from_iter(bind.iter().cloned()), |r| {
                r.get::<_, i64>(0)
            })
            .map_err(|e| format!("{e}"))? as usize;

        if total == 0 || limit == 0 || offset >= total {
            return Ok((Vec::new(), total));
        }

        let page_sql = format!(
            "SELECT f.id, f.root_id, r.path, r.role, f.rel_path, f.size, f.mtime, f.file_created_at,
                    f.file_sha256, f.streaminfo_md5, f.audio_md5, f.head_hash,
                    f.channels, f.channel_mask, f.sample_rate, f.bits_per_sample,
                    f.total_samples, f.duration_s, f.analyzed_at, f.analyzed_at_epoch,
                    f.detector_version, f.code_checksum, f.status, f.error_message
             {where_sql}
             ORDER BY r.role ASC, f.rel_path ASC, f.id ASC
             LIMIT ? OFFSET ?"
        );
        bind.push(SqlValue::Integer(limit as i64));
        bind.push(SqlValue::Integer(offset as i64));

        let page_files: Vec<FileRecord> = {
            let mut stmt = self.conn.prepare(&page_sql).map_err(|e| format!("{e}"))?;
            let rows = stmt
                .query_map(params_from_iter(bind), map_file_record)
                .map_err(|e| format!("{e}"))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| format!("{e}"))?
        };

        let views = self
            .load_light_views_for_files(page_files, ranking_version)
            .map_err(|e| format!("{e}"))?;
        Ok((views, total))
    }

    /// M19: SQL-filtered, SQL-paginated flagged/MQA track query for MCP `list_flagged`.
    /// Hydrates only the returned page via `load_light_views_for_files` (never loads fingerprints).
    pub fn list_flagged_paged(
        &self,
        only: &str,
        role: Option<RootRole>,
        ranking_version: u32,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<FullFileView>, usize), String> {
        let mut where_sql = String::from(
            "FROM files f
             JOIN roots r ON r.id = f.root_id
             LEFT JOIN scores s ON s.file_id = f.id AND s.ranking_version = ?
             WHERE 1=1",
        );
        let mut bind: Vec<SqlValue> = vec![SqlValue::Integer(i64::from(ranking_version))];

        if let Some(rf) = role {
            where_sql.push_str(" AND r.role = ?");
            bind.push(SqlValue::Text(rf.as_str().to_string()));
        }

        match only {
            "flagged" => where_sql.push_str(
                " AND (s.score < 70.0 OR EXISTS (
                    SELECT 1 FROM detections d WHERE d.file_id = f.id AND d.verdict = 'positive'
                ))",
            ),
            "mqa" => where_sql.push_str(
                " AND EXISTS (
                    SELECT 1 FROM detections d
                    WHERE d.file_id = f.id
                      AND d.detector IN ('mqa_signal', 'mqa_tag')
                      AND d.verdict = 'positive'
                )",
            ),
            "all" => {}
            other => return Err(format!("invalid flagged filter '{other}'")),
        }

        let count_sql = format!("SELECT COUNT(*) {where_sql}");
        let total: usize = self
            .conn
            .query_row(&count_sql, params_from_iter(bind.iter().cloned()), |r| {
                r.get::<_, i64>(0)
            })
            .map_err(|e| format!("{e}"))? as usize;

        if total == 0 || limit == 0 || offset >= total {
            return Ok((Vec::new(), total));
        }

        let page_sql = format!(
            "SELECT f.id, f.root_id, r.path, r.role, f.rel_path, f.size, f.mtime, f.file_created_at,
                    f.file_sha256, f.streaminfo_md5, f.audio_md5, f.head_hash,
                    f.channels, f.channel_mask, f.sample_rate, f.bits_per_sample,
                    f.total_samples, f.duration_s, f.analyzed_at, f.analyzed_at_epoch,
                    f.detector_version, f.code_checksum, f.status, f.error_message
             {where_sql}
             ORDER BY r.role ASC, f.rel_path ASC, f.id ASC
             LIMIT ? OFFSET ?"
        );
        bind.push(SqlValue::Integer(limit as i64));
        bind.push(SqlValue::Integer(offset as i64));

        let page_files: Vec<FileRecord> = {
            let mut stmt = self.conn.prepare(&page_sql).map_err(|e| format!("{e}"))?;
            let rows = stmt
                .query_map(params_from_iter(bind), map_file_record)
                .map_err(|e| format!("{e}"))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| format!("{e}"))?
        };

        let views = self
            .load_light_views_for_files(page_files, ranking_version)
            .map_err(|e| format!("{e}"))?;
        Ok((views, total))
    }

    /// M19: Bulk report entry loader (2 queries total, never loads tags, `detail_json`, or fingerprints).
    pub fn load_report_entries(
        &self,
        only: &str,
        ranking_version: u32,
    ) -> Result<Vec<ReportFileEntry>, String> {
        let filter_clause = match only {
            "all" => "",
            "flagged" => {
                " WHERE (s.score < 70.0 OR EXISTS (
                    SELECT 1 FROM detections d WHERE d.file_id = f.id AND d.verdict = 'positive'
                ))"
            }
            "mqa" => {
                " WHERE EXISTS (
                    SELECT 1 FROM detections d
                    WHERE d.file_id = f.id
                      AND d.detector IN ('mqa_signal', 'mqa_tag')
                      AND d.verdict = 'positive'
                )"
            }
            other => return Err(format!("invalid report filter '{other}'")),
        };

        let sql = format!(
            "SELECT f.id, r.role, r.path, f.rel_path, f.status,
                    f.channels, f.sample_rate, f.bits_per_sample,
                    m_dr.value, m_lufs.value,
                    s.score, s.grade, s.explanation,
                    f.analyzed_at, f.file_sha256, f.code_checksum
             FROM files f
             JOIN roots r ON r.id = f.root_id
             LEFT JOIN scores s ON s.file_id = f.id AND s.ranking_version = ?1
             LEFT JOIN metrics m_dr ON m_dr.file_id = f.id AND m_dr.name = 'dr'
             LEFT JOIN metrics m_lufs ON m_lufs.file_id = f.id AND m_lufs.name = 'lufs_i'
             {filter_clause}
             ORDER BY r.role ASC, f.rel_path ASC, f.id ASC"
        );

        let mut entries: Vec<ReportFileEntry> = {
            let mut stmt = self.conn.prepare(&sql).map_err(|e| format!("{e}"))?;
            let rows = stmt
                .query_map(params![ranking_version], |r| {
                    let role_str: String = r.get(1)?;
                    let grade_opt: Option<String> = r.get(11)?;
                    let exp_opt: Option<String> = r.get(12)?;
                    Ok(ReportFileEntry {
                        id: r.get(0)?,
                        root_role: RootRole::parse(&role_str).unwrap_or(RootRole::Primary),
                        root_path: r.get(2)?,
                        rel_path: r.get(3)?,
                        status: r.get(4)?,
                        channels: r.get::<_, i64>(5)? as u8,
                        sample_rate: r.get::<_, i64>(6)? as u32,
                        bits_per_sample: r.get::<_, i64>(7)? as u16,
                        dr: r.get(8)?,
                        lufs_i: r.get(9)?,
                        score: r.get(10)?,
                        grade: grade_opt.as_deref().map(QualityGrade::from_str_lossy),
                        flags: Vec::new(),
                        explanation: exp_opt.unwrap_or_default(),
                        analyzed_at: r.get(13)?,
                        file_sha256: r.get(14)?,
                        code_checksum: r.get(15)?,
                    })
                })
                .map_err(|e| format!("{e}"))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| format!("{e}"))?
        };

        if !entries.is_empty() {
            let mut idx_by_id: HashMap<i64, usize> = HashMap::with_capacity(entries.len());
            for (i, e) in entries.iter().enumerate() {
                idx_by_id.insert(e.id, i);
            }
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT file_id, detector FROM detections
                     WHERE verdict = 'positive'
                     ORDER BY file_id, detector",
                )
                .map_err(|e| format!("{e}"))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| format!("{e}"))?;
            for row in rows {
                let (fid, det) = row.map_err(|e| format!("{e}"))?;
                if let Some(&idx) = idx_by_id.get(&fid) {
                    entries[idx].flags.push(det);
                }
            }
        }

        Ok(entries)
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
                    finite_or(rec.match_confidence, 0.0),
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
                    finite_or(r.delta, 0.0),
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

    // M15: Upsert in place (`ON CONFLICT DO UPDATE`) so rescanning a changed file preserves its
    // `files.id`, `recording_members`, and `recommendations` instead of cascading wipes.
    let extra_json = format_file_extra_json(identity.mtime_subsec_ns);
    tx.execute(
        "INSERT INTO files (
            root_id, rel_path, size, mtime, file_created_at, file_sha256, streaminfo_md5, audio_md5, head_hash,
            channels, channel_mask, sample_rate, bits_per_sample, total_samples, duration_s,
            analyzed_at, analyzed_at_epoch, detector_version, code_checksum, run_id,
            status, error_message, extra_json
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
            ?10, ?11, ?12, ?13, ?14, ?15,
            ?16, ?17, ?18, ?19, ?20,
            ?21, ?22, ?23
         )
         ON CONFLICT(root_id, rel_path) DO UPDATE SET
            size = excluded.size,
            mtime = excluded.mtime,
            file_created_at = excluded.file_created_at,
            file_sha256 = excluded.file_sha256,
            streaminfo_md5 = excluded.streaminfo_md5,
            audio_md5 = excluded.audio_md5,
            head_hash = excluded.head_hash,
            channels = excluded.channels,
            channel_mask = excluded.channel_mask,
            sample_rate = excluded.sample_rate,
            bits_per_sample = excluded.bits_per_sample,
            total_samples = excluded.total_samples,
            duration_s = excluded.duration_s,
            analyzed_at = excluded.analyzed_at,
            analyzed_at_epoch = excluded.analyzed_at_epoch,
            detector_version = excluded.detector_version,
            code_checksum = excluded.code_checksum,
            run_id = excluded.run_id,
            status = excluded.status,
            error_message = excluded.error_message,
            extra_json = excluded.extra_json",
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
            finite_or(analysis.duration_s, 0.0),
            analyzed_at,
            analyzed_at_epoch,
            detector_version,
            code_checksum,
            run_id,
            status,
            analysis.decode_error,
            extra_json,
        ],
    )?;
    let file_id: i64 = tx.query_row(
        "SELECT id FROM files WHERE root_id = ?1 AND rel_path = ?2",
        params![root_id, rel],
        |r| r.get(0),
    )?;

    // Clear only per-file analysis child tables (preserving `recording_members` & `recommendations`).
    tx.execute("DELETE FROM tags WHERE file_id = ?1", params![file_id])?;
    tx.execute("DELETE FROM metrics WHERE file_id = ?1", params![file_id])?;
    tx.execute(
        "DELETE FROM detections WHERE file_id = ?1",
        params![file_id],
    )?;
    tx.execute(
        "DELETE FROM fingerprints WHERE file_id = ?1",
        params![file_id],
    )?;
    tx.execute("DELETE FROM scores WHERE file_id = ?1", params![file_id])?;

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
            let conf = if det.confidence.is_finite() {
                det.confidence.clamp(0.0, 1.0)
            } else {
                0.0
            };
            stmt.execute(params![
                file_id,
                det.detector,
                det.verdict.as_str(),
                conf,
                detail_json
            ])?;
        }
    }

    if let Some((algo, fp_data)) = fingerprint_bytes {
        let sanitized_env: Vec<f32> = analysis
            .loudness_envelope_db
            .iter()
            .map(|&v| if v.is_finite() { v } else { -120.0 })
            .collect();
        let env_json = serde_json::to_string(&sanitized_env).unwrap_or_else(|_| "[]".into());
        tx.execute(
            "INSERT INTO fingerprints (file_id, algo, duration_s, data, envelope_json)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                file_id,
                algo,
                finite_or(analysis.duration_s, 0.0),
                fp_data,
                env_json
            ],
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
    // M15: Upsert in place (`ON CONFLICT DO UPDATE`) so a failed rescan preserves `files.id`
    // and existing comparison links rather than cascading wipes.
    let extra_json = format_file_extra_json(identity.mtime_subsec_ns);
    tx.execute(
        "INSERT INTO files (
            root_id, rel_path, size, mtime, file_created_at, file_sha256, streaminfo_md5, audio_md5, head_hash,
            channels, channel_mask, sample_rate, bits_per_sample, total_samples, duration_s,
            analyzed_at, analyzed_at_epoch, detector_version, code_checksum, run_id,
            status, error_message, extra_json
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, ?7,
            0, 0, 0, 0, 0, 0.0,
            ?8, ?9, ?10, ?11, ?12,
            'error', ?13, ?14
         )
         ON CONFLICT(root_id, rel_path) DO UPDATE SET
            size = excluded.size,
            mtime = excluded.mtime,
            file_created_at = excluded.file_created_at,
            file_sha256 = excluded.file_sha256,
            streaminfo_md5 = NULL,
            audio_md5 = NULL,
            head_hash = excluded.head_hash,
            channels = 0,
            channel_mask = 0,
            sample_rate = 0,
            bits_per_sample = 0,
            total_samples = 0,
            duration_s = 0.0,
            analyzed_at = excluded.analyzed_at,
            analyzed_at_epoch = excluded.analyzed_at_epoch,
            detector_version = excluded.detector_version,
            code_checksum = excluded.code_checksum,
            run_id = excluded.run_id,
            status = 'error',
            error_message = excluded.error_message,
            extra_json = excluded.extra_json",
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
            extra_json,
        ],
    )?;
    let file_id: i64 = tx.query_row(
        "SELECT id FROM files WHERE root_id = ?1 AND rel_path = ?2",
        params![root_id, rel],
        |r| r.get(0),
    )?;
    tx.execute("DELETE FROM tags WHERE file_id = ?1", params![file_id])?;
    tx.execute("DELETE FROM metrics WHERE file_id = ?1", params![file_id])?;
    tx.execute(
        "DELETE FROM detections WHERE file_id = ?1",
        params![file_id],
    )?;
    tx.execute(
        "DELETE FROM fingerprints WHERE file_id = ?1",
        params![file_id],
    )?;
    tx.execute("DELETE FROM scores WHERE file_id = ?1", params![file_id])?;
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
            finite_or(score.score, 0.0),
            score.grade.as_str(),
            score.hard_gate,
            dims_json,
            score.explanation,
            computed_at,
        ],
    )?;
    Ok(())
}

fn finite_or(v: f64, fallback: f64) -> f64 {
    if v.is_finite() { v } else { fallback }
}

fn is_unc_like_path(s: &str) -> bool {
    s.starts_with(r"\\") || s.starts_with("//")
}

fn strip_verbatim_prefix(norm: &str) -> &str {
    norm.strip_prefix("//?/").unwrap_or(norm)
}

fn path_norm_matches_registered_root(path_cmp: &str, roots: &[RootRow]) -> bool {
    roots.iter().any(|r| {
        let r_norm = r.path.replace('\\', "/");
        let r_cmp = strip_verbatim_prefix(&r_norm).trim_end_matches('/');
        if cfg!(windows) {
            let q_lo = path_cmp.to_ascii_lowercase();
            let r_lo = r_cmp.to_ascii_lowercase();
            q_lo == r_lo || q_lo.starts_with(&format!("{r_lo}/"))
        } else {
            path_cmp == r_cmp || path_cmp.starts_with(&format!("{r_cmp}/"))
        }
    })
}

fn is_local_drive_path_without_parent_dir(norm: &str) -> bool {
    let bytes = norm.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || bytes[2] != b'/' {
        return false;
    }
    let rest = &norm[3..];
    !rest.split('/').any(|s| s == "..")
}

fn rel_parent_dir(rel: &str) -> &str {
    rel.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn is_detector_relevant_tag(key_upper: &str, val_trimmed: &str) -> bool {
    let key_match = matches!(
        key_upper,
        "ENCODER"
            | "ENCODED_BY"
            | "ENCODEDBY"
            | "ENCODING"
            | "ENCODER_SETTINGS"
            | "TOOL"
            | "SOFTWARE"
            | "WRITING_APPLICATION"
            | "WRITING_LIBRARY"
            | "MEDIA"
            | "SOURCEMEDIA"
            | "SOURCE"
            | "COMMENT"
            | "COMMENTS"
            | "DESCRIPTION"
            | "NOTES"
            | "INFO"
            | "ORIGINALSAMPLERATE"
            | "ORIGINAL_SAMPLE_RATE"
            | "RIPPING_TOOL"
            | "RIPPER"
            | "FORMAT"
            | "CODEC"
            | "SURROUND"
            | "ATMOS"
            | "DOLBY"
            | "DSD"
            | "SACD"
            | "HDCD"
            | "PRE_EMPHASIS"
            | "PREEMPHASIS"
            | "LOG"
            | "CUE"
            | "TRACKNUMBER"
            | "TRACKTOTAL"
            | "TOTALTRACKS"
            | "DISCNUMBER"
    ) || key_upper.starts_with("MQA")
        || key_upper.starts_with("ACCURATERIP")
        || key_upper.starts_with("CTDB")
        || key_upper.starts_with("RIP");
    if key_match {
        return true;
    }
    let vl = val_trimmed.to_ascii_lowercase();
    vl.contains("mqa")
        || vl.contains("dolby surround")
        || vl.contains("pro logic")
        || vl.contains("pro-logic")
        || vl.contains("lt/rt")
        || vl.contains("qs quad")
        || vl.contains("sq quad")
        || vl.contains("dolby atmos")
        || vl.contains("spatial audio")
        || vl.contains("binaural mix")
        || vl.contains("360 reality audio")
        || vl.contains("sacd")
        || vl.contains("dsd")
        || vl.contains("lame")
        || vl.contains("lavf")
        || vl.contains("lossy")
        || vl.contains("transcode")
}

fn analysis_relevant_tags(tags: &[(String, String)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = tags
        .iter()
        .filter_map(|(k, v)| {
            let ku = k.trim().to_ascii_uppercase();
            let vt = v.trim();
            if is_detector_relevant_tag(&ku, vt) {
                Some((ku, vt.to_string()))
            } else {
                None
            }
        })
        .collect();
    out.sort();
    out
}

fn is_unix_abs_path_without_parent_dir(trimmed: &str) -> bool {
    trimmed.starts_with('/') && !trimmed.starts_with("//") && !trimmed.split('/').any(|s| s == "..")
}

fn query_matches_registered_root(trimmed: &str, q_norm: &str, roots: &[RootRow]) -> bool {
    if is_unc_like_path(trimmed) {
        return false;
    }
    let q_path = Path::new(trimmed);
    if q_path.is_relative() {
        if q_path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return false;
        }
        return roots
            .iter()
            .any(|r| Path::new(&r.path).join(trimmed).exists());
    }
    let q_cmp = strip_verbatim_prefix(q_norm);
    path_norm_matches_registered_root(q_cmp, roots)
}

fn is_windows_style_path(s: &str) -> bool {
    if s.starts_with(r"\\") {
        return true;
    }
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\'
}

fn join_root_rel_posix(root: &str, rel: &str) -> String {
    let r = if cfg!(windows) || is_windows_style_path(root) {
        root.replace('\\', "/")
    } else {
        root.to_string()
    };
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{
        RootRole, RootRow, is_local_drive_path_without_parent_dir,
        is_unix_abs_path_without_parent_dir, normalize_rel_path_impl,
        path_norm_matches_registered_root,
    };

    #[test]
    fn normalize_rel_path_preserves_backslashes_on_unix_and_converts_on_windows() {
        assert_eq!(
            normalize_rel_path_impl(r"AC\DC - Back.flac", false),
            r"AC\DC - Back.flac"
        );
        assert_eq!(
            normalize_rel_path_impl(r"./Band/AC\DC - Back.flac", false),
            r"Band/AC\DC - Back.flac"
        );
        assert_eq!(
            normalize_rel_path_impl(r"Artist\Album\01.flac", true),
            "Artist/Album/01.flac"
        );
    }

    #[test]
    fn windows_local_drive_gate_and_root_matching() {
        let roots = vec![RootRow {
            id: 1,
            path: r"\\?\C:\Users\runneradmin\AppData\Local\Temp\primary".to_string(),
            role: RootRole::Primary,
            created_at: String::new(),
        }];
        assert!(is_local_drive_path_without_parent_dir(
            "C:/Users/RUNNER~1/AppData/Local/Temp/primary/AlbumOne/01.flac",
        ));
        assert!(is_local_drive_path_without_parent_dir(
            "D:/MusicJunction/AlbumOne/01.flac",
        ));
        assert!(!is_local_drive_path_without_parent_dir(
            "//server/share/RUNNER~1/01.flac",
        ));
        assert!(!is_local_drive_path_without_parent_dir(
            "C:/Users/RUNNER~1/../secret/01.flac",
        ));
        assert!(!is_local_drive_path_without_parent_dir("AlbumOne/01.flac",));
        assert!(path_norm_matches_registered_root(
            "C:/Users/runneradmin/AppData/Local/Temp/primary/AlbumOne/01.flac",
            &roots
        ));
        assert!(!path_norm_matches_registered_root(
            "C:/Users/other/AppData/Local/Temp/primary/AlbumOne/01.flac",
            &roots
        ));
    }

    #[test]
    fn unix_abs_path_gate_rejects_traversal_unc_and_relative() {
        assert!(is_unix_abs_path_without_parent_dir(
            "/var/folders/td/T/primary/AlbumOne/01_track.flac"
        ));
        assert!(is_unix_abs_path_without_parent_dir(
            "/var/folders/a..b/01_track.flac"
        ));
        assert!(!is_unix_abs_path_without_parent_dir(
            "//server/share/01_track.flac"
        ));
        assert!(!is_unix_abs_path_without_parent_dir(
            "/var/folders/../etc/passwd"
        ));
        assert!(!is_unix_abs_path_without_parent_dir(
            "AlbumOne/01_track.flac"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn unix_symlinked_ancestor_resolves_only_within_registered_root() {
        use std::collections::BTreeMap;
        use std::os::unix::fs::symlink;
        use std::time::{SystemTime, UNIX_EPOCH};

        use mqa_detector_core::types::{
            DetectionRecord, DetectorVerdict, FileIdentity, FlacHeaderInfo, TrackAnalysis,
        };
        use mqa_detector_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION};

        use super::Database;

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base =
            std::env::temp_dir().join(format!("mqd_unix_sym_{}_{}", std::process::id(), nonce));
        let real_root = base.join("real_root");
        let outside_dir = base.join("outside");
        let album = real_root.join("AlbumOne");
        std::fs::create_dir_all(&album).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        let track = album.join("01_track.flac");
        let outside_file = outside_dir.join("01_track.flac");
        std::fs::write(&track, b"flac").unwrap();
        std::fs::write(&outside_file, b"other").unwrap();

        let root_link = base.join("root_link");
        let outside_link = base.join("outside_link");
        symlink(&real_root, &root_link).unwrap();
        symlink(&outside_dir, &outside_link).unwrap();

        let canon_root = std::fs::canonicalize(&real_root).unwrap();
        let mut db = Database::open_in_memory().unwrap();
        let root = db
            .upsert_root(&canon_root.to_string_lossy(), RootRole::Primary, false)
            .unwrap();
        let id = FileIdentity {
            size: 4,
            mtime: 0,
            mtime_subsec_ns: 0,
            created_at: None,
            file_sha256: "a".repeat(64),
            head_hash: "b".repeat(32),
        };
        let analysis = TrackAnalysis {
            header: FlacHeaderInfo {
                channels: 2,
                channel_mask: 3,
                sample_rate: 48_000,
                bits_per_sample: 24,
                tags: vec![("TITLE".into(), "t".into())],
                ..Default::default()
            },
            decoded_frames: 48_000,
            duration_s: 1.0,
            audio_md5: None,
            md5_matches: None,
            decode_error: None,
            metrics: BTreeMap::new(),
            detections: vec![DetectionRecord::new(
                "mqa_signal",
                DetectorVerdict::Negative,
                0.0,
                serde_json::json!({}),
            )],
            loudness_envelope_db: Vec::new(),
            chromaprint_pcm_11025: Vec::new(),
        };
        db.upsert_track_analysis(
            root.id,
            "AlbumOne/01_track.flac",
            &id,
            &analysis,
            None,
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
        )
        .unwrap();

        let link_query = root_link
            .join("AlbumOne")
            .join("01_track.flac")
            .to_string_lossy()
            .into_owned();
        let found = db.find_file_by_query(&link_query).unwrap();
        assert!(
            found.is_some(),
            "expected symlinked path under root to match: {link_query}"
        );
        assert_eq!(found.unwrap().rel_path, "AlbumOne/01_track.flac");

        let found_no_fs = db.find_file_by_query_no_fs(&link_query).unwrap();
        assert!(
            found_no_fs.is_none(),
            "no_fs lookup must not resolve symlinks via filesystem"
        );

        let outside_query = outside_link
            .join("01_track.flac")
            .to_string_lossy()
            .into_owned();
        assert!(
            db.find_file_by_query(&outside_query).unwrap().is_none(),
            "symlink outside registered root must not match"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn detector_tag_keys_and_stereo_phrases_stay_in_sync_with_core() {
        let det_dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../mqa-detector-core/src/detectors");
        let mut keys = Vec::new();
        let mut stereo_phrases = Vec::new();
        for entry in std::fs::read_dir(&det_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let src = std::fs::read_to_string(&path).unwrap();
            let mut rest = src.as_str();
            while let Some(pos) = rest.find(".first_tag(\"") {
                let after = &rest[pos + ".first_tag(\"".len()..];
                if let Some(end) = after.find('"') {
                    keys.push(after[..end].to_string());
                }
                rest = after;
            }
            if path.file_name().and_then(|n| n.to_str()) == Some("stereo.rs") {
                for fn_name in ["fn detect_matrix_tags", "fn detect_atmos_spatial_tags"] {
                    let start = src.find(fn_name).expect("stereo tag fn missing");
                    let body = &src[start..];
                    let end = body.find("\n}").expect("stereo tag fn end missing");
                    let mut seg = &body[..end];
                    while let Some(p) = seg.find("vl.contains(\"") {
                        let after = &seg[p + "vl.contains(\"".len()..];
                        if let Some(q) = after.find('"') {
                            stereo_phrases.push(after[..q].to_string());
                        }
                        seg = after;
                    }
                }
            }
        }
        assert!(!keys.is_empty(), "expected extracted .first_tag() keys");
        assert!(
            !stereo_phrases.is_empty(),
            "expected extracted stereo tag phrases"
        );
        for key in &keys {
            assert!(
                super::is_detector_relevant_tag(&key.to_ascii_uppercase(), ""),
                "detector tag key '{key}' missing from is_detector_relevant_tag"
            );
        }
        for phrase in &stereo_phrases {
            assert!(
                super::is_detector_relevant_tag("TITLE", &format!("Track ({phrase})")),
                "stereo phrase '{phrase}' missing from is_detector_relevant_tag"
            );
        }
    }

    #[test]
    fn retag_fast_path_rejects_n1_to_n4_changes() {
        use std::collections::{BTreeMap, HashSet};
        use std::time::{SystemTime, UNIX_EPOCH};

        use mqa_detector_core::types::{
            DetectionRecord, DetectorVerdict, FileIdentity, FlacHeaderInfo, TrackAnalysis,
        };
        use mqa_detector_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION};

        use super::Database;

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("mqd_n1_n4_{}_{}", std::process::id(), nonce));
        let dir_eac = base.join("eac");
        let dir_xld = base.join("xld");
        std::fs::create_dir_all(&dir_eac).unwrap();
        std::fs::create_dir_all(&dir_xld).unwrap();
        std::fs::write(dir_eac.join("rip.log"), "Exact Audio Copy V1.6\n").unwrap();
        std::fs::write(dir_xld.join("rip.log"), "X Lossless Decoder version 2024\n").unwrap();
        let xld_track = dir_xld.join("01.flac");
        std::fs::write(&xld_track, b"flac").unwrap();

        let md5 = "11223344556677889900aabbccddeeff";
        let mut db = Database::open_in_memory().unwrap();
        let root = db
            .upsert_root(&base.to_string_lossy(), RootRole::Primary, false)
            .unwrap();
        let id = FileIdentity {
            size: 100,
            mtime: 1_700_000_000,
            mtime_subsec_ns: 0,
            created_at: None,
            file_sha256: "1".repeat(64),
            head_hash: "2".repeat(32),
        };
        let analysis = TrackAnalysis {
            header: FlacHeaderInfo {
                channels: 2,
                channel_mask: 3,
                sample_rate: 44_100,
                bits_per_sample: 16,
                streaminfo_md5: Some(md5.into()),
                vendor_string: Some("reference libFLAC 1.4.3".into()),
                tags: vec![
                    ("TRACKNUMBER".into(), "1".into()),
                    ("TRACKTOTAL".into(), "10".into()),
                    ("CTDBTRACKCONFIDENCE".into(), "5/5".into()),
                    ("TITLE".into(), "Song".into()),
                ],
                ..Default::default()
            },
            decoded_frames: 44_100,
            duration_s: 1.0,
            audio_md5: Some(md5.into()),
            md5_matches: Some(true),
            decode_error: None,
            metrics: BTreeMap::new(),
            detections: vec![DetectionRecord::new(
                "encoder_provenance",
                DetectorVerdict::Negative,
                1.0,
                serde_json::json!({
                    "vendor_string": "reference libFLAC 1.4.3",
                    "has_log_file": true,
                    "has_cue_file": false,
                    "rip_log_tools": ["EAC"]
                }),
            )],
            loudness_envelope_db: Vec::new(),
            chromaprint_pcm_11025: Vec::new(),
        };
        db.upsert_track_analysis(
            root.id,
            "eac/01.flac",
            &id,
            &analysis,
            None,
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
        )
        .unwrap();

        let id2 = FileIdentity {
            size: 104,
            mtime: 1_700_000_010,
            mtime_subsec_ns: 0,
            created_at: None,
            file_sha256: "3".repeat(64),
            head_hash: "4".repeat(32),
        };
        let present: HashSet<String> = ["eac/01.flac".to_string()].into_iter().collect();
        for changed_tags in [
            vec![
                ("TRACKNUMBER".into(), "2".into()),
                ("TRACKTOTAL".into(), "10".into()),
                ("CTDBTRACKCONFIDENCE".into(), "5/5".into()),
                ("TITLE".into(), "Song".into()),
            ],
            vec![
                ("TRACKNUMBER".into(), "1".into()),
                ("TRACKTOTAL".into(), "12".into()),
                ("CTDBTRACKCONFIDENCE".into(), "5/5".into()),
                ("TITLE".into(), "Song".into()),
            ],
            vec![
                ("TRACKNUMBER".into(), "1".into()),
                ("TRACKTOTAL".into(), "10".into()),
                ("CTDBTRACKCONFIDENCE".into(), "10/10".into()),
                ("TITLE".into(), "Song".into()),
            ],
            vec![
                ("TRACKNUMBER".into(), "1".into()),
                ("TRACKTOTAL".into(), "10".into()),
                ("CTDBTRACKCONFIDENCE".into(), "5/5".into()),
                ("TITLE".into(), "Song (QS Quad)".into()),
            ],
        ] {
            let res = db
                .try_rekey_moved_or_retagged_file_checked(
                    root.id,
                    "eac/01.flac",
                    &id2,
                    Some(md5),
                    Some(1.0),
                    Some(&changed_tags),
                    Some(Some("reference libFLAC 1.4.3")),
                    None,
                    DETECTOR_VERSION,
                    CURRENT_CODE_CHECKSUM,
                    &present,
                    None,
                )
                .unwrap();
            assert_eq!(res, None, "expected rekey refusal for {changed_tags:?}");
        }

        // N4: Moving from EAC-logged folder to XLD-logged folder must refuse rekey.
        let present_moved: HashSet<String> = ["xld/01.flac".to_string()].into_iter().collect();
        let moved = db
            .try_rekey_moved_or_retagged_file_checked(
                root.id,
                "xld/01.flac",
                &id2,
                Some(md5),
                Some(1.0),
                Some(&analysis.header.tags),
                Some(Some("reference libFLAC 1.4.3")),
                Some(&xld_track),
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
                &present_moved,
                None,
            )
            .unwrap();
        assert_eq!(
            moved, None,
            "expected rekey refusal when rip_log_tools changed EAC -> XLD"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn windows_relative_query_and_subsec_mtime_freshness() {
        use std::collections::BTreeMap;

        use mqa_detector_core::types::{
            DetectionRecord, DetectorVerdict, FileIdentity, FlacHeaderInfo, TrackAnalysis,
        };
        use mqa_detector_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION};

        use super::{Database, FileFreshness};

        let mut db = Database::open_in_memory().unwrap();
        let root = db.upsert_root("/lib", RootRole::Primary, false).unwrap();
        let id = FileIdentity {
            size: 1_000,
            mtime: 1_700_000_000,
            mtime_subsec_ns: 100_000_000,
            created_at: None,
            file_sha256: "a".repeat(64),
            head_hash: "b".repeat(32),
        };
        let analysis = TrackAnalysis {
            header: FlacHeaderInfo {
                channels: 2,
                channel_mask: 3,
                sample_rate: 44_100,
                bits_per_sample: 16,
                ..Default::default()
            },
            decoded_frames: 44_100,
            duration_s: 1.0,
            audio_md5: None,
            md5_matches: None,
            decode_error: None,
            metrics: BTreeMap::new(),
            detections: vec![DetectionRecord::new(
                "mqa_signal",
                DetectorVerdict::Negative,
                0.0,
                serde_json::json!({}),
            )],
            loudness_envelope_db: Vec::new(),
            chromaprint_pcm_11025: Vec::new(),
        };
        db.upsert_track_analysis(
            root.id,
            "AlbumOne/01_track.flac",
            &id,
            &analysis,
            None,
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
        )
        .unwrap();

        // N7: relative Windows-style exact & substring queries match forward-slash rel_path.
        let found_exact = db
            .find_files_by_query_with_fs(r"AlbumOne\01_track.flac", false)
            .unwrap();
        assert_eq!(found_exact.len(), 1);
        assert_eq!(found_exact[0].rel_path, "AlbumOne/01_track.flac");
        let found_sub = db
            .find_files_by_query_with_fs(r"AlbumOne\01", false)
            .unwrap();
        assert_eq!(found_sub.len(), 1);
        assert_eq!(found_sub[0].rel_path, "AlbumOne/01_track.flac");

        // N8: sub-second mtime catches edits within ±2 s while preserving FAT/SMB whole-second fallback.
        let exact_match = db
            .check_file_freshness_ns(
                root.id,
                "AlbumOne/01_track.flac",
                1_000,
                1_700_000_000,
                100_000_000,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        assert!(matches!(exact_match, FileFreshness::UpToDate { .. }));

        let within_2s_diff_sec = db
            .check_file_freshness_ns(
                root.id,
                "AlbumOne/01_track.flac",
                1_000,
                1_700_000_001,
                200_000_000,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        assert!(matches!(
            within_2s_diff_sec,
            FileFreshness::NeedsChecksumVerify { .. }
        ));

        let same_sec_diff_ns = db
            .check_file_freshness_ns(
                root.id,
                "AlbumOne/01_track.flac",
                1_000,
                1_700_000_000,
                200_000_000,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        assert!(matches!(
            same_sec_diff_ns,
            FileFreshness::NeedsChecksumVerify { .. }
        ));

        let whole_sec_within_2s = db
            .check_file_freshness_ns(
                root.id,
                "AlbumOne/01_track.flac",
                1_000,
                1_700_000_001,
                0,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        assert!(matches!(
            whole_sec_within_2s,
            FileFreshness::UpToDate { .. }
        ));

        let whole_sec_beyond_2s = db
            .check_file_freshness_ns(
                root.id,
                "AlbumOne/01_track.flac",
                1_000,
                1_700_000_005,
                0,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        assert!(matches!(
            whole_sec_beyond_2s,
            FileFreshness::NeedsChecksumVerify { .. }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn unix_literal_drive_style_filename_query_n6() {
        use std::collections::BTreeMap;

        use mqa_detector_core::types::{
            DetectionRecord, DetectorVerdict, FileIdentity, FlacHeaderInfo, TrackAnalysis,
        };
        use mqa_detector_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION};

        use super::Database;

        let mut db = Database::open_in_memory().unwrap();
        let root = db.upsert_root("/lib", RootRole::Primary, false).unwrap();
        let id = FileIdentity {
            size: 10,
            mtime: 0,
            mtime_subsec_ns: 0,
            created_at: None,
            file_sha256: "f".repeat(64),
            head_hash: "e".repeat(32),
        };
        let analysis = TrackAnalysis {
            header: FlacHeaderInfo::default(),
            decoded_frames: 0,
            duration_s: 0.0,
            audio_md5: None,
            md5_matches: None,
            decode_error: None,
            metrics: BTreeMap::new(),
            detections: vec![DetectionRecord::new(
                "mqa_signal",
                DetectorVerdict::Negative,
                0.0,
                serde_json::json!({}),
            )],
            loudness_envelope_db: Vec::new(),
            chromaprint_pcm_11025: Vec::new(),
        };
        db.upsert_track_analysis(
            root.id,
            r"C:\x.flac",
            &id,
            &analysis,
            None,
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
        )
        .unwrap();

        let exact = db.find_files_by_query_with_fs(r"C:\x.flac", false).unwrap();
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0].rel_path, r"C:\x.flac");
        let sub = db.find_files_by_query_with_fs(r"C:\x", false).unwrap();
        assert_eq!(sub.len(), 1);
        assert_eq!(sub[0].rel_path, r"C:\x.flac");
    }
}
