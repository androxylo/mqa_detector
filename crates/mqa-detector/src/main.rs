// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! `mqa-detector` CLI: read-only FLAC library scanner, quality ranker,
//! stale-record purger, alternative-folder replacement comparator, and read-only MCP server.

mod report;
mod scanner;
mod setup;

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};

use clap::{Parser, Subcommand, ValueEnum};
use mqa_detector_core::scoring::{ScoringWeights, score_track};
use mqa_detector_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION, RANKING_VERSION};
use mqa_detector_db::Database;
use mqa_detector_db::glossary::{CLI_DEFECT_AND_METRIC_GLOSSARY, CLI_DEFECT_GLOSSARY};
use mqa_detector_db::models::{PurgeReport, RootRole};
use mqa_detector_db::queries::format_unix_rfc3339;
use mqa_detector_db::stats::{compute_library_stats, render_stats_text};
use mqa_detector_db::trends::{DateAxis, TimeBucket, compute_date_trends, render_trends_text};
use mqa_detector_match::compare::{CompareOptions, run_comparison};

use crate::report::{
    ReportFilter, ReportFormat, render_report, sanitize_terminal, sanitize_terminal_single_line,
};
use crate::scanner::{SampleMode, ScanOptions, scan_folder};

#[derive(Parser)]
#[command(
    name = "mqa-detector",
    version,
    about = "Read-only Free Lossless Audio Codec (FLAC) library auditor: detects fake hi-res, lossy origin, MQA encoding, surround bitstreams, dynamic range, defects, and ranks quality",
    after_help = "QUICK START:\n  1. mqa-detector scan <folder>\n  2. mqa-detector report --format table --only flagged\n  3. mqa-detector mcp config --client claude-desktop\n\nThird-party format names (e.g. MQA, AccurateRip, HDCD, DTS, Dolby) are trademarks of their owners, used only to describe detection/compatibility.",
    after_long_help = CLI_DEFECT_AND_METRIC_GLOSSARY
)]
struct Cli {
    /// Path to SQLite database file (run `mqa-detector doctor` to see resolved OS-standard default)
    #[arg(long, global = true)]
    db: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Scan a Free Lossless Audio Codec (FLAC) folder read-only, purging stale code records and missing files automatically
    #[command(after_long_help = CLI_DEFECT_GLOSSARY)]
    Scan {
        /// Folder containing Free Lossless Audio Codec (FLAC) audio files
        folder: PathBuf,
        /// Library role for comparison (`primary` or `alternative`)
        #[arg(long, default_value = "primary")]
        role: String,
        /// Allow changing the role of an already-registered library root
        #[arg(long)]
        reassign_role: bool,
        /// Number of parallel worker threads
        #[arg(long)]
        jobs: Option<usize>,
        /// Pilot scan: randomly select N tracks from the folder
        #[arg(long)]
        sample: Option<usize>,
        /// Sampling strategy (`uniform` across all files, or `dirs` round-robin across random directories)
        #[arg(long, value_enum, default_value_t = CliSampleMode::Uniform)]
        sample_mode: CliSampleMode,
        /// When sampling, select only tracks not yet present and fresh in the database (for multi-wave sampling)
        #[arg(long)]
        sample_new: bool,
        /// Optional random number generator seed for reproducible `--sample` selection
        #[arg(long)]
        seed: Option<u64>,
        /// Directory name(s) to exclude during discovery (repeatable, case-insensitive)
        #[arg(long = "exclude-dir")]
        exclude_dirs: Vec<String>,
        /// Optional newline-delimited list of specific Free Lossless Audio Codec (FLAC) file paths (absolute or relative to folder) to scan
        #[arg(long)]
        file_list: Option<PathBuf>,
        /// Re-verify full-file Secure Hash Algorithm 256-bit (SHA-256) checksum even when size and modification time match
        #[arg(long)]
        verify_checksum: bool,
        /// Skip automatic quality scoring right after scanning
        #[arg(long)]
        no_rank: bool,
        /// Override the >20% missing-file automatic purge safety guard
        #[arg(long)]
        force: bool,
    },
    /// Compute and display a library-wide statistical summary (audio formats, quality grades, loudness/dynamic-range metrics, and defect detector hit rates)
    #[command(after_long_help = CLI_DEFECT_AND_METRIC_GLOSSARY)]
    Stats {
        /// Optional library role filter (`primary` or `alternative`)
        #[arg(long)]
        role: Option<String>,
        /// Number of lowest-ranked and highest-ranked tracks to highlight (default 10)
        #[arg(long, default_value_t = 10)]
        top: usize,
        /// Output JavaScript Object Notation (JSON) summary
        #[arg(long)]
        json: bool,
    },
    /// Purge stale database records (outdated detector code checksums, deleted files, expired timestamps, or all records)
    Purge {
        /// Purge records analyzed with an older detector version or code checksum (default when no flags given)
        #[arg(long)]
        stale_code: bool,
        /// Purge records whose files no longer exist on disk (skips unmounted or inaccessible roots)
        #[arg(long)]
        missing: bool,
        /// Purge records analyzed earlier than this age (for example `30d`, `12h`, `3600s`; `0` requires `--force` unless `--dry-run`)
        #[arg(long)]
        older_than: Option<String>,
        /// Purge all analyzed file records from the database (requires `--force` unless `--dry-run`)
        #[arg(long)]
        all: bool,
        /// Report what would be purged without deleting anything
        #[arg(long)]
        dry_run: bool,
        /// Override safety guards (such as >20% or empty-root missing-file protection, `--all`, or `--older-than 0`)
        #[arg(long)]
        force: bool,
        /// Output JavaScript Object Notation (JSON) summary
        #[arg(long)]
        json: bool,
    },
    /// Recompute quality scores and A-F grades from stored metrics without re-decoding audio
    #[command(after_long_help = CLI_DEFECT_GLOSSARY)]
    Rank {
        /// Optional JavaScript Object Notation (JSON) file overriding scoring weights (validated and persisted as active weights)
        #[arg(long)]
        weights: Option<PathBuf>,
    },
    /// Match primary vs alternative library roots and flag better-quality track and album replacements
    #[command(after_long_help = CLI_DEFECT_GLOSSARY)]
    Compare {
        /// Optional primary root path filter (defaults to all `primary` roots)
        primary: Option<String>,
        /// Optional alternative root path filter (defaults to all `alternative` roots)
        alternative: Option<String>,
        /// Minimum quality score improvement margin required to recommend replacement (default 8.0)
        #[arg(long, default_value_t = 8.0)]
        margin: f64,
    },
    /// Generate a library quality or better-copy replacement report
    #[command(after_long_help = CLI_DEFECT_AND_METRIC_GLOSSARY)]
    Report {
        /// Output format: text table (`table`), comma-separated values (`csv`), JavaScript Object Notation (`json`), or web page (`html`)
        #[arg(long, value_enum, default_value_t = CliFormat::Table)]
        format: CliFormat,
        /// Track filter: `all`, `flagged` (any detected defect or score below 70), `mqa` (Master Quality Authenticated signal or tag), or `replace` (replacement recommendations)
        #[arg(long, value_enum, default_value_t = CliFilter::All)]
        only: CliFilter,
        /// Optional output file path outside music roots (defaults to standard output)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Allow overwriting an existing `--out` report file
        #[arg(long)]
        force: bool,
    },
    /// Explain every audio metric, detected defect, timestamp, checksum, and score deduction for one track
    #[command(after_long_help = CLI_DEFECT_AND_METRIC_GLOSSARY)]
    Explain {
        /// Full path, relative path, unique substring, or >=8-character Secure Hash Algorithm 256-bit (SHA-256) prefix
        file: String,
        /// Output full JavaScript Object Notation (JSON) document
        #[arg(long)]
        json: bool,
    },
    /// Show database status, active detector code checksum, analysis timestamps, and stale record counts
    Status {
        /// Output JavaScript Object Notation (JSON) summary
        #[arg(long)]
        json: bool,
    },
    /// Analyze audio quality trends versus file creation or modification date (time cohorts, rank/linear correlations, and 95% bootstrap confidence intervals)
    #[command(after_long_help = CLI_DEFECT_AND_METRIC_GLOSSARY)]
    Trends {
        /// Timestamp axis (`created` = operating-system file creation date, `modified` = file last-modified time)
        #[arg(long, value_enum, default_value_t = CliDateAxis::Created)]
        by: CliDateAxis,
        /// Time cohort grouping (`month`, `quarter`, or `year`)
        #[arg(long, value_enum, default_value_t = CliTimeBucket::Month)]
        bucket: CliTimeBucket,
        /// Optional library role filter (`primary` or `alternative`)
        #[arg(long)]
        role: Option<String>,
        /// Output JavaScript Object Notation (JSON) summary
        #[arg(long)]
        json: bool,
    },
    /// Check database path resolution, SQLite status, PATH visibility, and MCP client registration
    Doctor {
        /// Output JSON diagnostics
        #[arg(long)]
        json: bool,
    },
    /// Print embedded third-party Rust crate license notices
    Licenses,
    /// Run a strictly read-only Model Context Protocol (MCP) server over stdio, or generate/install client config
    #[command(after_long_help = CLI_DEFECT_AND_METRIC_GLOSSARY)]
    Mcp {
        #[command(subcommand)]
        action: Option<McpAction>,
    },
}

