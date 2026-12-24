// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Recording matching, shift-aligned same-master vs remaster classification, and
//! track/album replacement recommendation engine.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use mqa_detector_core::RANKING_VERSION;
use mqa_detector_core::types::DetectorVerdict;
use mqa_detector_db::Database;
use mqa_detector_db::models::{FullFileView, RootRole};
use mqa_detector_db::queries::{ComparisonWriteRecord, RecommendationWriteItem};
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

#[derive(Clone)]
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

/// M22: Return true when a folder name represents a multi-disc subfolder (`Disc 1`, `CD 2`,
/// `CD01`, `Disk 1 of 2`, etc.) so multi-disc albums are evaluated as a single album unit.
fn is_disc_subfolder(segment: &str) -> bool {
    let lower = segment.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in lower.chars() {
        if ch.is_ascii_alphanumeric() {
            cur.push(ch);
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }

    let is_disc_num =
        |s: &str| !s.is_empty() && s.len() <= 3 && s.chars().all(|c| c.is_ascii_digit());
    match tokens.as_slice() {
        [single] => {
            for prefix in ["disc", "disk", "cd"] {
                if let Some(rest) = single.strip_prefix(prefix) {
                    if is_disc_num(rest) {
                        return true;
                    }
                }
            }
            false
        }
        [prefix, num] => matches!(prefix.as_str(), "disc" | "disk" | "cd") && is_disc_num(num),
        [prefix, num, of, total] => {
            matches!(prefix.as_str(), "disc" | "disk" | "cd")
                && is_disc_num(num)
                && of == "of"
                && is_disc_num(total)
        }
        _ => false,
    }
}

/// M22: Normalize an album directory key from a relative file path, collapsing trailing
/// multi-disc subfolders (`Artist/Album/Disc 1/01.flac` -> `Artist/Album`).
fn normalize_album_dir(rel_path: &str) -> String {
    let parent = Path::new(rel_path)
        .parent()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let trimmed = parent.trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    match trimmed.rsplit_once('/') {
        Some((head, last)) if is_disc_subfolder(last) => head.to_string(),
        None if is_disc_subfolder(trimmed) => String::new(),
        _ => trimmed.to_string(),
    }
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

    let prepare =
        |records: Vec<mqa_detector_db::models::FileRecord>| -> Result<Vec<PreparedTrack>, String> {
            let mut out = Vec::with_capacity(records.len());
            for f in records {
                let full_view = db
                    .load_full_view(f, RANKING_VERSION)
                    .map_err(|e| format!("failed to load file view: {e}"))?;
                let (mbid, isrc, norm_artist, norm_title, _norm_album) =
                    extract_identity_tags(&full_view.tags, &full_view.file.rel_path);
                let album_dir = normalize_album_dir(&full_view.file.rel_path);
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

    // M10: Parallelize primary-vs-alternative matching across CPU cores with deterministic ordering,
    // then resolve intra-album collisions one-to-one while allowing cross-album duplicates.
    let ranked_results: Vec<Vec<MatchResult>> = primaries
        .par_iter()
        .map(|pri| find_ranked_matches(pri, &alt_index, opts))
        .collect();
    let match_results = assign_one_to_one_per_album(&primaries, ranked_results);

    let mut matched_pairs = 0usize;
    let mut track_recs = 0usize;
    let mut recording_writes: Vec<ComparisonWriteRecord> = Vec::new();
    let mut rec_writes: Vec<RecommendationWriteItem> = Vec::new();

    // M11 + M22: Key album stats by `(root_id, normalized_album_dir)` so different roots with
    // identical folder names don't merge, while Disc 1 / CD 2 subfolders of the same album do.
    let mut album_stats: BTreeMap<(i64, String), AlbumAcc> = BTreeMap::new();

    for (pri, match_opt) in primaries.iter().zip(match_results.into_iter()) {
        let album_key = (pri.view.file.root_id, pri.album_dir.clone());
        let entry = album_stats.entry(album_key).or_default();
        entry.total += 1;

        let Some(matched) = match_opt else {
            continue;
        };
        let cand = &alternatives[matched.cand_idx];
        matched_pairs += 1;

        let same_master = is_same_master(&pri.view, &cand.view, matched.shift_frames);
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
            match_method: matched.method.to_string(),
            match_confidence: matched.confidence,
            master_group,
        });

        // H3: Weak tag-id-only matches (ISRC/MBID whose audio or duration disagreed) are recorded
        // for visibility but MUST NOT generate replacement recommendations or album swaps.
        if !matched.can_recommend {
            continue;
        }

        let eval = evaluate_replacement(&pri.view, &cand.view, same_master, opts.margin);
        let raw_delta = match (&pri.view.score, &cand.view.score) {
            (Some(ps), Some(cs)) => cs.score - ps.score,
            _ => 0.0,
        };
        let dr_delta = if pri.view.file.status == "ok" {
            match (pri.view.metrics.get("dr"), cand.view.metrics.get("dr")) {
                (Some(&dp), Some(&dc)) if dp.is_finite() && dc.is_finite() => Some(dc - dp),
                _ => None,
            }
        } else {
            None
        };
        let auth_delta = match (&pri.view.score, &cand.view.score) {
            (Some(ps), Some(cs)) => Some(cs.dims.source_authenticity - ps.dims.source_authenticity),
            _ => None,
        };
        let cand_has_hard_gate = cand
            .view
            .score
            .as_ref()
            .is_some_and(|s| s.hard_gate.is_some());
        let pri_has_non_auth_gate = pri
            .view
            .score
            .as_ref()
            .and_then(|s| s.hard_gate.as_deref())
            .is_some_and(has_non_auth_hard_gate);

        let improved_delta = eval.as_ref().map(|(d, _)| *d);
        entry.matched_tracks.push(MatchedAlbumTrack {
            pri_id: pri.view.file.id,
            cand_id: cand.view.file.id,
            cand_album_key: (cand.view.file.root_id, cand.album_dir.clone()),
            raw_delta,
            improved_delta,
            dr_delta,
            auth_delta,
            cand_has_hard_gate,
            pri_has_non_auth_gate,
            same_master,
        });

        if let Some((delta, reason)) = eval {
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

    // M11 + M22: Album-level recommendations requiring consistent single alternative album,
    // zero regressions on non-improved matched tracks, and full/partial coverage checks.
    let (album_recs, partial_album_recs) =
        build_album_recommendations(album_stats, &mut rec_writes);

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

#[derive(Debug, Clone)]
struct MatchResult {
    cand_idx: usize,
    method: &'static str,
    confidence: f64,
    shift_frames: isize,
    can_recommend: bool,
}

#[derive(Debug, Clone)]
struct MatchedAlbumTrack {
    pri_id: i64,
    cand_id: i64,
    cand_album_key: (i64, String),
    raw_delta: f64,
    improved_delta: Option<f64>,
    dr_delta: Option<f64>,
    auth_delta: Option<f64>,
    cand_has_hard_gate: bool,
    pri_has_non_auth_gate: bool,
    same_master: Option<bool>,
}

#[derive(Default)]
struct AlbumAcc {
    total: usize,
    matched_tracks: Vec<MatchedAlbumTrack>,
}

/// M22: Evaluate album-level replacement recommendations strictly per dominant alternative album,
/// refusing to mix unrelated albums or hide regressions on non-improved matched tracks.
fn build_album_recommendations(
    album_stats: BTreeMap<(i64, String), AlbumAcc>,
    rec_writes: &mut Vec<RecommendationWriteItem>,
) -> (usize, usize) {
    let mut album_recs = 0usize;
    let mut partial_album_recs = 0usize;

    for ((_root_id, album_dir), acc) in album_stats {
        if acc.matched_tracks.is_empty() {
            continue;
        }

        // Count (improved_count, matched_count) per candidate album key.
        let mut alt_album_counts: BTreeMap<&(i64, String), (usize, usize)> = BTreeMap::new();
        for item in &acc.matched_tracks {
            let counts = alt_album_counts
                .entry(&item.cand_album_key)
                .or_insert((0, 0));
            if item.improved_delta.is_some() {
                counts.0 += 1;
            }
            counts.1 += 1;
        }

        let Some((&dominant_key, &(dom_improved_count, dom_matched_count))) =
            alt_album_counts.iter().max_by_key(|(_, counts)| **counts)
        else {
            continue;
        };

        if dom_improved_count < 2 {
            continue;
        }

        // M22: Require >= 80% of all matched tracks in this primary album to come from the single
        // dominant alternative album so scattered compilations never trigger an album swap.
        if dom_matched_count * 5 < acc.matched_tracks.len() * 4 {
            continue;
        }

        // Restrict all metrics strictly to tracks belonging to the dominant alternative album.
        let dom_tracks: Vec<&MatchedAlbumTrack> = acc
            .matched_tracks
            .iter()
            .filter(|t| &t.cand_album_key == dominant_key)
            .collect();
        let dom_improved: Vec<&MatchedAlbumTrack> = dom_tracks
            .iter()
            .copied()
            .filter(|t| t.improved_delta.is_some())
            .collect();

        // M22: Inspect non-improved matched tracks from the dominant alternative album for
        // regressions (hard gate, >3 pt score drop, >1 dB DR drop, or authenticity drop).
        let has_regression = dom_tracks.iter().any(|t| {
            t.improved_delta.is_none()
                && (t.cand_has_hard_gate
                    || t.raw_delta < -3.0
                    || t.dr_delta.is_some_and(|d| d < -1.0)
                    || (!t.pri_has_non_auth_gate && t.auth_delta.is_some_and(|d| d < -0.1)))
        });
        if has_regression {
            // Individual improved tracks already have track-level recommendations; do not emit an
            // album-level recommendation that would hide regressions on sibling tracks.
            continue;
        }

        // Full album replacement: >= 50% of ALL tracks improve AND >= 80% of tracks matched from
        // the dominant alternative album, with zero regressions.
        let full_album =
            dom_improved.len() * 2 >= acc.total && dom_tracks.len() * 5 >= acc.total * 4;
        // Partial album replacement: >= 50% of matched tracks from the dominant alternative album
        // improve, zero regressions, when full album coverage is incomplete.
        let partial_album = !full_album && dom_improved.len() * 2 >= dom_tracks.len().max(1);

        if !full_album && !partial_album {
            continue;
        }

        if let Some(first) = dom_improved.first() {
            let avg_delta = dom_improved
                .iter()
                .filter_map(|x| x.improved_delta)
                .sum::<f64>()
                / (dom_improved.len() as f64);
            let album_same_master = if dom_improved.iter().all(|x| x.same_master == Some(true)) {
                Some(true)
            } else if dom_improved.iter().any(|x| x.same_master == Some(false)) {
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
                if album_dir.is_empty() {
                    "."
                } else {
                    &album_dir
                },
                dom_improved.len(),
                acc.total,
                dom_tracks.len(),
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

    (album_recs, partial_album_recs)
}

/// Score key used to pick the highest-quality candidate among multiple matching alternatives (M9).
fn candidate_quality_key(t: &PreparedTrack) -> (u8, i64, i64) {
    match &t.view.score {
        Some(s) => {
            let no_gate = u8::from(s.hard_gate.is_none());
            let score_hundredths = (s.score * 100.0).round() as i64;
            (no_gate, score_hundredths, -t.view.file.id)
        }
        None => (0, -1, -t.view.file.id),
    }
}

/// H4 + M21: Rank verified candidates `(cand_idx, fp_sim, shift)` descending.
/// 1. (H4) When fingerprint similarities are present, keep only candidates within 0.03 of the
///    highest similarity (or >= 0.90), so a high-scoring remix/live version with weak similarity
///    cannot beat the true recording.
/// 2. (M21) Prioritize candidates that actually pass `evaluate_replacement` (DR, authenticity,
///    hard-gate, and score-margin guards) so a higher-scoring but guard-failing candidate never
///    hides a passing second-best alternative.
/// 3. Within each tier, order by quality score, breaking ties by fingerprint similarity.
fn rank_candidates(
    pri: &PreparedTrack,
    candidates: &[(usize, Option<f64>, isize)],
    alts: &[PreparedTrack],
    opts: &CompareOptions,
) -> Vec<(usize, Option<f64>, isize)> {
    if candidates.is_empty() {
        return Vec::new();
    }

    let best_sim = candidates
        .iter()
        .filter_map(|c| c.1)
        .fold(f64::NEG_INFINITY, f64::max);
    let sim_floor = if best_sim.is_finite() {
        Some((best_sim - 0.03).max(opts.min_fp_similarity))
    } else {
        None
    };

    let mut filtered: Vec<(usize, Option<f64>, isize)> = candidates
        .iter()
        .copied()
        .filter(|&(_, sim_opt, _)| match (sim_opt, sim_floor) {
            (Some(sim), Some(floor)) => sim >= floor || sim >= 0.90,
            _ => true,
        })
        .collect();

    filtered.sort_by(|a, b| {
        let same_a = is_same_master(&pri.view, &alts[a.0].view, a.2);
        let same_b = is_same_master(&pri.view, &alts[b.0].view, b.2);
        let pass_a =
            evaluate_replacement(&pri.view, &alts[a.0].view, same_a, opts.margin).is_some();
        let pass_b =
            evaluate_replacement(&pri.view, &alts[b.0].view, same_b, opts.margin).is_some();
        pass_b
            .cmp(&pass_a)
            .then_with(|| candidate_quality_key(&alts[b.0]).cmp(&candidate_quality_key(&alts[a.0])))
            .then_with(|| b.1.unwrap_or(0.0).total_cmp(&a.1.unwrap_or(0.0)))
    });
    filtered
}

/// H3: Verify MBID/ISRC candidates against duration (<= 10 s) and Chromaprint similarity (when
/// both fingerprints exist). Returns `(verified, demoted_tag_only)`.
fn partition_id_candidates(
    pri: &PreparedTrack,
    cands: &[usize],
    alts: &[PreparedTrack],
    opts: &CompareOptions,
) -> (
    Vec<(usize, Option<f64>, isize)>,
    Vec<(usize, Option<f64>, isize)>,
) {
    let mut verified = Vec::new();
    let mut demoted = Vec::new();
    for &idx in cands {
        let cand = &alts[idx];
        let dur_ok = (pri.view.file.duration_s - cand.view.file.duration_s).abs() <= 10.0;
        if pri.fp_u32.len() >= 8 && cand.fp_u32.len() >= 8 {
            let (sim, shift) = chromaprint_similarity_with_shift(&pri.fp_u32, &cand.fp_u32);
            if dur_ok && sim >= opts.min_fp_similarity {
                verified.push((idx, Some(sim), shift));
            } else {
                demoted.push((idx, Some(sim), shift));
            }
        } else if dur_ok {
            verified.push((idx, None, 0));
        } else {
            demoted.push((idx, None, 0));
        }
    }
    (verified, demoted)
}

fn pick_best_demoted(
    demoted: &[(usize, Option<f64>, isize)],
    alts: &[PreparedTrack],
) -> Option<(usize, Option<f64>, isize)> {
    demoted.iter().copied().max_by(|a, b| {
        a.1.unwrap_or(0.0)
            .total_cmp(&b.1.unwrap_or(0.0))
            .then_with(|| candidate_quality_key(&alts[a.0]).cmp(&candidate_quality_key(&alts[b.0])))
    })
}

const MAX_RANKED_CANDIDATES: usize = 8;

/// Find up to `MAX_RANKED_CANDIDATES` deduplicated matching alternative tracks for `pri`,
/// ordered across MBID, ISRC, Chromaprint, normalized-tag, and weak tag-only fallback tiers.
fn find_ranked_matches(
    pri: &PreparedTrack,
    index: &AlternativeIndex<'_>,
    opts: &CompareOptions,
) -> Vec<MatchResult> {
    let mut results: Vec<MatchResult> = Vec::new();
    let mut seen: HashSet<usize> = HashSet::new();
    let mut weak_tag_id_fallback: Option<MatchResult> = None;

    fn push_unique(results: &mut Vec<MatchResult>, seen: &mut HashSet<usize>, item: MatchResult) {
        if results.len() < MAX_RANKED_CANDIDATES && seen.insert(item.cand_idx) {
            results.push(item);
        }
    }

    // 1. Exact MusicBrainz Recording ID match, verified against audio & duration (H3 + H4 + M21)
    if let Some(mbid) = pri.mbid.as_deref() {
        if let Some(cands) = index.by_mbid.get(mbid) {
            let (verified, demoted) = partition_id_candidates(pri, cands, index.alts, opts);
            for (idx, _sim, shift) in rank_candidates(pri, &verified, index.alts, opts) {
                push_unique(
                    &mut results,
                    &mut seen,
                    MatchResult {
                        cand_idx: idx,
                        method: "mbid",
                        confidence: 1.0,
                        shift_frames: shift,
                        can_recommend: true,
                    },
                );
            }
            if weak_tag_id_fallback.is_none() {
                if let Some((idx, _sim, shift)) = pick_best_demoted(&demoted, index.alts) {
                    weak_tag_id_fallback = Some(MatchResult {
                        cand_idx: idx,
                        method: "mbid_tag_only",
                        confidence: 0.40,
                        shift_frames: shift,
                        can_recommend: false,
                    });
                }
            }
        }
    }

    // 2. Exact ISRC match, verified against audio & duration (H3 + H4 + M21)
    if results.len() < MAX_RANKED_CANDIDATES {
        if let Some(isrc) = pri.isrc.as_deref() {
            if let Some(cands) = index.by_isrc.get(isrc) {
                let (verified, demoted) = partition_id_candidates(pri, cands, index.alts, opts);
                for (idx, _sim, shift) in rank_candidates(pri, &verified, index.alts, opts) {
                    push_unique(
                        &mut results,
                        &mut seen,
                        MatchResult {
                            cand_idx: idx,
                            method: "isrc",
                            confidence: 0.98,
                            shift_frames: shift,
                            can_recommend: true,
                        },
                    );
                }
                if weak_tag_id_fallback.is_none() {
                    if let Some((idx, _sim, shift)) = pick_best_demoted(&demoted, index.alts) {
                        weak_tag_id_fallback = Some(MatchResult {
                            cand_idx: idx,
                            method: "isrc_tag_only",
                            confidence: 0.40,
                            shift_frames: shift,
                            can_recommend: false,
                        });
                    }
                }
            }
        }
    }

    // 3. Chromaprint audio fingerprint match (duration-bucketed ±10 s; H4 + M10 + M21)
    if results.len() < MAX_RANKED_CANDIDATES && pri.fp_u32.len() >= 8 {
        let base_bucket = duration_bucket(pri.view.file.duration_s);
        let mut matched_cands: Vec<(usize, Option<f64>, isize)> = Vec::new();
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
                    matched_cands.push((idx, Some(sim), shift));
                }
            }
        }
        for (idx, sim_opt, shift) in rank_candidates(pri, &matched_cands, index.alts, opts) {
            push_unique(
                &mut results,
                &mut seen,
                MatchResult {
                    cand_idx: idx,
                    method: "chromaprint",
                    confidence: sim_opt.unwrap_or(opts.min_fp_similarity),
                    shift_frames: shift,
                    can_recommend: true,
                },
            );
        }
    }

    // 4. Normalized artist + title + duration ±2.0 s fallback ONLY when at least one track lacks
    // a usable fingerprint (M21: still guard-aware).
    if results.len() < MAX_RANKED_CANDIDATES
        && !pri.norm_title.is_empty()
        && !pri.norm_artist.is_empty()
    {
        if let Some(cands) = index.by_norm_title.get(pri.norm_title.as_str()) {
            let eligible: Vec<(usize, Option<f64>, isize)> = cands
                .iter()
                .copied()
                .filter(|&idx| {
                    let cand = &index.alts[idx];
                    let fp_unavailable = pri.fp_u32.len() < 8 || cand.fp_u32.len() < 8;
                    if !fp_unavailable {
                        return false;
                    }
                    let dur_ok =
                        (pri.view.file.duration_s - cand.view.file.duration_s).abs() <= 2.0;
                    let artist_ok = pri.norm_artist == cand.norm_artist;
                    dur_ok && artist_ok
                })
                .map(|idx| (idx, None, 0))
                .collect();
            for (idx, _, _) in rank_candidates(pri, &eligible, index.alts, opts) {
                push_unique(
                    &mut results,
                    &mut seen,
                    MatchResult {
                        cand_idx: idx,
                        method: "normalized_tags",
                        confidence: 0.80,
                        shift_frames: 0,
                        can_recommend: true,
                    },
                );
            }
        }
    }

    // 5. H3: If only a disagreeing MBID/ISRC tag match existed and no audio match was found,
    // return the demoted tag-only match (can_recommend = false).
    if results.is_empty() {
        if let Some(weak) = weak_tag_id_fallback {
            results.push(weak);
        }
    }

    results
}

/// Find the single best matching alternative track for `pri`.
#[cfg(test)]
fn find_best_match(
    pri: &PreparedTrack,
    index: &AlternativeIndex<'_>,
    opts: &CompareOptions,
) -> Option<MatchResult> {
    find_ranked_matches(pri, index, opts).into_iter().next()
}

fn match_method_rank(method: &str) -> u8 {
    match method {
        "mbid" => 4,
        "isrc" => 3,
        "chromaprint" => 2,
        "normalized_tags" => 1,
        _ => 0,
    }
}

/// Assign matched alternative tracks one-to-one within each primary album directory so two
/// tracks on the same album cannot claim the same alternative file, while duplicate copies in
/// different primary albums may still match the same pristine alternative.
fn assign_one_to_one_per_album(
    primaries: &[PreparedTrack],
    ranked: Vec<Vec<MatchResult>>,
) -> Vec<Option<MatchResult>> {
    let mut assigned: Vec<Option<MatchResult>> = vec![None; primaries.len()];
    let mut by_album: BTreeMap<(i64, &str), Vec<usize>> = BTreeMap::new();
    for (idx, pri) in primaries.iter().enumerate() {
        by_album
            .entry((pri.view.file.root_id, pri.album_dir.as_str()))
            .or_default()
            .push(idx);
    }

    for pri_indices in by_album.into_values() {
        let mut edges: Vec<(usize, usize, &MatchResult)> = Vec::new();
        for &pri_idx in &pri_indices {
            for (rank_idx, m) in ranked[pri_idx].iter().enumerate() {
                edges.push((pri_idx, rank_idx, m));
            }
        }
        edges.sort_by(|a, b| {
            b.2.can_recommend
                .cmp(&a.2.can_recommend)
                .then_with(|| match_method_rank(b.2.method).cmp(&match_method_rank(a.2.method)))
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| b.2.confidence.total_cmp(&a.2.confidence))
                .then_with(|| {
                    primaries[a.0]
                        .view
                        .file
                        .id
                        .cmp(&primaries[b.0].view.file.id)
                })
        });

        let mut claimed_pri: HashSet<usize> = HashSet::new();
        let mut claimed_cand: HashSet<usize> = HashSet::new();
        for (pri_idx, _rank_idx, m) in edges {
            if !claimed_pri.contains(&pri_idx) && !claimed_cand.contains(&m.cand_idx) {
                claimed_pri.insert(pri_idx);
                claimed_cand.insert(m.cand_idx);
                assigned[pri_idx] = Some(m.clone());
            }
        }
    }

    assigned
}

/// H5: Returns true when `hard_gate` contains a broken-audio/playback gate that does not set
/// `source_authenticity` to 0 (corrupt file, DTS/IEC noise in PCM, polarity inversion, silent channel).
fn has_non_auth_hard_gate(hard_gate: &str) -> bool {
    hard_gate.split(',').map(str::trim).any(|g| {
        matches!(
            g,
            "integrity_error"
                | "dts_bitstream"
                | "iec61937_bitstream"
                | "polarity_inverted"
                | "silent_channel"
        )
    })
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

/// Better-replacement rule:
/// - Candidate has NO hard-gate hits
/// - `score(candidate) >= score(current) + margin` (or current hits a hard gate and `delta > 0.0`)
/// - Candidate is ALWAYS checked for DR protection: not worse in DR by > 1.0 dB (when current decoded cleanly)
/// - Candidate is checked for Source Authenticity protection unless current is hard-gated by a
///   non-authenticity playback/integrity defect (H5: corrupt, DTS/IEC, polarity-inverted, silent channel)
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

    // Always protect dynamics — never let a brickwalled, missing-DR, or NaN-DR candidate beat a
    // healthy dynamic track, even when rescuing an MQA or lossy hard-gated file.
    if current.file.status == "ok" {
        if let Some(&dr_cur) = current.metrics.get("dr") {
            if dr_cur.is_finite() {
                match candidate.metrics.get("dr").copied() {
                    Some(dr_cand) if dr_cand.is_finite() && dr_cand >= dr_cur - 1.0 => {}
                    _ => return None,
                }
            }
        }
    }

    // H5: Protect source authenticity on normal replacements (and authenticity-gated tracks, whose
    // source_authenticity is 0.0), while allowing non-gated alternatives with minor authenticity
    // deductions (e.g. mqa_tag_only, fake_24bit, lossy_inconclusive) to rescue hard-gated broken
    // primaries (integrity_error, dts_bitstream, iec61937_bitstream, polarity_inverted, silent_channel).
    let broken_playback_gate = cur_score
        .hard_gate
        .as_deref()
        .is_some_and(has_non_auth_hard_gate);
    if !broken_playback_gate
        && cand_score.dims.source_authenticity + 0.1 < cur_score.dims.source_authenticity
    {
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
    use mqa_detector_core::scoring::DimensionScores;
    use mqa_detector_core::types::QualityGrade;
    use mqa_detector_db::models::{FileRecord, StoredScore};

    fn make_view(id: i64, score: f64, hard_gate: Option<&str>, dr: f64, auth: f64) -> FullFileView {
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

    fn make_prepared(
        id: i64,
        score: f64,
        hard_gate: Option<&str>,
        dr: f64,
        auth: f64,
        duration_s: f64,
        isrc: Option<&str>,
        fp_u32: Vec<u32>,
    ) -> PreparedTrack {
        let mut view = make_view(id, score, hard_gate, dr, auth);
        view.file.duration_s = duration_s;
        PreparedTrack {
            view,
            mbid: None,
            isrc: isrc.map(str::to_string),
            norm_artist: "artist".into(),
            norm_title: "title".into(),
            album_dir: "Artist/Album".into(),
            fp_u32,
        }
    }

    /// Build a deterministic fingerprint of `len` words, flipping `flip_bits_per_word` bits from `base`.
    fn make_fp_with_bit_diff(base: &[u32], flip_bits_per_word: u32) -> Vec<u32> {
        let mask = if flip_bits_per_word == 0 {
            0
        } else if flip_bits_per_word >= 32 {
            u32::MAX
        } else {
            (1u32 << flip_bits_per_word) - 1
        };
        base.iter().map(|&w| w ^ mask).collect()
    }

    #[test]
    fn h3_reused_isrc_disagreeing_audio_demotes_and_cannot_recommend() {
        let base_fp: Vec<u32> = (0..32u32)
            .map(|i| 0xA5A5_1234u32.wrapping_mul(i + 1))
            .collect();
        let diff_fp: Vec<u32> = base_fp.iter().map(|&w| w ^ 0xFFFF_0000).collect(); // 0.50 sim

        let pri = make_prepared(
            1,
            60.0,
            None,
            10.0,
            30.0,
            200.0,
            Some("USABC2000001"),
            base_fp.clone(),
        );
        // Different live recording reusing the same ISRC, higher score
        let alt_wrong_isrc = make_prepared(
            2,
            95.0,
            None,
            12.0,
            30.0,
            200.0,
            Some("USABC2000001"),
            diff_fp.clone(),
        );
        let alts = vec![alt_wrong_isrc.clone()];
        let idx = AlternativeIndex::build(&alts);
        let opts = CompareOptions::default();

        let m = find_best_match(&pri, &idx, &opts).expect("weak tag-id match should be recorded");
        assert_eq!(m.method, "isrc_tag_only");
        assert!(
            !m.can_recommend,
            "H3: disagreeing ISRC match must NOT be allowed to recommend"
        );

        // Also check duration mismatch (>10 s) without fingerprints
        let pri_nofp = make_prepared(
            3,
            60.0,
            None,
            10.0,
            30.0,
            180.0,
            Some("USABC2000002"),
            vec![],
        );
        let alt_long = make_prepared(
            4,
            95.0,
            None,
            12.0,
            30.0,
            310.0,
            Some("USABC2000002"),
            vec![],
        );
        let alts2 = vec![alt_long];
        let idx2 = AlternativeIndex::build(&alts2);
        let m2 = find_best_match(&pri_nofp, &idx2, &opts).unwrap();
        assert_eq!(m2.method, "isrc_tag_only");
        assert!(
            !m2.can_recommend,
            "H3: >10s duration mismatch must demote ISRC match"
        );

        // When a real audio match exists alongside a mis-tagged ISRC, Chromaprint must find the real match!
        let alt_real_audio = make_prepared(5, 85.0, None, 12.0, 30.0, 200.0, None, base_fp);
        let alts3 = vec![alt_wrong_isrc, alt_real_audio];
        let idx3 = AlternativeIndex::build(&alts3);
        let m3 = find_best_match(&pri, &idx3, &opts).unwrap();
        assert_eq!(m3.cand_idx, 1);
        assert_eq!(m3.method, "chromaprint");
        assert!(m3.can_recommend);
    }

    #[test]
    fn h4_and_m21_similarity_band_beats_remix_and_guard_passing_second_best_wins() {
        let base_fp: Vec<u32> = (0..32u32)
            .map(|i| 0x1357_9BDFu32.wrapping_mul(i + 3))
            .collect();
        let fp_sim_97 = make_fp_with_bit_diff(&base_fp, 1); // 31/32 = 0.96875
        let fp_sim_94 = make_fp_with_bit_diff(&base_fp, 2); // 30/32 = 0.9375
        let fp_sim_84 = make_fp_with_bit_diff(&base_fp, 5); // 27/32 = 0.84375

        let opts = CompareOptions::default();

        // H4: True match (sim 0.97, score 70) MUST beat remix (sim 0.84, score 92).
        let pri = make_prepared(1, 55.0, None, 10.0, 30.0, 200.0, None, base_fp.clone());
        let alt_true = make_prepared(2, 70.0, None, 10.0, 30.0, 200.0, None, fp_sim_97.clone());
        let alt_remix = make_prepared(3, 92.0, None, 12.0, 30.0, 200.0, None, fp_sim_84);
        let alts = vec![alt_true, alt_remix];
        let idx = AlternativeIndex::build(&alts);
        let m = find_best_match(&pri, &idx, &opts).unwrap();
        assert_eq!(
            m.cand_idx, 0,
            "H4: true match (sim 0.97) must not lose to lower-similarity remix (sim 0.84)"
        );

        // M21: Both candidates are inside similarity band (>= 0.90), but candidate 0 (score 92, DR 6)
        // fails the DR guard against DR 12 primary, while candidate 1 (score 85, DR 12) passes!
        let pri_dyn = make_prepared(10, 65.0, None, 12.0, 30.0, 200.0, None, base_fp);
        let alt_crushed = make_prepared(11, 92.0, None, 6.0, 30.0, 200.0, None, fp_sim_97);
        let alt_dynamic = make_prepared(12, 85.0, None, 12.0, 30.0, 200.0, None, fp_sim_94);
        let alts_m21 = vec![alt_crushed, alt_dynamic];
        let idx_m21 = AlternativeIndex::build(&alts_m21);
        let m21 = find_best_match(&pri_dyn, &idx_m21, &opts).unwrap();
        assert_eq!(
            m21.cand_idx, 1,
            "M21: failing higher-score candidate must not hide guard-passing second-best"
        );
    }

    #[test]
    fn h5_broken_hard_gated_primaries_can_be_rescued_despite_minor_auth_deduction() {
        for gate in [
            "integrity_error",
            "dts_bitstream",
            "iec61937_bitstream",
            "polarity_inverted",
            "silent_channel",
        ] {
            let broken = make_view(1, 39.9, Some(gate), 11.0, 30.0);
            // Clean alternative with fake_24bit (auth 24) or mqa_tag_only (auth 27) or lossy_inconclusive (auth 20)
            let alt_fake24 = make_view(2, 82.0, None, 11.0, 24.0);
            let alt_mqa_tag = make_view(3, 86.0, None, 11.0, 27.0);
            assert!(
                evaluate_replacement(&broken, &alt_fake24, Some(true), 8.0).is_some(),
                "H5: {gate} primary must be rescuable by clean fake_24bit alternative"
            );
            assert!(
                evaluate_replacement(&broken, &alt_mqa_tag, Some(true), 8.0).is_some(),
                "H5: {gate} primary must be rescuable by clean mqa_tag_only alternative"
            );
        }

        // Non-gated healthy primary (auth 30) MUST STILL reject lower-authenticity candidate (auth 24).
        let healthy = make_view(10, 70.0, None, 11.0, 30.0);
        let alt_fake24 = make_view(11, 85.0, None, 11.0, 24.0);
        assert!(
            evaluate_replacement(&healthy, &alt_fake24, Some(true), 8.0).is_none(),
            "H5: non-gated primary must still enforce source_authenticity non-regression"
        );
    }

    #[test]
    fn m22_disc_subfolder_normalization_album_consistency_and_regression_guard() {
        // Disc subfolders collapse to one album key, while distinct volumes do not.
        assert_eq!(
            normalize_album_dir("Artist/The Wall/Disc 1/01.flac"),
            "Artist/The Wall"
        );
        assert_eq!(
            normalize_album_dir("Artist/The Wall/CD 02/05.flac"),
            "Artist/The Wall"
        );
        assert_eq!(
            normalize_album_dir("Artist/The Wall/Disk 1 of 2/01.flac"),
            "Artist/The Wall"
        );
        assert_eq!(
            normalize_album_dir("Artist/Greatest Hits Vol 1/01.flac"),
            "Artist/Greatest Hits Vol 1"
        );

        let mk_track = |pri_id: i64,
                        cand_album: &str,
                        raw_delta: f64,
                        imp: Option<f64>,
                        dr_delta: Option<f64>| {
            MatchedAlbumTrack {
                pri_id,
                cand_id: pri_id + 100,
                cand_album_key: (2, cand_album.to_string()),
                raw_delta,
                improved_delta: imp,
                dr_delta,
                auth_delta: Some(0.0),
                cand_has_hard_gate: false,
                pri_has_non_auth_gate: false,
                same_master: Some(true),
            }
        };

        // Case 1: 3 tracks improve, 1 non-improved matched track regresses by -6 pts -> NO album rec!
        let mut stats_reg = BTreeMap::new();
        stats_reg.insert(
            (1, "Artist/Album".to_string()),
            AlbumAcc {
                total: 4,
                matched_tracks: vec![
                    mk_track(1, "Alt/Album", 15.0, Some(15.0), Some(0.0)),
                    mk_track(2, "Alt/Album", 12.0, Some(12.0), Some(0.0)),
                    mk_track(3, "Alt/Album", 10.0, Some(10.0), Some(0.0)),
                    mk_track(4, "Alt/Album", -6.0, None, Some(-2.0)),
                ],
            },
        );
        let mut recs = Vec::new();
        let (full, partial) = build_album_recommendations(stats_reg, &mut recs);
        assert_eq!(
            (full, partial),
            (0, 0),
            "M22: regressed track must block album swap"
        );

        // Case 2: Mixed alternative albums (2 from AltA, 2 from AltB -> 50% < 80%) -> NO album rec!
        let mut stats_mix = BTreeMap::new();
        stats_mix.insert(
            (1, "Artist/Album".to_string()),
            AlbumAcc {
                total: 4,
                matched_tracks: vec![
                    mk_track(1, "Alt/AlbumA", 15.0, Some(15.0), Some(0.0)),
                    mk_track(2, "Alt/AlbumA", 12.0, Some(12.0), Some(0.0)),
                    mk_track(3, "Alt/CompB", 11.0, Some(11.0), Some(0.0)),
                    mk_track(4, "Alt/CompB", 10.0, Some(10.0), Some(0.0)),
                ],
            },
        );
        let (full2, partial2) = build_album_recommendations(stats_mix, &mut recs);
        assert_eq!(
            (full2, partial2),
            (0, 0),
            "M22: mixed alternative albums must not merge into album rec"
        );

        // Case 3: Clean consistent album (4/4 matched from Alt/Album, 3 improve, 1 neutral, 0 regress) -> full album rec!
        let mut stats_ok = BTreeMap::new();
        stats_ok.insert(
            (1, "Artist/Album".to_string()),
            AlbumAcc {
                total: 4,
                matched_tracks: vec![
                    mk_track(1, "Alt/Album", 15.0, Some(15.0), Some(0.0)),
                    mk_track(2, "Alt/Album", 12.0, Some(12.0), Some(0.0)),
                    mk_track(3, "Alt/Album", 10.0, Some(10.0), Some(0.0)),
                    mk_track(4, "Alt/Album", 0.0, None, Some(0.0)),
                ],
            },
        );
        let (full3, partial3) = build_album_recommendations(stats_ok, &mut recs);
        assert_eq!(
            (full3, partial3),
            (1, 0),
            "M22: consistent regression-free album must emit full album rec"
        );
        assert_eq!(recs.len(), 1);
        assert!(recs[0].album_level && !recs[0].partial_album);
    }

    #[test]
    fn dr_guard_rejects_nan_and_missing_dr_candidates() {
        let cur = make_view(1, 70.0, None, 12.0, 25.0);
        let cand_nan = make_view(2, 90.0, None, f64::NAN, 30.0);
        let mut cand_missing = make_view(3, 90.0, None, 12.0, 30.0);
        cand_missing.metrics.remove("dr");
        let cand_ok = make_view(4, 90.0, None, 11.5, 30.0);

        assert!(
            evaluate_replacement(&cur, &cand_nan, Some(false), 8.0).is_none(),
            "NaN dr_cand must be rejected by DR guard"
        );
        assert!(
            evaluate_replacement(&cur, &cand_missing, Some(false), 8.0).is_none(),
            "missing dr_cand must be rejected when current DR is finite"
        );
        assert!(
            evaluate_replacement(&cur, &cand_ok, Some(false), 8.0).is_some(),
            "valid candidate within 1.0 dB DR must pass"
        );
    }

    #[test]
    fn one_to_one_per_album_prevents_same_album_collision_but_allows_cross_album() {
        let mk_pri = |id: i64, album_dir: &str| PreparedTrack {
            view: make_view(id, 70.0, None, 10.0, 25.0),
            mbid: None,
            isrc: None,
            norm_artist: "artist".into(),
            norm_title: format!("t{id}"),
            album_dir: album_dir.into(),
            fp_u32: Vec::new(),
        };
        let primaries = vec![
            mk_pri(1, "Artist/AlbumA"),
            mk_pri(2, "Artist/AlbumA"),
            mk_pri(3, "Artist/AlbumB"),
        ];
        let mk_m = |cand_idx: usize, conf: f64| MatchResult {
            cand_idx,
            method: "chromaprint",
            confidence: conf,
            shift_frames: 0,
            can_recommend: true,
        };
        let ranked = vec![
            vec![mk_m(0, 0.90), mk_m(1, 0.85)], // weaker match in AlbumA -> falls back to alt 1
            vec![mk_m(0, 0.97), mk_m(1, 0.82)], // stronger match in AlbumA -> claims alt 0
            vec![mk_m(0, 0.95)],                // different album AlbumB -> may also claim alt 0
        ];
        let assigned = assign_one_to_one_per_album(&primaries, ranked);
        assert_eq!(assigned[0].as_ref().unwrap().cand_idx, 1);
        assert_eq!(assigned[1].as_ref().unwrap().cand_idx, 0);
        assert_eq!(assigned[2].as_ref().unwrap().cand_idx, 0);
    }
}
