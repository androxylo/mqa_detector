// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! MCP tool schema-vs-validator conformance tests (Proposal 8 from roundtrip-mqa_detector.md).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use mqa_detector_core::scoring::{DimensionScores, ScoreResult};
use mqa_detector_core::types::{
    DetectionRecord, DetectorVerdict, FileIdentity, FlacHeaderInfo, QualityGrade, TrackAnalysis,
};
use mqa_detector_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION, RANKING_VERSION};
use mqa_detector_db::Database;
use mqa_detector_db::models::RootRole;
use mqa_detector_mcp::handle_jsonrpc_message;
use serde_json::{Value, json};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn build_seeded_db() -> (PathBuf, PathBuf) {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mqd_mcp_schema_{}_{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("library.db");

    let mut db = Database::open(&db_path).unwrap();
    let root = db
        .upsert_root("/virtual_music", RootRole::Primary, false)
        .unwrap();
    let identity = FileIdentity {
        size: 12345,
        mtime: 1_700_000_000,
        mtime_subsec_ns: 0,
        created_at: Some(1_700_000_000),
        file_sha256: "a".repeat(64),
        head_hash: "b".repeat(32),
    };
    let analysis = TrackAnalysis {
        header: FlacHeaderInfo {
            channels: 2,
            channel_mask: 3,
            sample_rate: 44_100,
            bits_per_sample: 16,
            total_samples: Some(44_100),
            tags: vec![
                ("ARTIST".into(), "Test Artist".into()),
                ("ALBUM".into(), "Test Album".into()),
                ("TITLE".into(), "Test Track".into()),
            ],
            ..Default::default()
        },
        decoded_frames: 44_100,
        duration_s: 1.0,
        audio_md5: Some("c".repeat(32)),
        md5_matches: Some(true),
        decode_error: None,
        metrics: BTreeMap::from([("dr".into(), 12.0), ("lufs_i".into(), -14.0)]),
        detections: vec![
            DetectionRecord::new("mqa_signal", DetectorVerdict::Positive, 1.0, json!({})),
            DetectionRecord::new(
                "integrity_error",
                DetectorVerdict::Negative,
                0.95,
                json!({}),
            ),
        ],
        loudness_envelope_db: vec![-14.0],
        chromaprint_pcm_11025: Vec::new(),
    };
    let fid = db
        .upsert_track_analysis(
            root.id,
            "Album/01_track.flac",
            &identity,
            &analysis,
            None,
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
        )
        .unwrap();
    let sc = ScoreResult {
        score: 78.0,
        grade: QualityGrade::B,
        hard_gate: None,
        dims: DimensionScores {
            source_authenticity: 10.0,
            dynamics: 25.0,
            mastering_defects: 15.0,
            channel_authenticity: 10.0,
            resolution: 10.0,
        },
        deductions: Vec::new(),
        explanation: "test".into(),
    };
    db.upsert_score(fid, RANKING_VERSION, "default", &sc)
        .unwrap();
    drop(db);
    (dir, db_path)
}

fn call_tool_raw(db_path: &std::path::Path, id: i64, name: &str, args: Value) -> Value {
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": args
        }
    });
    let resp = handle_jsonrpc_message(db_path, &req)
        .unwrap_or_else(|| panic!("tool {name} returned None response"));
    assert_eq!(resp["jsonrpc"], "2.0", "tool {name} jsonrpc envelope");
    assert_eq!(resp["id"], id, "tool {name} id echo");
    resp
}

fn is_rejected(resp: &Value) -> bool {
    if let Some(err) = resp.get("error") {
        return err["code"].as_i64() == Some(-32602);
    }
    resp["result"]["isError"].as_bool().unwrap_or(false)
}