#[derive(Subcommand)]
enum McpAction {
    /// Print an MCP client config snippet using absolute executable and database paths
    Config {
        /// Client format (`claude-desktop`, `claude-code`, `cursor`, `vscode`, `generic`)
        #[arg(long, default_value = "claude-desktop")]
        client: String,
    },
    /// Merge this MCP server into a client config file atomically (keeps other servers + writes .bak)
    Install {
        /// Client to configure (`claude-desktop`, or prints command for `claude-code`)
        #[arg(long, default_value = "claude-desktop")]
        client: String,
        /// Print the merged JSON without writing files
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum CliSampleMode {
    Uniform,
    Dirs,
}

#[derive(Clone, Copy, ValueEnum)]
enum CliDateAxis {
    Created,
    Modified,
}

#[derive(Clone, Copy, ValueEnum)]
enum CliTimeBucket {
    Month,
    Quarter,
    Year,
}

#[derive(Clone, Copy, ValueEnum)]
enum CliFormat {
    Table,
    Csv,
    Json,
    Html,
}

#[derive(Clone, Copy, ValueEnum)]
enum CliFilter {
    All,
    Flagged,
    Mqa,
    Replace,
}

const FORBIDDEN_REPORT_EXTENSIONS: &[&str] = &[
    "flac", "wav", "aiff", "aif", "mp3", "m4a", "aac", "ogg", "opus", "dsf", "dff", "wv", "alac",
    "ape", "pcm", "mka", "wma",
];

fn normalize_path_for_prefix_check(p: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(p) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (p.parent(), p.file_name()) {
        let parent_resolved = if parent.as_os_str().is_empty() {
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            fs::canonicalize(&cwd).unwrap_or(cwd)
        } else {
            fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf())
        };
        return parent_resolved.join(name);
    }
    p.to_path_buf()
}

fn is_path_inside(candidate: &Path, dir: &Path) -> bool {
    let c = normalize_path_for_prefix_check(candidate);
    let d = normalize_path_for_prefix_check(dir);
    if cfg!(windows) {
        let cs = c.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
        let ds = d
            .to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_ascii_lowercase();
        cs == ds || cs.starts_with(&format!("{ds}/"))
    } else {
        c.starts_with(&d)
    }
}

fn append_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

fn normalized_cmp_string(p: &Path) -> String {
    let norm = normalize_path_for_prefix_check(p);
    let s = norm.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        s.to_ascii_lowercase()
    } else {
        s
    }
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        normalized_cmp_string(a) == normalized_cmp_string(b)
    } else {
        normalize_path_for_prefix_check(a) == normalize_path_for_prefix_check(b)
    }
}

