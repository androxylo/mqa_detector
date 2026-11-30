// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Recording matching, shift-aligned same-master vs remaster classification, and
//! track/album replacement recommendation engine.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use mqd_core::RANKING_VERSION;
use mqd_core::types::DetectorVerdict;
use mqd_db::Database;
use mqd_db::models::{FullFileView, RootRole};
use mqd_db::queries::{ComparisonWriteRecord, RecommendationWriteItem};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::fingerprint::{
    CHROMAPRINT_FRAME_RATE_HZ, chromaprint_similarity_with_shift, decode_chromaprint_bytes,
    envelope_correlation_aligned,
};
use crate::normalize::extract_identity_tags;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompareOptions {
    /// Minimum score improvement required to recommend replacement (default 8.0).
    pub margin: f64,
    /// Minimum Chromaprint bit similarity (0..1) to match by fingerprint (default 0.82).
    pub min_fp_similarity: f64,
}

impl Default for CompareOptions {
    fn default() -> Self {
        Self {
            margin: 8.0,
            min_fp_similarity: 0.82,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompareSummary {
    pub primary_files: usize,
    pub alternative_files: usize,
    pub matched_pairs: usize,
    pub track_recommendations: usize,
    pub album_recommendations: usize,
    pub partial_album_recommendations: usize,
}

struct PreparedTrack {
    view: FullFileView,
    mbid: Option<String>,
    isrc: Option<String>,
    norm_artist: String,
    norm_title: String,
    album_dir: String,
    fp_u32: Vec<u32>,
}

struct AlternativeIndex<'a> {
    alts: &'a [PreparedTrack],
    by_mbid: HashMap<&'a str, Vec<usize>>,
    by_isrc: HashMap<&'a str, Vec<usize>>,
    /// Duration bucketed in 5-second bins for fast ±10 s Chromaprint lookup (M10).
    by_dur_bucket: HashMap<i64, Vec<usize>>,
    /// Normalized title lookup for tag fallback when fingerprints are unavailable (H4).
    by_norm_title: HashMap<&'a str, Vec<usize>>,
}

impl<'a> AlternativeIndex<'a> {
    fn build(alts: &'a [PreparedTrack]) -> Self {
        let mut by_mbid: HashMap<&'a str, Vec<usize>> = HashMap::new();
        let mut by_isrc: HashMap<&'a str, Vec<usize>> = HashMap::new();
        let mut by_dur_bucket: HashMap<i64, Vec<usize>> = HashMap::new();
        let mut by_norm_title: HashMap<&'a str, Vec<usize>> = HashMap::new();

        for (idx, alt) in alts.iter().enumerate() {
            if let Some(mbid) = alt.mbid.as_deref() {
                if !mbid.is_empty() {
                    by_mbid.entry(mbid).or_default().push(idx);
                }
            }
            if let Some(isrc) = alt.isrc.as_deref() {
                if !isrc.is_empty() {
                    by_isrc.entry(isrc).or_default().push(idx);
                }
            }
            if alt.fp_u32.len() >= 8 {
                let bucket = duration_bucket(alt.view.file.duration_s);
                by_dur_bucket.entry(bucket).or_default().push(idx);
            }
            if !alt.norm_title.is_empty() && !alt.norm_artist.is_empty() {
                by_norm_title
                    .entry(alt.norm_title.as_str())
                    .or_default()
                    .push(idx);
            }
        }

        Self {
            alts,
            by_mbid,
            by_isrc,
            by_dur_bucket,
            by_norm_title,
        }
    }
}

fn duration_bucket(duration_s: f64) -> i64 {
    (duration_s / 5.0).floor() as i64
}

fn canonical_root_key(raw: &str) -> String {
    let p = Path::new(raw);
    let canon: PathBuf = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = canon
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string();
    if cfg!(windows) {
        s.to_ascii_lowercase()
    } else {
        s
    }
}

/// Match tracks between `primary` and `alternative` roots (optionally filtered to specific root paths),
/// atomically persist recording clusters and replacement recommendations in SQLite, and return summary counts.
pub fn run_comparison(
    db: &mut Database,
    primary_filter: Option<&str>,
    alternative_filter: Option<&str>,
    opts: &CompareOptions,
) -> Result<CompareSummary, String> {
    let pri_filter_key = primary_filter.map(canonical_root_key);
    let alt_filter_key = alternative_filter.map(canonical_root_key);

    // M10: Load only the files relevant to primary/alternative roles (or exact canonical root paths).
    let (pri_records, alt_records) = if pri_filter_key.is_none() && alt_filter_key.is_none() {
        let p = db
            .list_files_by_role(RootRole::Primary)
            .map_err(|e| format!("failed to list primary files: {e}"))?;
        let a = db
            .list_files_by_role(RootRole::Alternative)
            .map_err(|e| format!("failed to list alternative files: {e}"))?;
        (p, a)
    } else {
        let all_files = db
            .list_all_files()
            .map_err(|e| format!("failed to list files: {e}"))?;
        let mut p = Vec::new();
        let mut a = Vec::new();
        for f in all_files {
            let root_key = canonical_root_key(&f.root_path);
            let is_pri = match &pri_filter_key {
                Some(k) => &root_key == k,
                None => f.root_role == RootRole::Primary,
            };
            let is_alt = !is_pri
                && match &alt_filter_key {
                    Some(k) => &root_key == k,
                    None => f.root_role == RootRole::Alternative,
                };
            if is_pri {
                p.push(f);
            } else if is_alt {
                a.push(f);
            }
        }
        (p, a)
    };

    let prepare = |records: Vec<mqd_db::models::FileRecord>| -> Result<Vec<PreparedTrack>, String> {
        let mut out = Vec::with_capacity(records.len());
        for f in records {
            let full_view = db
                .load_full_view(f, RANKING_VERSION)
                .map_err(|e| format!("failed to load file view: {e}"))?;
            let (mbid, isrc, norm_artist, norm_title, _norm_album) =
                extract_identity_tags(&full_view.tags, &full_view.file.rel_path);
            let album_dir = Path::new(&full_view.file.rel_path)
                .parent()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            let fp_u32 = full_view
                .fingerprint
                .as_ref()
                .map(|fp| decode_chromaprint_bytes(&fp.data))
                .unwrap_or_default();
            out.push(PreparedTrack {
                view: full_view,
                mbid,
                isrc,
                norm_artist,
                norm_title,
                album_dir,
                fp_u32,
            });
        }
        Ok(out)
    };

    let primaries = prepare(pri_records)?;
    let alternatives = prepare(alt_records)?;
    let alt_index = AlternativeIndex::build(&alternatives);

    // M10: Parallelize primary-vs-alternative matching across CPU cores with deterministic ordering.
    let match_results: Vec<Option<(usize, &'static str, f64, isize)>> = primaries
        .par_iter()
        .map(|pri| find_best_match(pri, &alt_index, opts))
        .collect();

    let mut matched_pairs = 0usize;
    let mut track_recs = 0usize;
    let mut recording_writes: Vec<ComparisonWriteRecord> = Vec::new();
    let mut rec_writes: Vec<RecommendationWriteItem> = Vec::new();

    // M11: Key album stats by `(root_id, album_dir)` so different roots with identical folder names don't merge.
    struct ImprovedTrack {
        pri_id: i64,
        cand_id: i64,
        cand_album_key: (i64, String),
        delta: f64,
        same_master: Option<bool>,
    }
    #[derive(Default)]
    struct AlbumAcc {
        total: usize,
        matched: usize,
        improved: Vec<ImprovedTrack>,
    }
    let mut album_stats: BTreeMap<(i64, String), AlbumAcc> = BTreeMap::new();

    for (pri, match_opt) in primaries.iter().zip(match_results.into_iter()) {
        let album_key = (pri.view.file.root_id, pri.album_dir.clone());
        let entry = album_stats.entry(album_key).or_default();
        entry.total += 1;

        let Some((cand_idx, method, conf, shift_frames)) = match_opt else {
            continue;
        };
        let cand = &alternatives[cand_idx];
        matched_pairs += 1;
        entry.matched += 1;

        let same_master = is_same_master(&pri.view, &cand.view, shift_frames);
        let master_group = match same_master {
            Some(true) => 0,
            Some(false) => 1,
            None => -1,
        };

        recording_writes.push(ComparisonWriteRecord {
            mbid: pri.mbid.clone().or_else(|| cand.mbid.clone()),
            isrc: pri.isrc.clone().or_else(|| cand.isrc.clone()),
            norm_artist: pri.norm_artist.clone(),
            norm_title: pri.norm_title.clone(),
            primary_file_id: pri.view.file.id,
            candidate_file_id: cand.view.file.id,
            match_method: method.to_string(),
            match_confidence: conf,
            master_group,
        });

        if let Some((delta, reason)) =
            evaluate_replacement(&pri.view, &cand.view, same_master, opts.margin)
        {
            entry.improved.push(ImprovedTrack {
                pri_id: pri.view.file.id,
                cand_id: cand.view.file.id,
                cand_album_key: (cand.view.file.root_id, cand.album_dir.clone()),
                delta,
                same_master,
            });
            rec_writes.push(RecommendationWriteItem {
                current_file_id: pri.view.file.id,
                candidate_file_id: cand.view.file.id,
                delta,
                same_master,
                reason,
                album_level: false,
                partial_album: false,
            });
            track_recs += 1;
        }
    }

    // M11: Album-level recommendations requiring consistent alternative album + full coverage check.
    let mut album_recs = 0usize;
    let mut partial_album_recs = 0usize;
    for ((_root_id, album_dir), acc) in album_stats {
        if acc.improved.len() < 2 {
            continue;
        }
        // Check whether improved candidates come consistently from one alternative album
        let mut alt_album_counts: BTreeMap<&(i64, String), usize> = BTreeMap::new();
        for item in &acc.improved {
            *alt_album_counts.entry(&item.cand_album_key).or_insert(0) += 1;
        }
        let dominant_count = alt_album_counts.values().copied().max().unwrap_or(0);
        if dominant_count * 2 < acc.improved.len() {
            // Candidates scatter across unrelated folders/compilations; skip album-level replacement
            continue;
        }

        // Full album replacement: >= 50% of ALL tracks improve AND >= 80% of tracks matched
        let full_album = acc.improved.len() * 2 >= acc.total && acc.matched * 5 >= acc.total * 4;
        // Partial album replacement: >= 50% of matched tracks improve, but album coverage is incomplete
        let partial_album = !full_album && acc.improved.len() * 2 >= acc.matched.max(1);

        if !full_album && !partial_album {
            continue;
        }

        if let Some(first) = acc.improved.first() {
            let avg_delta =
                acc.improved.iter().map(|x| x.delta).sum::<f64>() / (acc.improved.len() as f64);
            let album_same_master = if acc.improved.iter().all(|x| x.same_master == Some(true)) {
                Some(true)
            } else if acc.improved.iter().any(|x| x.same_master == Some(false)) {
                Some(false)
            } else {
                None
            };
            let master_label = match album_same_master {
                Some(true) => "same master",
                Some(false) => "mixed/remaster",
                None => "master unknown",
            };
            let prefix = if partial_album {
                "Partial album"
            } else {
                "Album"
            };
            let reason = format!(
                "{prefix} '{}': {}/{} tracks improve (matched {}/{}, avg +{:.1} pts, {master_label})",
                if album_dir.is_empty() { "." } else { &album_dir },
                acc.improved.len(),
                acc.total,
                acc.matched,
                acc.total,
                avg_delta,
            );
            rec_writes.push(RecommendationWriteItem {
                current_file_id: first.pri_id,
                candidate_file_id: first.cand_id,
                delta: (avg_delta * 10.0).round() / 10.0,
                same_master: album_same_master,
                reason,
                album_level: true,
                partial_album,
            });
            if partial_album {
                partial_album_recs += 1;
            } else {
                album_recs += 1;
            }
        }
    }

    db.replace_comparisons_atomic(RANKING_VERSION, &recording_writes, &rec_writes)
        .map_err(|e| format!("failed to persist comparison results: {e}"))?;

    Ok(CompareSummary {
        primary_files: primaries.len(),
        alternative_files: alternatives.len(),
        matched_pairs,
        track_recommendations: track_recs,
        album_recommendations: album_recs,
        partial_album_recommendations: partial_album_recs,
    })
}

/// Score key used to pick the highest-quality candidate among multiple matching alternatives (M9).
fn candidate_quality_key(t: &PreparedTrack) -> (u8, i64, i64) {
    match &t.view.score {
        Some(s) => {
            let no_gate = u8::from(s.hard_gate.is_none());
            let score_tenths = (s.score * 100.0).round() as i64;
            (no_gate, score_tenths, -t.view.file.id)
        }
        None => (0, -1, -t.view.file.id),
    }
}

fn pick_best_candidate_idx(indices: &[usize], alts: &[PreparedTrack]) -> Option<usize> {
    indices
        .iter()
        .copied()
        .max_by_key(|&i| candidate_quality_key(&alts[i]))
}

/// Returns `(alt_index, match_method, confidence, fp_shift_frames)`.
fn find_best_match(
    pri: &PreparedTrack,
    index: &AlternativeIndex<'_>,
    opts: &CompareOptions,
) -> Option<(usize, &'static str, f64, isize)> {
    // 1. Exact MusicBrainz Recording ID match (M9: pick highest-scoring among all matching alts)
    if let Some(mbid) = pri.mbid.as_deref() {
        if let Some(cands) = index.by_mbid.get(mbid) {
            if let Some(best_idx) = pick_best_candidate_idx(cands, index.alts) {
                let shift = compute_fp_shift_if_available(pri, &index.alts[best_idx]);
                return Some((best_idx, "mbid", 1.0, shift));
            }
        }
    }

    // 2. Exact ISRC match (M9: pick highest-scoring among all matching alts)
    if let Some(isrc) = pri.isrc.as_deref() {
        if let Some(cands) = index.by_isrc.get(isrc) {
            if let Some(best_idx) = pick_best_candidate_idx(cands, index.alts) {
                let shift = compute_fp_shift_if_available(pri, &index.alts[best_idx]);
                return Some((best_idx, "isrc", 0.98, shift));
            }
        }
    }

    // 3. Chromaprint audio fingerprint match (duration-bucketed ±10 s; M9 + M10)
    if pri.fp_u32.len() >= 8 {
        let base_bucket = duration_bucket(pri.view.file.duration_s);
        let mut matched_cands: Vec<(usize, f64, isize)> = Vec::new();
        for b in (base_bucket - 2)..=(base_bucket + 2) {
            let Some(bucket_indices) = index.by_dur_bucket.get(&b) else {
                continue;
            };
            for &idx in bucket_indices {
                let cand = &index.alts[idx];
                if (pri.view.file.duration_s - cand.view.file.duration_s).abs() > 10.0 {
                    continue;
                }
                let (sim, shift) = chromaprint_similarity_with_shift(&pri.fp_u32, &cand.fp_u32);
                if sim >= opts.min_fp_similarity {
                    matched_cands.push((idx, sim, shift));
                }
            }
        }
        if !matched_cands.is_empty() {
            // Pick highest-scoring matched candidate (so a clean PCM alt wins over an MQA alt of the same track!)
            let best = matched_cands.into_iter().max_by(|a, b| {
                candidate_quality_key(&index.alts[a.0])
                    .cmp(&candidate_quality_key(&index.alts[b.0]))
                    .then_with(|| a.1.total_cmp(&b.1))
            });
            if let Some((idx, sim, shift)) = best {
                return Some((idx, "chromaprint", sim, shift));
            }
        }
    }

    // 4. H4: Normalized artist + title + duration ±2.0 s fallback ONLY when at least one track lacks a usable fingerprint.
    if !pri.norm_title.is_empty() && !pri.norm_artist.is_empty() {
        if let Some(cands) = index.by_norm_title.get(pri.norm_title.as_str()) {
            let eligible: Vec<usize> = cands
                .iter()
                .copied()
                .filter(|&idx| {
                    let cand = &index.alts[idx];
                    let fp_unavailable = pri.fp_u32.len() < 8 || cand.fp_u32.len() < 8;
                    if !fp_unavailable {
                        return false;
                    }
                    let dur_ok = (pri.view.file.duration_s - cand.view.file.duration_s).abs() <= 2.0;
                    let artist_ok = pri.norm_artist == cand.norm_artist;
                    dur_ok && artist_ok
                })
                .collect();
            if let Some(best_idx) = pick_best_candidate_idx(&eligible, index.alts) {
                return Some((best_idx, "normalized_tags", 0.80, 0));
            }
        }
    }

    None
}

fn compute_fp_shift_if_available(pri: &PreparedTrack, cand: &PreparedTrack) -> isize {
    if pri.fp_u32.len() >= 8 && cand.fp_u32.len() >= 8 {
        chromaprint_similarity_with_shift(&pri.fp_u32, &cand.fp_u32).1
    } else {
        0
    }
}

/// M12: Same master vs different master/remaster classification.
///
/// Uses DR within ±1.0, LRA within ±1.5, and shift-aligned 1 s loudness envelope correlation
/// (>= 0.88). Returns `None` ("unknown") when required DR or loudness envelope data is absent.
fn is_same_master(a: &FullFileView, b: &FullFileView, fp_shift_frames: isize) -> Option<bool> {
    let dr_a = a.metrics.get("dr").copied();
    let dr_b = b.metrics.get("dr").copied();
    if let (Some(da), Some(db)) = (dr_a, dr_b) {
        if (da - db).abs() > 1.0 {
            return Some(false);
        }
    }

    if let (Some(&la), Some(&lb)) = (a.metrics.get("lra"), b.metrics.get("lra")) {
        if (la - lb).abs() > 1.5 {
            return Some(false);
        }
    }

    let shift_secs = (fp_shift_frames as f64 / CHROMAPRINT_FRAME_RATE_HZ).round() as isize;
    let corr = match (&a.fingerprint, &b.fingerprint) {
        (Some(fa), Some(fb)) => {
            envelope_correlation_aligned(&fa.envelope_db, &fb.envelope_db, shift_secs)
        }
        _ => None,
    };

    match (dr_a.is_some() && dr_b.is_some(), corr) {
        (_, Some(c)) if c < 0.88 => Some(false),
        (true, Some(_)) => Some(true),
        _ => None,
    }
}

/// H3: Better-replacement rule:
/// - Candidate has NO hard-gate hits
/// - `score(candidate) >= score(current) + margin` (or current hits a hard gate and `delta > 0.0`)
/// - Candidate is ALWAYS checked for DR protection: not worse in DR by > 1.0 dB (when current decoded cleanly)
/// - Candidate is ALWAYS checked for Source Authenticity protection: not worse than current
fn evaluate_replacement(
    current: &FullFileView,
    candidate: &FullFileView,
    same_master: Option<bool>,
    margin: f64,
) -> Option<(f64, String)> {
    let cur_score = current.score.as_ref()?;
    let cand_score = candidate.score.as_ref()?;

    if cand_score.hard_gate.is_some() {
        return None;
    }

    let delta = cand_score.score - cur_score.score;
    let gate_rescue = cur_score.hard_gate.is_some();
    if gate_rescue {
        // Hard-gated tracks are capped at 39.9 in scoring; still forbid downgrades.
        if delta <= 0.0 {
            return None;
        }
    } else if delta < margin {
        return None;
    }

    // H3: Always protect dynamics — never let a brickwalled loud remaster beat a dynamic track,
    // even when rescuing an MQA or lossy hard-gated file.
    if current.file.status == "ok" {
        if let (Some(&dr_cur), Some(&dr_cand)) =
            (current.metrics.get("dr"), candidate.metrics.get("dr"))
        {
            if dr_cand < dr_cur - 1.0 {
                return None;
            }
        }
    }

    // H3: Always protect source authenticity (hard-gated tracks already have authenticity == 0.0).
    if cand_score.dims.source_authenticity + 0.1 < cur_score.dims.source_authenticity {
        return None;
    }

    let fmt_track = |v: &FullFileView| -> String {
        let mut tags = Vec::new();
        if v.detections
            .iter()
            .any(|d| d.detector == "mqa_signal" && d.verdict == DetectorVerdict::Positive)
        {
            tags.push("MQA signal".to_string());
        } else {
            tags.push(format!(
                "{}/{:.1}k PCM",
                v.file.bits_per_sample,
                f64::from(v.file.sample_rate) / 1000.0
            ));
        }
        if let Some(&dr) = v.metrics.get("dr") {
            tags.push(format!("DR{:.0}", dr.round()));
        }
        if let Some(s) = &v.score {
            if let Some(g) = &s.hard_gate {
                tags.push(format!("GATE:{g}"));
            }
        }
        tags.join(", ")
    };

    let master_desc = match same_master {
        Some(true) => "same master",
        Some(false) => "different master",
        None => "master unknown",
    };

    let reason = format!(
        "current: {} ({:.1}) -> candidate: {} ({:.1}), {master_desc}",
        fmt_track(current),
        cur_score.score,
        fmt_track(candidate),
        cand_score.score,
    );

    Some(((delta * 10.0).round() / 10.0, reason))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mqd_core::scoring::DimensionScores;
    use mqd_core::types::QualityGrade;
    use mqd_db::models::{FileRecord, StoredScore};

    fn make_view(
        id: i64,
        score: f64,
        hard_gate: Option<&str>,
        dr: f64,
        auth: f64,
    ) -> FullFileView {
        FullFileView {
            file: FileRecord {
                id,
                root_id: 1,
                root_path: "/music".into(),
                root_role: RootRole::Primary,
                rel_path: format!("track_{id}.flac"),
                size: 1000,
                mtime: 0,
                file_created_at: Some(1_700_000_000),
                file_sha256: "a".repeat(64),
                streaminfo_md5: None,
                audio_md5: None,
                head_hash: "b".repeat(64),
                channels: 2,
                channel_mask: 3,
                sample_rate: 44_100,
                bits_per_sample: 16,
                total_samples: 441_000,
                duration_s: 10.0,
                analyzed_at: "2026-01-01T00:00:00Z".into(),
                analyzed_at_epoch: 1_767_225_600,
                detector_version: 1,
                code_checksum: "c".repeat(16),
                status: "ok".into(),
                error_message: None,
            },
            tags: Vec::new(),
            metrics: BTreeMap::from([("dr".into(), dr)]),
            detections: Vec::new(),
            score: Some(StoredScore {
                file_id: id,
                ranking_version: RANKING_VERSION,
                weights_hash: "w".into(),
                score,
                grade: if hard_gate.is_some() || score < 40.0 {
                    QualityGrade::F
                } else if score >= 85.0 {
                    QualityGrade::A
                } else if score >= 70.0 {
                    QualityGrade::B
                } else if score >= 55.0 {
                    QualityGrade::C
                } else {
                    QualityGrade::D
                },
                hard_gate: hard_gate.map(str::to_string),
                dims: DimensionScores {
                    source_authenticity: auth,
                    dynamics: 25.0,
                    mastering_defects: 15.0,
                    channel_authenticity: 8.0,
                    resolution: 5.0,
                },
                explanation: String::new(),
                computed_at: "2026-01-01T00:00:00Z".into(),
            }),
            fingerprint: None,
        }
    }

    #[test]
    fn h3_gate_rescue_rejects_brickwalled_remaster_and_score_downgrade() {
        // MQA DR12 file (capped at 39.9) vs loud crushed DR6 remaster (score 65):
        // MUST BE REJECTED because dr_cand (6) < dr_cur (12) - 1.0!
        let mqa_dr12 = make_view(1, 39.9, Some("mqa_signal"), 12.0, 0.0);
        let crushed_dr6 = make_view(2, 65.0, None, 6.0, 40.0);
        assert!(
            evaluate_replacement(&mqa_dr12, &crushed_dr6, Some(false), 8.0).is_none(),
            "H3: brickwalled DR6 remaster must NOT replace dynamic DR12 MQA file"
        );

        // Score downgrade (candidate 35.0 < gated 39.9): MUST BE REJECTED!
        let worse_score = make_view(3, 35.0, None, 12.0, 40.0);
        assert!(
            evaluate_replacement(&mqa_dr12, &worse_score, Some(true), 8.0).is_none(),
            "H3: lower-scoring candidate must NOT replace gated file"
        );

        // Clean DR12 PCM (score 88.0): MUST BE ACCEPTED!
        let clean_dr12 = make_view(4, 88.0, None, 12.0, 40.0);
        let rec = evaluate_replacement(&mqa_dr12, &clean_dr12, Some(true), 8.0)
            .expect("clean DR12 PCM should replace DR12 MQA");
        assert!(rec.0 > 40.0);
    }
}
