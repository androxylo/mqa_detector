// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Streaming, bounded-memory, panic-isolated parallel read-only FLAC library scanner
//! with worker-side hashing, STREAMINFO MD5 move/retag fast path, batched transactional
//! DB writes, Ctrl-C cooperative cancellation, and safe root-scoped stale-record purging.

use std::collections::{BTreeMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once, mpsc};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use mqd_core::detectors::analyze_flac_file;
use mqd_core::flac::read_flac_header_only;
use mqd_core::hash::{compute_file_identity, stat_size_mtime};
use mqd_core::scoring::score_track;
use mqd_core::types::{DetectionRecord, DetectorVerdict, FileIdentity, TrackAnalysis};
use mqd_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION, RANKING_VERSION};
use mqd_db::Database;
use mqd_db::models::{FileFreshness, RootRole};
use mqd_db::queries::{BatchWriteItem, normalize_rel_path};
use mqd_match::fingerprint::{CHROMAPRINT_ALGO, compute_chromaprint_bytes};
use rayon::prelude::*;

/// Bounded channel depth between Rayon workers and the main-thread SQLite writer (H1 + H2).
const PIPELINE_CHANNEL_BOUND: usize = 64;

/// Number of analyzed/failed files committed per `BEGIN IMMEDIATE` transaction (H1).
const DB_COMMIT_BATCH_SIZE: usize = 100;

static CANCEL_REQUESTED: AtomicBool = AtomicBool::new(false);
static CTRL_C_HANDLER_INSTALLED: Once = Once::new();

#[cfg(windows)]
unsafe extern "system" {
    fn SetConsoleCtrlHandler(
        handler: Option<unsafe extern "system" fn(u32) -> i32>,
        add: i32,
    ) -> i32;
}

#[cfg(windows)]
unsafe extern "system" fn windows_ctrl_handler(_ctrl_type: u32) -> i32 {
    CANCEL_REQUESTED.store(true, Ordering::SeqCst);
    1 // Handled — allow graceful flush of current DB batch and `finish_run`.
}

#[cfg(unix)]
unsafe extern "C" {
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
}

#[cfg(unix)]
extern "C" fn unix_sigint_handler(_sig: i32) {
    CANCEL_REQUESTED.store(true, Ordering::SeqCst);
}

fn install_ctrl_c_handler() {
    CTRL_C_HANDLER_INSTALLED.call_once(|| {
        #[cfg(windows)]
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(windows_ctrl_handler), 1);
        }
        #[cfg(unix)]
        unsafe {
            const SIGINT: i32 = 2;
            let _ = signal(SIGINT, unix_sigint_handler);
        }
    });
}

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

fn shuffle_in_place<T>(items: &mut [T], rng: &mut SplitMix64) {
    let n = items.len();
    for i in 0..n {
        let j = i + rng.next_usize(n - i);
        items.swap(i, j);
    }
}

fn random_sample_in_place<T>(items: &mut Vec<T>, count: usize, seed: u64) {
    let n = items.len();
    if count >= n {
        return;
    }
    let mut rng = SplitMix64(seed);
    for i in 0..count {
        let j = i + rng.next_usize(n - i);
        items.swap(i, j);
    }
    items.truncate(count);
}