/// Collect `path`, its canonicalized target (following symlinks if present), and any direct
/// `read_link` target (catching dangling symlinks to forbidden audio files or roots).
fn collect_candidate_targets(path: &Path) -> Vec<PathBuf> {
    let mut targets = vec![path.to_path_buf(), normalize_path_for_prefix_check(path)];
    if let Ok(link_target) = fs::read_link(path) {
        let resolved = if link_target.is_absolute() {
            link_target
        } else if let Some(parent) = path.parent() {
            parent.join(link_target)
        } else {
            link_target
        };
        targets.push(resolved.clone());
        targets.push(normalize_path_for_prefix_check(&resolved));
    }
    targets
}

fn check_db_path_outside_root_list(root_paths: &[String], db_path: &Path) -> Result<(), String> {
    let targets = collect_candidate_targets(db_path);
    for root in root_paths {
        let root_path = Path::new(root);
        for target in &targets {
            if is_path_inside(target, root_path) {
                return Err(format!(
                    "refusing to write to database '{}' located inside registered music root '{}' (music folders must stay strictly read-only)",
                    db_path.display(),
                    root
                ));
            }
        }
    }
    Ok(())
}

/// Strictly read-only preflight check before `Database::open` / `open_existing` so an existing
/// DB sitting inside a registered music root is refused BEFORE WAL activation or migrations write
/// anything into the music folder.
fn preflight_ensure_db_outside_roots(db_path: &Path) -> Result<(), String> {
    let root_paths = Database::list_root_paths_readonly(db_path)?;
    check_db_path_outside_root_list(&root_paths, db_path)
}

fn ensure_db_outside_roots(db: &Database, db_path: &Path) -> Result<(), String> {
    let roots = db
        .list_roots()
        .map_err(|e| format!("failed to query roots: {e}"))?;
    let root_paths: Vec<String> = roots.into_iter().map(|r| r.path).collect();
    check_db_path_outside_root_list(&root_paths, db_path)
}

fn validate_report_out_path(db: &Database, db_path: &Path, out_path: &Path) -> Result<(), String> {
    let targets = collect_candidate_targets(out_path);

    // M28: Check both the literal `--out` path and any symlink target against forbidden audio extensions.
    for target in &targets {
        if let Some(ext) = target.extension().and_then(|e| e.to_str()) {
            let lower = ext.to_ascii_lowercase();
            if FORBIDDEN_REPORT_EXTENSIONS.contains(&lower.as_str()) {
                return Err(format!(
                    "refusing to write report to audio-extension path '{}' (target '{}'; read-only audio safeguard)",
                    out_path.display(),
                    target.display()
                ));
            }
        }
    }

    // M28: Never overwrite the live SQLite database or its WAL/SHM/journal sidecar files.
    let protected_db_paths = [
        db_path.to_path_buf(),
        append_path_suffix(db_path, "-wal"),
        append_path_suffix(db_path, "-shm"),
        append_path_suffix(db_path, "-journal"),
    ];
    for target in &targets {
        for protected in &protected_db_paths {
            if paths_equal(target, protected) {
                return Err(format!(
                    "refusing to write report '{}' over active SQLite database or journal file '{}'",
                    out_path.display(),
                    protected.display()
                ));
            }
        }
    }

    let roots = db
        .list_roots()
        .map_err(|e| format!("failed to query roots: {e}"))?;
    for root in &roots {
        let root_path = Path::new(&root.path);
        for target in &targets {
            if is_path_inside(target, root_path) {
                return Err(format!(
                    "refusing to write report '{}' inside registered music root '{}' (read-only music folder safeguard)",
                    out_path.display(),
                    root.path
                ));
            }
        }
    }
    Ok(())
}

