// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Read-only Model Context Protocol (MCP) stdio server for `mqa-detector`.
//!
//! Strictly read-only toward both audio files and SQLite (`Database::open_readonly`).
//! Speaks newline-delimited JSON-RPC 2.0 over stdin/stdout (`protocolVersion: "2024-11-05"`).

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;

use mqd_core::RANKING_VERSION;
use mqd_core::types::DetectorVerdict;
use mqd_db::Database;
use mqd_db::models::{FullFileView, RecommendationRow, RootRole, TrackSearchFilter};
use mqd_db::stats::compute_library_stats;
use serde::Serialize;
use serde_json::{Value, json};

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
pub const DEFAULT_PAGE_LIMIT: usize = 25;
pub const MAX_PAGE_LIMIT: usize = 200;

/// Run the read-only MCP server over process stdin/stdout until EOF.
pub fn run_stdio_server(db_path: &Path) -> Result<(), String> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let reader = BufReader::new(stdin.lock());
    let writer = stdout.lock();
    serve_io(db_path, reader, writer)
}

/// Serve newline-delimited JSON-RPC 2.0 MCP messages from `reader` to `writer`.
pub fn serve_io<R: BufRead, W: Write>(
    db_path: &Path,
    reader: R,
    mut writer: W,
) -> Result<(), String> {
    for line_res in reader.lines() {
        let line = line_res.map_err(|e| format!("MCP stdin read error: {e}"))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(trimmed) {
            Ok(msg) => handle_jsonrpc_message(db_path, &msg),
            Err(e) => Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": {
                    "code": -32700,
                    "message": format!("Parse error: {e}")
                }
            })),
        };

        if let Some(resp) = response {
            let serialized = serde_json::to_string(&resp)
                .map_err(|e| format!("MCP response serialize error: {e}"))?;
            writeln!(writer, "{serialized}")
                .map_err(|e| format!("MCP stdout write error: {e}"))?;
            writer
                .flush()
                .map_err(|e| format!("MCP stdout flush error: {e}"))?;
        }
    }
    Ok(())
}

/// Process a single decoded JSON-RPC 2.0 request or notification.
/// Returns `None` for notifications (messages without an `"id"` field).
pub fn handle_jsonrpc_message(db_path: &Path, msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    // Notifications (no id) require no response per JSON-RPC 2.0 & MCP.
    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let id = id.unwrap_or(Value::Null);

    match method {
        "initialize" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "mqa-detector",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        })),
        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        })),
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": tool_definitions()
            }
        })),
        "tools/call" => {
            let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
                return Some(jsonrpc_error(id, -32602, "missing required parameter 'name'"));
            };
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if !args.is_object() {
                return Some(jsonrpc_error(
                    id,
                    -32602,
                    "parameter 'arguments' must be a JSON object",
                ));
            }
            let result = match dispatch_tool(db_path, tool_name, &args) {
                Ok(payload) => tool_ok(payload),
                Err(err_msg) => tool_err(err_msg),
            };
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result
            }))
        }
        other => Some(jsonrpc_error(
            id,
            -32601,
            &format!("Method not found: '{other}'"),
        )),
    }
}

fn jsonrpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

fn tool_ok(payload: Value) -> Value {
    let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false
    })
}

