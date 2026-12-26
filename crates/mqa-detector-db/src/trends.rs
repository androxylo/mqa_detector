// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Temporal quality trend analysis (`mqa-detector trends`):
//! Evaluates whether newer files (by OS file creation timestamp `file_created_at` or `mtime`)
//! score higher or lower than older files, reporting both track-level and directory-clustered
//! Spearman/Pearson correlations, OLS slopes, 95% bootstrap confidence intervals, per-bucket
//! cohort tables, and per-detector driver correlations.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use mqa_detector_core::RANKING_VERSION;
use mqa_detector_core::types::QualityGrade;
use rusqlite::params_from_iter;
use rusqlite::types::Value as SqlValue;
use serde::Serialize;

use crate::Database;
use crate::models::RootRole;
use crate::queries::format_unix_rfc3339;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DateAxis {
    Created,
    Modified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TimeBucket {
    Month,
    Quarter,
    Year,
}

#[derive(Debug, Clone, Serialize)]
pub struct DateCohortStats {
    pub bucket: String,
    pub count: usize,
    pub unique_dirs: usize,
    pub mean_score: f64,
    pub median_score: f64,
    pub grade_a_pct: f64,
    pub grade_f_pct: f64,
    pub median_dr: Option<f64>,
    pub mqa_pct: f64,
    pub lossy_pct: f64,
    pub fake_hires_pct: f64,
    pub iso_pct: f64,
    pub hires_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TrendMetricSummary {
    pub n: usize,
    pub spearman_rho: f64,
    pub spearman_ci95: (f64, f64),
    pub pearson_r: f64,
    pub p_value_approx: f64,
    pub slope_per_year: f64,
    pub median_split_utc: String,
    pub older_half_mean: f64,
    pub newer_half_mean: f64,
    pub half_diff: f64,
    pub half_diff_ci95: (f64, f64),
}

#[derive(Debug, Clone, Serialize)]
pub struct DriverCorrelation {
    pub name: String,
    pub track_spearman_rho: f64,
    pub dir_spearman_rho: f64,
    pub older_half_mean: f64,
    pub newer_half_mean: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DateTrendReport {
    pub axis: DateAxis,
    pub bucket: TimeBucket,
    pub total_scored_with_date: usize,
    pub unique_dirs: usize,
    pub skipped_missing_date: usize,
    pub earliest_utc: Option<String>,
    pub latest_utc: Option<String>,
    pub track_level_score: Option<TrendMetricSummary>,
    pub dir_level_score: Option<TrendMetricSummary>,
    pub cohorts: Vec<DateCohortStats>,
    pub drivers: Vec<DriverCorrelation>,
}

struct TrackPoint {
    ts: i64,
    dir_key: (i64, String),
    score: f64,
    grade: QualityGrade,
    dr: Option<f64>,
    mqa: bool,
    lossy: bool,
    fake_hires: bool,
    iso: bool,
    loudness_war: bool,
    hires: bool,
}

pub fn compute_date_trends(
    db: &Database,
    role_filter: Option<RootRole>,
    axis: DateAxis,
    bucket: TimeBucket,
) -> Result<DateTrendReport, String> {
    let mut points: Vec<TrackPoint> = Vec::new();
    let mut idx_by_file_id: HashMap<i64, usize> = HashMap::new();
    let mut skipped_missing_date = 0usize;

    // Query 1 (M19): Bulk scored ok files + DR metric (never loads tags, detail_json, or fingerprints).
    {
        let mut sql = String::from(
            "SELECT f.id, f.root_id, f.rel_path, f.file_created_at, f.mtime,
                    f.bits_per_sample, f.sample_rate, s.score, s.grade, m_dr.value
             FROM files f
             JOIN roots r ON r.id = f.root_id
             JOIN scores s ON s.file_id = f.id AND s.ranking_version = ?
             LEFT JOIN metrics m_dr ON m_dr.file_id = f.id AND m_dr.name = 'dr'
             WHERE f.status = 'ok'",
        );
        let mut bind: Vec<SqlValue> = vec![SqlValue::Integer(i64::from(RANKING_VERSION))];
        if let Some(rf) = role_filter {
            sql.push_str(" AND r.role = ?");
            bind.push(SqlValue::Text(rf.as_str().to_string()));
        }
        sql.push_str(" ORDER BY r.role ASC, f.rel_path ASC, f.id ASC");

        let mut stmt = db
            .conn
            .prepare(&sql)
            .map_err(|e| format!("failed to prepare trends query: {e}"))?;
        let rows = stmt
            .query_map(params_from_iter(bind), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)? as u16,
                    r.get::<_, i64>(6)? as u32,
                    r.get::<_, f64>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, Option<f64>>(9)?,
                ))
            })
            .map_err(|e| format!("failed to query trends files: {e}"))?;

        for row in rows {
            let (
                file_id,
                root_id,
                rel_path,
                file_created_at,
                mtime,
                bits_per_sample,
                sample_rate,
                score,
                grade_str,
                dr,
            ) = row.map_err(|e| format!("failed to read trends file row: {e}"))?;

            let ts_opt = match axis {
                DateAxis::Created => file_created_at.filter(|&ts| ts > 0),
                DateAxis::Modified => (mtime > 0).then_some(mtime),
            };
            let Some(ts) = ts_opt else {
                skipped_missing_date += 1;
                continue;
            };

            let dir_rel = Path::new(&rel_path)
                .parent()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();

            let idx = points.len();
            idx_by_file_id.insert(file_id, idx);
            points.push(TrackPoint {
                ts,
                dir_key: (root_id, dir_rel),
                score,
                grade: QualityGrade::from_str_lossy(&grade_str),
                dr,
                mqa: false,
                lossy: false,
                fake_hires: false,
                iso: false,
                loudness_war: false,
                hires: bits_per_sample >= 24 || sample_rate > 48_000,
            });
        }
    }

    // Query 2 (M19): Bulk positive flags for trend drivers.
    if !points.is_empty() {
        let mut sql = String::from(
            "SELECT d.file_id, d.detector
             FROM detections d
             JOIN files f ON f.id = d.file_id
             JOIN roots r ON r.id = f.root_id
             WHERE f.status = 'ok'
               AND d.verdict = 'positive'
               AND d.detector IN ('mqa_signal', 'lossy_origin', 'fake_hires', 'intersample_overs', 'loudness_war')",
        );
        let mut bind: Vec<SqlValue> = Vec::new();
        if let Some(rf) = role_filter {
            sql.push_str(" AND r.role = ?");
            bind.push(SqlValue::Text(rf.as_str().to_string()));
        }

        let mut stmt = db
            .conn
            .prepare(&sql)
            .map_err(|e| format!("failed to prepare trends detections query: {e}"))?;
        let rows = stmt
            .query_map(params_from_iter(bind), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| format!("failed to query trends detections: {e}"))?;

        for row in rows {
            let (fid, det) =
                row.map_err(|e| format!("failed to read trends detection row: {e}"))?;
            if let Some(&idx) = idx_by_file_id.get(&fid) {
                let p = &mut points[idx];
                match det.as_str() {
                    "mqa_signal" => p.mqa = true,
                    "lossy_origin" => p.lossy = true,
                    "fake_hires" => p.fake_hires = true,
                    "intersample_overs" => p.iso = true,
                    "loudness_war" => p.loudness_war = true,
                    _ => {}
                }
            }
        }
    }

    let total_scored_with_date = points.len();
    let all_dirs: HashSet<&(i64, String)> = points.iter().map(|p| &p.dir_key).collect();
    let unique_dirs = all_dirs.len();
    let earliest_utc = points.iter().map(|p| p.ts).min().map(format_unix_rfc3339);
    let latest_utc = points.iter().map(|p| p.ts).max().map(format_unix_rfc3339);

    // 1. Cohorts by bucket
    let mut bucket_map: BTreeMap<String, Vec<&TrackPoint>> = BTreeMap::new();
    for p in &points {
        let key = bucket_label(p.ts, bucket);
        bucket_map.entry(key).or_default().push(p);
    }

    let mut cohorts = Vec::with_capacity(bucket_map.len());
    for (b_label, group) in bucket_map {
        let n = group.len();
        let n_f = n.max(1) as f64;
        let dirs: HashSet<&(i64, String)> = group.iter().map(|p| &p.dir_key).collect();
        let mut scs: Vec<f64> = group.iter().map(|p| p.score).collect();
        let mean_score = scs.iter().sum::<f64>() / n_f;
        let median_score = median_in_place(&mut scs).unwrap_or(0.0);
        let mut drs: Vec<f64> = group.iter().filter_map(|p| p.dr).collect();
        let median_dr = median_in_place(&mut drs).map(round2);
        let pct = |c: usize| round1(100.0 * (c as f64) / n_f);

        cohorts.push(DateCohortStats {
            bucket: b_label,
            count: n,
            unique_dirs: dirs.len(),
            mean_score: round2(mean_score),
            median_score: round2(median_score),
            grade_a_pct: pct(group.iter().filter(|p| p.grade == QualityGrade::A).count()),
            grade_f_pct: pct(group.iter().filter(|p| p.grade == QualityGrade::F).count()),
            median_dr,
            mqa_pct: pct(group.iter().filter(|p| p.mqa).count()),
            lossy_pct: pct(group.iter().filter(|p| p.lossy).count()),
            fake_hires_pct: pct(group.iter().filter(|p| p.fake_hires).count()),
            iso_pct: pct(group.iter().filter(|p| p.iso).count()),
            hires_pct: pct(group.iter().filter(|p| p.hires).count()),
        });
    }

    // 2. Track-level trend summary
    let track_xy: Vec<(f64, f64)> = points.iter().map(|p| (p.ts as f64, p.score)).collect();
    let track_level_score = compute_trend_summary(&track_xy, 2_026_001);

    // 3. Directory-clustered trend summary (eliminates intra-album pseudoreplication!)
    let mut by_dir: BTreeMap<&(i64, String), Vec<&TrackPoint>> = BTreeMap::new();
    for p in &points {
        by_dir.entry(&p.dir_key).or_default().push(p);
    }
    struct DirAgg {
        ts: f64,
        score: f64,
        dr: Option<f64>,
        mqa: f64,
        lossy: f64,
        fake_hires: f64,
        iso: f64,
        loudness_war: f64,
        hires: f64,
    }
    let dir_aggs: Vec<DirAgg> = by_dir
        .values()
        .map(|grp| {
            let n = grp.len() as f64;
            let mut ts_vals: Vec<f64> = grp.iter().map(|p| p.ts as f64).collect();
            let med_ts = median_in_place(&mut ts_vals).unwrap_or(0.0);
            let dr_vals: Vec<f64> = grp.iter().filter_map(|p| p.dr).collect();
            let mean_dr = if dr_vals.is_empty() {
                None
            } else {
                Some(dr_vals.iter().sum::<f64>() / (dr_vals.len() as f64))
            };
            DirAgg {
                ts: med_ts,
                score: grp.iter().map(|p| p.score).sum::<f64>() / n,
                dr: mean_dr,
                mqa: grp.iter().filter(|p| p.mqa).count() as f64 / n,
                lossy: grp.iter().filter(|p| p.lossy).count() as f64 / n,
                fake_hires: grp.iter().filter(|p| p.fake_hires).count() as f64 / n,
                iso: grp.iter().filter(|p| p.iso).count() as f64 / n,
                loudness_war: grp.iter().filter(|p| p.loudness_war).count() as f64 / n,
                hires: grp.iter().filter(|p| p.hires).count() as f64 / n,
            }
        })
        .collect();

    let dir_xy: Vec<(f64, f64)> = dir_aggs.iter().map(|d| (d.ts, d.score)).collect();
    let dir_level_score = compute_trend_summary(&dir_xy, 2_026_002);

    // 4. Per-driver correlations (to explain WHY newer vs older differs)
    let mut drivers = Vec::new();
    let push_driver = |out: &mut Vec<DriverCorrelation>,
                       name: &str,
                       t_xy: Vec<(f64, f64)>,
                       d_xy: Vec<(f64, f64)>| {
        if t_xy.len() < 4 {
            return;
        }
        let t_rho = spearman_rho(&t_xy).unwrap_or(0.0);
        let d_rho = spearman_rho(&d_xy).unwrap_or(0.0);
        let (_, old_m, new_m, _) = split_half_means(&t_xy);
        let fallback_mean = t_xy.iter().map(|&(_, y)| y).sum::<f64>() / (t_xy.len() as f64);
        let safe_old = if old_m.is_finite() {
            old_m
        } else {
            fallback_mean
        };
        let safe_new = if new_m.is_finite() {
            new_m
        } else {
            fallback_mean
        };
        out.push(DriverCorrelation {
            name: name.to_string(),
            track_spearman_rho: round3(t_rho),
            dir_spearman_rho: round3(d_rho),
            older_half_mean: round3(safe_old),
            newer_half_mean: round3(safe_new),
        });
    };

    push_driver(
        &mut drivers,
        "dr",
        points
            .iter()
            .filter_map(|p| p.dr.map(|v| (p.ts as f64, v)))
            .collect(),
        dir_aggs
            .iter()
            .filter_map(|d| d.dr.map(|v| (d.ts, v)))
            .collect(),
    );
    push_driver(
        &mut drivers,
        "hires_rate",
        points
            .iter()
            .map(|p| (p.ts as f64, if p.hires { 1.0 } else { 0.0 }))
            .collect(),
        dir_aggs.iter().map(|d| (d.ts, d.hires)).collect(),
    );
    push_driver(
        &mut drivers,
        "mqa_rate",
        points
            .iter()
            .map(|p| (p.ts as f64, if p.mqa { 1.0 } else { 0.0 }))
            .collect(),
        dir_aggs.iter().map(|d| (d.ts, d.mqa)).collect(),
    );
    push_driver(
        &mut drivers,
        "lossy_rate",
        points
            .iter()
            .map(|p| (p.ts as f64, if p.lossy { 1.0 } else { 0.0 }))
            .collect(),
        dir_aggs.iter().map(|d| (d.ts, d.lossy)).collect(),
    );
    push_driver(
        &mut drivers,
        "fake_hires_rate",
        points
            .iter()
            .map(|p| (p.ts as f64, if p.fake_hires { 1.0 } else { 0.0 }))
            .collect(),
        dir_aggs.iter().map(|d| (d.ts, d.fake_hires)).collect(),
    );
    push_driver(
        &mut drivers,
        "intersample_overs_rate",
        points
            .iter()
            .map(|p| (p.ts as f64, if p.iso { 1.0 } else { 0.0 }))
            .collect(),
        dir_aggs.iter().map(|d| (d.ts, d.iso)).collect(),
    );
    push_driver(
        &mut drivers,
        "loudness_war_rate",
        points
            .iter()
            .map(|p| (p.ts as f64, if p.loudness_war { 1.0 } else { 0.0 }))
            .collect(),
        dir_aggs.iter().map(|d| (d.ts, d.loudness_war)).collect(),
    );

    Ok(DateTrendReport {
        axis,
        bucket,
        total_scored_with_date,
        unique_dirs,
        skipped_missing_date,
        earliest_utc,
        latest_utc,
        track_level_score,
        dir_level_score,
        cohorts,
        drivers,
    })
}

