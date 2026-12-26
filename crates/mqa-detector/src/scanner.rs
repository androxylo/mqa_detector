// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Streaming, bounded-memory, panic-isolated parallel read-only FLAC library scanner
//! with worker-side hashing, STREAMINFO MD5 move/retag fast path, batched transactional
//! DB writes, Ctrl-C cooperative cancellation, and safe root-scoped stale-record purging.

use std::collections::{BTreeMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once, OnceLock, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mqa_detector_core::detectors::{analyze_flac_file, analyze_flac_file_with_identity};
use mqa_detector_core::flac::{FlacStreamReader, read_flac_header_only};
use mqa_detector_core::hash::{compute_file_identity, stat_size_mtime_ns};
use mqa_detector_core::scoring::score_track;
use mqa_detector_core::types::{DetectionRecord, DetectorVerdict, FileIdentity, TrackAnalysis};
use mqa_detector_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION, RANKING_VERSION};
use mqa_detector_db::Database;
use mqa_detector_db::models::{FileFreshness, RootRole};
use mqa_detector_db::queries::{BatchWriteItem, normalize_rel_path};
use mqa_detector_db::sanitize_terminal_single_line;
use mqa_detector_match::fingerprint::{CHROMAPRINT_ALGO, compute_chromaprint_bytes};
use rayon::prelude::*;

/// Bounded channel depth between Rayon workers and the main-thread SQLite writer (H1 + H2).
const PIPELINE_CHANNEL_BOUND: usize = 64;

/// Number of analyzed/failed files committed per `BEGIN IMMEDIATE` transaction (H1).
const DB_COMMIT_BATCH_SIZE: usize = 100;

static CANCEL_REQUESTED: AtomicBool = AtomicBool::new(false);
static SCAN_ACTIVE: AtomicBool = AtomicBool::new(false);
static SCAN_SHUTDOWN_SYNC: OnceLock<(Mutex<bool>, Condvar)> = OnceLock::new();
static CTRL_C_HANDLER_INSTALLED: Once = Once::new();

fn scan_shutdown_sync() -> &'static (Mutex<bool>, Condvar) {
    SCAN_SHUTDOWN_SYNC.get_or_init(|| (Mutex::new(false), Condvar::new()))
}

struct ScanActiveGuard;

impl ScanActiveGuard {
    fn enter() -> Self {
        let (lock, _) = scan_shutdown_sync();
        if let Ok(mut done) = lock.lock() {
            *done = false;
        }
        SCAN_ACTIVE.store(true, Ordering::SeqCst);
        Self
    }
}

impl Drop for ScanActiveGuard {
    fn drop(&mut self) {
        SCAN_ACTIVE.store(false, Ordering::SeqCst);
        let (lock, cvar) = scan_shutdown_sync();
        if let Ok(mut done) = lock.lock() {
            *done = true;
            cvar.notify_all();
        }
    }
}

#[cfg(windows)]
unsafe extern "system" {
    fn SetConsoleCtrlHandler(
        handler: Option<unsafe extern "system" fn(u32) -> i32>,
        add: i32,
    ) -> i32;
}