/// Directory-stratified random sampling: shuffles directories and each directory's files,
/// then draws round-robin 1 random track per random directory until `count` tracks are selected.
fn random_sample_by_dirs(items: &mut Vec<(PathBuf, String)>, count: usize, seed: u64) {
    if count >= items.len() {
        return;
    }
    let mut by_dir: BTreeMap<String, Vec<(PathBuf, String)>> = BTreeMap::new();
    for item in items.drain(..) {
        let dir = Path::new(&item.1)
            .parent()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        by_dir.entry(dir).or_default().push(item);
    }
    let mut rng = SplitMix64(seed);
    let mut groups: Vec<Vec<(PathBuf, String)>> = by_dir.into_values().collect();
    shuffle_in_place(&mut groups, &mut rng);
    for g in &mut groups {
        shuffle_in_place(g, &mut rng);
    }

    let mut picked = Vec::with_capacity(count);
    while picked.len() < count {
        let mut any_this_round = false;
        for g in &mut groups {
            if let Some(item) = g.pop() {
                picked.push(item);
                any_this_round = true;
                if picked.len() >= count {
                    break;
                }
            }
        }
        if !any_this_round {
            break;
        }
    }
    *items = picked;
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

/// Recursively discover `.flac` files strictly read-only, skipping macOS `._*` AppleDouble files,
/// excluded directory names, and tracking any unreadable directory prefixes (H5).
fn collect_flac_files(
    root: &Path,
    dir: &Path,
    exclude_dirs_upper: &[String],
    out: &mut Vec<(PathBuf, String)>,
    failed_prefixes: &mut Vec<String>,
) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) => {
            let rel = dir
                .strip_prefix(root)
                .map(|p| normalize_rel_path(&p.to_string_lossy()))
                .unwrap_or_default();
            eprintln!("warning: cannot read directory '{}': {err}", dir.display());
            failed_prefixes.push(rel);
            return;
        }
    };

    for entry_res in entries {
        let Ok(entry) = entry_res else {
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            if let Some(name) = entry.file_name().to_str() {
                if is_skipped_system_dir(name)
                    || exclude_dirs_upper
                        .iter()
                        .any(|ex| ex == &name.to_ascii_uppercase())
                {
                    continue;
                }
            }
            collect_flac_files(root, &path, exclude_dirs_upper, out, failed_prefixes);
        } else if ft.is_file() {
            // Skip macOS AppleDouble resource forks (`._*.flac`)
            if entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("._"))
            {
                continue;
            }
            let is_flac = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("flac"));
            if is_flac {
                let rel = normalize_rel_path(
                    &path.strip_prefix(root).unwrap_or(&path).to_string_lossy(),
                );
                out.push((path, rel));
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleMode {
    Uniform,
    Dirs,
}

#[derive(Debug, Clone)]
pub struct ScanOptions {
    pub role: RootRole,
    pub reassign_role: bool,
    pub jobs: Option<usize>,
    pub verify_checksum: bool,
    pub auto_rank: bool,
    /// Override the >20% missing-file auto-purge safety guard (H5).
    pub force: bool,
    /// Optional pilot sampling limit (randomly select N tracks from the folder).
    pub sample: Option<usize>,
    /// Sampling strategy (`uniform` across all files, or `dirs` round-robin across random directories).
    pub sample_mode: SampleMode,
    /// When sampling, exclude tracks already fresh in the DB so repeated waves add brand-new tracks.
    pub sample_new: bool,
    /// Optional RNG seed for reproducible `--sample` selection.
    pub seed: Option<u64>,
    /// Optional directory names to skip during discovery (case-insensitive).
    pub exclude_dirs: Vec<String>,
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
    pub analyzed_ok: usize,
    pub errors: usize,
    pub failed_dirs: usize,
    pub cancelled: bool,
    pub total_audio_s: f64,
    pub elapsed_s: f64,
}

struct QueuedTask {
    abs_path: PathBuf,
    rel_path: String,
    freshness: FileFreshness,
}

enum WorkerOutcome {
    /// Checksum matched existing DB row (`--verify-checksum` or mtime/size touch); only refresh stat.
    StatRefresh {
        file_id: i64,
        size: u64,
        mtime: i64,
    },
    /// Potential move or retag fast path (M8) — worker skipped full audio decode.
    TryRekey {
        abs_path: PathBuf,
        rel_path: String,
        identity: FileIdentity,
        streaminfo_md5: Option<String>,
        duration_s: Option<f64>,
        tags: Option<Vec<(String, String)>>,
    },
    /// Full analysis succeeded (with PCM buffer already freed!).
    Analyzed {
        rel_path: String,
        identity: FileIdentity,
        analysis: Box<TrackAnalysis>,
        fingerprint: Option<Vec<u8>>,
    },
    /// Decode error, IO error, or caught worker panic (H1).
    Failed {
        rel_path: String,
        identity: FileIdentity,
        error_message: String,
    },
    /// File disappeared or could not be hashed before analysis.
    HashError {
        rel_path: String,
        error_message: String,
    },
}

fn analyze_one_isolated(
    abs_path: &Path,
) -> Result<(Box<TrackAnalysis>, Option<Vec<u8>>), String> {
    let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
        analyze_flac_file(abs_path).map(|mut analysis| {
            let fp = compute_chromaprint_bytes(&analysis.chromaprint_pcm_11025);
            // H2: Immediately drop the ~2.6 MB 11 kHz PCM buffer before queueing to the DB writer!
            let _ = std::mem::take(&mut analysis.chromaprint_pcm_11025);
            (Box::new(analysis), fp)
        })
    }));
    match caught {
        Ok(res) => res,
        Err(payload) => {
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "unknown panic".to_string()
            };
            Err(format!("internal analyzer panic: {msg}"))
        }
    }
}