pub fn render_trends_text(r: &DateTrendReport) -> String {
    let mut out = String::new();
    let axis_str = match r.axis {
        DateAxis::Created => "file creation date (file_created_at)",
        DateAxis::Modified => "file modified date (mtime)",
    };
    out.push_str("=== MQA Detector Quality Trend by File Date ===\n");
    out.push_str(&format!("Date Axis:         {axis_str}\n"));
    out.push_str(&format!(
        "Sample Size:       {} tracks across {} unique directories ({} skipped without date)\n",
        r.total_scored_with_date, r.unique_dirs, r.skipped_missing_date
    ));
    if let (Some(e), Some(l)) = (&r.earliest_utc, &r.latest_utc) {
        out.push_str(&format!("Date Range (UTC):  {e} .. {l}\n"));
    }

    let fmt_summary = |label: &str, s: &TrendMetricSummary| -> String {
        format!(
            "\n--- {label} (n={}) ---\n  Spearman rho:    {:+.4}  (95% CI [{:+.4}, {:+.4}], p≈{:.4})\n  Pearson r:       {:+.4}  |  OLS slope: {:+.2} pts/year\n  Older vs Newer:  older={:.2}  newer={:.2}  diff={:+.2} pts (95% CI [{:+.2}, {:+.2}])  [split @ {}]\n",
            s.n,
            s.spearman_rho,
            s.spearman_ci95.0,
            s.spearman_ci95.1,
            s.p_value_approx,
            s.pearson_r,
            s.slope_per_year,
            s.older_half_mean,
            s.newer_half_mean,
            s.half_diff,
            s.half_diff_ci95.0,
            s.half_diff_ci95.1,
            s.median_split_utc
        )
    };

    if let Some(ts) = &r.track_level_score {
        out.push_str(&fmt_summary("Track-Level Quality vs Date", ts));
    }
    if let Some(ds) = &r.dir_level_score {
        out.push_str(&fmt_summary("Directory-Clustered Quality vs Date", ds));
    }

    if !r.cohorts.is_empty() {
        out.push_str("\n--- Cohorts ---\n");
        out.push_str(&format!(
            "  {:<9} {:>5} {:>4} {:>6} {:>6} {:>6} {:>5} {:>5} {:>5} {:>6} {:>6} {:>6}\n",
            "BUCKET",
            "N",
            "DIRS",
            "MEAN",
            "MED",
            "A%",
            "F%",
            "DR",
            "MQA%",
            "LOSSY%",
            "ISO%",
            "HIRES%"
        ));
        for c in &r.cohorts {
            let dr_s = c
                .median_dr
                .map(|v| format!("{v:>5.1}"))
                .unwrap_or_else(|| "    -".into());
            out.push_str(&format!(
                "  {:<9} {:>5} {:>4} {:>6.1} {:>6.1} {:>5.1}% {:>4.1}% {} {:>4.1}% {:>5.1}% {:>5.1}% {:>5.1}%\n",
                c.bucket,
                c.count,
                c.unique_dirs,
                c.mean_score,
                c.median_score,
                c.grade_a_pct,
                c.grade_f_pct,
                dr_s,
                c.mqa_pct,
                c.lossy_pct,
                c.iso_pct,
                c.hires_pct,
            ));
        }
    }

    if !r.drivers.is_empty() {
        out.push_str("\n--- Driver Correlations with File Date ---\n");
        out.push_str(&format!(
            "  {:<24} {:>10} {:>10} {:>10} {:>10}\n",
            "DRIVER", "TRACK_RHO", "DIR_RHO", "OLDER_AVG", "NEWER_AVG"
        ));
        for d in &r.drivers {
            out.push_str(&format!(
                "  {:<24} {:>+10.3} {:>+10.3} {:>10.3} {:>10.3}\n",
                d.name,
                d.track_spearman_rho,
                d.dir_spearman_rho,
                d.older_half_mean,
                d.newer_half_mean
            ));
        }
    }

    out
}