static REPORT_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// M28: Write `--out` report atomically via a same-directory temporary file + link/rename so a
/// failed write never leaves a partial or truncated file behind.
fn write_report_atomically(out_path: &Path, contents: &[u8], force: bool) -> Result<(), String> {
    if !force && out_path.symlink_metadata().is_ok() {
        return Err(format!(
            "refusing to overwrite existing file '{}' (pass --force to overwrite)",
            out_path.display()
        ));
    }

    let parent = match out_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let base_name = out_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("report");

    let pid = std::process::id();
    let (mut tmp_file, tmp_path) = loop {
        let seq = REPORT_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{base_name}.mqd_tmp_{pid}_{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => break (f, candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "failed to create temporary report file in '{}': {e}",
                    parent.display()
                ));
            }
        }
    };

    let write_res = tmp_file
        .write_all(contents)
        .and_then(|()| tmp_file.sync_all());
    drop(tmp_file);
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to write report '{}': {e}",
            out_path.display()
        ));
    }

    finalize_report_file(&tmp_path, out_path, force, |src, dst| {
        fs::hard_link(src, dst)
    })
}

fn finalize_report_file<F>(
    tmp_path: &Path,
    out_path: &Path,
    force: bool,
    hard_link_fn: F,
) -> Result<(), String>
where
    F: FnOnce(&Path, &Path) -> std::io::Result<()>,
{
    if force {
        if let Err(e) = fs::rename(tmp_path, out_path) {
            let _ = fs::remove_file(tmp_path);
            return Err(format!(
                "failed to replace report '{}': {e}",
                out_path.display()
            ));
        }
    } else {
        match hard_link_fn(tmp_path, out_path) {
            Ok(()) => {
                let _ = fs::remove_file(tmp_path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let _ = fs::remove_file(tmp_path);
                return Err(format!(
                    "refusing to overwrite existing file '{}' (pass --force to overwrite)",
                    out_path.display()
                ));
            }
            Err(_) => {
                // FAT32/exFAT and many SMB shares reject hard_link with PermissionDenied (EPERM),
                // Unsupported, or OS-specific errors. Re-check target existence and fall back to
                // rename so `--out` still works without requiring `--force`.
                if out_path.symlink_metadata().is_ok() {
                    let _ = fs::remove_file(tmp_path);
                    return Err(format!(
                        "refusing to overwrite existing file '{}' (pass --force to overwrite)",
                        out_path.display()
                    ));
                }
                if let Err(re) = fs::rename(tmp_path, out_path) {
                    let _ = fs::remove_file(tmp_path);
                    return Err(format!(
                        "failed to finalize report '{}': {re}",
                        out_path.display()
                    ));
                }
            }
        }
    }

    Ok(())
}

fn write_stdout(s: &str) -> Result<(), String> {
    let mut out = std::io::stdout().lock();
    match out.write_all(s.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(format!("failed to write to stdout: {e}")),
    }
}

fn write_stdout_ln(s: &str) -> Result<(), String> {
    let mut buf = String::with_capacity(s.len() + 1);
    buf.push_str(s);
    buf.push('\n');
    write_stdout(&buf)
}

fn main() -> ExitCode {
    // Bare `mqa-detector` (also what winget validation runs): print help and exit 0 instead of clap's exit 2.
    if std::env::args_os().len() == 1 {
        let mut cmd = <Cli as clap::CommandFactory>::command();
        let _ = cmd.print_help();
        println!();
        return ExitCode::SUCCESS;
    }
    let cli = Cli::parse();
    let db_override = cli.db.as_deref();
    let db_path = cli.db.clone().unwrap_or_else(Database::default_db_path);

    match run(cli.command, &db_path, db_override) {
        Ok(code) => code,
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "error: {}", sanitize_terminal(&e));
            ExitCode::FAILURE
        }
    }
}