fn tool_err(message: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": json!({ "error": message }).to_string() }],
        "isError": true
    })
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "status",
            "description": "Read-only database status: DB path, schema version, active code checksum, detector/ranking versions, tracked/fresh/stale file counts, timestamps, and registered library roots.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "stats",
            "description": "Library-wide statistical summary: format distribution, quality grade distribution, hard-gate counts, score and audio metric quantiles (DR, LUFS, LRA, PLR, true peak, clipping, stereo), detector hit rates, and top/bottom tracks.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "role": {
                        "type": "string",
                        "enum": ["primary", "alternative"],
                        "description": "Optional library root role filter."
                    },
                    "top": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 50,
                        "default": 10,
                        "description": "Number of lowest-ranked and highest-ranked tracks to return (1..50)."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "search_tracks",
            "description": "Search scanned tracks with optional filters on path, artist/title/album tags, root role, grade, detector hit (e.g. mqa_signal, mqa_tag, dts_bitstream, dual_mono, hdcd, lossy_origin, fake_hires, fake_24bit, matrix_surround, broadcast_processed), and score range. Returns bounded paginated results.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Case-insensitive substring filter on file path."
                    },
                    "artist_or_title": {
                        "type": "string",
                        "description": "Case-insensitive substring filter on artist, album, title tags, or relative path."
                    },
                    "role": {
                        "type": "string",
                        "enum": ["primary", "alternative"],
                        "description": "Optional root role filter."
                    },
                    "grade": {
                        "type": "string",
                        "enum": ["A", "B", "C", "D", "F"],
                        "description": "Optional quality grade filter."
                    },
                    "detector": {
                        "type": "string",
                        "description": "Detector name to filter on (e.g. 'mqa_signal', 'dts_bitstream', 'dual_mono', 'hdcd', 'lossy_origin')."
                    },
                    "verdict": {
                        "type": "string",
                        "enum": ["positive", "inconclusive", "negative"],
                        "default": "positive",
                        "description": "Detector verdict to match when 'detector' is specified (default 'positive')."
                    },
                    "min_score": {
                        "type": "number",
                        "description": "Minimum numeric quality score (0..100)."
                    },
                    "max_score": {
                        "type": "number",
                        "description": "Maximum numeric quality score (0..100)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 200,
                        "default": 25,
                        "description": "Page size (default 25, max 200)."
                    },
                    "cursor": {
                        "type": "string",
                        "description": "Pagination cursor returned as 'next_cursor' by a previous call."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "explain_track",
            "description": "Return every stored metric, detector verdict with evidence JSON, quality score, dimension breakdown, deductions, timestamps, checksums (file SHA-256, STREAMINFO MD5, audio MD5, code checksum), tags, and any replacement recommendations for one track.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "file": {
                        "type": "string",
                        "description": "Full path, relative path, unique path substring, or >=8-character SHA-256 prefix."
                    }
                },
                "required": ["file"],
                "additionalProperties": false
            }
        },
        {
            "name": "list_flagged",
            "description": "List flagged tracks or replacements mirroring `mqa-detector report --only flagged|mqa|replace`, with bounded pagination.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "only": {
                        "type": "string",
                        "enum": ["flagged", "mqa", "replace"],
                        "default": "flagged",
                        "description": "'flagged' (any positive detector or score < 70), 'mqa' (mqa_signal or mqa_tag positive), or 'replace' (replacement recommendations)."
                    },
                    "role": {
                        "type": "string",
                        "enum": ["primary", "alternative"],
                        "description": "Optional root role filter (for 'flagged' and 'mqa')."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 200,
                        "default": 25,
                        "description": "Page size (default 25, max 200)."
                    },
                    "cursor": {
                        "type": "string",
                        "description": "Pagination cursor returned as 'next_cursor' by a previous call."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "list_recommendations",
            "description": "List track-level and album-level better-quality replacement recommendations with score deltas, master relationship, current track detector flags, album folder, and human-readable reasons.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "album_only": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true, return only album-level recommendations."
                    },
                    "include_partial_albums": {
                        "type": "boolean",
                        "default": true,
                        "description": "When false, exclude partial-match album recommendations."
                    },
                    "detector": {
                        "type": "string",
                        "description": "Optional filter requiring the current track to have a positive hit for this detector (use 'mqa' to match either 'mqa_signal' or 'mqa_tag')."
                    },
                    "min_delta": {
                        "type": "number",
                        "description": "Optional minimum score improvement delta."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 200,
                        "default": 25,
                        "description": "Page size (default 25, max 200)."
                    },
                    "cursor": {
                        "type": "string",
                        "description": "Pagination cursor returned as 'next_cursor' by a previous call."
                    }
                },
                "additionalProperties": false
            }
        }
    ])
}