fn bucket_label(epoch_secs: i64, bucket: TimeBucket) -> String {
    let rfc = format_unix_rfc3339(epoch_secs); // YYYY-MM-DDTHH:MM:SSZ
    let year = &rfc[0..4];
    let month: u32 = rfc[5..7].parse().unwrap_or(1);
    match bucket {
        TimeBucket::Year => year.to_string(),
        TimeBucket::Month => format!("{year}-{month:02}"),
        TimeBucket::Quarter => {
            let q = (month - 1) / 3 + 1;
            format!("{year}-Q{q}")
        }
    }
}

fn compute_trend_summary(xy: &[(f64, f64)], seed: u64) -> Option<TrendMetricSummary> {
    let n = xy.len();
    if n < 5 {
        return None;
    }
    let rho = spearman_rho(xy)?;
    let r = pearson_r(xy).unwrap_or(0.0);
    let slope_per_sec = ols_slope(xy).unwrap_or(0.0);
    let slope_per_year = slope_per_sec * (365.25 * 86_400.0);

    // Two-tailed p-value approximation for Spearman rho using Student-t -> normal/erfc approximation
    let p_approx = if rho.abs() >= 1.0 - 1e-12 {
        0.0
    } else {
        let df = (n as f64) - 2.0;
        let t = rho.abs() * (df / (1.0 - rho * rho)).sqrt();
        two_tailed_t_p_approx(t, df)
    };

    let (med_ts, older_mean, newer_mean, inclusive_older) = split_half_means(xy);
    if !older_mean.is_finite() || !newer_mean.is_finite() {
        return None;
    }
    let half_diff = newer_mean - older_mean;

    // 2,000-resample deterministic bootstrap for 95% CIs on Spearman rho and (newer - older) diff
    const B: usize = 2000;
    let mut rng = SplitMix64(seed);
    let mut boot_rhos = Vec::with_capacity(B);
    let mut boot_diffs = Vec::with_capacity(B);
    let mut sample = Vec::with_capacity(n);

    for _ in 0..B {
        sample.clear();
        for _ in 0..n {
            let idx = (rng.next_u64() % (n as u64)) as usize;
            sample.push(xy[idx]);
        }
        if let Some(br) = spearman_rho(&sample) {
            boot_rhos.push(br);
        }
        let (_, om, nm) = split_half_means_at(&sample, med_ts, inclusive_older);
        if om.is_finite() && nm.is_finite() {
            boot_diffs.push(nm - om);
        }
    }

    let rho_ci = bootstrap_ci95(&mut boot_rhos).unwrap_or((rho, rho));
    let raw_diff_ci = bootstrap_ci95(&mut boot_diffs).unwrap_or((half_diff, half_diff));
    let diff_ci = if raw_diff_ci.0.is_finite() && raw_diff_ci.1.is_finite() {
        raw_diff_ci
    } else {
        (half_diff, half_diff)
    };

    Some(TrendMetricSummary {
        n,
        spearman_rho: round4(rho),
        spearman_ci95: (round4(rho_ci.0), round4(rho_ci.1)),
        pearson_r: round4(r),
        p_value_approx: round4(p_approx),
        slope_per_year: round2(slope_per_year),
        median_split_utc: format_unix_rfc3339(med_ts.round() as i64),
        older_half_mean: round2(older_mean),
        newer_half_mean: round2(newer_mean),
        half_diff: round2(half_diff),
        half_diff_ci95: (round2(diff_ci.0), round2(diff_ci.1)),
    })
}

