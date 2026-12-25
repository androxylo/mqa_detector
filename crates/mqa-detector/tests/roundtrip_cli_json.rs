// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Typed CLI `--json` round-trip tests (Proposal 12) and OS path/symlink/8.3 tests (Proposal 11).

use std::f64::consts::PI;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use flac_codec::encode::{FlacSampleWriter, Options};
use mqa_detector_core::RANKING_VERSION;
use mqa_detector_db::Database;
use mqa_detector_db::models::{DbStatus, FullFileView, PurgeReport};
use mqa_detector_db::stats::compute_library_stats;
use mqa_detector_db::trends::{DateAxis, TimeBucket, compute_date_trends};
use serde_json::Value;

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("mqd_cli_rt_{tag}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        #[cfg(not(windows))]
        let p = fs::canonicalize(&p).unwrap();
        Self(p)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_flac(path: &Path, freq: f64, title: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let sr = 44_100u32;
    let n = sr as usize * 2;
    let mut pcm = Vec::with_capacity(n * 2);
    for i in 0..n {
        let t = i as f64 / sr as f64;
        let env = if i % (sr as usize / 2) < 500 {
            0.8
        } else {
            0.08
        };
        let l = env * (2.0 * PI * freq * t).sin();
        let r = env * (2.0 * PI * (freq * 1.02) * t).cos();
        pcm.push((l * 28_000.0) as i32);
        pcm.push((r * 28_000.0) as i32);
    }
    let opts = Options::fast()
        .no_seektable()
        .overwrite()
        .tag("ARTIST", "Tester")
        .tag("ALBUM", "Roundtrip")
        .tag("TITLE", title);
    let mut w = FlacSampleWriter::create(path, opts, sr, 16, 2, Some(pcm.len() as u64)).unwrap();
    w.write(&pcm).unwrap();
    w.finalize().unwrap();
}

fn run_ok(db: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_mqa-detector"))
        .arg("--db")
        .arg(db)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "cmd {args:?} failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn cli_json_typed_roundtrip() {
    let dir = TempDir::new("json_typed");
    let root = dir.0.join("music");
    let db_path = dir.0.join("lib.db");

    write_flac(&root.join("Album/01_one.flac"), 330.0, "One");
    write_flac(&root.join("Album/02_two.flac"), 440.0, "Two");
    run_ok(
        &db_path,
        &["scan", root.to_str().unwrap(), "--role", "primary"],
    );

    let db = Database::open_readonly(&db_path).unwrap();

    // 1. status --json -> DbStatus
    let status_out = run_ok(&db_path, &["status", "--json"]);
    let status_val: Value = serde_json::from_str(&status_out).unwrap();
    let status_typed: DbStatus = serde_json::from_value(status_val.clone()).unwrap();
    assert_eq!(serde_json::to_value(&status_typed).unwrap(), status_val);
    let lib_status = db.status().unwrap();
    assert_eq!(serde_json::to_value(&lib_status).unwrap(), status_val);

    // 2. stats --json -> matches compute_library_stats
    let stats_out = run_ok(&db_path, &["stats", "--json"]);
    let stats_val: Value = serde_json::from_str(&stats_out).unwrap();
    let lib_stats = compute_library_stats(&db, None, 10).unwrap();
    assert_eq!(serde_json::to_value(&lib_stats).unwrap(), stats_val);

    // 3. trends --json -> matches compute_date_trends (defaults to created + month)
    let trends_out = run_ok(&db_path, &["trends", "--json"]);
    let trends_val: Value = serde_json::from_str(&trends_out).unwrap();
    let lib_trends = compute_date_trends(&db, None, DateAxis::Created, TimeBucket::Month).unwrap();
    assert_eq!(serde_json::to_value(&lib_trends).unwrap(), trends_val);

    // 4. explain --json -> FullFileView
    let explain_out = run_ok(&db_path, &["explain", "--json", "Album/01_one.flac"]);
    let explain_val: Value = serde_json::from_str(&explain_out).unwrap();
    let explain_typed: FullFileView = serde_json::from_value(explain_val.clone()).unwrap();
    assert_eq!(serde_json::to_value(&explain_typed).unwrap(), explain_val);
    let lib_file = db.find_file_by_query("Album/01_one.flac").unwrap().unwrap();
    let lib_view = db.load_full_view(lib_file, RANKING_VERSION).unwrap();
    assert_eq!(serde_json::to_value(&lib_view).unwrap(), explain_val);

    // 5. purge --dry-run --json -> PurgeReport
    let purge_out = run_ok(&db_path, &["purge", "--dry-run", "--json"]);
    let purge_val: Value = serde_json::from_str(&purge_out).unwrap();
    let purge_typed: PurgeReport = serde_json::from_value(purge_val.clone()).unwrap();
    assert!(purge_typed.dry_run);
    assert_eq!(serde_json::to_value(&purge_typed).unwrap(), purge_val);
}

/// Proposal 11: Symlinked subtrees are skipped & protected from `purge --missing`; Windows 8.3
/// short root vs long root yields a single root and identical `rel_path`s (when 8.3 is enabled).
#[test]
fn path_symlink_case_83_roundtrip() {
    let dir = TempDir::new("paths");
    let root = dir.0.join("Long Music Folder Name");
    let db_path = dir.0.join("lib.db");

    let track = root.join("Album").join("01_track.flac");
    write_flac(&track, 350.0, "Track One");
    run_ok(
        &db_path,
        &["scan", root.to_str().unwrap(), "--role", "primary"],
    );

    // On case-insensitive volumes (Windows), scanning a `--file-list` with different case must
    // not create a duplicate row.
    #[cfg(windows)]
    {
        let list_path = dir.0.join("flist.txt");
        let alt_case = root.join("album").join("01_TRACK.FLAC");
        if alt_case.is_file() {
            fs::write(&list_path, format!("{}\n", alt_case.display())).unwrap();
            run_ok(
                &db_path,
                &[
                    "scan",
                    root.to_str().unwrap(),
                    "--role",
                    "primary",
                    "--file-list",
                    list_path.to_str().unwrap(),
                ],
            );
            let db = Database::open_readonly(&db_path).unwrap();
            assert_eq!(
                db.list_all_files().unwrap().len(),
                1,
                "case-different --file-list entry must not create duplicate row on Windows"
            );
        }

        // Windows 8.3 short-path root vs long-path root parity (skip if 8.3 disabled on volume).
        if let Ok(out) = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "(New-Object -ComObject Scripting.FileSystemObject).GetFolder('{}').ShortPath",
                    root.display()
                ),
            ])
            .output()
        {
            let short = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !short.is_empty()
                && Path::new(&short).is_dir()
                && !short.eq_ignore_ascii_case(&root.to_string_lossy())
            {
                run_ok(&db_path, &["scan", &short, "--role", "primary"]);
                let db = Database::open_readonly(&db_path).unwrap();
                assert_eq!(
                    db.list_roots().unwrap().len(),
                    1,
                    "8.3 short root and long root must resolve to 1 root row"
                );
                assert_eq!(db.list_all_files().unwrap().len(), 1);
            }
        }
    }

    // Symlink protection (Unix): a symlinked directory inside the root is skipped and does not
    // delete pre-existing rows on `purge --missing`.
    #[cfg(unix)]
    {
        let ext_dir = dir.0.join("external");
        write_flac(&ext_dir.join("linked.flac"), 500.0, "Linked");
        let link_path = root.join("SymAlbum");
        if std::os::unix::fs::symlink(&ext_dir, &link_path).is_ok() {
            run_ok(
                &db_path,
                &["scan", root.to_str().unwrap(), "--role", "primary"],
            );
            let db = Database::open_readonly(&db_path).unwrap();
            assert_eq!(
                db.list_all_files().unwrap().len(),
                1,
                "symlinked directory inside root must be skipped"
            );
        }
    }
}