#[cfg(windows)]
unsafe extern "system" fn windows_ctrl_handler(ctrl_type: u32) -> i32 {
    const CTRL_CLOSE_EVENT: u32 = 2;
    const CTRL_LOGOFF_EVENT: u32 = 5;
    const CTRL_SHUTDOWN_EVENT: u32 = 6;
    CANCEL_REQUESTED.store(true, Ordering::SeqCst);
    if matches!(
        ctrl_type,
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
    ) && SCAN_ACTIVE.load(Ordering::SeqCst)
    {
        let (lock, cvar) = scan_shutdown_sync();
        let deadline = Instant::now() + Duration::from_secs(4);
        if let Ok(mut done) = lock.lock() {
            while !*done {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                match cvar.wait_timeout(done, remaining) {
                    Ok((g, res)) => {
                        done = g;
                        if res.timed_out() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    }
    1 // Handled — allow graceful flush of current DB batch and `finish_run`.
}

#[cfg(unix)]
unsafe extern "C" {
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
}

#[cfg(unix)]
extern "C" fn unix_cancel_handler(_sig: i32) {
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
            const SIGHUP: i32 = 1;
            const SIGINT: i32 = 2;
            const SIGTERM: i32 = 15;
            let _ = signal(SIGHUP, unix_cancel_handler);
            let _ = signal(SIGINT, unix_cancel_handler);
            let _ = signal(SIGTERM, unix_cancel_handler);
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
/// excluded directory names, symlinks, and non-UTF-8 paths, while tracking:
/// - `failed_prefixes`: subtrees that encountered directory/entry I/O errors (H5 + M11)
/// - `protected_prefixes`: subtrees skipped intentionally (`--exclude-dir`, symlinks) so existing
///   DB rows under them are never purged as "missing" (M12).
fn collect_flac_files(
    root: &Path,
    dir: &Path,
    exclude_dirs_upper: &[String],
    out: &mut Vec<(PathBuf, String)>,
    failed_prefixes: &mut Vec<String>,
    protected_prefixes: &mut Vec<String>,
) {
    if CANCEL_REQUESTED.load(Ordering::Relaxed) {
        return;
    }
    let dir_rel = || -> String {
        dir.strip_prefix(root)
            .ok()
            .and_then(|p| p.to_str())
            .map(normalize_rel_path)
            .unwrap_or_default()
    };

    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) => {
            let rel = dir_rel();
            eprintln!(
                "warning: cannot read directory '{}': {}",
                sanitize_terminal_single_line(&dir.display().to_string()),
                sanitize_terminal_single_line(&err.to_string())
            );
            failed_prefixes.push(rel.clone());
            protected_prefixes.push(rel);
            return;
        }
    };

    for entry_res in entries {
        if CANCEL_REQUESTED.load(Ordering::Relaxed) {
            return;
        }
        let entry = match entry_res {
            Ok(e) => e,
            Err(err) => {
                // M11: Do not silently ignore per-entry walk errors; protect the parent directory.
                let rel = dir_rel();
                eprintln!(
                    "warning: cannot read entry in '{}': {} (protecting directory from missing-file purge)",
                    sanitize_terminal_single_line(&dir.display().to_string()),
                    sanitize_terminal_single_line(&err.to_string())
                );
                failed_prefixes.push(rel.clone());
                protected_prefixes.push(rel);
                continue;
            }
        };
        let path = entry.path();
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(err) => {
                // M11: Protect entry (or its parent directory if non-UTF-8) on metadata/file_type error.
                let rel = path
                    .strip_prefix(root)
                    .ok()
                    .and_then(|p| p.to_str())
                    .map(normalize_rel_path)
                    .unwrap_or_else(dir_rel);
                eprintln!(
                    "warning: cannot inspect '{}': {} (protecting path from missing-file purge)",
                    sanitize_terminal_single_line(&path.display().to_string()),
                    sanitize_terminal_single_line(&err.to_string())
                );
                failed_prefixes.push(rel.clone());
                protected_prefixes.push(rel);
                continue;
            }
        };

        // M13: Reject non-UTF-8 file/directory names cleanly instead of storing lossy U+FFFD paths.
        let Some(name_str) = entry.file_name().to_str().map(str::to_string) else {
            eprintln!(
                "warning: skipping non-UTF-8 path '{}' (cannot represent losslessly in UTF-8 database)",
                sanitize_terminal_single_line(&path.display().to_string())
            );
            continue;
        };
        let Some(rel_str) = path
            .strip_prefix(root)
            .ok()
            .and_then(|p| p.to_str())
            .map(normalize_rel_path)
        else {
            eprintln!(
                "warning: skipping non-UTF-8 path '{}' (cannot represent losslessly in UTF-8 database)",
                sanitize_terminal_single_line(&path.display().to_string())
            );
            continue;
        };

        if ft.is_symlink() {
            // M12: Protect skipped symlinked paths so previously tracked rows underneath are not purged.
            protected_prefixes.push(rel_str);
            continue;
        }
        if ft.is_dir() {
            if is_skipped_system_dir(&name_str) {
                continue;
            }
            if exclude_dirs_upper
                .iter()
                .any(|ex| ex == &name_str.to_ascii_uppercase())
            {
                // M12: Protect `--exclude-dir` subtrees so existing DB rows are not purged on rescan.
                protected_prefixes.push(rel_str);
                continue;
            }
            collect_flac_files(
                root,
                &path,
                exclude_dirs_upper,
                out,
                failed_prefixes,
                protected_prefixes,
            );
        } else if ft.is_file() {
            // Skip macOS AppleDouble resource forks (`._*.flac`)
            if name_str.starts_with("._") {
                continue;
            }
            let is_flac = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("flac"));
            if is_flac {
                out.push((path, rel_str));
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
    /// Optional newline-delimited list of FLAC paths to scan instead of walking the full folder.
    pub file_list: Option<PathBuf>,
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
    pub crashed: bool,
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
        mtime_subsec_ns: u32,
    },
    /// Potential move or retag fast path (M8) — worker skipped full audio decode.
    TryRekey {
        abs_path: PathBuf,
        rel_path: String,
        identity: FileIdentity,
        streaminfo_md5: Option<String>,
        duration_s: Option<f64>,
        tags: Option<Vec<(String, String)>>,
        vendor_string: Option<Option<String>>,
    },
    /// Full analysis succeeded (with PCM buffer already freed!).
    Analyzed {
        rel_path: String,
        identity: FileIdentity,
        analysis: Box<TrackAnalysis>,
        fingerprint: Option<Vec<u8>>,
    },
    /// Decode error or IO error (H1).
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
    /// Internal worker panic isolated by `catch_unwind` (N5).
    WorkerPanic {
        rel_path: String,
        error_message: String,
    },
}

fn analyze_one_isolated(abs_path: &Path) -> Result<(Box<TrackAnalysis>, Option<Vec<u8>>), String> {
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

type IsolatedAnalysisWithIdentity = (FileIdentity, Box<TrackAnalysis>, Option<Vec<u8>>);

fn analyze_one_with_identity_isolated(
    abs_path: &Path,
) -> Result<IsolatedAnalysisWithIdentity, String> {
    let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
        analyze_flac_file_with_identity(abs_path).map(|(identity, mut analysis)| {
            let fp = compute_chromaprint_bytes(&analysis.chromaprint_pcm_11025);
            let _ = std::mem::take(&mut analysis.chromaprint_pcm_11025);
            (identity, Box::new(analysis), fp)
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

/// M18: Verify every FLAC frame (CRC-8/CRC-16, total sample count, and recomputed RFC 9639 PCM MD5)
/// before trusting the STREAMINFO MD5 retag fast path. This skips the DSP detectors and
/// Chromaprint fingerprinting while ensuring post-header audio corruption or truncation can never
/// be masked as a benign metadata retag.
fn verify_flac_audio_matches_md5(path: &Path, expected_md5: &str) -> bool {
    let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let mut reader = match FlacStreamReader::open(path) {
            Ok(r) => r,
            Err(_) => return false,
        };
        let expected_samples = reader.header().total_samples;
        loop {
            match reader.next_frame() {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => return false,
            }
        }
        if let Some(exp) = expected_samples
            && reader.decoded_frames() != exp
        {
            return false;
        }
        reader.computed_md5() == Some(expected_md5)
    }));
    caught.unwrap_or(false)
}

fn process_queued_task(
    task: &QueuedTask,
    fresh_sha256s: &HashSet<String>,
    fresh_md5s: &HashSet<String>,
) -> WorkerOutcome {
    // Single-pass optimization: when scanning a brand-new/stale file with no move/retag fast-path
    // candidates, tee SHA-256 + 4 KiB head hash directly into FLAC decoding (reads file once).
    if matches!(task.freshness, FileFreshness::StaleOrMissing)
        && fresh_sha256s.is_empty()
        && fresh_md5s.is_empty()
    {
        return match analyze_one_with_identity_isolated(&task.abs_path) {
            Ok((identity, analysis, fp)) => WorkerOutcome::Analyzed {
                rel_path: task.rel_path.clone(),
                identity,
                analysis,
                fingerprint: fp,
            },
            Err(error_message) => match compute_file_identity(&task.abs_path) {
                Ok(identity) => WorkerOutcome::Failed {
                    rel_path: task.rel_path.clone(),
                    identity,
                    error_message,
                },
                Err(hash_err) => WorkerOutcome::HashError {
                    rel_path: task.rel_path.clone(),
                    error_message: hash_err,
                },
            },
        };
    }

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
                    mtime_subsec_ns: identity.mtime_subsec_ns,
                };
            }
            // Bytes changed on an existing path: check FLAC header STREAMINFO MD5 AND verify
            // decoded audio frames match that MD5 before taking the M8 retag fast path (M18).
            if !fresh_md5s.is_empty()
                && let Ok(hdr) = read_flac_header_only(&task.abs_path)
                && let Some(md5) = hdr.streaminfo_md5.as_deref()
                && fresh_md5s.contains(md5)
                && verify_flac_audio_matches_md5(&task.abs_path, md5)
            {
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
                    vendor_string: Some(hdr.vendor_string),
                };
            }
        }
        FileFreshness::StaleOrMissing => {
            // M8 move fast path: exact SHA-256 match (cryptographically covers entire file)
            if fresh_sha256s.contains(&identity.file_sha256) {
                return WorkerOutcome::TryRekey {
                    abs_path: task.abs_path.clone(),
                    rel_path: task.rel_path.clone(),
                    identity,
                    streaminfo_md5: None,
                    duration_s: None,
                    tags: None,
                    vendor_string: None,
                };
            }
            // M8 + M18 move + retag fast path: STREAMINFO MD5 header match verified against decoded audio
            if !fresh_md5s.is_empty()
                && let Ok(hdr) = read_flac_header_only(&task.abs_path)
                && let Some(md5) = hdr.streaminfo_md5.as_deref()
                && fresh_md5s.contains(md5)
                && verify_flac_audio_matches_md5(&task.abs_path, md5)
            {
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
                    vendor_string: Some(hdr.vendor_string),
                };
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

fn run_queued_task_isolated(
    task: &QueuedTask,
    fresh_sha256s: &HashSet<String>,
    fresh_md5s: &HashSet<String>,
) -> WorkerOutcome {
    match std::panic::catch_unwind(AssertUnwindSafe(|| {
        process_queued_task(task, fresh_sha256s, fresh_md5s)
    })) {
        Ok(outcome) => outcome,
        Err(payload) => {
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "unknown panic".to_string()
            };
            WorkerOutcome::WorkerPanic {
                rel_path: task.rel_path.clone(),
                error_message: format!("analysis panicked: {msg}"),
            }
        }
    }
}

fn has_symlink_component(base: &Path, rel: &Path) -> bool {
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        if let std::path::Component::Normal(seg) = comp {
            cur.push(seg);
            if std::fs::symlink_metadata(&cur)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
            {
                return true;
            }
        }
    }
    false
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
    let _scan_active_guard = ScanActiveGuard::enter();

    let started = Instant::now();
    let canonical = std::fs::canonicalize(folder)
        .unwrap_or_else(|_| folder.to_path_buf())
        .to_string_lossy()
        .to_string();

    // M2: Refuses to silently flip an existing root's role unless `--reassign-role` was passed.
    let root = db.upsert_root(&canonical, opts.role, opts.reassign_role)?;

    // Warn (non-fatal) if the scanned root is strictly nested inside or contains another root.
    if let Ok(existing_roots) = db.list_roots() {
        let norm_cmp = |p: &str| -> String {
            let s = if cfg!(windows) {
                p.replace('\\', "/")
            } else {
                p.to_string()
            };
            let s = s.trim_end_matches('/').to_string();
            if cfg!(windows) {
                s.to_ascii_lowercase()
            } else {
                s
            }
        };
        let cur_cmp = norm_cmp(&canonical);
        for other in existing_roots {
            if other.id == root.id {
                continue;
            }
            let oth_cmp = norm_cmp(&other.path);
            if cur_cmp.starts_with(&format!("{oth_cmp}/")) {
                eprintln!(
                    "warning: scan root '{}' is nested inside already-registered root '{}' (role '{}'); files inside may be tracked twice",
                    sanitize_terminal_single_line(&canonical),
                    sanitize_terminal_single_line(&other.path),
                    other.role.as_str()
                );
            } else if oth_cmp.starts_with(&format!("{cur_cmp}/")) {
                eprintln!(
                    "warning: scan root '{}' contains already-registered root '{}' (role '{}'); files inside may be tracked twice",
                    sanitize_terminal_single_line(&canonical),
                    sanitize_terminal_single_line(&other.path),
                    other.role.as_str()
                );
            }
        }
    }

    // 2. Discover .flac files strictly read-only (either from `--file-list` or recursive walk).
    // M20: Do NOT purge stale code before discovery/analysis; stale rows on disk re-analyze in place,
    // and leftover stale rows are purged only after a full non-cancelled scan finishes.
    let exclude_upper: Vec<String> = opts
        .exclude_dirs
        .iter()
        .map(|s| s.to_ascii_uppercase())
        .collect();
    let mut discovered: Vec<(PathBuf, String)> = Vec::new();
    let mut failed_prefixes: Vec<String> = Vec::new();
    let mut protected_prefixes: Vec<String> = Vec::new();
    let scan_root_canon = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    if let Some(list_path) = &opts.file_list {
        let raw = std::fs::read_to_string(list_path)
            .map_err(|e| format!("failed to read --file-list '{}': {e}", list_path.display()))?;
        let canon_root = std::fs::canonicalize(folder).map_err(|e| {
            format!(
                "failed to canonicalize scan root '{}': {e}",
                folder.display()
            )
        })?;
        let mut seen_rel: HashSet<String> = HashSet::new();
        for line in raw.lines() {
            let trimmed = line.trim().trim_start_matches('\u{feff}');
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let raw_path = if cfg!(windows) {
                PathBuf::from(trimmed.replace('/', "\\"))
            } else {
                PathBuf::from(trimmed)
            };
            if raw_path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                eprintln!(
                    "warning: --file-list entry contains '..' and was skipped: '{}'",
                    sanitize_terminal_single_line(trimmed)
                );
                continue;
            }
            let abs = if raw_path.is_absolute() {
                raw_path.clone()
            } else {
                folder.join(&raw_path)
            };
            let is_flac = abs
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("flac"));
            if !is_flac {
                continue;
            }
            let meta = match std::fs::symlink_metadata(&abs) {
                Ok(m) => m,
                Err(_) => {
                    eprintln!(
                        "warning: --file-list path not found: '{}'",
                        sanitize_terminal_single_line(&abs.display().to_string())
                    );
                    continue;
                }
            };
            if meta.file_type().is_symlink() {
                eprintln!(
                    "warning: --file-list symlink skipped: '{}'",
                    sanitize_terminal_single_line(&abs.display().to_string())
                );
                continue;
            }
            if !meta.file_type().is_file() {
                eprintln!(
                    "warning: --file-list non-regular file skipped: '{}'",
                    sanitize_terminal_single_line(&abs.display().to_string())
                );
                continue;
            }
            let has_symlink_ancestor = if !raw_path.is_absolute() {
                has_symlink_component(folder, &raw_path)
            } else if let Ok(rel_in) = raw_path.strip_prefix(folder) {
                has_symlink_component(folder, rel_in)
            } else if let Ok(rel_in) = raw_path.strip_prefix(&canon_root) {
                has_symlink_component(&canon_root, rel_in)
            } else {
                false
            };
            if has_symlink_ancestor {
                eprintln!(
                    "warning: --file-list entry traverses symlink and was skipped: '{}'",
                    sanitize_terminal_single_line(&abs.display().to_string())
                );
                continue;
            }
            let canon_abs = match std::fs::canonicalize(&abs) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!(
                        "warning: failed to canonicalize --file-list path '{}': {}",
                        sanitize_terminal_single_line(&abs.display().to_string()),
                        sanitize_terminal_single_line(&e.to_string())
                    );
                    continue;
                }
            };
            let rel_path = match canon_abs.strip_prefix(&canon_root) {
                Ok(r) if !r.as_os_str().is_empty() => r,
                _ => {
                    eprintln!(
                        "warning: --file-list path outside scan root skipped: '{}'",
                        sanitize_terminal_single_line(&abs.display().to_string())
                    );
                    continue;
                }
            };
            let Some(rel_str) = rel_path.to_str() else {
                eprintln!(
                    "warning: skipping non-UTF-8 --file-list path '{}' (cannot represent losslessly in UTF-8 database)",
                    sanitize_terminal_single_line(&abs.display().to_string())
                );
                continue;
            };
            let rel = normalize_rel_path(rel_str);
            if seen_rel.insert(rel.clone()) {
                discovered.push((canon_abs, rel));
            }
        }
    } else {
        collect_flac_files(
            folder,
            folder,
            &exclude_upper,
            &mut discovered,
            &mut failed_prefixes,
            &mut protected_prefixes,
        );
    }
    if CANCEL_REQUESTED.load(Ordering::Relaxed) {
        return Ok(ScanSummary {
            root_path: canonical,
            discovered: discovered.len(),
            cancelled: true,
            elapsed_s: started.elapsed().as_secs_f64(),
            ..Default::default()
        });
    }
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

    let mode = if opts.file_list.is_some() {
        "file-list"
    } else if opts.sample.is_some() {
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
        stale_code_purged: 0,
        failed_dirs: failed_prefixes.len(),
        ..Default::default()
    };

    // Execute scan body and ALWAYS call `finish_run` afterwards even on cancellation or error.
    let body_res = run_scan_body(
        db,
        root.id,
        run_id,
        &scan_root_canon,
        opts,
        discovered,
        &present_rel,
        &protected_prefixes,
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
    scan_root: &Path,
    opts: &ScanOptions,
    discovered: Vec<(PathBuf, String)>,
    present_rel: &HashSet<String>,
    protected_prefixes: &[String],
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
    let mut errored_rel: Vec<String> = Vec::new();
    for (abs_path, rel_path) in discovered {
        if CANCEL_REQUESTED.load(Ordering::Relaxed) {
            summary.cancelled = true;
            break;
        }
        let (size, mtime, mtime_subsec_ns) = match stat_size_mtime_ns(&abs_path) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("warning: {}", sanitize_terminal_single_line(&e));
                errored_rel.push(rel_path);
                summary.errors += 1;
                continue;
            }
        };

        let freshness = db
            .check_file_freshness_ns(
                root_id,
                &rel_path,
                size,
                mtime,
                mtime_subsec_ns,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .map_err(|e| format!("DB freshness query failed: {e}"))?;

        if let FileFreshness::UpToDate { .. } = &freshness
            && !opts.verify_checksum
        {
            summary.skipped_unchanged += 1;
            continue;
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
                    let outcome = run_queued_task_isolated(task, &sha_ref, &md5_ref);
                    let _ = sender.send(outcome);
                });
            };
            if let Some(n) = jobs
                && let Ok(pool) = rayon::ThreadPoolBuilder::new()
                    .num_threads(n.max(1))
                    .build()
            {
                pool.install(run_pool);
                return;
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
                let input = mqa_detector_core::scoring::ScoringInput {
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
                analysis: Box::new(analysis),
                fingerprint: fp.map(|b| (CHROMAPRINT_ALGO.to_string(), b)),
                score: score_opt,
            };
            (item, is_err, dur)
        };

        let make_failed_item =
            |rel_path: String, identity: FileIdentity, error_message: String| -> BatchWriteItem {
                let score_opt = if opts.auto_rank {
                    let input = mqa_detector_core::scoring::ScoringInput {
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
                    mtime_subsec_ns,
                } => {
                    if let Err(e) = db.update_file_stat_ns(file_id, size, mtime, mtime_subsec_ns) {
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
                    vendor_string,
                } => {
                    // H1: Never abort the scan or drop pending_batch on a re-key DB error;
                    // log a warning and seamlessly fall back to full analysis.
                    let partial_scan_root = if opts.file_list.is_some() {
                        Some(scan_root)
                    } else {
                        None
                    };
                    let vendor_opt = vendor_string.as_ref().map(|v| v.as_deref());
                    let rekeyed = match db.try_rekey_moved_or_retagged_file_checked(
                        root_id,
                        &rel_path,
                        &identity,
                        streaminfo_md5.as_deref(),
                        duration_s,
                        tags.as_deref(),
                        vendor_opt,
                        Some(&abs_path),
                        DETECTOR_VERSION,
                        CURRENT_CODE_CHECKSUM,
                        present_rel,
                        partial_scan_root,
                    ) {
                        Ok(id_opt) => id_opt,
                        Err(e) => {
                            eprintln!(
                                "warning: move/retag re-key failed for '{}': {}; falling back to full analysis",
                                sanitize_terminal_single_line(&rel_path),
                                sanitize_terminal_single_line(&e.to_string())
                            );
                            None
                        }
                    };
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
                    eprintln!(
                        "warning: failed to hash '{}': {}",
                        sanitize_terminal_single_line(&rel_path),
                        sanitize_terminal_single_line(&error_message)
                    );
                    errored_rel.push(rel_path);
                    summary.errors += 1;
                }
                WorkerOutcome::WorkerPanic {
                    rel_path,
                    error_message,
                } => {
                    eprintln!(
                        "warning: analysis panicked on '{}': {}",
                        sanitize_terminal_single_line(&rel_path),
                        sanitize_terminal_single_line(&error_message)
                    );
                    errored_rel.push(rel_path);
                    summary.errors += 1;
                    summary.crashed = true;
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

        // Flush remaining items in final batch even on cancellation or prior non-batch error (H1)
        if !pending_batch.is_empty()
            && let Err(e) = db.upsert_track_batch(
                root_id,
                Some(run_id),
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
                &pending_batch,
            )
            && write_err.is_none()
        {
            write_err = Some(format!("failed to commit final analysis batch: {e}"));
        }

        if write_err.is_some() {
            CANCEL_REQUESTED.store(true, Ordering::SeqCst);
        }
        let producer_panicked = producer.join().is_err();

        if let Some(err) = write_err {
            return Err(err);
        }
        if producer_panicked {
            eprintln!(
                "error: scan worker pool panicked; marking scan incomplete and skipping purges (internal error, please report)"
            );
            summary.crashed = true;
            summary.errors += 1;
        }
        if CANCEL_REQUESTED.load(Ordering::Relaxed) {
            summary.cancelled = true;
        }
    }

    // 5. M1 + M20 + SYS-2: Purge leftover stale-code rows ONLY after a full, non-cancelled, non-crashed
    // scan finishes (never during `--sample`, `--file-list`, cancelled/crashed runs, or empty/unmounted
    // roots), and only for files that were actually rediscovered and did not error this run. Absent rows
    // are deferred to `purge_missing_in_root_safe` so the H2/20% guard always sees them.
    if !summary.cancelled
        && !summary.crashed
        && opts.sample.is_none()
        && opts.file_list.is_none()
        && (!present_rel.is_empty() || opts.force)
    {
        let mut stale_protected: Vec<String> = protected_prefixes.to_vec();
        stale_protected.extend(errored_rel);
        let stale_report = db
            .purge_stale_code_in_root_protected(
                root_id,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
                &stale_protected,
                Some(present_rel),
                false,
            )
            .map_err(|e| format!("failed to purge stale code records: {e}"))?;
        summary.stale_code_purged = stale_report.stale_code_files;
    }

    // 6. H2 + H5 + M12: Safely purge DB records for files deleted from disk under this root
    // (skipped if scan was cancelled/crashed, targeted `--file-list`, or subtrees were protected/unreadable).
    if !summary.cancelled && !summary.crashed && opts.file_list.is_none() {
        summary.missing_purged = db.purge_missing_in_root_safe(
            root_id,
            present_rel,
            protected_prefixes,
            opts.force,
            false,
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod worker_panic_tests {
    use super::*;

    fn isolate_with<F: FnOnce() -> WorkerOutcome>(rel_path: &str, f: F) -> WorkerOutcome {
        match std::panic::catch_unwind(AssertUnwindSafe(f)) {
            Ok(o) => o,
            Err(payload) => {
                let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                    (*s).to_string()
                } else if let Some(s) = payload.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "unknown panic".to_string()
                };
                WorkerOutcome::WorkerPanic {
                    rel_path: rel_path.to_string(),
                    error_message: format!("analysis panicked: {msg}"),
                }
            }
        }
    }

    #[test]
    fn worker_panic_maps_to_worker_panic_instead_of_aborting_pool() {
        let outcome = isolate_with("Album/bad.flac", || {
            panic!("simulated metadata parser panic");
        });
        match outcome {
            WorkerOutcome::WorkerPanic {
                rel_path,
                error_message,
            } => {
                assert_eq!(rel_path, "Album/bad.flac");
                assert!(
                    error_message.contains("simulated metadata parser panic"),
                    "got: {error_message}"
                );
            }
            _ => panic!("expected WorkerOutcome::WorkerPanic on worker panic"),
        }
    }
}