fn split_half_means(xy: &[(f64, f64)]) -> (f64, f64, f64, bool) {
    let mut xs: Vec<f64> = xy.iter().map(|&(x, _)| x).collect();
    let med = median_in_place(&mut xs).unwrap_or(0.0);
    let (_, old_m, new_m) = split_half_means_at(xy, med, true);
    if new_m.is_finite() {
        (med, old_m, new_m, true)
    } else {
        // When >= 50% of timestamps tie at the maximum, fall back to strict `x < med` so the
        // newer half contains the tied maximum cluster instead of being empty (NaN).
        let (_, old_s, new_s) = split_half_means_at(xy, med, false);
        (med, old_s, new_s, false)
    }
}

fn split_half_means_at(xy: &[(f64, f64)], split_x: f64, inclusive_older: bool) -> (f64, f64, f64) {
    let mut old_sum = 0.0;
    let mut old_n = 0usize;
    let mut new_sum = 0.0;
    let mut new_n = 0usize;
    for &(x, y) in xy {
        let is_older = if inclusive_older {
            x <= split_x
        } else {
            x < split_x
        };
        if is_older {
            old_sum += y;
            old_n += 1;
        } else {
            new_sum += y;
            new_n += 1;
        }
    }
    let old_m = if old_n > 0 {
        old_sum / (old_n as f64)
    } else {
        f64::NAN
    };
    let new_m = if new_n > 0 {
        new_sum / (new_n as f64)
    } else {
        f64::NAN
    };
    (split_x, old_m, new_m)
}

