// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Library-wide statistical summary engine (shared by `mqa-detector stats` and MCP `stats`):
//! format distributions, grade/score quantiles, dynamics/loudness/stereo metric percentiles,
//! detector positive/inconclusive/negative hit rates with sample tracks, and top/bottom tracks.

use std::collections::{BTreeMap, HashMap};

use mqa_detector_core::types::{DetectorVerdict, QualityGrade};
use mqa_detector_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION, RANKING_VERSION};
use rusqlite::params_from_iter;
use rusqlite::types::Value as SqlValue;
use serde::Serialize;

use crate::Database;
use crate::models::RootRole;

#[derive(Debug, Clone, Serialize)]
pub struct DistributionStats {
    pub count: usize,
    pub min: f64,
    pub p10: f64,
    pub p25: f64,
    pub median: f64,
    pub mean: f64,
    pub p75: f64,
    pub p90: f64,
    pub max: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct FormatBucket {
    pub format: String,
    pub count: usize,
    pub pct: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DetectorHitSummary {
    pub detector: String,
    pub positive: usize,
    pub positive_pct: f64,
    pub inconclusive: usize,
    pub inconclusive_pct: f64,
    pub negative: usize,
    pub sample_positives: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TrackHighlight {
    pub rel_path: String,
    pub format: String,
    pub dr: Option<f64>,
    pub lufs_i: Option<f64>,
    pub score: f64,
    pub grade: String,
    pub explanation: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LibraryStats {
    pub total_files: usize,
    pub ok_files: usize,
    pub error_files: usize,
    pub scored_files: usize,
    pub stale_code_files: usize,
    pub total_duration_hours: f64,
    pub avg_duration_s: f64,
    pub total_size_gib: f64,
    pub oldest_analyzed_at: Option<String>,
    pub newest_analyzed_at: Option<String>,
    pub current_code_checksum: String,
    pub current_detector_version: u32,
    pub formats: Vec<FormatBucket>,
    pub grade_counts: BTreeMap<String, usize>,
    pub hard_gate_counts: BTreeMap<String, usize>,
    pub score_stats: Option<DistributionStats>,
    pub metric_stats: BTreeMap<String, DistributionStats>,
    pub detector_hits: Vec<DetectorHitSummary>,
    pub worst_tracks: Vec<TrackHighlight>,
    pub best_tracks: Vec<TrackHighlight>,
}

const SUMMARY_METRICS: &[&str] = &[
    "dr",
    "lufs_i",
    "lra",
    "plr",
    "true_peak_dbtp",
    "sample_peak_dbfs",
    "crest_factor_db",
    "clipped_pct",
    "limiter_pct_01db",
    "corr_mean",
    "side_mid_db",
    "lr_balance_db",
    "effective_bandwidth_hz",
    "effective_bits",
];

pub fn compute_library_stats(
    db: &Database,
    role_filter: Option<RootRole>,
    top_n: usize,
) -> Result<LibraryStats, String> {
    let mut total_files = 0usize;
    let mut ok_files = 0usize;
    let mut error_files = 0usize;
    let mut stale_code_files = 0usize;
    let mut total_duration_s = 0.0f64;
    let mut total_size_bytes = 0u64;
    let mut oldest_ts: Option<String> = None;
    let mut newest_ts: Option<String> = None;

    let mut fmt_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut grade_counts: BTreeMap<String, usize> = BTreeMap::new();
    for g in ["A", "B", "C", "D", "F"] {
        grade_counts.insert(g.to_string(), 0);
    }
    let mut hard_gate_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut scores_vec: Vec<f64> = Vec::new();
    let mut metric_values: BTreeMap<String, Vec<f64>> = BTreeMap::new();

    // detector -> (pos, inc, neg, sample_paths)
    let mut det_map: BTreeMap<String, (usize, usize, usize, Vec<String>)> = BTreeMap::new();
    let mut scored_tracks: Vec<TrackHighlight> = Vec::new();
    let mut scored_idx_by_file_id: HashMap<i64, usize> = HashMap::new();

    // Query 1 (M19): Bulk files + roots + scores (never loads tags, detail_json, or fingerprints).
    {
        let mut sql = String::from(
            "SELECT f.id, f.rel_path, f.status, f.channels, f.bits_per_sample, f.sample_rate,
                    f.duration_s, f.size, f.analyzed_at, f.detector_version, f.code_checksum,
                    s.score, s.grade, s.hard_gate, s.explanation
             FROM files f
             JOIN roots r ON r.id = f.root_id
             LEFT JOIN scores s ON s.file_id = f.id AND s.ranking_version = ?",
        );
        let mut bind: Vec<SqlValue> = vec![SqlValue::Integer(i64::from(RANKING_VERSION))];
        if let Some(rf) = role_filter {
            sql.push_str(" WHERE r.role = ?");
            bind.push(SqlValue::Text(rf.as_str().to_string()));
        }
        sql.push_str(" ORDER BY r.role ASC, f.rel_path ASC, f.id ASC");

        let mut stmt = db
            .conn
            .prepare(&sql)
            .map_err(|e| format!("failed to prepare stats files query: {e}"))?;
        let rows = stmt
            .query_map(params_from_iter(bind), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)? as u8,
                    r.get::<_, i64>(4)? as u16,
                    r.get::<_, i64>(5)? as u32,
                    r.get::<_, f64>(6)?,
                    r.get::<_, i64>(7)? as u64,
                    r.get::<_, String>(8)?,
                    r.get::<_, u32>(9)?,
                    r.get::<_, String>(10)?,
                    r.get::<_, Option<f64>>(11)?,
                    r.get::<_, Option<String>>(12)?,
                    r.get::<_, Option<String>>(13)?,
                    r.get::<_, Option<String>>(14)?,
                ))
            })
            .map_err(|e| format!("failed to query stats files: {e}"))?;

        for row in rows {
            let (
                file_id,
                rel_path,
                status,
                channels,
                bits_per_sample,
                sample_rate,
                duration_s,
                size,
                analyzed_at,
                detector_version,
                code_checksum,
                score_opt,
                grade_opt,
                hard_gate_opt,
                explanation_opt,
            ) = row.map_err(|e| format!("failed to read stats file row: {e}"))?;

            total_files += 1;
            let is_ok = status == "ok";
            if is_ok {
                ok_files += 1;
                total_duration_s += duration_s;
            } else {
                error_files += 1;
            }
            if detector_version != DETECTOR_VERSION || code_checksum != CURRENT_CODE_CHECKSUM {
                stale_code_files += 1;
            }
            total_size_bytes = total_size_bytes.saturating_add(size);

            match &oldest_ts {
                None => oldest_ts = Some(analyzed_at.clone()),
                Some(cur) if analyzed_at < *cur => oldest_ts = Some(analyzed_at.clone()),
                _ => {}
            }
            match &newest_ts {
                None => newest_ts = Some(analyzed_at.clone()),
                Some(cur) if analyzed_at > *cur => newest_ts = Some(analyzed_at.clone()),
                _ => {}
            }

            let fmt_key = if is_ok {
                let k = format!(
                    "{}ch {}/{:.1}k",
                    channels,
                    bits_per_sample,
                    f64::from(sample_rate) / 1000.0
                );
                // Exclude failed (`0ch 0/0.0k`) files from format distribution buckets.
                *fmt_counts.entry(k.clone()).or_insert(0) += 1;
                k
            } else {
                "error".to_string()
            };

            if let Some(score) = score_opt {
                let grade_str = grade_opt
                    .as_deref()
                    .map(QualityGrade::from_str_lossy)
                    .unwrap_or(QualityGrade::F)
                    .as_str()
                    .to_string();
                *grade_counts.entry(grade_str.clone()).or_insert(0) += 1;
                scores_vec.push(score);
                if let Some(gates) = &hard_gate_opt {
                    for g in gates.split(',') {
                        let gt = g.trim();
                        if !gt.is_empty() {
                            *hard_gate_counts.entry(gt.to_string()).or_insert(0) += 1;
                        }
                    }
                }
                let idx = scored_tracks.len();
                scored_idx_by_file_id.insert(file_id, idx);
                scored_tracks.push(TrackHighlight {
                    rel_path,
                    format: fmt_key,
                    dr: None,
                    lufs_i: None,
                    score,
                    grade: grade_str,
                    explanation: explanation_opt.unwrap_or_default(),
                });
            }
        }
    }

