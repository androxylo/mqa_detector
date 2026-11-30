// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Recording matching, same-master vs remaster classification, and track/album
//! replacement recommendation engine.

use std::collections::BTreeMap;
use std::path::Path;

use mqd_core::RANKING_VERSION;
use mqd_core::types::DetectorVerdict;
use mqd_db::Database;
use mqd_db::models::{FullFileView, RootRole};
use serde::{Deserialize, Serialize};

use crate::fingerprint::{chromaprint_similarity, decode_chromaprint_bytes, envelope_correlation};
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

/// Match tracks between `primary` and `alternative` roots (optionally filtered to specific root paths),
/// persist recording clusters and replacement recommendations in SQLite, and return summary counts.
pub fn run_comparison(
    db: &Database,
    primary_filter: Option<&str>,
    alternative_filter: Option<&str>,
    opts: &CompareOptions,
) -> Result<CompareSummary, String> {
    let all_files = db
        .list_all_files()
        .map_err(|e| format!("failed to list files: {e}"))?;

    let mut primaries = Vec::new();
    let mut alternatives = Vec::new();

    for f in all_files {
        let full_view = db
            .load_full_view(f, RANKING_VERSION)
            .map_err(|e| format!("failed to load file view: {e}"))?;

        let matches_role_or_path = |filter: Option<&str>, expected_role: RootRole| -> bool {
            if let Some(path_filter) = filter {
                let pf = path_filter.replace('\\', "/").to_ascii_lowercase();
                let rp = full_view.file.root_path.replace('\\', "/").to_ascii_lowercase();
                rp == pf || rp.ends_with(&pf)
            } else {
                full_view.file.root_role == expected_role
            }
        };

        let is_pri = matches_role_or_path(primary_filter, RootRole::Primary);
        let is_alt = !is_pri && matches_role_or_path(alternative_filter, RootRole::Alternative);
        if !is_pri && !is_alt {
            continue;
        }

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

        let prepared = PreparedTrack {
            view: full_view,
            mbid,
            isrc,
            norm_artist,
            norm_title,
            album_dir,
            fp_u32,
        };
        if is_pri {
            primaries.push(prepared);
        } else {
            alternatives.push(prepared);
        }
    }

    db.clear_comparisons(RANKING_VERSION)
        .map_err(|e| format!("failed to clear prior comparisons: {e}"))?;

    let mut matched_pairs = 0usize;
    let mut track_recs = 0usize;
    // Track per-album statistics: album_dir -> (total_tracks, matched_tracks, improved_rec_ids)
    let mut album_stats: BTreeMap<String, (usize, usize, Vec<(i64, i64, f64, bool, String)>)> =
        BTreeMap::new();

    for pri in &primaries {
        let entry = album_stats
            .entry(pri.album_dir.clone())
            .or_insert_with(|| (0, 0, Vec::new()));
        entry.0 += 1;

        let Some((cand, method, conf)) = find_best_match(pri, &alternatives, opts) else {
            continue;
        };
        matched_pairs += 1;
        entry.1 += 1;

        let same_master = is_same_master(&pri.view, &cand.view);
        let rec_id = db
            .insert_recording(
                pri.mbid.as_deref().or(cand.mbid.as_deref()),
                pri.isrc.as_deref().or(cand.isrc.as_deref()),
                &pri.norm_artist,
                &pri.norm_title,
            )
            .map_err(|e| format!("failed to insert recording: {e}"))?;
        let _ = db.insert_recording_member(rec_id, pri.view.file.id, "primary", 1.0, 0);
        let _ = db.insert_recording_member(
            rec_id,
            cand.view.file.id,
            method,
            conf,
            if same_master { 0 } else { 1 },
        );

        if let Some((delta, reason)) = evaluate_replacement(&pri.view, &cand.view, same_master, opts.margin) {
            entry.2.push((pri.view.file.id, cand.view.file.id, delta, same_master, reason.clone()));
            db.insert_recommendation(
                pri.view.file.id,
                cand.view.file.id,
                RANKING_VERSION,
                delta,
                same_master,
                &reason,
                false,
            )
            .map_err(|e| format!("failed to insert recommendation: {e}"))?;
            track_recs += 1;
        }
    }

    // Album-level recommendations: flag when >= 50% of matched tracks (and >= 2 tracks) improve.
    let mut album_recs = 0usize;
    for (album_dir, (total, matched, improved)) in album_stats {
        if improved.len() >= 2 && improved.len() * 2 >= matched.max(1) {
            if let Some((pri_id, cand_id, _, _, _)) = improved.first() {
                let avg_delta =
                    improved.iter().map(|x| x.2).sum::<f64>() / (improved.len() as f64);
                let all_same_master = improved.iter().all(|x| x.3);
                let reason = format!(
                    "Album '{}': {}/{} tracks improve (matched {}/{}, avg +{:.1} pts, {})",
                    if album_dir.is_empty() { "." } else { &album_dir },
                    improved.len(),
                    total,
                    matched,
                    total,
                    avg_delta,
                    if all_same_master { "same master" } else { "mixed/remaster" }
                );
                db.insert_recommendation(
                    *pri_id,
                    *cand_id,
                    RANKING_VERSION,
                    (avg_delta * 10.0).round() / 10.0,
                    all_same_master,
                    &reason,
                    true,
                )
                .map_err(|e| format!("failed to insert album recommendation: {e}"))?;
                album_recs += 1;
            }
        }
    }

    Ok(CompareSummary {
        primary_files: primaries.len(),
        alternative_files: alternatives.len(),
        matched_pairs,
        track_recommendations: track_recs,
        album_recommendations: album_recs,
    })
}

