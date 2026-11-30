// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! `mqa-detector` CLI: read-only FLAC library scanner, quality ranker,
//! stale-record purger, alternative-folder replacement comparator, and read-only MCP server.

mod report;
mod scanner;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use mqd_core::scoring::{ScoringWeights, score_track};
use mqd_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION, RANKING_VERSION};
use mqd_db::Database;
use mqd_db::models::{PurgeReport, RootRole};
use mqd_db::queries::format_unix_rfc3339;
use mqd_db::stats::{compute_library_stats, render_stats_text};
use mqd_db::trends::{DateAxis, TimeBucket, compute_date_trends, render_trends_text};
use mqd_match::compare::{CompareOptions, run_comparison};

use crate::report::{ReportFilter, ReportFormat, render_report};
use crate::scanner::{SampleMode, ScanOptions, scan_folder};

#[derive(Parser)]
#[command(
    name = "mqa-detector",
    version,
    about = "Read-only FLAC scanner for MQA, surround/bitstream, dynamic range, and quality ranking"
)]
struct Cli {
    /// Path to SQLite database (defaults to OS app-data directory outside music folders)
    #[arg(long, global = true)]
    db: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Scan a FLAC folder read-only, purging stale code records and missing files automatically
    Scan {
        /// Folder containing FLAC files
        folder: PathBuf,
        /// Library role for comparison (`primary` or `alternative`)
        #[arg(long, default_value = "primary")]
        role: String,
        /// Allow changing the role of an already-registered root (M2 guard)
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
        /// When sampling, select only tracks not yet present and fresh in the DB (for multi-wave sampling)
        #[arg(long)]
        sample_new: bool,
        /// Optional PRNG seed for reproducible `--sample` selection
        #[arg(long)]
        seed: Option<u64>,
        /// Directory name(s) to exclude during discovery (repeatable, case-insensitive)
        #[arg(long = "exclude-dir")]
        exclude_dirs: Vec<String>,
        /// Re-verify full-file SHA-256 checksum even when size+mtime match
        #[arg(long)]
        verify_checksum: bool,
        /// Skip automatic scoring right after scanning
        #[arg(long)]
        no_rank: bool,
        /// Override >20% missing-file auto-purge safety guard (H5)
        #[arg(long)]
        force: bool,
    },
    /// Compute and display library-wide statistical summary (formats, grades, metrics, detector hit rates)
    Stats {
        /// Optional role filter (`primary` or `alternative`)
        #[arg(long)]
        role: Option<String>,
        /// Number of lowest-ranked and highest-ranked tracks to highlight (default 10)
        #[arg(long, default_value_t = 10)]
        top: usize,
        /// Output JSON summary
        #[arg(long)]
        json: bool,
    },
    /// Purge stale records (code-checksum mismatches, deleted files, expired timestamps, or all)
    Purge {
        /// Purge records analyzed with an older detector version or code checksum (default when no flags given)
        #[arg(long)]
        stale_code: bool,
        /// Purge records whose files no longer exist on disk (skips unmounted/inaccessible roots)
        #[arg(long)]
        missing: bool,
        /// Purge records analyzed earlier than this age (e.g. `30d`, `12h`, `3600s`)
        #[arg(long)]
        older_than: Option<String>,
        /// Purge all analyzed file records from the database
        #[arg(long)]
        all: bool,
        /// Report what would be purged without deleting anything
        #[arg(long)]
        dry_run: bool,
        /// Output JSON summary
        #[arg(long)]
        json: bool,
    },
    /// Recompute quality scores and grades from stored metrics without re-decoding audio
    Rank {
        /// Optional JSON file overriding scoring weights (validated and persisted as active weights)
        #[arg(long)]
        weights: Option<PathBuf>,
    },
    /// Match primary vs alternative roots and flag better-quality track/album replacements
    Compare {
        /// Optional primary root path filter (defaults to all `primary` roots)
        primary: Option<String>,
        /// Optional alternative root path filter (defaults to all `alternative` roots)
        alternative: Option<String>,
        /// Minimum score improvement margin (default 8.0)
        #[arg(long, default_value_t = 8.0)]
        margin: f64,
    },
    /// Generate a library or replacement report
    Report {
        #[arg(long, value_enum, default_value_t = CliFormat::Table)]
        format: CliFormat,
        #[arg(long, value_enum, default_value_t = CliFilter::All)]
        only: CliFilter,
        /// Optional output file path outside music roots (defaults to stdout)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Allow overwriting an existing `--out` report file (M6)
        #[arg(long)]
        force: bool,
    },
    /// Explain every metric, detection, timestamp, checksum, and deduction for one track
    Explain {
        /// Full path, relative path, unique substring, or >=8-character SHA-256 prefix
        file: String,
        /// Output full JSON document
        #[arg(long)]
        json: bool,
    },
    /// Show database status, active code checksum, timestamps, and stale record counts
    Status {
        /// Output JSON summary
        #[arg(long)]
        json: bool,
    },
    /// Analyze quality trends vs file creation or modification date (cohorts, Spearman/Pearson, bootstrap 95% CI)
    Trends {
        /// Timestamp axis (`created` = OS file creation date, `modified` = file mtime)
        #[arg(long, value_enum, default_value_t = CliDateAxis::Created)]
        by: CliDateAxis,
        /// Cohort grouping (`month`, `quarter`, or `year`)
        #[arg(long, value_enum, default_value_t = CliTimeBucket::Month)]
        bucket: CliTimeBucket,
        /// Optional role filter (`primary` or `alternative`)
        #[arg(long)]
        role: Option<String>,
        /// Output JSON summary
        #[arg(long)]
        json: bool,
    },
    /// Run a strictly read-only MCP (Model Context Protocol) server over stdio
    Mcp,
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
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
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

fn validate_report_out_path(db: &Database, out_path: &Path) -> Result<(), String> {
    if let Some(ext) = out_path.extension().and_then(|e| e.to_str()) {
        let lower = ext.to_ascii_lowercase();
        if FORBIDDEN_REPORT_EXTENSIONS.contains(&lower.as_str()) {
            return Err(format!(
                "refusing to write report to audio-extension path '{}' (read-only audio safeguard)",
                out_path.display()
            ));
        }
    }
    let roots = db
        .list_roots()
        .map_err(|e| format!("failed to query roots: {e}"))?;
    for root in &roots {
        if is_path_inside(out_path, Path::new(&root.path)) {
            return Err(format!(
                "refusing to write report '{}' inside registered music root '{}' (read-only music folder safeguard)",
                out_path.display(),
                root.path
            ));
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let db_path = cli.db.unwrap_or_else(Database::default_db_path);

    let result = run(cli.command, &db_path);
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(cmd: Commands, db_path: &Path) -> Result<(), String> {
    match cmd {
        // Strictly read-only commands: NEVER create or mutate the SQLite database.
        Commands::Mcp => mqd_mcp::run_stdio_server(db_path),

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
                println!(
                    "{}",
                    serde_json::to_string_pretty(&tr).map_err(|e| format!("{e}"))?
                );
            } else {
                print!("{}", render_trends_text(&tr));
            }
            Ok(())
        }

        Commands::Status { json } => {
            let db = Database::open_readonly(db_path)?;
            let st = db
                .status()
                .map_err(|e| format!("status query failed: {e}"))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&st).map_err(|e| format!("{e}"))?
                );
            } else {
                println!("Database:          {}", db_path.display());
                println!("Schema Version:    {}", st.schema_version);
                println!("Detector Version:  {}", st.current_detector_version);
                println!("Code Checksum:     {}", st.current_code_checksum);
                println!("Ranking Version:   {}", st.current_ranking_version);
                println!("Total Files:       {}", st.total_files);
                println!("Fresh Files:       {}", st.fresh_files);
                println!("Stale Code Files:  {}", st.stale_code_files);
                println!("Scored Files:      {}", st.scored_files);
                println!("Recommendations:   {}", st.recommendations_count);
                if let Some(oldest) = &st.oldest_analyzed_at {
                    println!("Oldest Analysis:   {oldest}");
                }
                if let Some(newest) = &st.newest_analyzed_at {
                    println!("Newest Analysis:   {newest}");
                }
                if !st.roots.is_empty() {
                    println!("Roots:");
                    for r in &st.roots {
                        println!(
                            "  [{}] {} (added {})",
                            r.role.as_str(),
                            r.path,
                            r.created_at
                        );
                    }
                }
            }
            Ok(())
        }

