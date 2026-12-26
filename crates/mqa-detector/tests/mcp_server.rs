// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! End-to-end integration tests for the read-only stdio MCP server (`mqa-detector mcp --db <path>`).
//!
//! Covers all 6 MCP tools (`status`, `stats`, `search_tracks`, `explain_track`, `list_flagged`,
//! `list_recommendations`), bounded pagination (`limit`/`cursor`), missing-DB & empty-DB cases,
//! missing-track errors, strict read-only guarantees, and the §11 exit criterion:
//! "which albums are MQA and have a better replacement?"

use std::f64::consts::PI;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use flac_codec::encode::{FlacSampleWriter, Options};
use mqa_detector_core::detectors::mqa::MQA_SYNC_WORD;
use mqa_detector_db::Database;
use serde_json::{Value, json};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "mqd_mcp_integ_{prefix}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_flac(
    path: &Path,
    sample_rate: u32,
    bits_per_sample: u32,
    tags: &[(&str, &str)],
    interleaved: &[i32],
) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut opts = Options::fast().no_seektable().overwrite();
    for &(k, v) in tags {
        opts = opts.tag(k, v);
    }
    let mut writer = FlacSampleWriter::create(
        path,
        opts,
        sample_rate,
        bits_per_sample,
        2,
        Some(interleaved.len() as u64),
    )
    .unwrap();
    writer.write(interleaved).unwrap();
    writer.finalize().unwrap();
}

fn gen_pcm(sr: u32, dur_s: usize, bits: u32, freq_offset: f64) -> Vec<i32> {
    let n = sr as usize * dur_s;
    let max_amp = ((1u64 << (bits - 1)) - 1) as f64;
    let mut out = Vec::with_capacity(n * 2);
    for i in 0..n {
        let t = i as f64 / sr as f64;
        let phase = i % (sr as usize / 2);
        let env = if phase < (sr as usize / 80) {
            0.85 * (-(phase as f64) / (sr as f64 * 0.002)).exp()
        } else {
            0.07
        };
        let f_mod = 310.0 + freq_offset + 95.0 * (0.55 * t).sin();
        let l = env
            * (0.45 * (2.0 * PI * f_mod * t).sin()
                + 0.30 * (2.0 * PI * (f_mod * 2.11) * t).sin()
                + 0.15 * (2.0 * PI * 14_200.0 * t).sin()
                + 0.10 * (2.0 * PI * 19_200.0 * t).sin());
        let r = env
            * (0.45 * (2.0 * PI * (f_mod * 1.09) * t).cos()
                + 0.30 * (2.0 * PI * (f_mod * 2.27) * t).sin()
                + 0.15 * (2.0 * PI * 15_000.0 * t).cos()
                + 0.10 * (2.0 * PI * 19_600.0 * t).cos());
        out.push((l.clamp(-0.98, 0.98) * max_amp) as i32);
        out.push((r.clamp(-0.98, 0.98) * max_amp) as i32);
    }
    out
}

fn embed_mqa(pcm: &mut [i32], bit_plane: usize, offset_frame: usize) {
    let post_bits: u64 = (0b0100u64 << 58) | (9u64 << 31); // 4x (192k), Studio
    for bit_i in 0..36 {
        let f = offset_frame + bit_i;
        let target = ((MQA_SYNC_WORD >> (35 - bit_i)) & 1) as i32;
        let l = pcm[f * 2];
        let mut r = pcm[f * 2 + 1];
        if (((l ^ r) >> bit_plane) & 1) != target {
            r ^= 1 << bit_plane;
        }
        pcm[f * 2 + 1] = r;
    }
    for bit_i in 0..64 {
        let f = offset_frame + 36 + bit_i;
        let target = ((post_bits >> (63 - bit_i)) & 1) as i32;
        let l = pcm[f * 2];
        let mut r = pcm[f * 2 + 1];
        if (((l ^ r) >> bit_plane) & 1) != target {
            r ^= 1 << bit_plane;
        }
        pcm[f * 2 + 1] = r;
    }
}

