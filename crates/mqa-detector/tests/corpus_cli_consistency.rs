// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Opt-in cross-surface consistency test (CLI `scan`/`explain`/`report`/`status` vs library
//! `analyze_flac_file` vs MCP `explain_track`) on real audio files (Proposal 6).
//! Skips cleanly and passes when `MQD_TEST_CORPUS` is unset.

#[path = "../../mqa-detector-core/tests/common/corpus.rs"]
mod corpus;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use mqa_detector_core::detectors::analyze_flac_file;
use mqa_detector_core::hash::compute_file_identity;
use mqa_detector_db::Database;
use mqa_detector_db::models::{DbStatus, FullFileView};
use mqa_detector_mcp::handle_jsonrpc_message;
use serde_json::{Value, json};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("mqd_corpus_cli_{tag}_{}_{id}", std::process::id()));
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

fn lenient_eq(a: f64, b: f64) -> bool {
    if a.is_finite() && b.is_finite() {
        a.to_bits() == b.to_bits()
    } else {
        !b.is_finite() || (a.is_nan() && b.is_nan()) || (a.is_infinite() && b == -120.0)
    }
}

#[test]
fn corpus_cli_library_mcp_consistency() {
    let Some(c) = corpus::open("corpus_cli_library_mcp_consistency", &["flac"]) else {
        return;
    };

    let dir = TempDir::new("consist");
    let root = dir.0.join("root");
    let db_path = dir.0.join("lib.db");
    fs::create_dir_all(&root).unwrap();

    // Copy sampled files into temp root (avoids registering user's library as a root).
    let mut copies: Vec<(String, PathBuf, String)> = Vec::new();
    for (i, src) in c.files.iter().enumerate() {
        let fname = src
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("track.flac");
        let rel = format!("{i}/{fname}");
        let dst = root.join(format!("{i}")).join(fname);
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::copy(src, &dst).unwrap();
        let sha_before = compute_file_identity(&dst).unwrap().file_sha256;
        copies.push((rel, dst, sha_before));
    }
    let n = copies.len();
    assert!(n > 0);

    // 1. Scan temp root.
    run_ok(
        &db_path,
        &["scan", root.to_str().unwrap(), "--role", "primary"],
    );

    let ids_before: BTreeMap<String, i64> = {
        let db = Database::open_readonly(&db_path).unwrap();
        db.list_all_files()
            .unwrap()
            .into_iter()
            .map(|f| (f.rel_path, f.id))
            .collect()
    };
    assert_eq!(ids_before.len(), n);

    // 2. Compare library analyze_flac_file vs CLI `explain --json` vs MCP `explain_track`.
    for (idx, (rel, copy_path, sha_before)) in copies.iter().enumerate() {
        let lib_a = analyze_flac_file(copy_path).unwrap();

        let cli_out = run_ok(&db_path, &["explain", "--json", rel]);
        let cli_view: FullFileView = serde_json::from_str(&cli_out).unwrap();

        assert_eq!(cli_view.metrics.len(), lib_a.metrics.len(), "{rel}");
        for (k, &v_lib) in &lib_a.metrics {
            let v_cli = cli_view.metrics[k];
            assert!(
                lenient_eq(v_lib, v_cli),
                "{rel}: metric '{k}' CLI={v_cli} vs lib={v_lib}"
            );
        }
        assert_eq!(cli_view.detections.len(), lib_a.detections.len(), "{rel}");
        for d_lib in &lib_a.detections {
            let d_cli = cli_view
                .detections
                .iter()
                .find(|d| d.detector == d_lib.detector)
                .unwrap();
            assert_eq!(d_cli.verdict, d_lib.verdict, "{rel}: {}", d_lib.detector);
            assert!((d_cli.confidence - d_lib.confidence).abs() < 1e-9);
            assert_eq!(d_cli.detail, d_lib.detail, "{rel}: {}", d_lib.detector);
        }

        // MCP explain_track parity on shared fields.
        let mcp_req = json!({
            "jsonrpc": "2.0",
            "id": idx as i64 + 1,
            "method": "tools/call",
            "params": {
                "name": "explain_track",
                "arguments": { "query": rel }
            }
        });
        let mcp_resp = handle_jsonrpc_message(&db_path, &mcp_req).unwrap();
        assert!(!mcp_resp["result"]["isError"].as_bool().unwrap_or(false));
        let mcp_payload: Value =
            serde_json::from_str(mcp_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(mcp_payload["file"]["rel_path"], rel.as_str());
        assert_eq!(
            mcp_payload["file"]["file_sha256"],
            cli_view.file.file_sha256
        );

        // Hard safety rule: file untouched.
        let sha_after = compute_file_identity(copy_path).unwrap().file_sha256;
        assert_eq!(&sha_after, sha_before, "{rel}: audio copy modified!");
    }

    // 3. Report & status counts.
    let rep_out = run_ok(&db_path, &["report", "--format", "json", "--only", "all"]);
    let rep_val: Value = serde_json::from_str(&rep_out).unwrap();
    let rep_count = rep_val
        .as_array()
        .map(Vec::len)
        .or_else(|| rep_val.get("files").and_then(Value::as_array).map(Vec::len))
        .unwrap_or(0);
    assert_eq!(rep_count, n, "report row count mismatch");

    let st_out = run_ok(&db_path, &["status", "--json"]);
    let st: DbStatus = serde_json::from_str(&st_out).unwrap();
    assert_eq!(st.fresh_files, n);

    // 4. Rescan -> 0 re-analyzed, N unchanged, files.id preserved.
    let rescan_out = run_ok(
        &db_path,
        &["scan", root.to_str().unwrap(), "--role", "primary"],
    );
    assert!(
        rescan_out.contains(&format!("Skipped (unchanged): {n}")),
        "rescan expected {n} unchanged, got:\n{rescan_out}"
    );
    assert!(
        rescan_out.contains("Analyzed (ok):       0"),
        "rescan expected 0 re-analyzed, got:\n{rescan_out}"
    );
    let ids_after: BTreeMap<String, i64> = {
        let db = Database::open_readonly(&db_path).unwrap();
        db.list_all_files()
            .unwrap()
            .into_iter()
            .map(|f| (f.rel_path, f.id))
            .collect()
    };
    assert_eq!(ids_after, ids_before, "rescan changed files.id");
}
