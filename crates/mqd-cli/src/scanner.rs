// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Parallel read-only FLAC library scanner with incremental skip, SHA-256 verification,
//! move re-keying, and automatic stale-record purging.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use mqd_core::detectors::analyze_flac_file;
use mqd_core::hash::{compute_file_identity, stat_size_mtime};
use mqd_core::scoring::{ScoringWeights, score_track};
use mqd_core::types::{FileIdentity, TrackAnalysis};
use mqd_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION, RANKING_VERSION};
use mqd_db::Database;
use mqd_db::models::{FileFreshness, RootRole};
use mqd_db::queries::normalize_rel_path;
use mqd_match::fingerprint::{CHROMAPRINT_ALGO, compute_chromaprint_bytes};
use rayon::prelude::*;

/// Minimal SplitMix64 PRNG for reproducible random pilot sampling (zero external crates).
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            return 0;
        }
        (self.next_u64() % (upper as u64)) as usize
    }
}

fn random_sample_in_place<T>(items: &mut Vec<T>, count: usize, seed: u64) {
    let n = items.len();
    if count >= n {
        return;
    }
    let mut rng = SplitMix64(seed);
    // Partial Fisher-Yates shuffle of first `count` slots.
    for i in 0..count {
        let j = i + rng.next_usize(n - i);
        items.swap(i, j);
    }
    items.truncate(count);
}

fn is_skipped_system_dir(name: &str) -> bool {
    let u = name.to_ascii_uppercase();
    u == "$RECYCLE.BIN"
        || u == "SYSTEM VOLUME INFORMATION"
        || u == "@EADIR"
        || u == ".SPOTLIGHT-V100"
        || u == ".FSEVENTSD"
        || u.starts_with(".TRASH")
}