fn run(cmd: Commands, db_path: &Path, db_override: Option<&Path>) -> Result<ExitCode, String> {
    match cmd {
        // Strictly read-only commands: NEVER create or mutate the SQLite database.
        Commands::Doctor { json } => {
            let ok = setup::run_doctor(db_override, json)?;
            Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Commands::Licenses => {
            setup::run_licenses();
            Ok(ExitCode::SUCCESS)
        }
        Commands::Mcp { action } => match action {
            None => {
                mqa_detector_mcp::run_stdio_server(db_path)?;
                Ok(ExitCode::SUCCESS)
            }
            Some(McpAction::Config { client }) => {
                setup::run_mcp_config(&client, db_path)?;
                Ok(ExitCode::SUCCESS)
            }
            Some(McpAction::Install { client, dry_run }) => {
                setup::run_mcp_install(&client, db_path, dry_run)?;
                Ok(ExitCode::SUCCESS)
            }
        },

        Commands::Trends {
            by,
            bucket,
            role,
            json,
        } => {
            let db = Database::open_readonly(db_path)?;
            let role_filter = match role {
                Some(r) => Some(RootRole::parse(&r)?),
                None => None,
            };
            let axis = match by {
                CliDateAxis::Created => DateAxis::Created,
                CliDateAxis::Modified => DateAxis::Modified,
            };
            let tb = match bucket {
                CliTimeBucket::Month => TimeBucket::Month,
                CliTimeBucket::Quarter => TimeBucket::Quarter,
                CliTimeBucket::Year => TimeBucket::Year,
            };
            let tr = compute_date_trends(&db, role_filter, axis, tb)?;
            if json {
                write_stdout_ln(&serde_json::to_string_pretty(&tr).map_err(|e| format!("{e}"))?)?;
            } else {
                write_stdout(&render_trends_text(&tr))?;
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Status { json } => {
            let db = Database::open_readonly(db_path)?;
            let st = db
                .status()
                .map_err(|e| format!("status query failed: {e}"))?;
            if json {
                write_stdout_ln(&serde_json::to_string_pretty(&st).map_err(|e| format!("{e}"))?)?;
            } else {
                let mut out = String::new();
                out.push_str(&format!(
                    "Database:          {}\n",
                    sanitize_terminal_single_line(&db_path.display().to_string())
                ));
                out.push_str(&format!("Schema Version:    {}\n", st.schema_version));
                out.push_str(&format!(
                    "Detector Version:  {}\n",
                    st.current_detector_version
                ));
                out.push_str(&format!(
                    "Code Checksum:     {}\n",
                    st.current_code_checksum
                ));
                out.push_str(&format!(
                    "Ranking Version:   {}\n",
                    st.current_ranking_version
                ));
                out.push_str(&format!("Total Files:       {}\n", st.total_files));
                out.push_str(&format!("Fresh Files:       {}\n", st.fresh_files));
                out.push_str(&format!("Stale Code Files:  {}\n", st.stale_code_files));
                out.push_str(&format!("Scored Files:      {}\n", st.scored_files));
                out.push_str(&format!(
                    "Recommendations:   {}\n",
                    st.recommendations_count
                ));
                if let Some(oldest) = &st.oldest_analyzed_at {
                    out.push_str(&format!("Oldest Analysis:   {oldest}\n"));
                }
                if let Some(newest) = &st.newest_analyzed_at {
                    out.push_str(&format!("Newest Analysis:   {newest}\n"));
                }
                if !st.roots.is_empty() {
                    out.push_str("Roots:\n");
                    for r in &st.roots {
                        out.push_str(&format!(
                            "  [{}] {} (added {})\n",
                            r.role.as_str(),
                            sanitize_terminal_single_line(&r.path),
                            r.created_at
                        ));
                    }
                }
                write_stdout(&out)?;
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Stats { role, top, json } => {
            let db = Database::open_readonly(db_path)?;
            let role_filter = match role {
                Some(r) => Some(RootRole::parse(&r)?),
                None => None,
            };
            let st = compute_library_stats(&db, role_filter, top)?;
            if json {
                write_stdout_ln(&serde_json::to_string_pretty(&st).map_err(|e| format!("{e}"))?)?;
            } else {
                write_stdout(&render_stats_text(&st))?;
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Report {
            format,
            only,
            out,
            force,
        } => {
            let db = Database::open_readonly(db_path)?;
            let fmt = match format {
                CliFormat::Table => ReportFormat::Table,
                CliFormat::Csv => ReportFormat::Csv,
                CliFormat::Json => ReportFormat::Json,
                CliFormat::Html => ReportFormat::Html,
            };
            let flt = match only {
                CliFilter::All => ReportFilter::All,
                CliFilter::Flagged => ReportFilter::Flagged,
                CliFilter::Mqa => ReportFilter::Mqa,
                CliFilter::Replace => ReportFilter::Replace,
            };
            if let Some(out_path) = &out {
                validate_report_out_path(&db, db_path, out_path)?;
            }
            let rendered = render_report(&db, fmt, flt)?;
            if let Some(out_path) = out {
                // M6 + M28: Atomic temp-file write + refuse to overwrite existing file without `--force`.
                write_report_atomically(&out_path, rendered.as_bytes(), force)?;
                write_stdout_ln(&format!(
                    "Wrote report to {}",
                    sanitize_terminal_single_line(&out_path.display().to_string())
                ))?;
            } else {
                write_stdout(&rendered)?;
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Explain { file, json } => {
            let db = Database::open_readonly(db_path)?;
            let rec = db
                .find_file_by_query(&file)?
                .ok_or_else(|| format!("no track found in DB matching '{file}'"))?;
            let view = db
                .load_full_view(rec, RANKING_VERSION)
                .map_err(|e| format!("failed to load file details: {e}"))?;

            if json {
                write_stdout_ln(&serde_json::to_string_pretty(&view).map_err(|e| format!("{e}"))?)?;
            } else {
                let mut out = String::new();
                let full_path = Path::new(&view.file.root_path).join(
                    view.file
                        .rel_path
                        .replace('/', std::path::MAIN_SEPARATOR_STR),
                );
                out.push_str(&format!(
                    "File:              {}\n",
                    sanitize_terminal_single_line(&full_path.display().to_string())
                ));
                out.push_str(&format!(
                    "Role:              {}\n",
                    view.file.root_role.as_str()
                ));
                out.push_str(&format!("Status:            {}\n", view.file.status));
                if let Some(err) = &view.file.error_message {
                    out.push_str(&format!(
                        "Error:             {}\n",
                        sanitize_terminal_single_line(err)
                    ));
                }
                out.push_str(&format!(
                    "Audio:             {} ch, {} Hz, {}-bit, {:.2} s\n",
                    view.file.channels,
                    view.file.sample_rate,
                    view.file.bits_per_sample,
                    view.file.duration_s
                ));
                out.push_str(&format!(
                    "File Created (UTC): {}\n",
                    view.file
                        .file_created_at
                        .map(format_unix_rfc3339)
                        .unwrap_or_else(|| "(unavailable)".to_string())
                ));
                out.push_str(&format!(
                    "Analyzed At (UTC): {} (epoch {})\n",
                    view.file.analyzed_at, view.file.analyzed_at_epoch
                ));
                out.push_str(&format!("File SHA-256:      {}\n", view.file.file_sha256));
                out.push_str(&format!(
                    "STREAMINFO MD5:    {}\n",
                    view.file.streaminfo_md5.as_deref().unwrap_or("(unset)")
                ));
                out.push_str(&format!(
                    "Audio PCM MD5:     {}\n",
                    view.file.audio_md5.as_deref().unwrap_or("(unavailable)")
                ));
                out.push_str(&format!(
                    "Code Checksum:     {} (detector v{})\n",
                    view.file.code_checksum, view.file.detector_version
                ));
                if let Some(s) = &view.score {
                    out.push_str(&format!(
                        "\nScore:             {:.1}/100 (Grade {}) — {}\n",
                        s.score,
                        s.grade,
                        sanitize_terminal_single_line(&s.explanation)
                    ));
                    out.push_str(&format!(
                        "Dimensions:        auth={:.1}  dyn={:.1}  master={:.1}  chan={:.1}  res={:.1}\n",
                        s.dims.source_authenticity,
                        s.dims.dynamics,
                        s.dims.mastering_defects,
                        s.dims.channel_authenticity,
                        s.dims.resolution
                    ));
                }
                out.push_str("\nDetections:\n");
                for d in &view.detections {
                    out.push_str(&format!(
                        "  {:<22} {:<13} conf={:.2}  {}\n",
                        d.detector,
                        d.verdict.as_str(),
                        d.confidence,
                        sanitize_terminal_single_line(&d.detail.to_string())
                    ));
                }
                out.push_str("\nMetrics:\n");
                for (k, v) in &view.metrics {
                    out.push_str(&format!("  {:<26} {:.4}\n", k, v));
                }
                write_stdout(&out)?;
            }
            Ok(ExitCode::SUCCESS)
        }

        // Write commands: open SQLite read/write.
        Commands::Scan {
            folder,
            role,
            reassign_role,
            jobs,
            sample,
            sample_mode,
            sample_new,
            seed,
            exclude_dirs,
            file_list,
            verify_checksum,
            no_rank,
            force,
        } => {
            if jobs == Some(0) {
                return Err("--jobs must be at least 1".into());
            }
            // Read-only music folder guard: refuse placing the SQLite DB inside the scanned music folder!
            for target in collect_candidate_targets(db_path) {
                if is_path_inside(&target, &folder) {
                    return Err(format!(
                        "refusing to store database '{}' inside scanned music folder '{}' (music folders must stay strictly read-only)",
                        db_path.display(),
                        folder.display()
                    ));
                }
            }
            preflight_ensure_db_outside_roots(db_path)?;
            let mut db = Database::open(db_path)?;
            ensure_db_outside_roots(&db, db_path)?;
            let role_enum = RootRole::parse(&role)?;
            let sm = match sample_mode {
                CliSampleMode::Uniform => SampleMode::Uniform,
                CliSampleMode::Dirs => SampleMode::Dirs,
            };
            let args_desc = format!(
                "scan {} --role {} --sample={:?} --sample-mode={:?} --sample-new={sample_new} --file-list={:?} --verify-checksum={verify_checksum}",
                folder.display(),
                role_enum.as_str(),
                sample,
                sm,
                file_list
            );
            let opts = ScanOptions {
                role: role_enum,
                reassign_role,
                jobs,
                verify_checksum,
                auto_rank: !no_rank,
                force,
                sample,
                sample_mode: sm,
                sample_new,
                seed,
                exclude_dirs,
                file_list,
            };
            let s = scan_folder(&mut db, &folder, &opts, &args_desc)?;
            let mut out = String::new();
            out.push_str(&format!(
                "Scanned root:        {}\n",
                sanitize_terminal_single_line(&s.root_path)
            ));
            out.push_str(&format!(
                "Code checksum:       {} (v{})\n",
                &CURRENT_CODE_CHECKSUM[..16],
                DETECTOR_VERSION
            ));
            out.push_str(&format!("Discovered FLACs:    {}\n", s.discovered));
            if let Some(n) = s.sampled {
                out.push_str(&format!(
                    "Pilot sample:        {} track(s) (seed={})\n",
                    n,
                    s.sample_seed.unwrap_or(0)
                ));
            }
            if s.failed_dirs > 0 {
                out.push_str(&format!(
                    "Unreadable dirs:     {} (files under those subtrees protected from auto-purge)\n",
                    s.failed_dirs
                ));
            }
            out.push_str(&format!("Stale code purged:   {}\n", s.stale_code_purged));
            out.push_str(&format!("Missing purged:      {}\n", s.missing_purged));
            out.push_str(&format!("Skipped (unchanged): {}\n", s.skipped_unchanged));
            out.push_str(&format!("Moved/retagged:      {}\n", s.rekeyed_moved));
            out.push_str(&format!("Analyzed (ok):       {}\n", s.analyzed_ok));
            out.push_str(&format!("Errors:              {}\n", s.errors));
            if s.analyzed_ok > 0 && s.elapsed_s > 0.0 {
                let rt_x = s.total_audio_s / s.elapsed_s;
                out.push_str(&format!(
                    "Throughput:          {:.2} s wall for {:.2} h audio ({:.0}x realtime)\n",
                    s.elapsed_s,
                    s.total_audio_s / 3600.0,
                    rt_x
                ));
            }
            if s.crashed {
                out.push_str("Notice:              Scan encountered an internal worker panic (please report); completed batches were saved safely and purges were skipped.\n");
            } else if s.cancelled {
                out.push_str("Notice:              Scan interrupted by Ctrl-C; completed batches were saved safely.\n");
            }
            write_stdout(&out)?;
            if s.crashed {
                Ok(ExitCode::from(70))
            } else if s.cancelled {
                Ok(ExitCode::from(130))
            } else {
                Ok(ExitCode::SUCCESS)
            }
        }

        Commands::Purge {
            stale_code,
            missing,
            older_than,
            all,
            dry_run,
            force,
            json,
        } => {
            // M29: Require explicit `--force` for destructive full-DB wipes (`--all` or `--older-than 0`)
            // unless running in `--dry-run` preview mode, and refuse creating a brand-new DB at a typo path.
            if all && !dry_run && !force {
                return Err(
                    "refusing to purge all database records without --force (use --dry-run to preview or pass --force to confirm)"
                        .into(),
                );
            }
            let older_than_secs = match older_than {
                Some(ref age_str) => {
                    let secs = parse_duration_secs(age_str)?;
                    if secs == 0 && !dry_run && !force {
                        return Err(
                            "refusing to purge with --older-than 0 without --force (deletes nearly all records; use --dry-run to preview or pass --force to confirm)"
                                .into(),
                        );
                    }
                    Some(secs)
                }
                None => None,
            };

            preflight_ensure_db_outside_roots(db_path)?;
            let mut db = Database::open_existing(db_path)?;
            ensure_db_outside_roots(&db, db_path)?;
            // H6: Bare `purge` defaults to `--stale-code` ONLY (keep `--missing` opt-in).
            let default_mode = !stale_code && !missing && older_than_secs.is_none() && !all;
            let report = if all {
                let removed = db
                    .purge_all_files(dry_run)
                    .map_err(|e| format!("purge --all failed: {e}"))?;
                PurgeReport {
                    dry_run,
                    total_files_removed: removed,
                    ..Default::default()
                }
            } else {
                db.purge_combined(
                    stale_code || default_mode,
                    missing,
                    older_than_secs,
                    DETECTOR_VERSION,
                    CURRENT_CODE_CHECKSUM,
                    force,
                    dry_run,
                )?
            };

            if json {
                write_stdout_ln(
                    &serde_json::to_string_pretty(&report).map_err(|e| format!("{e}"))?,
                )?;
            } else {
                let verb = if dry_run { "Would purge" } else { "Purged" };
                let mut out = String::new();
                out.push_str(&format!(
                    "{verb} {} file record(s):\n",
                    report.total_files_removed
                ));
                out.push_str(&format!(
                    "  stale code/version:  {}\n",
                    report.stale_code_files
                ));
                out.push_str(&format!(
                    "  missing on disk:     {}\n",
                    report.missing_files
                ));
                out.push_str(&format!(
                    "  expired timestamp:   {}\n",
                    report.expired_files
                ));
                out.push_str(&format!("  stale score rows:    {}\n", report.stale_scores));
                out.push_str(&format!(
                    "  stale recs:          {}\n",
                    report.stale_recommendations
                ));
                if !report.skipped_roots.is_empty() {
                    out.push_str(&format!(
                        "  skipped unmounted roots ({}):\n",
                        report.skipped_roots.len()
                    ));
                    for sr in &report.skipped_roots {
                        out.push_str(&format!("    - {sr}\n"));
                    }
                }
                write_stdout(&out)?;
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Rank { weights } => {
            preflight_ensure_db_outside_roots(db_path)?;
            let mut db = Database::open_existing(db_path)?;
            ensure_db_outside_roots(&db, db_path)?;
            let w: ScoringWeights = if let Some(w_path) = weights {
                let raw = fs::read_to_string(&w_path)
                    .map_err(|e| format!("failed to read weights '{}': {e}", w_path.display()))?;
                let parsed: ScoringWeights = serde_json::from_str(&raw)
                    .map_err(|e| format!("invalid weights JSON '{}': {e}", w_path.display()))?;
                parsed.validate()?;
                parsed
            } else {
                ScoringWeights::default()
            };
            w.validate()?;

            // M5: Persist active weights so subsequent `scan` / `compare` use the same weights.
            let weights_hash = db.save_active_weights(&w)?;

            let (purged_scores, _) = db
                .purge_stale_ranking(RANKING_VERSION)
                .map_err(|e| format!("failed to purge stale scores: {e}"))?;
            let files = db
                .list_all_files()
                .map_err(|e| format!("failed to list files: {e}"))?;

            let mut counts = [0usize; 5]; // A, B, C, D, F
            for f in &files {
                let input = db
                    .load_scoring_input(f)
                    .map_err(|e| format!("failed to load metrics for '{}': {e}", f.rel_path))?;
                let res = score_track(&input, &w);
                db.upsert_score(f.id, RANKING_VERSION, &weights_hash, &res)
                    .map_err(|e| format!("failed to save score: {e}"))?;
                match res.grade {
                    mqa_detector_core::types::QualityGrade::A => counts[0] += 1,
                    mqa_detector_core::types::QualityGrade::B => counts[1] += 1,
                    mqa_detector_core::types::QualityGrade::C => counts[2] += 1,
                    mqa_detector_core::types::QualityGrade::D => counts[3] += 1,
                    mqa_detector_core::types::QualityGrade::F => counts[4] += 1,
                }
            }
            let out = format!(
                "Ranked {} files (ranking_version={}, weights={}, purged {} stale scores):\n  Grades: A={}  B={}  C={}  D={}  F={}\n",
                files.len(),
                RANKING_VERSION,
                &weights_hash[..weights_hash.len().min(12)],
                purged_scores,
                counts[0],
                counts[1],
                counts[2],
                counts[3],
                counts[4]
            );
            write_stdout(&out)?;
            Ok(ExitCode::SUCCESS)
        }

        Commands::Compare {
            primary,
            alternative,
            margin,
        } => {
            if !margin.is_finite() || margin < 0.0 {
                return Err(format!(
                    "--margin must be a finite non-negative number (got {margin})"
                ));
            }
            preflight_ensure_db_outside_roots(db_path)?;
            let mut db = Database::open_existing(db_path)?;
            ensure_db_outside_roots(&db, db_path)?;
            // Ensure all files have up-to-date scores under the active persisted weights (M5).
            let (active_w, weights_hash) = db.load_active_weights();
            let files = db.list_all_files().map_err(|e| format!("{e}"))?;
            for f in &files {
                let existing = db
                    .load_score(f.id, RANKING_VERSION)
                    .map_err(|e| format!("{e}"))?;
                if existing.is_none_or(|s| s.weights_hash != weights_hash) {
                    let input = db.load_scoring_input(f).map_err(|e| format!("{e}"))?;
                    let res = score_track(&input, &active_w);
                    db.upsert_score(f.id, RANKING_VERSION, &weights_hash, &res)
                        .map_err(|e| format!("{e}"))?;
                }
            }

            let opts = CompareOptions {
                margin,
                ..Default::default()
            };
            let summary =
                run_comparison(&mut db, primary.as_deref(), alternative.as_deref(), &opts)?;
            let mut out = String::new();
            out.push_str(&format!(
                "Primary files:           {}\n",
                summary.primary_files
            ));
            out.push_str(&format!(
                "Alternative files:       {}\n",
                summary.alternative_files
            ));
            out.push_str(&format!(
                "Matched recordings:      {}\n",
                summary.matched_pairs
            ));
            out.push_str(&format!(
                "Track recommendations:   {}\n",
                summary.track_recommendations
            ));
            out.push_str(&format!(
                "Album recommendations:   {}\n",
                summary.album_recommendations
            ));
            if summary.partial_album_recommendations > 0 {
                out.push_str(&format!(
                    "Partial album recs:      {}\n",
                    summary.partial_album_recommendations
                ));
            }
            if summary.track_recommendations > 0
                || summary.album_recommendations > 0
                || summary.partial_album_recommendations > 0
            {
                out.push('\n');
                out.push_str(&render_report(
                    &db,
                    ReportFormat::Table,
                    ReportFilter::Replace,
                )?);
            }
            write_stdout(&out)?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn parse_duration_secs(raw: &str) -> Result<i64, String> {
    let t = raw.trim().to_ascii_lowercase();
    if t == "0" {
        return Ok(0);
    }
    let (num_str, mult) = if let Some(s) = t.strip_suffix('d') {
        (s, 86_400i64)
    } else if let Some(s) = t.strip_suffix('h') {
        (s, 3_600i64)
    } else if let Some(s) = t.strip_suffix('m') {
        (s, 60i64)
    } else if let Some(s) = t.strip_suffix('s') {
        (s, 1i64)
    } else {
        return Err(format!(
            "invalid duration '{raw}': specify a unit suffix ('d', 'h', 'm', or 's', e.g. '30d', '12h', '600s')"
        ));
    };
    let n: i64 = num_str
        .parse()
        .map_err(|_| format!("invalid duration '{raw}' (use e.g. '30d', '12h', '600s')"))?;
    if n < 0 {
        return Err(format!("duration must be non-negative, got '{raw}'"));
    }
    Ok(n.saturating_mul(mult))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finalize_report_file_falls_back_to_rename_on_non_exists_hard_link_error() {
        let dir =
            std::env::temp_dir().join(format!("mqd_finalize_report_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1. PermissionDenied (e.g. Linux vfat/exFAT EPERM) falls back to rename when target absent.
        let tmp1 = dir.join("tmp1.html");
        let out1 = dir.join("out1.html");
        fs::write(&tmp1, b"report-1").unwrap();
        finalize_report_file(&tmp1, &out1, false, |_, _| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "EPERM on vfat",
            ))
        })
        .expect("PermissionDenied hard_link should fall back to rename");
        assert_eq!(fs::read(&out1).unwrap(), b"report-1");
        assert!(!tmp1.exists());

        // 2. PermissionDenied still refuses to overwrite if target already exists!
        let tmp2 = dir.join("tmp2.html");
        fs::write(&tmp2, b"report-2").unwrap();
        let err = finalize_report_file(&tmp2, &out1, false, |_, _| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "EPERM on vfat",
            ))
        })
        .unwrap_err();
        assert!(err.contains("refusing to overwrite"), "got: {err}");
        assert_eq!(fs::read(&out1).unwrap(), b"report-1");
        assert!(!tmp2.exists());

        // 3. AlreadyExists fails immediately without overwriting.
        let tmp3 = dir.join("tmp3.html");
        fs::write(&tmp3, b"report-3").unwrap();
        let err3 = finalize_report_file(&tmp3, &out1, false, |_, _| {
            Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "exists",
            ))
        })
        .unwrap_err();
        assert!(err3.contains("refusing to overwrite"), "got: {err3}");
        assert!(!tmp3.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