fn average_ranks(vals: &[f64]) -> Vec<f64> {
    let n = vals.len();
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| vals[a].total_cmp(&vals[b]));
    let mut ranks = vec![0.0f64; n];
    let mut i = 0;
    while i < n {
        let mut j = i + 1;
        while j < n && (vals[order[j]] - vals[order[i]]).abs() == 0.0 {
            j += 1;
        }
        let avg_rank = ((i + j - 1) as f64) * 0.5 + 1.0;
        for &idx in &order[i..j] {
            ranks[idx] = avg_rank;
        }
        i = j;
    }
    ranks
}

fn spearman_rho(xy: &[(f64, f64)]) -> Option<f64> {
    if xy.len() < 3 {
        return None;
    }
    let xs: Vec<f64> = xy.iter().map(|&(x, _)| x).collect();
    let ys: Vec<f64> = xy.iter().map(|&(_, y)| y).collect();
    let rx = average_ranks(&xs);
    let ry = average_ranks(&ys);
    let pairs: Vec<(f64, f64)> = rx.into_iter().zip(ry).collect();
    pearson_r(&pairs)
}

fn pearson_r(xy: &[(f64, f64)]) -> Option<f64> {
    let n = xy.len() as f64;
    if xy.len() < 2 {
        return None;
    }
    let mx = xy.iter().map(|&(x, _)| x).sum::<f64>() / n;
    let my = xy.iter().map(|&(_, y)| y).sum::<f64>() / n;
    let mut num = 0.0;
    let mut dx2 = 0.0;
    let mut dy2 = 0.0;
    for &(x, y) in xy {
        let dx = x - mx;
        let dy = y - my;
        num += dx * dy;
        dx2 += dx * dx;
        dy2 += dy * dy;
    }
    let denom = (dx2 * dy2).sqrt();
    if denom < 1e-12 {
        None
    } else {
        Some((num / denom).clamp(-1.0, 1.0))
    }
}