    // Query 2 (M19): Bulk summary metrics across ok files.
    if ok_files > 0 {
        let metric_in = SUMMARY_METRICS
            .iter()
            .map(|m| format!("'{m}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut sql = format!(
            "SELECT m.file_id, m.name, m.value
             FROM metrics m
             JOIN files f ON f.id = m.file_id
             JOIN roots r ON r.id = f.root_id
             WHERE f.status = 'ok' AND m.name IN ({metric_in})"
        );
        let mut bind: Vec<SqlValue> = Vec::new();
        if let Some(rf) = role_filter {
            sql.push_str(" AND r.role = ?");
            bind.push(SqlValue::Text(rf.as_str().to_string()));
        }

        let mut stmt = db
            .conn
            .prepare(&sql)
            .map_err(|e| format!("failed to prepare stats metrics query: {e}"))?;
        let rows = stmt
            .query_map(params_from_iter(bind), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, f64>(2)?,
                ))
            })
            .map_err(|e| format!("failed to query stats metrics: {e}"))?;

        for row in rows {
            let (fid, mname, val) =
                row.map_err(|e| format!("failed to read stats metric row: {e}"))?;
            if val.is_finite() {
                metric_values.entry(mname.clone()).or_default().push(val);
            }
            if let Some(&idx) = scored_idx_by_file_id.get(&fid) {
                if mname == "dr" {
                    scored_tracks[idx].dr = Some(val);
                } else if mname == "lufs_i" {
                    scored_tracks[idx].lufs_i = Some(val);
                }
            }
        }
    }

    // Query 3 (M19): Bulk detections summary (ordered deterministically for sample_positives).
    if total_files > 0 {
        let mut sql = String::from(
            "SELECT d.detector, d.verdict, f.rel_path
             FROM detections d
             JOIN files f ON f.id = d.file_id
             JOIN roots r ON r.id = f.root_id",
        );
        let mut bind: Vec<SqlValue> = Vec::new();
        if let Some(rf) = role_filter {
            sql.push_str(" WHERE r.role = ?");
            bind.push(SqlValue::Text(rf.as_str().to_string()));
        }
        sql.push_str(" ORDER BY r.role ASC, f.rel_path ASC, f.id ASC");

        let mut stmt = db
            .conn
            .prepare(&sql)
            .map_err(|e| format!("failed to prepare stats detections query: {e}"))?;
        let rows = stmt
            .query_map(params_from_iter(bind), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| format!("failed to query stats detections: {e}"))?;

        for row in rows {
            let (detector, verdict_str, rel_path) =
                row.map_err(|e| format!("failed to read stats detection row: {e}"))?;
            let entry = det_map
                .entry(detector)
                .or_insert_with(|| (0, 0, 0, Vec::new()));
            match DetectorVerdict::from_str_lossy(&verdict_str) {
                DetectorVerdict::Positive => {
                    entry.0 += 1;
                    if entry.3.len() < 3 {
                        entry.3.push(rel_path);
                    }
                }
                DetectorVerdict::Inconclusive => entry.1 += 1,
                DetectorVerdict::Negative => entry.2 += 1,
            }
        }
    }

    let scored_files = scores_vec.len();
    let fmt_denom = ok_files.max(1) as f64;
    let mut formats: Vec<FormatBucket> = fmt_counts
        .into_iter()
        .map(|(format, count)| FormatBucket {
            format,
            count,
            pct: round1(100.0 * (count as f64) / fmt_denom),
        })
        .collect();
    formats.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.format.cmp(&b.format)));

    let score_stats = summarize_distribution(&mut scores_vec);

    let mut metric_stats = BTreeMap::new();
    for &mname in SUMMARY_METRICS {
        if let Some(mut vals) = metric_values.remove(mname) {
            if let Some(dist) = summarize_distribution(&mut vals) {
                metric_stats.insert(mname.to_string(), dist);
            }
        }
    }

    let mut detector_hits: Vec<DetectorHitSummary> = det_map
        .into_iter()
        .map(|(detector, (pos, inc, neg, sample_positives))| {
            let d_tot = (pos + inc + neg).max(1) as f64;
            DetectorHitSummary {
                detector,
                positive: pos,
                positive_pct: round1(100.0 * (pos as f64) / d_tot),
                inconclusive: inc,
                inconclusive_pct: round1(100.0 * (inc as f64) / d_tot),
                negative: neg,
                sample_positives,
            }
        })
        .collect();
    detector_hits.sort_by(|a, b| {
        b.positive
            .cmp(&a.positive)
            .then_with(|| b.inconclusive.cmp(&a.inconclusive))
            .then_with(|| a.detector.cmp(&b.detector))
    });

    // Sort worst first: Grade F first, then lowest score
    scored_tracks.sort_by(|a, b| {
        let ga = QualityGrade::from_str_lossy(&a.grade);
        let gb = QualityGrade::from_str_lossy(&b.grade);
        gb.cmp(&ga)
            .then_with(|| a.score.total_cmp(&b.score))
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    let worst_tracks = scored_tracks.iter().take(top_n).cloned().collect();

    // Best tracks: Grade A first, highest score (honoring `top_n`)
    let mut best_sorted = scored_tracks;
    best_sorted.sort_by(|a, b| {
        let ga = QualityGrade::from_str_lossy(&a.grade);
        let gb = QualityGrade::from_str_lossy(&b.grade);
        ga.cmp(&gb)
            .then_with(|| b.score.total_cmp(&a.score))
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    let best_tracks = best_sorted.into_iter().take(top_n).collect();

    Ok(LibraryStats {
        total_files,
        ok_files,
        error_files,
        scored_files,
        stale_code_files,
        total_duration_hours: round2(total_duration_s / 3600.0),
        avg_duration_s: if ok_files > 0 {
            round1(total_duration_s / (ok_files as f64))
        } else {
            0.0
        },
        total_size_gib: round2((total_size_bytes as f64) / (1024.0 * 1024.0 * 1024.0)),
        oldest_analyzed_at: oldest_ts,
        newest_analyzed_at: newest_ts,
        current_code_checksum: CURRENT_CODE_CHECKSUM.to_string(),
        current_detector_version: DETECTOR_VERSION,
        formats,
        grade_counts,
        hard_gate_counts,
        score_stats,
        metric_stats,
        detector_hits,
        worst_tracks,
        best_tracks,
    })
}

pub fn render_stats_text(s: &LibraryStats) -> String {
    let mut out = String::new();
    out.push_str("=== MQA Detector Statistical Summary ===\n");
    out.push_str(&format!(
        "Tracks:            {} total ({} ok, {} errors, {} scored, {} stale code)\n",
        s.total_files, s.ok_files, s.error_files, s.scored_files, s.stale_code_files
    ));
    out.push_str(&format!(
        "Audio / Size:      {:.2} hours (avg {:.1} s/ok track) | {:.2} GiB\n",
        s.total_duration_hours, s.avg_duration_s, s.total_size_gib
    ));
    out.push_str(&format!(
        "Code Checksum:     {} (detector v{})\n",
        &s.current_code_checksum[..s.current_code_checksum.len().min(16)],
        s.current_detector_version
    ));
    if let (Some(o), Some(n)) = (&s.oldest_analyzed_at, &s.newest_analyzed_at) {
        out.push_str(&format!("Analyzed Window:   {o} .. {n}\n"));
    }

    if s.total_files == 0 {
        out.push_str("\n(no tracks in database)\n");
        return out;
    }

    // Grades (computed over `scored_files` so `--no-rank` doesn't distort grade shares)
    out.push_str("\n--- Quality Grades ---\n");
    if s.scored_files == 0 {
        out.push_str("  (no scored tracks — run `mqa-detector rank`)\n");
    } else {
        let denom = s.scored_files.max(1) as f64;
        for g in ["A", "B", "C", "D", "F"] {
            let c = s.grade_counts.get(g).copied().unwrap_or(0);
            let pct = 100.0 * (c as f64) / denom;
            let bar = "#".repeat(((pct / 2.5).round() as usize).min(40));
            out.push_str(&format!("  Grade {g}: {:>5} ({:>5.1}%)  {bar}\n", c, pct));
        }
    }
    if let Some(sc) = &s.score_stats {
        out.push_str(&format!(
            "  Score:   min={:.1}  p10={:.1}  median={:.1}  mean={:.1}  p90={:.1}  max={:.1}\n",
            sc.min, sc.p10, sc.median, sc.mean, sc.p90, sc.max
        ));
    }
    if !s.hard_gate_counts.is_empty() {
        out.push_str("  Hard Gates:");
        for (gate, cnt) in &s.hard_gate_counts {
            out.push_str(&format!(
                "  {}={cnt}",
                crate::sanitize_terminal_single_line(gate)
            ));
        }
        out.push('\n');
    }

    // Formats
    out.push_str("\n--- Format Distribution ---\n");
    for f in &s.formats {
        out.push_str(&format!(
            "  {:<16} {:>5} ({:>5.1}%)\n",
            crate::sanitize_terminal_single_line(&f.format),
            f.count,
            f.pct
        ));
    }

    // Key metrics
    out.push_str("\n--- Metric Distributions ---\n");
    out.push_str(&format!(
        "  {:<22} {:>5} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8}\n",
        "METRIC", "N", "MIN", "P10", "MEDIAN", "MEAN", "P90", "MAX"
    ));
    for &mname in SUMMARY_METRICS {
        if let Some(d) = s.metric_stats.get(mname) {
            out.push_str(&format!(
                "  {:<22} {:>5} {:>8.2} {:>8.2} {:>8.2} {:>8.2} {:>8.2} {:>8.2}\n",
                mname, d.count, d.min, d.p10, d.median, d.mean, d.p90, d.max
            ));
        }
    }

    // Detector hits
    out.push_str("\n--- Detector Hit Rates ---\n");
    out.push_str(&format!(
        "  {:<22} {:>12} {:>14} {:>8}\n",
        "DETECTOR", "POSITIVE", "INCONCLUSIVE", "NEGATIVE"
    ));
    for d in &s.detector_hits {
        out.push_str(&format!(
            "  {:<22} {:>4} ({:>5.1}%) {:>5} ({:>5.1}%) {:>8}\n",
            crate::sanitize_terminal_single_line(&d.detector),
            d.positive,
            d.positive_pct,
            d.inconclusive,
            d.inconclusive_pct,
            d.negative
        ));
    }

    // Worst tracks
    if !s.worst_tracks.is_empty() {
        out.push_str("\n--- Lowest-Ranked / Flagged Tracks ---\n");
        for t in &s.worst_tracks {
            let dr_s =
                t.dr.map(|v| format!("DR{:>4.1}", v))
                    .unwrap_or_else(|| "DR   -".into());
            out.push_str(&format!(
                "  [{} {:>5.1}] {} {:<13} {}\n             -> {}\n",
                t.grade,
                t.score,
                dr_s,
                crate::sanitize_terminal_single_line(&t.format),
                crate::sanitize_terminal_single_line(&t.rel_path),
                crate::sanitize_terminal_single_line(&t.explanation)
            ));
        }
    }

    // Best tracks
    if !s.best_tracks.is_empty() {
        out.push_str("\n--- Highest-Ranked Tracks ---\n");
        for t in &s.best_tracks {
            let dr_s =
                t.dr.map(|v| format!("DR{:>4.1}", v))
                    .unwrap_or_else(|| "DR   -".into());
            out.push_str(&format!(
                "  [{} {:>5.1}] {} {:<13} {} ({})\n",
                t.grade,
                t.score,
                dr_s,
                crate::sanitize_terminal_single_line(&t.format),
                crate::sanitize_terminal_single_line(&t.rel_path),
                crate::sanitize_terminal_single_line(&t.explanation)
            ));
        }
    }

    out
}

fn summarize_distribution(vals: &mut [f64]) -> Option<DistributionStats> {
    if vals.is_empty() {
        return None;
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    let n = vals.len();
    let mean = vals.iter().sum::<f64>() / (n as f64);
    Some(DistributionStats {
        count: n,
        min: round2(vals[0]),
        p10: round2(percentile(vals, 0.10)),
        p25: round2(percentile(vals, 0.25)),
        median: round2(percentile(vals, 0.50)),
        mean: round2(mean),
        p75: round2(percentile(vals, 0.75)),
        p90: round2(percentile(vals, 0.90)),
        max: round2(vals[n - 1]),
    })
}

/// Standard R-7 linear-interpolated percentile (so median of `n=2` is `(a + b) / 2`).
fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let pos = (sorted.len() - 1) as f64 * p.clamp(0.0, 1.0);
    let lo = pos.floor() as usize;
    let hi = (lo + 1).min(sorted.len() - 1);
    let frac = pos - (lo as f64);
    sorted[lo] + frac * (sorted[hi] - sorted[lo])
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_uses_linear_interpolation_for_even_and_odd_sizes() {
        assert!((percentile(&[42.0], 0.50) - 42.0).abs() < 1e-12);
        assert!((percentile(&[10.0, 20.0], 0.50) - 15.0).abs() < 1e-12);
        assert!((percentile(&[10.0, 20.0, 30.0], 0.50) - 20.0).abs() < 1e-12);
        assert!((percentile(&[10.0, 20.0, 30.0, 40.0], 0.50) - 25.0).abs() < 1e-12);
        assert!((percentile(&[10.0, 20.0, 30.0, 40.0], 0.25) - 17.5).abs() < 1e-12);
        assert!((percentile(&[10.0, 20.0, 30.0, 40.0], 0.75) - 32.5).abs() < 1e-12);
    }
}