fn process_queued_task(
    task: &QueuedTask,
    fresh_sha256s: &HashSet<String>,
    fresh_md5s: &HashSet<String>,
) -> WorkerOutcome {
    // M3: Compute file SHA-256 + head hash inside Rayon worker threads (parallel I/O).
    let identity = match compute_file_identity(&task.abs_path) {
        Ok(id) => id,
        Err(e) => {
            return WorkerOutcome::HashError {
                rel_path: task.rel_path.clone(),
                error_message: e,
            };
        }
    };

    match &task.freshness {
        FileFreshness::UpToDate {
            file_id,
            file_sha256,
        }
        | FileFreshness::NeedsChecksumVerify {
            file_id,
            stored_sha256: file_sha256,
        } => {
            if identity.file_sha256 == *file_sha256 {
                return WorkerOutcome::StatRefresh {
                    file_id: *file_id,
                    size: identity.size,
                    mtime: identity.mtime,
                };
            }
            // Bytes changed on an existing path: check cheap FLAC header STREAMINFO MD5 for M8 retag fast path!
            if !fresh_md5s.is_empty() {
                if let Ok(hdr) = read_flac_header_only(&task.abs_path) {
                    if let Some(md5) = hdr.streaminfo_md5.as_deref() {
                        if fresh_md5s.contains(md5) {
                            let dur = if hdr.sample_rate > 0 {
                                hdr.total_samples
                                    .map(|ts| (ts as f64) / f64::from(hdr.sample_rate))
                            } else {
                                None
                            };
                            return WorkerOutcome::TryRekey {
                                abs_path: task.abs_path.clone(),
                                rel_path: task.rel_path.clone(),
                                identity,
                                streaminfo_md5: hdr.streaminfo_md5,
                                duration_s: dur,
                                tags: Some(hdr.tags),
                            };
                        }
                    }
                }
            }
        }
        FileFreshness::StaleOrMissing => {
            // M8 move fast path: exact SHA-256 match
            if fresh_sha256s.contains(&identity.file_sha256) {
                return WorkerOutcome::TryRekey {
                    abs_path: task.abs_path.clone(),
                    rel_path: task.rel_path.clone(),
                    identity,
                    streaminfo_md5: None,
                    duration_s: None,
                    tags: None,
                };
            }
            // M8 move + retag fast path: cheap STREAMINFO MD5 header match
            if !fresh_md5s.is_empty() {
                if let Ok(hdr) = read_flac_header_only(&task.abs_path) {
                    if let Some(md5) = hdr.streaminfo_md5.as_deref() {
                        if fresh_md5s.contains(md5) {
                            let dur = if hdr.sample_rate > 0 {
                                hdr.total_samples
                                    .map(|ts| (ts as f64) / f64::from(hdr.sample_rate))
                            } else {
                                None
                            };
                            return WorkerOutcome::TryRekey {
                                abs_path: task.abs_path.clone(),
                                rel_path: task.rel_path.clone(),
                                identity,
                                streaminfo_md5: hdr.streaminfo_md5,
                                duration_s: dur,
                                tags: Some(hdr.tags),
                            };
                        }
                    }
                }
            }
        }
    }

    match analyze_one_isolated(&task.abs_path) {
        Ok((analysis, fp)) => WorkerOutcome::Analyzed {
            rel_path: task.rel_path.clone(),
            identity,
            analysis,
            fingerprint: fp,
        },
        Err(error_message) => WorkerOutcome::Failed {
            rel_path: task.rel_path.clone(),
            identity,
            error_message,
        },
    }
}

