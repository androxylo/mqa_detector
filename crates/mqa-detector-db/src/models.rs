// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Typed database models and reporting structs.

use std::collections::BTreeMap;

use mqa_detector_core::scoring::{DimensionScores, ScoreResult};
use mqa_detector_core::types::{DetectionRecord, QualityGrade};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RootRole {
    Primary,
    Alternative,
}

impl RootRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Alternative => "alternative",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "primary" => Ok(Self::Primary),
            "alternative" | "alt" => Ok(Self::Alternative),
            other => Err(format!(
                "invalid root role '{other}' (expected 'primary' or 'alternative')"
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RootRow {
    pub id: i64,
    pub path: String,
    pub role: RootRole,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileRecord {
    pub id: i64,
    pub root_id: i64,
    pub root_path: String,
    pub root_role: RootRole,
    pub rel_path: String,
    pub size: u64,
    pub mtime: i64,
    pub file_created_at: Option<i64>,
    pub file_sha256: String,
    pub streaminfo_md5: Option<String>,
    pub audio_md5: Option<String>,
    pub head_hash: String,
    pub channels: u8,
    pub channel_mask: u32,
    pub sample_rate: u32,
    pub bits_per_sample: u16,
    pub total_samples: u64,
    pub duration_s: f64,
    pub analyzed_at: String,
    pub analyzed_at_epoch: i64,
    pub detector_version: u32,
    pub code_checksum: String,
    pub status: String,
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FullFileView {
    pub file: FileRecord,
    pub tags: Vec<(String, String)>,
    pub metrics: BTreeMap<String, f64>,
    pub detections: Vec<DetectionRecord>,
    pub score: Option<StoredScore>,
    pub fingerprint: Option<StoredFingerprint>,
}

/// Lightweight report row loaded in bulk without tags, detection JSON blobs, or fingerprints (M19).
#[derive(Debug, Clone)]
pub struct ReportFileEntry {
    pub id: i64,
    pub root_role: RootRole,
    pub root_path: String,
    pub rel_path: String,
    pub status: String,
    pub channels: u8,
    pub sample_rate: u32,
    pub bits_per_sample: u16,
    pub dr: Option<f64>,
    pub lufs_i: Option<f64>,
    pub score: Option<f64>,
    pub grade: Option<QualityGrade>,
    pub flags: Vec<String>,
    pub explanation: String,
    pub analyzed_at: String,
    pub file_sha256: String,
    pub code_checksum: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredScore {
    pub file_id: i64,
    pub ranking_version: u32,
    pub weights_hash: String,
    pub score: f64,
    pub grade: QualityGrade,
    pub hard_gate: Option<String>,
    pub dims: DimensionScores,
    pub explanation: String,
    pub computed_at: String,
}

impl StoredScore {
    pub fn from_score_result(
        file_id: i64,
        ranking_version: u32,
        weights_hash: String,
        res: &ScoreResult,
        computed_at: String,
    ) -> Self {
        Self {
            file_id,
            ranking_version,
            weights_hash,
            score: res.score,
            grade: res.grade,
            hard_gate: res.hard_gate.clone(),
            dims: res.dims.clone(),
            explanation: res.explanation.clone(),
            computed_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredFingerprint {
    pub file_id: i64,
    pub algo: String,
    pub duration_s: f64,
    pub data: Vec<u8>,
    pub envelope_db: Vec<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecommendationRow {
    pub id: i64,
    pub current_file_id: i64,
    pub current_path: String,
    pub candidate_file_id: i64,
    pub candidate_path: String,
    pub ranking_version: u32,
    pub delta: f64,
    pub same_master: Option<bool>,
    pub reason: String,
    pub album_level: bool,
    pub partial_album: bool,
    pub created_at: String,
}

/// Summary returned by purge operations (or `--dry-run`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PurgeReport {
    pub dry_run: bool,
    pub stale_code_files: usize,
    pub missing_files: usize,
    pub expired_files: usize,
    pub stale_scores: usize,
    pub stale_recommendations: usize,
    pub orphaned_recordings: usize,
    pub total_files_removed: usize,
    /// Roots skipped because their directory was inaccessible or unmounted.
    pub skipped_roots: Vec<String>,
}

/// High-level database diagnostic status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbStatus {
    pub schema_version: u32,
    pub current_detector_version: u32,
    pub current_code_checksum: String,
    pub current_ranking_version: u32,
    pub roots: Vec<RootRow>,
    pub total_files: usize,
    pub fresh_files: usize,
    pub stale_code_files: usize,
    pub scored_files: usize,
    pub recommendations_count: usize,
    pub oldest_analyzed_at: Option<String>,
    pub newest_analyzed_at: Option<String>,
}

/// Result of checking whether an on-disk file is already fresh in the DB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileFreshness {
    /// Matching `(root_id, rel_path)`, `detector_version`, `code_checksum`, `size`, and `mtime`.
    UpToDate { file_id: i64, file_sha256: String },
    /// Matching `detector_version` & `code_checksum`, but `size` or `mtime` changed; check SHA-256.
    NeedsChecksumVerify { file_id: i64, stored_sha256: String },
    /// Not present or stale code/detector version -> must analyze fresh.
    StaleOrMissing,
}

/// Query filter for `search_tracks` (used by MCP & CLI).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrackSearchFilter {
    pub role: Option<RootRole>,
    pub path_contains: Option<String>,
    pub query: Option<String>,
    pub grade: Option<String>,
    pub detector: Option<String>,
    pub verdict: Option<String>,
    pub min_score: Option<f64>,
    pub max_score: Option<f64>,
}