        Commands::Stats { role, top, json } => {
            let db = Database::open_readonly(db_path)?;
            let role_filter = match role {
                Some(r) => Some(RootRole::parse(&r)?),
                None => None,
            };
            let st = compute_library_stats(&db, role_filter, top)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&st).map_err(|e| format!("{e}"))?
                );
            } else {
                print!("{}", render_stats_text(&st));
            }
            Ok(())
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
                validate_report_out_path(&db, out_path)?;
            }
            let rendered = render_report(&db, fmt, flt)?;
            if let Some(out_path) = out {
                // M6: Refuse to silently overwrite an existing file unless `--force` is passed.
                let mut f = if force {
                    OpenOptions::new()
                        .write(true)
                        .create(true)
                        .truncate(true)
                        .open(&out_path)
                        .map_err(|e| {
                            format!("failed to write report '{}': {e}", out_path.display())
                        })?
                } else {
                    OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&out_path)
                        .map_err(|e| {
                            if e.kind() == std::io::ErrorKind::AlreadyExists {
                                format!(
                                    "refusing to overwrite existing file '{}' (pass --force to overwrite)",
                                    out_path.display()
                                )
                            } else {
                                format!("failed to write report '{}': {e}", out_path.display())
                            }
                        })?
                };
                f.write_all(rendered.as_bytes())
                    .map_err(|e| format!("failed to write report '{}': {e}", out_path.display()))?;
                println!("Wrote report to {}", out_path.display());
            } else {
                print!("{rendered}");
            }
            Ok(())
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
                println!(
                    "{}",
                    serde_json::to_string_pretty(&view).map_err(|e| format!("{e}"))?
                );
            } else {
                let full_path = Path::new(&view.file.root_path).join(
                    view.file
                        .rel_path
                        .replace('/', std::path::MAIN_SEPARATOR_STR),
                );
                println!("File:              {}", full_path.display());
                println!("Role:              {}", view.file.root_role.as_str());
                println!("Status:            {}", view.file.status);
                if let Some(err) = &view.file.error_message {
                    println!("Error:             {err}");
                }
                println!(
                    "Audio:             {} ch, {} Hz, {}-bit, {:.2} s",
                    view.file.channels,
                    view.file.sample_rate,
                    view.file.bits_per_sample,
                    view.file.duration_s
                );
                println!(
                    "File Created (UTC): {}",
                    view.file
                        .file_created_at
                        .map(format_unix_rfc3339)
                        .unwrap_or_else(|| "(unavailable)".to_string())
                );
                println!(
                    "Analyzed At (UTC): {} (epoch {})",
                    view.file.analyzed_at, view.file.analyzed_at_epoch
                );
                println!("File SHA-256:      {}", view.file.file_sha256);
                println!(
                    "STREAMINFO MD5:    {}",
                    view.file.streaminfo_md5.as_deref().unwrap_or("(unset)")
                );
                println!(
                    "Audio PCM MD5:     {}",
                    view.file.audio_md5.as_deref().unwrap_or("(unavailable)")
                );
                println!(
                    "Code Checksum:     {} (detector v{})",
                    view.file.code_checksum, view.file.detector_version
                );
                if let Some(s) = &view.score {
                    println!(
                        "\nScore:             {:.1}/100 (Grade {}) — {}",
                        s.score, s.grade, s.explanation
                    );
                    println!(
                        "Dimensions:        auth={:.1}  dyn={:.1}  master={:.1}  chan={:.1}  res={:.1}",
                        s.dims.source_authenticity,
                        s.dims.dynamics,
                        s.dims.mastering_defects,
                        s.dims.channel_authenticity,
                        s.dims.resolution
                    );
                }
                println!("\nDetections:");
                for d in &view.detections {
                    println!(
                        "  {:<22} {:<13} conf={:.2}  {}",
                        d.detector,
                        d.verdict.as_str(),
                        d.confidence,
                        d.detail
                    );
                }
                println!("\nMetrics:");
                for (k, v) in &view.metrics {
                    println!("  {:<26} {:.4}", k, v);
                }
            }
            Ok(())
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
            verify_checksum,
            no_rank,
            force,
        } => {
            // Read-only music folder guard: refuse placing the SQLite DB inside the scanned music folder!
            if is_path_inside(db_path, &folder) {
                return Err(format!(
                    "refusing to store database '{}' inside scanned music folder '{}' (music folders must stay strictly read-only)",
                    db_path.display(),
                    folder.display()
                ));
            }
            let mut db = Database::open(db_path)?;
            let role_enum = RootRole::parse(&role)?;
            let sm = match sample_mode {
                CliSampleMode::Uniform => SampleMode::Uniform,
                CliSampleMode::Dirs => SampleMode::Dirs,
            };
            let args_desc = format!(
                "scan {} --role {} --sample={:?} --sample-mode={:?} --sample-new={sample_new} --verify-checksum={verify_checksum}",
                folder.display(),
                role_enum.as_str(),
                sample,
                sm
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
            };
            let s = scan_folder(&mut db, &folder, &opts, &args_desc)?;
            println!("Scanned root:        {}", s.root_path);
            println!(
                "Code checksum:       {} (v{})",
                &CURRENT_CODE_CHECKSUM[..16],
                DETECTOR_VERSION
            );
            println!("Discovered FLACs:    {}", s.discovered);
            if let Some(n) = s.sampled {
                println!(
                    "Pilot sample:        {} track(s) (seed={})",
                    n,
                    s.sample_seed.unwrap_or(0)
                );
            }
            if s.failed_dirs > 0 {
                println!(
                    "Unreadable dirs:     {} (files under those subtrees protected from auto-purge)",
                    s.failed_dirs
                );
            }
            println!("Stale code purged:   {}", s.stale_code_purged);
            println!("Missing purged:      {}", s.missing_purged);
            println!("Skipped (unchanged): {}", s.skipped_unchanged);
            println!("Moved/retagged:      {}", s.rekeyed_moved);
            println!("Analyzed (ok):       {}", s.analyzed_ok);
            println!("Errors:              {}", s.errors);
            if s.analyzed_ok > 0 && s.elapsed_s > 0.0 {
                let rt_x = s.total_audio_s / s.elapsed_s;
                println!(
                    "Throughput:          {:.2} s wall for {:.2} h audio ({:.0}x realtime)",
                    s.elapsed_s,
                    s.total_audio_s / 3600.0,
                    rt_x
                );
            }
            if s.cancelled {
                println!("Notice:              Scan interrupted by Ctrl-C; completed batches were saved safely.");
            }
            Ok(())
        }

        Commands::Purge {
            stale_code,
            missing,
            older_than,
            all,
            dry_run,
            json,
        } => {
            let mut db = Database::open(db_path)?;
            // H6: Bare `purge` defaults to `--stale-code` ONLY (keep `--missing` opt-in).
            let default_mode = !stale_code && !missing && older_than.is_none() && !all;
            let mut report = PurgeReport {
                dry_run,
                ..Default::default()
            };

            if all {
                let removed = db
                    .purge_all_files(dry_run)
                    .map_err(|e| format!("purge --all failed: {e}"))?;
                report.total_files_removed = removed;
            } else {
                if stale_code || default_mode {
                    let r = db
                        .purge_stale_code_records(DETECTOR_VERSION, CURRENT_CODE_CHECKSUM, dry_run)
                        .map_err(|e| format!("purge stale code failed: {e}"))?;
                    report.stale_code_files = r.stale_code_files;
                    report.stale_scores = r.stale_scores;
                    report.stale_recommendations = r.stale_recommendations;
                    report.orphaned_recordings += r.orphaned_recordings;
                }
                if missing {
                    let (removed_missing, skipped_roots) = db.purge_missing_on_disk(dry_run)?;
                    report.missing_files = removed_missing;
                    report.skipped_roots = skipped_roots;
                }
                if let Some(age_str) = older_than {
                    let secs = parse_duration_secs(&age_str)?;
                    report.expired_files = db
                        .purge_older_than(secs, dry_run)
                        .map_err(|e| format!("purge older-than failed: {e}"))?;
                }
                report.total_files_removed =
                    report.stale_code_files + report.missing_files + report.expired_files;
            }

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(|e| format!("{e}"))?
                );
            } else {
                let verb = if dry_run { "Would purge" } else { "Purged" };
                println!("{verb} {} file record(s):", report.total_files_removed);
                println!("  stale code/version:  {}", report.stale_code_files);
                println!("  missing on disk:     {}", report.missing_files);
                println!("  expired timestamp:   {}", report.expired_files);
                println!("  stale score rows:    {}", report.stale_scores);
                println!("  stale recs:          {}", report.stale_recommendations);
                if !report.skipped_roots.is_empty() {
                    println!(
                        "  skipped unmounted roots ({}):",
                        report.skipped_roots.len()
                    );
                    for sr in &report.skipped_roots {
                        println!("    - {sr}");
                    }
                }
            }
            Ok(())
        }

        Commands::Rank { weights } => {
            let mut db = Database::open(db_path)?;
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
                    mqd_core::types::QualityGrade::A => counts[0] += 1,
                    mqd_core::types::QualityGrade::B => counts[1] += 1,
                    mqd_core::types::QualityGrade::C => counts[2] += 1,
                    mqd_core::types::QualityGrade::D => counts[3] += 1,
                    mqd_core::types::QualityGrade::F => counts[4] += 1,
                }
            }
            println!(
                "Ranked {} files (ranking_version={}, weights={}, purged {} stale scores):",
                files.len(),
                RANKING_VERSION,
                &weights_hash[..weights_hash.len().min(12)],
                purged_scores
            );
            println!(
                "  Grades: A={}  B={}  C={}  D={}  F={}",
                counts[0], counts[1], counts[2], counts[3], counts[4]
            );
            Ok(())
        }

        Commands::Compare {
            primary,
            alternative,
            margin,
        } => {
            let mut db = Database::open(db_path)?;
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
            println!("Primary files:           {}", summary.primary_files);
            println!("Alternative files:       {}", summary.alternative_files);
            println!("Matched recordings:      {}", summary.matched_pairs);
            println!("Track recommendations:   {}", summary.track_recommendations);
            println!("Album recommendations:   {}", summary.album_recommendations);
            if summary.partial_album_recommendations > 0 {
                println!(
                    "Partial album recs:      {}",
                    summary.partial_album_recommendations
                );
            }
            if summary.track_recommendations > 0
                || summary.album_recommendations > 0
                || summary.partial_album_recommendations > 0
            {
                println!();
                let tbl = render_report(&db, ReportFormat::Table, ReportFilter::Replace)?;
                print!("{tbl}");
            }
            Ok(())
        }
    }
}

fn parse_duration_secs(raw: &str) -> Result<i64, String> {
    let t = raw.trim().to_ascii_lowercase();
    let (num_str, mult) = if let Some(s) = t.strip_suffix('d') {
        (s, 86_400i64)
    } else if let Some(s) = t.strip_suffix('h') {
        (s, 3_600i64)
    } else if let Some(s) = t.strip_suffix('m') {
        (s, 60i64)
    } else if let Some(s) = t.strip_suffix('s') {
        (s, 1i64)
    } else {
        (t.as_str(), 1i64)
    };
    let n: i64 = num_str
        .parse()
        .map_err(|_| format!("invalid duration '{raw}' (use e.g. '30d', '12h', '600s')"))?;
    if n < 0 {
        return Err(format!("duration must be non-negative, got '{raw}'"));
    }
    Ok(n.saturating_mul(mult))
}