fn collect_flac_files(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, String)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            if entry
                .file_name()
                .to_str()
                .is_some_and(is_skipped_system_dir)
            {
                continue;
            }
            collect_flac_files(root, &path, out);
        } else if ft.is_file() {
            let is_flac = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("flac"));
            if is_flac {
                let rel = normalize_rel_path(&path.strip_prefix(root).unwrap_or(&path).to_string_lossy());
                out.push((path, rel));
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ScanOptions {
    pub role: RootRole,
    pub jobs: Option<usize>,
    pub verify_checksum: bool,
    pub auto_rank: bool,
    /// Optional pilot sampling limit (randomly select N tracks from the folder).
    pub sample: Option<usize>,
    /// Optional RNG seed for reproducible `--sample` selection.
    pub seed: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct ScanSummary {
    pub root_path: String,
    pub discovered: usize,
    pub sampled: Option<usize>,
    pub sample_seed: Option<u64>,
    pub stale_code_purged: usize,
    pub missing_purged: usize,
    pub skipped_unchanged: usize,
    pub rekeyed_moved: usize,
    pub analyzed: usize,
    pub errors: usize,
    pub total_audio_s: f64,
    pub elapsed_s: f64,
}

struct WorkItem {
    abs_path: PathBuf,
    rel_path: String,
    identity: FileIdentity,
}

struct WorkOutcome {
    rel_path: String,
    identity: FileIdentity,
    result: Result<(TrackAnalysis, Option<Vec<u8>>), String>,
}

pub fn scan_folder(
    db: &mut Database,
    folder: &Path,
    opts: &ScanOptions,
    args_desc: &str,
) -> Result<ScanSummary, String> {
    if !folder.exists() || !folder.is_dir() {
        return Err(format!("scan target '{}' is not an existing directory", folder.display()));
    }

    let started = Instant::now();
    let canonical = std::fs::canonicalize(folder)
        .unwrap_or_else(|_| folder.to_path_buf())
        .to_string_lossy()
        .to_string();

    let root = db
        .upsert_root(&canonical, opts.role)
        .map_err(|e| format!("failed to register root: {e}"))?;

    // 1. Automatically purge any stale records from older detector code before scanning.
    let stale_report = db
        .purge_stale_code_records(DETECTOR_VERSION, CURRENT_CODE_CHECKSUM, false)
        .map_err(|e| format!("failed to purge stale code records: {e}"))?;

    // 2. Discover all .flac files strictly read-only.
    let mut discovered: Vec<(PathBuf, String)> = Vec::new();
    collect_flac_files(folder, folder, &mut discovered);
    discovered.sort_by(|a, b| a.1.cmp(&b.1));
    let total_discovered = discovered.len();
    let present_rel: HashSet<String> = discovered.iter().map(|(_, r)| r.clone()).collect();

    // Optional reproducible random pilot sampling (`--sample N [--seed S]`).
    let mut used_seed: Option<u64> = None;
    let mut sampled_count: Option<usize> = None;
    if let Some(n) = opts.sample {
        let seed = opts.seed.unwrap_or_else(|| {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(42);
            nanos ^ (std::process::id() as u64).wrapping_mul(0x9E37_79B9)
        });
        random_sample_in_place(&mut discovered, n, seed);
        discovered.sort_by(|a, b| a.1.cmp(&b.1));
        used_seed = Some(seed);
        sampled_count = Some(discovered.len());
    }

    let mode = if opts.sample.is_some() {
        "pilot-sample"
    } else {
        "full"
    };
    let run_extra = serde_json::json!({
        "discovered": total_discovered,
        "sampled": sampled_count,
        "seed": used_seed,
    })
    .to_string();
    let run_id = db
        .start_run(mode, args_desc, &run_extra)
        .map_err(|e| format!("failed to start scan run: {e}"))?;

    let mut summary = ScanSummary {
        root_path: canonical,
        discovered: total_discovered,
        sampled: sampled_count,
        sample_seed: used_seed,
        stale_code_purged: stale_report.stale_code_files,
        ..Default::default()
    };

    // 3. Classify each file: skip unchanged, verify checksum if mtime/size changed, re-key moves, or queue.
    let mut queue: Vec<WorkItem> = Vec::new();
    for (abs_path, rel_path) in discovered {
        let (size, mtime) = match stat_size_mtime(&abs_path) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("warning: {e}");
                summary.errors += 1;
                continue;
            }
        };

        let freshness = db
            .check_file_freshness(
                root.id,
                &rel_path,
                size,
                mtime,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .map_err(|e| format!("DB freshness query failed: {e}"))?;

        match freshness {
            FileFreshness::UpToDate { file_id, file_sha256 } => {
                if !opts.verify_checksum {
                    summary.skipped_unchanged += 1;
                    continue;
                }
                let id = compute_file_identity(&abs_path)?;
                if id.file_sha256 == file_sha256 {
                    let _ = db.update_file_stat(file_id, id.size, id.mtime);
                    summary.skipped_unchanged += 1;
                } else {
                    queue.push(WorkItem {
                        abs_path,
                        rel_path,
                        identity: id,
                    });
                }
            }
            FileFreshness::NeedsChecksumVerify {
                file_id,
                stored_sha256,
            } => {
                let id = compute_file_identity(&abs_path)?;
                if id.file_sha256 == stored_sha256 {
                    let _ = db.update_file_stat(file_id, id.size, id.mtime);
                    summary.skipped_unchanged += 1;
                } else {
                    queue.push(WorkItem {
                        abs_path,
                        rel_path,
                        identity: id,
                    });
                }
            }
            FileFreshness::StaleOrMissing => {
                let id = compute_file_identity(&abs_path)?;
                if db
                    .try_rekey_moved_file(
                        root.id,
                        &rel_path,
                        &id,
                        DETECTOR_VERSION,
                        CURRENT_CODE_CHECKSUM,
                        &present_rel,
                    )
                    .map_err(|e| format!("DB move re-key failed: {e}"))?
                    .is_some()
                {
                    summary.rekeyed_moved += 1;
                } else {
                    queue.push(WorkItem {
                        abs_path,
                        rel_path,
                        identity: id,
                    });
                }
            }
        }
    }

    // 4. Purge DB records for files deleted from disk under this root.
    summary.missing_purged = db
        .purge_missing_in_root(root.id, &present_rel, false)
        .map_err(|e| format!("failed to purge missing files: {e}"))?;

    // 5. Analyze queued files in parallel using Rayon.
    let outcomes: Vec<WorkOutcome> = if let Some(jobs) = opts.jobs {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(jobs.max(1))
            .build()
            .map_err(|e| format!("failed to build Rayon pool: {e}"))?;
        pool.install(|| analyze_batch(&queue))
    } else {
        analyze_batch(&queue)
    };

    // 6. Persist analysis results with exact timestamps, file SHA-256, audio MD5, and code checksum.
    let default_weights = ScoringWeights::default();
    for item in outcomes {
        match item.result {
            Ok((analysis, fp_opt)) => {
                let fp_ref = fp_opt.as_deref().map(|b| (CHROMAPRINT_ALGO, b));
                let file_id = db
                    .upsert_track_analysis(
                        root.id,
                        &item.rel_path,
                        &item.identity,
                        &analysis,
                        fp_ref,
                        Some(run_id),
                        DETECTOR_VERSION,
                        CURRENT_CODE_CHECKSUM,
                    )
                    .map_err(|e| format!("failed to save analysis for '{}': {e}", item.rel_path))?;

                if analysis.decode_error.is_some() {
                    summary.errors += 1;
                }
                summary.total_audio_s += analysis.duration_s;
                summary.analyzed += 1;

                if opts.auto_rank {
                    let input = mqd_core::scoring::ScoringInput {
                        channels: analysis.header.channels,
                        sample_rate: analysis.header.sample_rate,
                        bits_per_sample: analysis.header.bits_per_sample,
                        metrics: analysis.metrics,
                        detections: analysis.detections,
                    };
                    let score = score_track(&input, &default_weights);
                    db.upsert_score(file_id, RANKING_VERSION, &score)
                        .map_err(|e| format!("failed to save score: {e}"))?;
                }
            }
            Err(err_msg) => {
                let file_id = db
                    .upsert_failed_file(
                        root.id,
                        &item.rel_path,
                        &item.identity,
                        &err_msg,
                        Some(run_id),
                        DETECTOR_VERSION,
                        CURRENT_CODE_CHECKSUM,
                    )
                    .map_err(|e| format!("failed to save failed file row: {e}"))?;
                if opts.auto_rank {
                    let input = mqd_core::scoring::ScoringInput {
                        channels: 0,
                        sample_rate: 0,
                        bits_per_sample: 0,
                        metrics: Default::default(),
                        detections: vec![mqd_core::types::DetectionRecord::new(
                            "integrity_error",
                            mqd_core::types::DetectorVerdict::Positive,
                            1.0,
                            serde_json::json!({ "decode_error": err_msg }),
                        )],
                    };
                    let score = score_track(&input, &default_weights);
                    let _ = db.upsert_score(file_id, RANKING_VERSION, &score);
                }
                summary.errors += 1;
                summary.analyzed += 1;
            }
        }
    }

    summary.elapsed_s = started.elapsed().as_secs_f64();
    let total_purged = summary.stale_code_purged + summary.missing_purged;
    let _ = db.finish_run(
        run_id,
        summary.analyzed,
        summary.skipped_unchanged + summary.rekeyed_moved,
        total_purged,
        summary.errors,
    );

    Ok(summary)
}

fn analyze_batch(queue: &[WorkItem]) -> Vec<WorkOutcome> {
    queue
        .par_iter()
        .map(|w| {
            let res = analyze_flac_file(&w.abs_path).map(|analysis| {
                let fp = compute_chromaprint_bytes(&analysis.chromaprint_pcm_11025);
                (analysis, fp)
            });
            WorkOutcome {
                rel_path: w.rel_path.clone(),
                identity: w.identity.clone(),
                result: res,
            }
        })
        .collect()
}