fn find_best_match<'a>(
    pri: &PreparedTrack,
    alts: &'a [PreparedTrack],
    opts: &CompareOptions,
) -> Option<(&'a PreparedTrack, &'static str, f64)> {
    // 1. Exact MusicBrainz Recording ID match
    if let Some(mbid) = &pri.mbid {
        if let Some(c) = alts.iter().find(|a| a.mbid.as_deref() == Some(mbid.as_str())) {
            return Some((c, "mbid", 1.0));
        }
    }

    // 2. Exact ISRC match
    if let Some(isrc) = &pri.isrc {
        if !isrc.is_empty() {
            if let Some(c) = alts.iter().find(|a| a.isrc.as_deref() == Some(isrc.as_str())) {
                return Some((c, "isrc", 0.98));
            }
        }
    }

    // 3. Chromaprint audio fingerprint match (duration within ±5 s to avoid unrelated lengths)
    if pri.fp_u32.len() >= 8 {
        let mut best_fp: Option<(&PreparedTrack, f64)> = None;
        for cand in alts {
            if cand.fp_u32.len() < 8 {
                continue;
            }
            if (pri.view.file.duration_s - cand.view.file.duration_s).abs() > 10.0 {
                continue;
            }
            let sim = chromaprint_similarity(&pri.fp_u32, &cand.fp_u32);
            if sim >= opts.min_fp_similarity {
                if best_fp.is_none_or(|(_, s)| sim > s) {
                    best_fp = Some((cand, sim));
                }
            }
        }
        if let Some((cand, sim)) = best_fp {
            return Some((cand, "chromaprint", sim));
        }
    }

    // 4. Normalized artist + title + duration ±2 s fallback
    if !pri.norm_title.is_empty() {
        for cand in alts {
            let dur_ok = (pri.view.file.duration_s - cand.view.file.duration_s).abs() <= 2.5;
            let title_ok = pri.norm_title == cand.norm_title;
            let artist_ok = pri.norm_artist.is_empty()
                || cand.norm_artist.is_empty()
                || pri.norm_artist == cand.norm_artist;
            if dur_ok && title_ok && artist_ok {
                return Some((cand, "normalized_tags", 0.80));
            }
        }
    }

    None
}

/// Same master vs different master/remaster: DR & LRA within ±1 and correlated 1 s envelope.
fn is_same_master(a: &FullFileView, b: &FullFileView) -> bool {
    let dr_diff = match (a.metrics.get("dr"), b.metrics.get("dr")) {
        (Some(&da), Some(&db)) => (da - db).abs(),
        _ => 0.0,
    };
    let lra_diff = match (a.metrics.get("lra"), b.metrics.get("lra")) {
        (Some(&la), Some(&lb)) => (la - lb).abs(),
        _ => 0.0,
    };
    if dr_diff > 1.2 || lra_diff > 1.5 {
        return false;
    }
    if let (Some(fa), Some(fb)) = (&a.fingerprint, &b.fingerprint) {
        if let Some(corr) = envelope_correlation(&fa.envelope_db, &fb.envelope_db) {
            return corr >= 0.88;
        }
    }
    dr_diff <= 1.0
}

/// Better-replacement rule:
/// - Candidate has NO hard-gate hits
/// - `score(candidate) >= score(current) + margin` (or current hits a hard gate and candidate does not)
/// - Candidate is not worse in DR by > 1.0 dB
/// - Candidate is not worse in Source Authenticity
fn evaluate_replacement(
    current: &FullFileView,
    candidate: &FullFileView,
    same_master: bool,
    margin: f64,
) -> Option<(f64, String)> {
    let cur_score = current.score.as_ref()?;
    let cand_score = candidate.score.as_ref()?;

    if cand_score.hard_gate.is_some() {
        return None;
    }

    let delta = cand_score.score - cur_score.score;
    let gate_rescue = cur_score.hard_gate.is_some();
    if !gate_rescue && delta < margin {
        return None;
    }

    // Protect dynamics: do not let a loud hi-res remaster beat a dynamic CD rip
    if let (Some(&dr_cur), Some(&dr_cand)) = (current.metrics.get("dr"), candidate.metrics.get("dr")) {
        if !gate_rescue && dr_cand < dr_cur - 1.0 {
            return None;
        }
    }

    // Protect source authenticity
    if !gate_rescue && cand_score.dims.source_authenticity + 0.1 < cur_score.dims.source_authenticity {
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

    let reason = format!(
        "current: {} ({:.1}) -> candidate: {} ({:.1}), {}",
        fmt_track(current),
        cur_score.score,
        fmt_track(candidate),
        cand_score.score,
        if same_master {
            "same master"
        } else {
            "different master"
        }
    );

    Some(((delta * 10.0).round() / 10.0, reason))
}