fn dispatch_tool(db_path: &Path, name: &str, args: &Value) -> Result<Value, String> {
    // Strictly read-only DB open on every tool invocation — never creates or mutates SQLite.
    let db = Database::open_readonly(db_path)?;

    match name {
        "status" => tool_status(&db, db_path),
        "stats" => tool_stats(&db, args),
        "search_tracks" => tool_search_tracks(&db, args),
        "explain_track" => tool_explain_track(&db, args),
        "list_flagged" => tool_list_flagged(&db, args),
        "list_recommendations" => tool_list_recommendations(&db, args),
        other => Err(format!("unknown MCP tool '{other}'")),
    }
}

fn parse_pagination(args: &Value) -> Result<(usize, usize), String> {
    let limit = match args.get("limit") {
        None | Some(Value::Null) => DEFAULT_PAGE_LIMIT,
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| "parameter 'limit' must be a positive integer".to_string())?;
            if n == 0 {
                return Err("parameter 'limit' must be >= 1".to_string());
            }
            (n as usize).min(MAX_PAGE_LIMIT)
        }
    };
    let offset = match args.get("cursor") {
        None | Some(Value::Null) => 0usize,
        Some(v) => {
            let s = v
                .as_str()
                .ok_or_else(|| "parameter 'cursor' must be a string".to_string())?;
            if s.trim().is_empty() {
                0usize
            } else {
                s.trim()
                    .parse::<usize>()
                    .map_err(|_| format!("invalid pagination cursor '{s}'"))?
            }
        }
    };
    Ok((limit, offset))
}

fn next_cursor_for(offset: usize, returned: usize, total: usize) -> Option<String> {
    let next = offset.saturating_add(returned);
    if next < total {
        Some(next.to_string())
    } else {
        None
    }
}

fn parse_optional_role(args: &Value) -> Result<Option<RootRole>, String> {
    match args.get("role") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let s = v
                .as_str()
                .ok_or_else(|| "parameter 'role' must be a string".to_string())?;
            Ok(Some(RootRole::parse(s)?))
        }
    }
}

fn tool_status(db: &Database, db_path: &Path) -> Result<Value, String> {
    let st = db
        .status()
        .map_err(|e| format!("status query failed: {e}"))?;
    Ok(json!({
        "db_path": db_path.display().to_string(),
        "schema_version": st.schema_version,
        "current_detector_version": st.current_detector_version,
        "current_code_checksum": st.current_code_checksum,
        "current_ranking_version": st.current_ranking_version,
        "total_files": st.total_files,
        "fresh_files": st.fresh_files,
        "stale_code_files": st.stale_code_files,
        "scored_files": st.scored_files,
        "recommendations_count": st.recommendations_count,
        "oldest_analyzed_at": st.oldest_analyzed_at,
        "newest_analyzed_at": st.newest_analyzed_at,
        "roots": st.roots,
    }))
}

fn tool_stats(db: &Database, args: &Value) -> Result<Value, String> {
    let role = parse_optional_role(args)?;
    let top = match args.get("top") {
        None | Some(Value::Null) => 10usize,
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| "parameter 'top' must be a positive integer".to_string())?;
            (n as usize).clamp(1, 50)
        }
    };
    let stats = compute_library_stats(db, role, top)?;
    serde_json::to_value(&stats).map_err(|e| format!("failed to serialize stats: {e}"))
}

#[derive(Debug, Serialize)]
struct TrackSummary {
    file_id: i64,
    role: String,
    root_path: String,
    rel_path: String,
    album_dir: String,
    artist: Option<String>,
    album: Option<String>,
    title: Option<String>,
    format: String,
    duration_s: f64,
    status: String,
    dr: Option<f64>,
    lufs_i: Option<f64>,
    score: Option<f64>,
    grade: String,
    hard_gate: Option<String>,
    positive_detectors: Vec<String>,
    explanation: String,
    analyzed_at: String,
    file_sha256: String,
    code_checksum: String,
    has_better_replacement: bool,
    replacement_delta: Option<f64>,
    replacement_path: Option<String>,
}