fn assert_ok_json(tool: &str, ctx: &str, resp: &Value) {
    assert!(
        resp.get("error").is_none(),
        "tool {tool} ({ctx}) returned unexpected JSON-RPC error: {resp}"
    );
    let res = &resp["result"];
    assert!(
        !res["isError"].as_bool().unwrap_or(false),
        "tool {tool} ({ctx}) returned isError=true: {res}"
    );
    let txt = res["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("tool {tool} ({ctx}) missing content[0].text"));
    let _: Value = serde_json::from_str(txt)
        .unwrap_or_else(|e| panic!("tool {tool} ({ctx}) returned non-JSON text: {e}"));
}

#[test]
fn mcp_schema_conformance() {
    let (dir, db_path) = build_seeded_db();

    let list_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
        "params": {}
    });
    let list_resp = handle_jsonrpc_message(&db_path, &list_req).unwrap();
    let tools = list_resp["result"]["tools"]
        .as_array()
        .expect("tools array")
        .clone();
    assert!(!tools.is_empty(), "tools/list must not be empty");

    let mut req_id = 10i64;
    for tool in &tools {
        let name = tool["name"].as_str().unwrap();
        let schema = &tool["inputSchema"];
        let required: Vec<String> = schema["required"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let props = schema["properties"]
            .as_object()
            .cloned()
            .unwrap_or_default();

        // Build a valid base args object filling any required fields.
        let mut base_args = serde_json::Map::new();
        for req_k in &required {
            let val = match req_k.as_str() {
                "query" | "file" => json!("Album/01_track.flac"),
                "detector" => json!("mqa_signal"),
                _ => json!("test"),
            };
            base_args.insert(req_k.clone(), val);
        }

        // (a) Empty `{}`: if tool has required fields -> rejected; else -> ok + valid JSON.
        req_id += 1;
        let empty_resp = call_tool_raw(&db_path, req_id, name, json!({}));
        if required.is_empty() {
            assert_ok_json(name, "empty", &empty_resp);
        } else {
            assert!(
                is_rejected(&empty_resp),
                "tool {name} requires {required:?} but accepted {{}}: {empty_resp}"
            );
        }

        // (b) Every declared property with schema-valid values must be accepted.
        for (prop_k, prop_schema) in &props {
            let valid_values: Vec<Value> = if let Some(enums) = prop_schema["enum"].as_array() {
                enums.clone()
            } else {
                match prop_schema["type"].as_str().unwrap_or("") {
                    "integer" => {
                        let lo = prop_schema["minimum"].as_i64().unwrap_or(1);
                        let hi = prop_schema["maximum"].as_i64().unwrap_or(lo);
                        if lo == hi {
                            vec![json!(lo)]
                        } else {
                            vec![json!(lo), json!(hi)]
                        }
                    }
                    "number" => vec![json!(0.0), json!(10.0)],
                    "boolean" => vec![json!(true), json!(false)],
                    "string" => match prop_k.as_str() {
                        "query" | "file" => vec![json!("Album/01_track.flac")],
                        "detector" => vec![json!("mqa_signal")],
                        // Opaque filter-bound cursors are validated against server tokens (SYS-8).
                        "cursor" => vec![],
                        _ => vec![json!("Test")],
                    },
                    _ => vec![],
                }
            };

            for val in valid_values {
                let mut args = base_args.clone();
                args.insert(prop_k.clone(), val.clone());
                req_id += 1;
                let resp = call_tool_raw(&db_path, req_id, name, Value::Object(args));
                assert_ok_json(name, &format!("{prop_k}={val}"), &resp);
            }

            // (d) Wrong JSON type for this property -> rejected.
            let wrong_val = match prop_schema["type"].as_str().unwrap_or("") {
                "string" => json!(12345),
                "integer" | "number" => json!("not_a_number"),
                "boolean" => json!("not_a_bool"),
                _ => json!([1, 2, 3]),
            };
            let mut wrong_args = base_args.clone();
            wrong_args.insert(prop_k.clone(), wrong_val.clone());
            req_id += 1;
            let wrong_resp = call_tool_raw(&db_path, req_id, name, Value::Object(wrong_args));
            assert!(
                is_rejected(&wrong_resp),
                "tool {name} accepted wrong type {prop_k}={wrong_val}: {wrong_resp}"
            );
        }

        // (c) Unknown key -> rejected (additionalProperties: false).
        let mut unk_args = base_args.clone();
        unk_args.insert("__definitely_unknown_key__".into(), json!("x"));
        req_id += 1;
        let unk_resp = call_tool_raw(&db_path, req_id, name, Value::Object(unk_args));
        assert!(
            is_rejected(&unk_resp),
            "tool {name} accepted unknown key: {unk_resp}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}