fn ols_slope(xy: &[(f64, f64)]) -> Option<f64> {
    let n = xy.len() as f64;
    if xy.len() < 2 {
        return None;
    }
    let mx = xy.iter().map(|&(x, _)| x).sum::<f64>() / n;
    let my = xy.iter().map(|&(_, y)| y).sum::<f64>() / n;
    let mut num = 0.0;
    let mut den = 0.0;
    for &(x, y) in xy {
        let dx = x - mx;
        num += dx * (y - my);
        den += dx * dx;
    }
    if den < 1e-12 { None } else { Some(num / den) }
}

/// Accurate two-tailed p-value approximation for Student-t via Wallace's transform to standard normal
/// and Abramowitz & Stegun 7.1.26 `erfc` (accurate to < 1e-4 for df >= 5).
fn two_tailed_t_p_approx(t: f64, df: f64) -> f64 {
    let z = if df > 2.0 {
        let a = (df * (1.0 + t * t / df).ln()).sqrt();
        a * (1.0 - 1.0 / (4.0 * df))
    } else {
        t
    };
    erfc_approx(z / std::f64::consts::SQRT_2).clamp(0.0, 1.0)
}

fn erfc_approx(x: f64) -> f64 {
    let ax = x.abs();
    let t = 1.0 / (1.0 + 0.3275911 * ax);
    let poly = t
        * (0.254829592
            + t * (-0.284496736 + t * (1.421413741 + t * (-1.453152027 + t * 1.061405429))));
    let r = poly * (-ax * ax).exp();
    if x >= 0.0 { r } else { 2.0 - r }
}