fn first_tag(tags: &[(String, String)], keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some((_, v)) = tags.iter().find(|(tk, _)| tk.eq_ignore_ascii_case(k)) {
            let t = v.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn album_dir_of(rel_path: &str) -> String {
    Path::new(rel_path)
        .parent()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default()
}

fn positive_detectors_of(view: &FullFileView) -> Vec<String> {
    view.detections
        .iter()
        .filter(|d| d.verdict == DetectorVerdict::Positive)
        .map(|d| d.detector.clone())
        .collect()
}

fn summarize_view(
    view: &FullFileView,
    track_rec_map: &HashMap<i64, (f64, String)>,
) -> TrackSummary {
    let rec_opt = track_rec_map.get(&view.file.id);
    TrackSummary {
        file_id: view.file.id,
        role: view.file.root_role.as_str().to_string(),
        root_path: view.file.root_path.clone(),
        rel_path: view.file.rel_path.clone(),
        album_dir: album_dir_of(&view.file.rel_path),
        artist: first_tag(&view.tags, &["ARTIST", "ALBUMARTIST"]),
        album: first_tag(&view.tags, &["ALBUM"]),
        title: first_tag(&view.tags, &["TITLE"]),
        format: if view.file.status == "ok" {
            format!(
                "{}ch {}/{:.1}k",
                view.file.channels,
                view.file.bits_per_sample,
                f64::from(view.file.sample_rate) / 1000.0
            )
        } else {
            "error".to_string()
        },
        duration_s: (view.file.duration_s * 100.0).round() / 100.0,
        status: view.file.status.clone(),
        dr: view.metrics.get("dr").copied(),
        lufs_i: view.metrics.get("lufs_i").copied(),
        score: view.score.as_ref().map(|s| s.score),
        grade: view
            .score
            .as_ref()
            .map(|s| s.grade.as_str().to_string())
            .unwrap_or_else(|| "-".to_string()),
        hard_gate: view.score.as_ref().and_then(|s| s.hard_gate.clone()),
        positive_detectors: positive_detectors_of(view),
        explanation: view
            .score
            .as_ref()
            .map(|s| s.explanation.clone())
            .unwrap_or_default(),
        analyzed_at: view.file.analyzed_at.clone(),
        file_sha256: view.file.file_sha256.clone(),
        code_checksum: view.file.code_checksum.clone(),
        has_better_replacement: rec_opt.is_some(),
        replacement_delta: rec_opt.map(|(d, _)| *d),
        replacement_path: rec_opt.map(|(_, p)| p.clone()),
    }
}

fn load_track_rec_map(db: &Database) -> Result<HashMap<i64, (f64, String)>, String> {
    let recs = db
        .list_recommendations(RANKING_VERSION)
        .map_err(|e| format!("failed to load recommendations: {e}"))?;
    let mut map: HashMap<i64, (f64, String)> = HashMap::new();
    for r in recs {
        if !r.album_level {
            map.entry(r.current_file_id)
                .or_insert((r.delta, r.candidate_path));
        }
    }
    Ok(map)
}

fn tool_search_tracks(db: &Database, args: &Value) -> Result<Value, String> {
    let (limit, offset) = parse_pagination(args)?;
    let filter = TrackSearchFilter {
        role: parse_optional_role(args)?,
        path_contains: args
            .get("path")
            .and_then(Value::as_str)
            .map(str::to_string),
        query: args
            .get("artist_or_title")
            .and_then(Value::as_str)
            .map(str::to_string),
        grade: args
            .get("grade")
            .and_then(Value::as_str)
            .map(str::to_string),
        detector: args
            .get("detector")
            .and_then(Value::as_str)
            .map(str::to_string),
        verdict: args
            .get("verdict")
            .and_then(Value::as_str)
            .map(str::to_string),
        min_score: args.get("min_score").and_then(Value::as_f64),
        max_score: args.get("max_score").and_then(Value::as_f64),
    };

    let (page, total) = db
        .search_tracks_paged(&filter, RANKING_VERSION, limit, offset)
        .map_err(|e| format!("search_tracks query failed: {e}"))?;
    let rec_map = load_track_rec_map(db)?;
    let items: Vec<TrackSummary> = page.iter().map(|v| summarize_view(v, &rec_map)).collect();
    let returned = items.len();

    Ok(json!({
        "items": items,
        "total": total,
        "returned": returned,
        "limit": limit,
        "next_cursor": next_cursor_for(offset, returned, total),
    }))
}

fn tool_explain_track(db: &Database, args: &Value) -> Result<Value, String> {
    let query = args
        .get("file")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "parameter 'file' is required and must be a non-empty string".to_string())?;

    let rec = db
        .find_file_by_query(query)?
        .ok_or_else(|| format!("no track found in database matching '{query}'"))?;
    let view = db
        .load_full_view(rec, RANKING_VERSION)
        .map_err(|e| format!("failed to load file details: {e}"))?;

    let recs: Vec<RecommendationRow> = db
        .list_recommendations(RANKING_VERSION)
        .map_err(|e| format!("failed to load recommendations: {e}"))?
        .into_iter()
        .filter(|r| r.current_file_id == view.file.id || r.candidate_file_id == view.file.id)
        .collect();

    Ok(json!({
        "file": view.file,
        "tags": view.tags,
        "score": view.score,
        "detections": view.detections,
        "metrics": view.metrics,
        "recommendations": recs,
    }))
}

fn tool_list_flagged(db: &Database, args: &Value) -> Result<Value, String> {
    let only = args
        .get("only")
        .and_then(Value::as_str)
        .unwrap_or("flagged")
        .trim()
        .to_ascii_lowercase();

    if only == "replace" {
        return tool_list_recommendations(db, args);
    }
    if only != "flagged" && only != "mqa" {
        return Err(format!(
            "invalid 'only' filter '{only}' (expected 'flagged', 'mqa', or 'replace')"
        ));
    }

    let (limit, offset) = parse_pagination(args)?;
    let role_filter = parse_optional_role(args)?;
    let files = match role_filter {
        Some(rf) => db
            .list_files_by_role(rf)
            .map_err(|e| format!("failed to list files: {e}"))?,
        None => db
            .list_all_files()
            .map_err(|e| format!("failed to list files: {e}"))?,
    };
    let rec_map = load_track_rec_map(db)?;

    let mut matched: Vec<TrackSummary> = Vec::new();
    for f in files {
        let view = db
            .load_full_view(f, RANKING_VERSION)
            .map_err(|e| format!("failed to load file details: {e}"))?;
        let flags = positive_detectors_of(&view);
        let keep = match only.as_str() {
            "flagged" => !flags.is_empty() || view.score.as_ref().is_some_and(|s| s.score < 70.0),
            "mqa" => flags.iter().any(|fl| fl == "mqa_signal" || fl == "mqa_tag"),
            _ => unreachable!(),
        };
        if keep {
            matched.push(summarize_view(&view, &rec_map));
        }
    }

    let total = matched.len();
    let items: Vec<TrackSummary> = matched.into_iter().skip(offset).take(limit).collect();
    let returned = items.len();

    Ok(json!({
        "only": only,
        "items": items,
        "total": total,
        "returned": returned,
        "limit": limit,
        "next_cursor": next_cursor_for(offset, returned, total),
    }))
}

#[derive(Debug, Serialize)]
struct EnrichedRecommendation {
    id: i64,
    album_level: bool,
    partial_album: bool,
    album_dir: String,
    delta: f64,
    same_master: Option<bool>,
    current_file_id: i64,
    current_path: String,
    current_flags: Vec<String>,
    candidate_file_id: i64,
    candidate_path: String,
    reason: String,
    created_at: String,
}

fn tool_list_recommendations(db: &Database, args: &Value) -> Result<Value, String> {
    let (limit, offset) = parse_pagination(args)?;
    let album_only = args
        .get("album_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let include_partial = args
        .get("include_partial_albums")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let det_filter = args
        .get("detector")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let min_delta = args.get("min_delta").and_then(Value::as_f64);

    let recs = db
        .list_recommendations(RANKING_VERSION)
        .map_err(|e| format!("failed to list recommendations: {e}"))?;

    let mut flags_cache: HashMap<i64, Vec<String>> = HashMap::new();
    let mut filtered: Vec<EnrichedRecommendation> = Vec::new();

    for r in recs {
        if album_only && !r.album_level {
            continue;
        }
        if !include_partial && r.partial_album {
            continue;
        }
        if let Some(md) = min_delta {
            if r.delta < md {
                continue;
            }
        }

        let current_flags = if let Some(cached) = flags_cache.get(&r.current_file_id) {
            cached.clone()
        } else {
            let dets = db
                .load_detections(r.current_file_id)
                .map_err(|e| format!("failed to load detections: {e}"))?;
            let pos: Vec<String> = dets
                .into_iter()
                .filter(|d| d.verdict == DetectorVerdict::Positive)
                .map(|d| d.detector)
                .collect();
            flags_cache.insert(r.current_file_id, pos.clone());
            pos
        };

        if let Some(df) = &det_filter {
            let matches = if df == "mqa" {
                current_flags
                    .iter()
                    .any(|f| f == "mqa_signal" || f == "mqa_tag")
            } else {
                current_flags.iter().any(|f| f.eq_ignore_ascii_case(df))
            };
            if !matches {
                continue;
            }
        }

        let album_dir = Path::new(&r.current_path)
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();

        filtered.push(EnrichedRecommendation {
            id: r.id,
            album_level: r.album_level,
            partial_album: r.partial_album,
            album_dir,
            delta: r.delta,
            same_master: r.same_master,
            current_file_id: r.current_file_id,
            current_path: r.current_path,
            current_flags,
            candidate_file_id: r.candidate_file_id,
            candidate_path: r.candidate_path,
            reason: r.reason,
            created_at: r.created_at,
        });
    }

    let total = filtered.len();
    let items: Vec<EnrichedRecommendation> = filtered.into_iter().skip(offset).take(limit).collect();
    let returned = items.len();

    Ok(json!({
        "items": items,
        "total": total,
        "returned": returned,
        "limit": limit,
        "next_cursor": next_cursor_for(offset, returned, total),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn temp_db_path(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mqd_mcp_unit_{}_{label}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir.join("test.db")
    }

    #[test]
    fn initialize_and_tools_list_return_all_six_tools() {
        let path = temp_db_path("list");
        let _ = std::fs::remove_file(&path);
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#, "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#, "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#, "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#, "\n"
        );
        let mut out = Vec::new();
        serve_io(&path, Cursor::new(input.as_bytes()), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3, "notification must not emit a response");
        assert_eq!(lines[0]["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        let tools = lines[1]["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "status",
                "stats",
                "search_tracks",
                "explain_track",
                "list_flagged",
                "list_recommendations"
            ]
        );
        // Must NEVER have created the non-existent DB file!
        assert!(!path.exists(), "MCP server must never create a DB file");
    }

    #[test]
    fn empty_db_and_missing_track_behave_cleanly_readonly() {
        let path = temp_db_path("empty");
        let _ = std::fs::remove_file(&path);
        {
            let _db = Database::open(&path).unwrap();
        }

        // status on empty DB
        let resp = handle_jsonrpc_message(
            &path,
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"status","arguments":{}}}),
        )
        .unwrap();
        assert_eq!(resp["result"]["isError"], false);
        let payload: Value =
            serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload["total_files"], 0);

        // explain_track on missing file -> isError: true
        let resp = handle_jsonrpc_message(
            &path,
            &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"explain_track","arguments":{"file":"does_not_exist.flac"}}}),
        )
        .unwrap();
        assert_eq!(resp["result"]["isError"], true);

        let _ = std::fs::remove_file(&path);
    }
}