pub fn scan_folder(
    db: &mut Database,
    folder: &Path,
    opts: &ScanOptions,
    args_desc: &str,
) -> Result<ScanSummary, String> {
    if !folder.exists() || !folder.is_dir() {
        return Err(format!(
            "scan target '{}' is not an existing directory",
            folder.display()
        ));
    }

    install_ctrl_c_handler();
    CANCEL_REQUESTED.store(false, Ordering::SeqCst);

    let started = Instant::now();
    let canonical = std::fs::canonicalize(folder)
        .unwrap_or_else(|_| folder.to_path_buf())
        .to_string_lossy()
        .to_string();

    // M2: Refuses to silently flip an existing root's role unless `--reassign-role` was passed.
    let root = db.upsert_root(&canonical, opts.role, opts.reassign_role)?;

    // M1: Automatically purge stale code records ONLY inside the root being scanned.
    let stale_report = db
        .purge_stale_code_in_root(root.id, DETECTOR_VERSION, CURRENT_CODE_CHECKSUM, false)
        .map_err(|e| format!("failed to purge stale code records: {e}"))?;

    // 2. Discover all .flac files strictly read-only, recording any unreadable subtrees (H5).
    let exclude_upper: Vec<String> = opts
        .exclude_dirs
        .iter()
        .map(|s| s.to_ascii_uppercase())
        .collect();
    let mut discovered: Vec<(PathBuf, String)> = Vec::new();
    let mut failed_prefixes: Vec<String> = Vec::new();
    collect_flac_files(folder, folder, &exclude_upper, &mut discovered, &mut failed_prefixes);
    discovered.sort_by(|a, b| a.1.cmp(&b.1));
    let total_discovered = discovered.len();
    let present_rel: HashSet<String> = discovered.iter().map(|(_, r)| r.clone()).collect();

    // Optional reproducible random pilot sampling (`--sample N [--sample-mode uniform|dirs] [--sample-new] [--seed S]`).
    let mut used_seed: Option<u64> = None;
    let mut sampled_count: Option<usize> = None;
    if let Some(n) = opts.sample {
        if opts.sample_new {
            let already_fresh = db
                .load_fresh_rel_paths(root.id, DETECTOR_VERSION, CURRENT_CODE_CHECKSUM)
                .map_err(|e| format!("failed to load existing fresh paths: {e}"))?;
            discovered.retain(|(_, rel)| !already_fresh.contains(rel));
        }
        let seed = opts.seed.unwrap_or_else(|| {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(42);
            nanos ^ (std::process::id() as u64).wrapping_mul(0x9E37_79B9)
        });
        match opts.sample_mode {
            SampleMode::Uniform => random_sample_in_place(&mut discovered, n, seed),
            SampleMode::Dirs => random_sample_by_dirs(&mut discovered, n, seed),
        }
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
        "failed_dirs": failed_prefixes.len(),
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
        failed_dirs: failed_prefixes.len(),
        ..Default::default()
    };

    // Execute scan body and ALWAYS call `finish_run` afterwards even on cancellation or error.
    let body_res = run_scan_body(
        db,
        root.id,
        run_id,
        opts,
        discovered,
        &present_rel,
        &failed_prefixes,
        &mut summary,
    );

    summary.elapsed_s = started.elapsed().as_secs_f64();
    let total_purged = summary.stale_code_purged + summary.missing_purged;
    let _ = db.finish_run(
        run_id,
        summary.analyzed_ok + summary.errors,
        summary.skipped_unchanged + summary.rekeyed_moved,
        total_purged,
        summary.errors,
    );

    body_res?;
    Ok(summary)
}