/// Spawn `mqa-detector mcp --db <db_path>`, stream raw bytes into stdin while draining stdout
/// and stderr on dedicated threads (preventing pipe-buffer deadlock), enforce a timeout, and
/// return parsed JSON-RPC responses.
fn call_mcp_stdio_raw(db_path: &Path, input: &[u8]) -> Vec<Value> {
    let bin = env!("CARGO_BIN_EXE_mqa-detector");
    let mut child = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn mqa-detector mcp");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();

    let stdout_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        stdout.read_to_end(&mut buf).unwrap();
        buf
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        stderr.read_to_end(&mut buf).unwrap();
        buf
    });
    let payload = input.to_vec();
    let stdin_handle = std::thread::spawn(move || {
        let _ = stdin.write_all(&payload);
        // Dropping `stdin` sends EOF to the server.
    });

    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        match child.try_wait().expect("try_wait on mcp child failed") {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("mqa-detector mcp child process timed out after 30 s");
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    };

    let _ = stdin_handle.join();
    let stdout_bytes = stdout_handle.join().expect("stdout reader thread panicked");
    let stderr_bytes = stderr_handle.join().expect("stderr reader thread panicked");
    assert!(
        status.success(),
        "mcp process failed (status={status:?}): stderr={}",
        String::from_utf8_lossy(&stderr_bytes)
    );

    let stdout_str = String::from_utf8(stdout_bytes).unwrap();
    stdout_str
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).expect("valid JSON-RPC line"))
        .collect()
}

/// Spawn `mqa-detector mcp --db <db_path>`, send all JSON-RPC messages, and return parsed responses.
fn call_mcp_stdio(db_path: &Path, requests: &[Value]) -> Vec<Value> {
    let mut input = Vec::new();
    for req in requests {
        input.extend_from_slice(serde_json::to_string(req).unwrap().as_bytes());
        input.push(b'\n');
    }
    call_mcp_stdio_raw(db_path, &input)
}

fn parse_tool_payload(resp: &Value) -> (bool, Value) {
    let is_err = resp["result"]["isError"].as_bool().unwrap_or(true);
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(text).expect("tool output must be valid JSON");
    (is_err, parsed)
}

#[test]
fn mcp_handles_missing_db_and_empty_db_strictly_readonly() {
    let dir = TempDir::new("empty");
    let missing_db = dir.path().join("does_not_exist.db");

    // 1. Missing DB: initialize + tools/list succeed, status returns isError=true, and DB is NEVER created
    let resps = call_mcp_stdio(
        &missing_db,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"status","arguments":{}}}),
        ],
    );
    assert_eq!(resps.len(), 3);
    assert_eq!(
        resps[0]["result"]["protocolVersion"],
        mqa_detector_mcp::MCP_PROTOCOL_VERSION
    );
    assert_eq!(resps[1]["result"]["tools"].as_array().unwrap().len(), 6);
    let (is_err, _) = parse_tool_payload(&resps[2]);
    assert!(is_err, "status on non-existent DB should return tool error");
    assert!(
        !missing_db.exists(),
        "MCP must NEVER create a missing DB file"
    );

    // 2. Empty DB: all 5 collection tools succeed cleanly; explain_track returns isError=true
    let empty_db = dir.path().join("empty.db");
    {
        let _db = Database::open(&empty_db).unwrap();
    }
    let resps = call_mcp_stdio(
        &empty_db,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"status","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"stats","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"search_tracks","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"list_flagged","arguments":{"only":"mqa"}}}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"list_recommendations","arguments":{"album_only":true}}}),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"explain_track","arguments":{"file":"missing.flac"}}}),
        ],
    );
    assert_eq!(resps.len(), 6);
    for (i, resp) in resps.iter().enumerate().take(5) {
        let (is_err, _) = parse_tool_payload(resp);
        assert!(!is_err, "empty-DB tool #{i} must not error: {resp}");
    }
    let (is_err_missing, _) = parse_tool_payload(&resps[5]);
    assert!(
        is_err_missing,
        "explain_track on missing file must return isError=true"
    );
}