fn bootstrap_ci95(vals: &mut [f64]) -> Option<(f64, f64)> {
    if vals.len() < 20 {
        return None;
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    let lo_i = ((vals.len() - 1) as f64 * 0.025).round() as usize;
    let hi_i = ((vals.len() - 1) as f64 * 0.975).round() as usize;
    Some((vals[lo_i], vals[hi_i]))
}

fn median_in_place(vals: &mut [f64]) -> Option<f64> {
    if vals.is_empty() {
        return None;
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    let mid = vals.len() / 2;
    if vals.len() % 2 == 1 {
        Some(vals[mid])
    } else {
        Some((vals[mid - 1] + vals[mid]) * 0.5)
    }
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}
fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}
fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}
fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spearman_and_bootstrap_detect_monotonic_trend() {
        let xy: Vec<(f64, f64)> = (0..40)
            .map(|i| {
                (
                    1_700_000_000.0 + (i as f64) * 86_400.0 * 10.0,
                    60.0 + (i as f64) * 0.8,
                )
            })
            .collect();
        let s = compute_trend_summary(&xy, 123).unwrap();
        assert!(s.spearman_rho > 0.99);
        assert!(s.spearman_ci95.0 > 0.95);
        assert!(s.p_value_approx < 0.001);
        assert!(s.half_diff > 10.0);
        assert!(s.half_diff_ci95.0 > 5.0);
    }

    #[test]
    fn tied_max_timestamps_never_produce_nan_or_null() {
        // 4 older points + 6 tied at the exact max timestamp (default x <= med leaves newer empty).
        let xy: Vec<(f64, f64)> = vec![
            (1_700_000_000.0, 60.0),
            (1_700_100_000.0, 62.0),
            (1_700_200_000.0, 64.0),
            (1_700_300_000.0, 66.0),
            (1_700_900_000.0, 80.0),
            (1_700_900_000.0, 82.0),
            (1_700_900_000.0, 84.0),
            (1_700_900_000.0, 86.0),
            (1_700_900_000.0, 88.0),
            (1_700_900_000.0, 90.0),
        ];
        let s = compute_trend_summary(&xy, 7)
            .expect("strict fallback should keep both halves non-empty");
        assert!(s.older_half_mean.is_finite());
        assert!(s.newer_half_mean.is_finite());
        assert!(s.half_diff.is_finite());
        assert!(s.half_diff_ci95.0.is_finite() && s.half_diff_ci95.1.is_finite());
        assert!(s.newer_half_mean > s.older_half_mean);
        let serialized = serde_json::to_string(&s).unwrap();
        assert!(
            !serialized.contains("null"),
            "unexpected null in JSON: {serialized}"
        );

        // All-identical timestamps: no valid split -> returns None instead of NaN.
        let flat: Vec<(f64, f64)> = (0..8).map(|i| (1_700_000_000.0, 70.0 + i as f64)).collect();
        assert!(compute_trend_summary(&flat, 9).is_none());
    }
}