#[allow(clippy::too_many_arguments)]
fn run_scan_body(
    db: &mut Database,
    root_id: i64,
    run_id: i64,
    opts: &ScanOptions,
    discovered: Vec<(PathBuf, String)>,
    present_rel: &HashSet<String>,
    failed_prefixes: &[String],
    summary: &mut ScanSummary,
) -> Result<(), String> {
    // M5: Load active weights persisted in DB (defaults to ScoringWeights::default()).
    let (active_weights, weights_hash) = db.load_active_weights();

    // Preload fresh SHA-256 and STREAMINFO MD5 sets so workers can run M8 move/retag fast path.
    let (fresh_sha256s, fresh_md5s) = db
        .load_fresh_identity_sets(root_id, DETECTOR_VERSION, CURRENT_CODE_CHECKSUM)
        .map_err(|e| format!("failed to load fresh identity index: {e}"))?;
    let fresh_sha256s = Arc::new(fresh_sha256s);
    let fresh_md5s = Arc::new(fresh_md5s);

    // 3. Fast stat + DB freshness filter (zero full-file hashing on main thread!).
    let mut queue: Vec<QueuedTask> = Vec::new();
    for (abs_path, rel_path) in discovered {
        if CANCEL_REQUESTED.load(Ordering::Relaxed) {
            summary.cancelled = true;
            break;
        }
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
                root_id,
                &rel_path,
                size,
                mtime,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .map_err(|e| format!("DB freshness query failed: {e}"))?;

        if let FileFreshness::UpToDate { .. } = &freshness {
            if !opts.verify_checksum {
                summary.skipped_unchanged += 1;
                continue;
            }
        }
        queue.push(QueuedTask {
            abs_path,
            rel_path,
            freshness,
        });
    }

    // 4. Streaming bounded-channel Rayon pipeline + batched transactional DB writer (H1 + H2 + M3).
    let total_queued = queue.len();
    if total_queued > 0 && !summary.cancelled {
        let (tx, rx) = mpsc::sync_channel::<WorkerOutcome>(PIPELINE_CHANNEL_BOUND);
        let jobs = opts.jobs;
        let sha_ref = Arc::clone(&fresh_sha256s);
        let md5_ref = Arc::clone(&fresh_md5s);

        let producer = std::thread::spawn(move || {
            let run_pool = || {
                queue.par_iter().for_each_with(tx, |sender, task| {
                    if CANCEL_REQUESTED.load(Ordering::Relaxed) {
                        return;
                    }
                    let outcome = process_queued_task(task, &sha_ref, &md5_ref);
                    let _ = sender.send(outcome);
                });
            };
            if let Some(n) = jobs {
                if let Ok(pool) = rayon::ThreadPoolBuilder::new()
                    .num_threads(n.max(1))
                    .build()
                {
                    pool.install(run_pool);
                    return;
                }
            }
            run_pool();
        });

        let mut pending_batch: Vec<BatchWriteItem> = Vec::with_capacity(DB_COMMIT_BATCH_SIZE);
        let mut processed = 0usize;
        let mut last_progress = Instant::now();

        let make_analyzed_item = |rel_path: String,
                                  identity: FileIdentity,
                                  analysis: TrackAnalysis,
                                  fp: Option<Vec<u8>>|
         -> (BatchWriteItem, bool, f64) {
            let is_err = analysis.decode_error.is_some();
            let dur = analysis.duration_s;
            let score_opt = if opts.auto_rank {
                let input = mqd_core::scoring::ScoringInput {
                    channels: analysis.header.channels,
                    sample_rate: analysis.header.sample_rate,
                    bits_per_sample: analysis.header.bits_per_sample,
                    metrics: analysis.metrics.clone(),
                    detections: analysis.detections.clone(),
                };
                let sc = score_track(&input, &active_weights);
                Some((RANKING_VERSION, weights_hash.clone(), sc))
            } else {
                None
            };
            let item = BatchWriteItem::Analyzed {
                rel_path,
                identity,
                analysis,
                fingerprint: fp.map(|b| (CHROMAPRINT_ALGO.to_string(), b)),
                score: score_opt,
            };
            (item, is_err, dur)
        };

        let make_failed_item = |rel_path: String,
                                identity: FileIdentity,
                                error_message: String|
         -> BatchWriteItem {
            let score_opt = if opts.auto_rank {
                let input = mqd_core::scoring::ScoringInput {
                    channels: 0,
                    sample_rate: 0,
                    bits_per_sample: 0,
                    metrics: Default::default(),
                    detections: vec![DetectionRecord::new(
                        "integrity_error",
                        DetectorVerdict::Positive,
                        1.0,
                        serde_json::json!({ "decode_error": error_message }),
                    )],
                };
                let sc = score_track(&input, &active_weights);
                Some((RANKING_VERSION, weights_hash.clone(), sc))
            } else {
                None
            };
            BatchWriteItem::Failed {
                rel_path,
                identity,
                error_message,
                score: score_opt,
            }
        };

        let mut write_err: Option<String> = None;

        for outcome in rx {
            processed += 1;
            match outcome {
                WorkerOutcome::StatRefresh {
                    file_id,
                    size,
                    mtime,
                } => {
                    if let Err(e) = db.update_file_stat(file_id, size, mtime) {
                        write_err = Some(format!("failed to update file stat: {e}"));
                        break;
                    }
                    summary.skipped_unchanged += 1;
                }
                WorkerOutcome::TryRekey {
                    abs_path,
                    rel_path,
                    identity,
                    streaminfo_md5,
                    duration_s,
                    tags,
                } => {
                    let rekeyed = db
                        .try_rekey_moved_or_retagged_file(
                            root_id,
                            &rel_path,
                            &identity,
                            streaminfo_md5.as_deref(),
                            duration_s,
                            tags.as_deref(),
                            DETECTOR_VERSION,
                            CURRENT_CODE_CHECKSUM,
                            present_rel,
                        )
                        .map_err(|e| format!("DB move/retag re-key failed: {e}"))?;
                    if rekeyed.is_some() {
                        summary.rekeyed_moved += 1;
                    } else {
                        // Rare collision or non-unique match: fall back to full analysis.
                        match analyze_one_isolated(&abs_path) {
                            Ok((analysis, fp)) => {
                                let (item, is_err, dur) =
                                    make_analyzed_item(rel_path, identity, *analysis, fp);
                                if is_err {
                                    summary.errors += 1;
                                } else {
                                    summary.analyzed_ok += 1;
                                    summary.total_audio_s += dur;
                                }
                                pending_batch.push(item);
                            }
                            Err(err_msg) => {
                                summary.errors += 1;
                                pending_batch.push(make_failed_item(rel_path, identity, err_msg));
                            }
                        }
                    }
                }
                WorkerOutcome::Analyzed {
                    rel_path,
                    identity,
                    analysis,
                    fingerprint,
                } => {
                    let (item, is_err, dur) =
                        make_analyzed_item(rel_path, identity, *analysis, fingerprint);
                    if is_err {
                        summary.errors += 1;
                    } else {
                        summary.analyzed_ok += 1;
                        summary.total_audio_s += dur;
                    }
                    pending_batch.push(item);
                }
                WorkerOutcome::Failed {
                    rel_path,
                    identity,
                    error_message,
                } => {
                    summary.errors += 1;
                    pending_batch.push(make_failed_item(rel_path, identity, error_message));
                }
                WorkerOutcome::HashError {
                    rel_path,
                    error_message,
                } => {
                    eprintln!("warning: failed to hash '{rel_path}': {error_message}");
                    summary.errors += 1;
                }
            }

            if pending_batch.len() >= DB_COMMIT_BATCH_SIZE {
                if let Err(e) = db.upsert_track_batch(
                    root_id,
                    Some(run_id),
                    DETECTOR_VERSION,
                    CURRENT_CODE_CHECKSUM,
                    &pending_batch,
                ) {
                    write_err = Some(format!("failed to commit analysis batch: {e}"));
                    break;
                }
                pending_batch.clear();
            }

            if total_queued >= 20 && last_progress.elapsed().as_secs_f64() >= 2.0 {
                eprintln!(
                    "progress: {processed}/{total_queued} queued files processed (ok={}, rekeyed={}, errors={})",
                    summary.analyzed_ok, summary.rekeyed_moved, summary.errors
                );
                last_progress = Instant::now();
            }
        }

        // Flush remaining items in final batch even on cancellation
        if write_err.is_none() && !pending_batch.is_empty() {
            if let Err(e) = db.upsert_track_batch(
                root_id,
                Some(run_id),
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
                &pending_batch,
            ) {
                write_err = Some(format!("failed to commit final analysis batch: {e}"));
            }
        }

        if write_err.is_some() {
            CANCEL_REQUESTED.store(true, Ordering::SeqCst);
        }
        let _ = producer.join();

        if let Some(err) = write_err {
            return Err(err);
        }
        if CANCEL_REQUESTED.load(Ordering::Relaxed) {
            summary.cancelled = true;
        }
    }

    // 5. H5: Safely purge DB records for files deleted from disk under this root
    // (skipped if scan was cancelled, and skips any subtree that failed `read_dir`).
    if !summary.cancelled {
        summary.missing_purged = db.purge_missing_in_root_safe(
            root_id,
            present_rel,
            failed_prefixes,
            opts.force,
            false,
        )?;
    }

    Ok(())
}