#[test]
fn mcp_all_six_tools_pagination_and_mqa_album_replacement_query() {
    let dir = TempDir::new("full");
    let pri_mqa_album = dir.path().join("primary").join("MqaAlbum");
    let pri_clean_album = dir.path().join("primary").join("CleanAlbum");
    let alt_clean_album = dir.path().join("alternative").join("MqaAlbum_PCM");
    let db_path = dir.path().join("library.db");
    let bin = env!("CARGO_BIN_EXE_mqa-detector");

    // Build 2-track MQA album + 1-track clean album in primary, and clean PCM replacements in alternative
    let pcm1 = gen_pcm(48_000, 8, 24, 0.0);
    let pcm2 = gen_pcm(48_000, 8, 24, 120.0);
    let pcm_clean = gen_pcm(44_100, 5, 16, 250.0);

    let mut mqa1 = pcm1.clone();
    embed_mqa(&mut mqa1, 8, 1_000);
    embed_mqa(&mut mqa1, 8, 50_000);
    let mut mqa2 = pcm2.clone();
    embed_mqa(&mut mqa2, 8, 1_000);
    embed_mqa(&mut mqa2, 8, 50_000);

    write_flac(
        &pri_mqa_album.join("01_alpha.flac"),
        48_000,
        24,
        &[
            ("ARTIST", "Artist MQA"),
            ("ALBUM", "MqaAlbum"),
            ("TITLE", "Alpha"),
        ],
        &mqa1,
    );
    write_flac(
        &pri_mqa_album.join("02_beta.flac"),
        48_000,
        24,
        &[
            ("ARTIST", "Artist MQA"),
            ("ALBUM", "MqaAlbum"),
            ("TITLE", "Beta"),
        ],
        &mqa2,
    );
    write_flac(
        &pri_clean_album.join("01_gamma.flac"),
        44_100,
        16,
        &[
            ("ARTIST", "Artist Clean"),
            ("ALBUM", "CleanAlbum"),
            ("TITLE", "Gamma"),
        ],
        &pcm_clean,
    );
    write_flac(
        &alt_clean_album.join("01_alpha_pcm.flac"),
        48_000,
        24,
        &[
            ("ARTIST", "Artist MQA"),
            ("ALBUM", "MqaAlbum"),
            ("TITLE", "Alpha"),
        ],
        &pcm1,
    );
    write_flac(
        &alt_clean_album.join("02_beta_pcm.flac"),
        48_000,
        24,
        &[
            ("ARTIST", "Artist MQA"),
            ("ALBUM", "MqaAlbum"),
            ("TITLE", "Beta"),
        ],
        &pcm2,
    );

    // Scan primary, scan alternative, run compare
    for args in [
        vec![
            "--db",
            db_path.to_str().unwrap(),
            "scan",
            dir.path().join("primary").to_str().unwrap(),
            "--role",
            "primary",
        ],
        vec![
            "--db",
            db_path.to_str().unwrap(),
            "scan",
            dir.path().join("alternative").to_str().unwrap(),
            "--role",
            "alternative",
        ],
        vec![
            "--db",
            db_path.to_str().unwrap(),
            "compare",
            "--margin",
            "8",
        ],
    ] {
        let out = Command::new(bin).args(&args).output().unwrap();
        assert!(
            out.status.success(),
            "cmd {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let db_sha_before = mqa_detector_core::hash::compute_file_identity(&db_path)
        .unwrap()
        .file_sha256;
    let mut db_dir_before: Vec<String> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    db_dir_before.sort();

    // Exercise ALL 6 MCP tools + pagination + §11 exit criterion query
    let resps = call_mcp_stdio(
        &db_path,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"status","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"stats","arguments":{"role":"primary","top":5}}}),
            // Paginated search_tracks: page 1 (limit=1) returns filter-bound next_cursor
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"search_tracks","arguments":{"detector":"mqa_signal","limit":1}}}),
            // explain_track on one MQA track
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"explain_track","arguments":{"file":"01_alpha.flac"}}}),
            // list_flagged --only mqa
            json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"list_flagged","arguments":{"only":"mqa"}}}),
            // §11 exit criterion: "which albums are MQA and have a better replacement?"
            json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"list_recommendations","arguments":{"album_only":true,"detector":"mqa"}}}),
        ],
    );
    assert_eq!(resps.len(), 7);

    // 1. status
    let (err, st) = parse_tool_payload(&resps[1]);
    assert!(!err);
    assert_eq!(st["total_files"], 5);
    assert_eq!(st["stale_code_files"], 0);
    assert_eq!(st["recommendations_count"], 3); // 2 track recs + 1 album rec

    // 2. stats
    let (err, stats) = parse_tool_payload(&resps[2]);
    assert!(!err);
    assert_eq!(stats["total_files"], 3);
    assert_eq!(stats["ok_files"], 3);

    // 3. search_tracks pagination (limit=1, total=2, next_cursor="1:<hash>" -> page 2 next_cursor=null)
    let (err, p1) = parse_tool_payload(&resps[3]);
    assert!(!err);
    assert_eq!(p1["total"], 2);
    assert_eq!(p1["returned"], 1);
    let cursor = p1["next_cursor"].as_str().unwrap_or_else(|| {
        panic!(
            "expected filter-bound cursor starting with '1:', got {:?}",
            p1["next_cursor"]
        )
    });
    assert!(
        cursor.starts_with("1:"),
        "expected filter-bound cursor starting with '1:', got {cursor}"
    );

    let page2_resps = call_mcp_stdio(
        &db_path,
        &[
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"search_tracks","arguments":{"detector":"mqa_signal","limit":1,"cursor":cursor}}}),
        ],
    );
    assert_eq!(page2_resps.len(), 1);
    let (err, p2) = parse_tool_payload(&page2_resps[0]);
    assert!(!err);
    assert_eq!(p2["total"], 2);
    assert_eq!(p2["returned"], 1);
    assert!(p2["next_cursor"].is_null());
    assert_ne!(p1["items"][0]["rel_path"], p2["items"][0]["rel_path"]);

    // 4. explain_track
    let (err, exp) = parse_tool_payload(&resps[4]);
    assert!(!err);
    assert_eq!(exp["file"]["rel_path"], "MqaAlbum/01_alpha.flac");
    assert!(exp["score"]["score"].as_f64().unwrap() < 85.0);
    assert!(
        exp["detections"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["detector"] == "mqa_signal" && d["verdict"] == "positive")
    );
    assert!(!exp["recommendations"].as_array().unwrap().is_empty());

    // 5. list_flagged(only="mqa")
    let (err, flg) = parse_tool_payload(&resps[5]);
    assert!(!err);
    assert_eq!(flg["total"], 2);
    assert!(
        flg["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|it| it["has_better_replacement"] == true)
    );

    // 6. list_recommendations(album_only=true, detector="mqa") -> answers "which albums are MQA and have a better replacement?"
    let (err, recs) = parse_tool_payload(&resps[6]);
    assert!(!err);
    assert_eq!(recs["total"], 1);
    let item = &recs["items"][0];
    assert_eq!(item["album_level"], true);
    assert_eq!(item["partial_album"], false);
    assert_eq!(item["album_dir"], "MqaAlbum");
    assert!(item["delta"].as_f64().unwrap() >= 15.0);
    assert!(
        item["current_flags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f == "mqa_signal")
    );

    // Verify DB was never modified (full SHA-256) and zero WAL frames were written.
    // Note: SYS-5 WAL MVCC read-only opens create `-shm` and a 0-byte `-wal` lock sidecar on
    // writable directories (without modifying DB bytes or writing WAL frames).
    let db_sha_after = mqa_detector_core::hash::compute_file_identity(&db_path)
        .unwrap()
        .file_sha256;
    assert_eq!(
        db_sha_before, db_sha_after,
        "MCP must never mutate the SQLite DB bytes"
    );
    assert_eq!(
        fs::metadata(dir.path().join("library.db-wal"))
            .map(|m| m.len())
            .unwrap_or(0),
        0,
        "MCP must never write frames to the -wal sidecar"
    );
    let mut db_dir_after: Vec<String> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .filter(|name| name != "library.db-shm" && name != "library.db-wal")
        .collect();
    db_dir_after.sort();
    assert_eq!(
        db_dir_before, db_dir_after,
        "MCP must not create unexpected files in DB dir"
    );
}

#[test]
fn mcp_m26_m27_malformed_stdio_negotiation_and_db_sha256_unchanged() {
    let dir = TempDir::new("m26_m27");
    let db_path = dir.path().join("library.db");

    // Initialize an empty database and capture its SHA-256 before launching MCP
    {
        let _db = Database::open(&db_path).unwrap();
    }
    let sha_before = mqa_detector_core::hash::compute_file_identity(&db_path)
        .unwrap()
        .file_sha256;

    // Raw invalid UTF-8 line followed by malformed JSON, batch, missing method,
    // bad arg type, unknown tool, protocol negotiation, and valid status/search_tracks
    let mut input = Vec::new();
    input.extend_from_slice(b"\xff\xfeinvalid\n");
    input.extend_from_slice(b"{bad json\n");
    input.extend_from_slice(b"[{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}]\n");
    input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":5}\n");
    input.extend_from_slice(
        b"{\"jsonrpc\":\"2.0\",\"id\":10,\"method\":\"tools/call\",\"params\":{\"name\":\"search_tracks\",\"arguments\":{\"min_score\":\"70\"}}}\n",
    );
    input.extend_from_slice(
        b"{\"jsonrpc\":\"2.0\",\"id\":11,\"method\":\"tools/call\",\"params\":{\"name\":\"does_not_exist\",\"arguments\":{}}}\n",
    );
    input.extend_from_slice(
        b"{\"jsonrpc\":\"2.0\",\"id\":20,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n",
    );
    input.extend_from_slice(
        b"{\"jsonrpc\":\"2.0\",\"id\":21,\"method\":\"tools/call\",\"params\":{\"name\":\"status\",\"arguments\":{}}}\n",
    );
    input.extend_from_slice(
        b"{\"jsonrpc\":\"2.0\",\"id\":22,\"method\":\"tools/call\",\"params\":{\"name\":\"search_tracks\",\"arguments\":{\"min_score\":70}}}\n",
    );
    let resps = call_mcp_stdio_raw(&db_path, &input);
    assert_eq!(resps.len(), 9);
    assert_eq!(resps[0]["error"]["code"], -32700); // invalid UTF-8
    assert_eq!(resps[1]["error"]["code"], -32700); // malformed JSON
    assert_eq!(resps[2]["error"]["code"], -32600); // batch
    assert_eq!(resps[3]["error"]["code"], -32600); // missing method
    assert_eq!(resps[3]["id"], 5);
    assert_eq!(resps[4]["error"]["code"], -32602); // min_score: "70"
    assert_eq!(resps[5]["error"]["code"], -32602); // unknown tool
    assert_eq!(resps[6]["result"]["protocolVersion"], "2025-06-18");
    let (err_status, st) = parse_tool_payload(&resps[7]);
    assert!(!err_status);
    assert_eq!(st["total_files"], 0);
    let (err_search, sr) = parse_tool_payload(&resps[8]);
    assert!(!err_search);
    assert_eq!(sr["total"], 0);

    // DB file must be byte-for-byte identical after the MCP session
    let sha_after = mqa_detector_core::hash::compute_file_identity(&db_path)
        .unwrap()
        .file_sha256;
    assert_eq!(sha_before, sha_after, "MCP must never mutate the SQLite DB");
}
