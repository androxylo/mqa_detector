// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Read-only Model Context Protocol (MCP) stdio server for `mqa-detector`.
//!
//! Strictly read-only toward both audio files and SQLite (`Database::open_readonly`).
//! Speaks newline-delimited JSON-RPC 2.0 over stdin/stdout with protocol version negotiation
//! (`2024-11-05`, `2025-03-26`, `2025-06-18`, `2025-11-25`).

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, BufReader, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

use mqa_detector_core::RANKING_VERSION;
use mqa_detector_core::types::DetectorVerdict;
use mqa_detector_db::Database;
use mqa_detector_db::glossary::{MCP_DETECTOR_PARAM_HELP, mcp_server_instructions};
use mqa_detector_db::models::{FullFileView, RecommendationRow, RootRole, TrackSearchFilter};
use mqa_detector_db::stats::compute_library_stats;
use serde::Serialize;
use serde_json::{Value, json};

pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
pub const MCP_PROTOCOL_VERSION: &str = "2025-11-25";
pub const MAX_MCP_LINE_BYTES: usize = 1_048_576; // 1 MiB
pub const DEFAULT_PAGE_LIMIT: usize = 25;
pub const MAX_PAGE_LIMIT: usize = 200;

enum BoundedLine {
    Eof,
    Line(Vec<u8>),
    TooLong,
}

/// Read a single newline-delimited line up to `max_bytes` without unbounded allocation (M26).
/// When a line exceeds `max_bytes`, drains the remainder through the next `\n` (or EOF) and
/// returns `BoundedLine::TooLong` so the server can emit `-32600` and stay alive.
fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<BoundedLine> {
    let mut out = Vec::new();
    let mut too_long = false;
    loop {
        let buf = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return Ok(if too_long {
                BoundedLine::TooLong
            } else if out.is_empty() {
                BoundedLine::Eof
            } else {
                BoundedLine::Line(out)
            });
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            if !too_long {
                if out.len().saturating_add(pos) > max_bytes {
                    too_long = true;
                    out.clear();
                } else {
                    out.extend_from_slice(&buf[..pos]);
                }
            }
            reader.consume(pos + 1);
            return Ok(if too_long {
                BoundedLine::TooLong
            } else {
                BoundedLine::Line(out)
            });
        }
        let len = buf.len();
        if !too_long {
            if out.len().saturating_add(len) > max_bytes {
                too_long = true;
                out.clear();
            } else {
                out.extend_from_slice(buf);
            }
        }
        reader.consume(len);
    }
}

/// Negotiate the Model Context Protocol version (M27): echo the client's requested version when
/// supported, otherwise respond with the latest supported version.
fn negotiate_protocol_version(params: &Value) -> Result<&'static str, String> {
    match params.get("protocolVersion") {
        None | Some(Value::Null) => Ok(MCP_PROTOCOL_VERSION),
        Some(Value::String(requested)) => {
            if let Some(&matched) = SUPPORTED_PROTOCOL_VERSIONS
                .iter()
                .find(|&&v| v == requested.as_str())
            {
                Ok(matched)
            } else {
                Ok(MCP_PROTOCOL_VERSION)
            }
        }
        Some(_) => Err("parameter 'protocolVersion' must be a string".to_string()),
    }
}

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
    mut reader: R,
    mut writer: W,
) -> Result<(), String> {
    loop {
        let response = match read_bounded_line(&mut reader, MAX_MCP_LINE_BYTES)
            .map_err(|e| format!("MCP stdin read error: {e}"))?
        {
            BoundedLine::Eof => break,
            BoundedLine::TooLong => Some(jsonrpc_error(
                Value::Null,
                -32600,
                "Invalid Request: message exceeds 1 MiB limit",
            )),
            BoundedLine::Line(bytes) => match std::str::from_utf8(&bytes) {
                Err(e) => Some(jsonrpc_error(
                    Value::Null,
                    -32700,
                    &format!("Parse error: invalid UTF-8 ({e})"),
                )),
                Ok(line) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<Value>(trimmed) {
                        Ok(msg) => handle_jsonrpc_message(db_path, &msg),
                        Err(e) => Some(jsonrpc_error(
                            Value::Null,
                            -32700,
                            &format!("Parse error: {e}"),
                        )),
                    }
                }
            },
        };

        if let Some(resp) = response {
            let serialized = serde_json::to_string(&resp)
                .map_err(|e| format!("MCP response serialize error: {e}"))?;
            writeln!(writer, "{serialized}").map_err(|e| format!("MCP stdout write error: {e}"))?;
            writer
                .flush()
                .map_err(|e| format!("MCP stdout flush error: {e}"))?;
        }
    }
    Ok(())
}

/// Process a single decoded JSON-RPC 2.0 request or notification.
/// Returns `None` for valid notifications and stray client responses.
pub fn handle_jsonrpc_message(db_path: &Path, msg: &Value) -> Option<Value> {
    // Reject JSON-RPC batches and non-object top-level values with -32600 (M26).
    let Some(obj) = msg.as_object() else {
        return Some(jsonrpc_error(
            Value::Null,
            -32600,
            "Invalid Request: expected a single JSON-RPC 2.0 object (batches are not supported)",
        ));
    };

    // Ignore stray client responses (no 'method', has 'result' or 'error') (M26).
    if !obj.contains_key("method") && (obj.contains_key("result") || obj.contains_key("error")) {
        return None;
    }

    // Validate 'id': absent = notification; present must be string or number (never null/object).
    let id = match obj.get("id") {
        None => None,
        Some(v @ (Value::String(_) | Value::Number(_))) => Some(v.clone()),
        Some(_) => {
            return Some(jsonrpc_error(
                Value::Null,
                -32600,
                "Invalid Request: 'id' must be a string or number",
            ));
        }
    };

    // Validate 'jsonrpc' envelope version.
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(jsonrpc_error(
            id.unwrap_or(Value::Null),
            -32600,
            "Invalid Request: 'jsonrpc' must be \"2.0\"",
        ));
    }

    // Validate 'method' exists and is a non-empty string (-32600, not -32601).
    let Some(method) = obj
        .get("method")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
    else {
        return Some(jsonrpc_error(
            id.unwrap_or(Value::Null),
            -32600,
            "Invalid Request: missing or invalid 'method'",
        ));
    };

    // Valid notifications (no 'id') require no response per JSON-RPC 2.0 & MCP.
    let id = id?;

    let params = match obj.get("params") {
        None | Some(Value::Null) => json!({}),
        Some(v) if v.is_object() => v.clone(),
        Some(_) => {
            return Some(jsonrpc_error(
                id,
                -32602,
                "Invalid params: 'params' must be a JSON object",
            ));
        }
    };

    match method {
        "initialize" => {
            let negotiated = match negotiate_protocol_version(&params) {
                Ok(v) => v,
                Err(msg) => {
                    return Some(jsonrpc_error(id, -32602, &format!("Invalid params: {msg}")));
                }
            };
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": { "listChanged": false }
                    },
                    "serverInfo": {
                        "name": "mqa-detector",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": mcp_server_instructions()
                }
            }))
        }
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
            let Some(tool_name) = params
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return Some(jsonrpc_error(
                    id,
                    -32602,
                    "Invalid params: missing or invalid parameter 'name'",
                ));
            };
            let args = match params.get("arguments") {
                None | Some(Value::Null) => json!({}),
                Some(v) if v.is_object() => v.clone(),
                Some(_) => {
                    return Some(jsonrpc_error(
                        id,
                        -32602,
                        "Invalid params: parameter 'arguments' must be a JSON object",
                    ));
                }
            };

            // Validate tool name and argument types/constraints BEFORE opening SQLite (M26).
            let validated = match validate_tool_call(tool_name, &args) {
                Ok(call) => call,
                Err(err_msg) => {
                    return Some(jsonrpc_error(
                        id,
                        -32602,
                        &format!("Invalid params: {err_msg}"),
                    ));
                }
            };

            // Isolate panics so a single malformed query cannot crash the stdio server (M26).
            let dispatch_result = catch_unwind(AssertUnwindSafe(|| {
                dispatch_validated_tool(db_path, validated)
            }));
            match dispatch_result {
                Ok(Ok(payload)) => Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": tool_ok(payload)
                })),
                Ok(Err(err_msg)) => Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": tool_err(err_msg)
                })),
                Err(panic_payload) => Some(jsonrpc_error(
                    id,
                    -32603,
                    &format!("Internal error: {}", panic_message(panic_payload.as_ref())),
                )),
            }
        }
        other => Some(jsonrpc_error(
            id,
            -32601,
            &format!("Method not found: '{other}'"),
        )),
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unexpected panic while executing tool".to_string()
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
    let rec_detector_desc = format!(
        "Optional filter requiring the current track to have a positive hit for this defect detector \
(use 'mqa' as a shortcut to match either 'mqa_signal' [Master Quality Authenticated audio signal] \
or 'mqa_tag' [Master Quality Authenticated metadata tag]). {MCP_DETECTOR_PARAM_HELP}"
    );
    let readonly_annotations = json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": false
    });
    json!([
        {
            "name": "status",
            "title": "Database Status",
            "annotations": readonly_annotations,
            "description": "Read-only SQLite database status: database file path, schema version, active detector code checksum, detector and ranking versions, tracked/fresh/stale file counts, analysis timestamps, and registered music library roots.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "stats",
            "title": "Library Quality Statistics",
            "annotations": readonly_annotations,
            "description": "Library-wide statistical summary: audio format distribution, A-F quality grade distribution, severe hard-gate defect counts, quality score and audio metric quantiles (Dynamic Range [DR], Integrated Loudness in Loudness Units relative to Full Scale [LUFS], Loudness Range [LRA], Peak-to-Loudness Ratio [PLR], True Peak in decibels True Peak [dBTP], Sample Peak in decibels relative to Full Scale [dBFS], Crest Factor, digital clipping, brickwall limiter activity, stereo phase correlation, left/right channel balance, effective frequency bandwidth, and effective bit depth), defect detector hit rates, and highest/lowest-ranked tracks.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "role": {
                        "type": "string",
                        "enum": ["primary", "alternative"],
                        "description": "Optional library root role filter ('primary' library or 'alternative' candidate folder)."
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
            "title": "Search Scanned Tracks",
            "annotations": readonly_annotations,
            "description": "Search scanned Free Lossless Audio Codec (FLAC) tracks with optional filters on file path, artist/title/album metadata tags, library root role, A-F quality grade, specific audio defect detector hit (such as Master Quality Authenticated [MQA] signal or tag, Digital Theater Systems [DTS] or International Electrotechnical Commission [IEC] 61937 surround bitstream, Lossy Compression Origin from Moving Picture Experts Group Audio Layer III [MP3] or Advanced Audio Coding [AAC], Fake High-Resolution, Fake 24-Bit, High Definition Compatible Digital [HDCD], Loudness War compression, Digital Clipping, Inter-Sample Overs, Frequency Modulation [FM] Radio Broadcast Processing, Compact Disc [CD] Pre-Emphasis, Direct Current [DC] Offset, Dual Mono, Pseudo-Stereo, Matrix-Encoded Surround, Dolby Atmos Downmix, Polarity-Inverted Channel, Silent Channel, or Left/Right Channel Imbalance), and numeric quality score range. Returns bounded paginated results.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Case-insensitive substring filter on file path."
                    },
                    "artist_or_title": {
                        "type": "string",
                        "description": "Case-insensitive substring filter on artist, album, title metadata tags, or relative path."
                    },
                    "role": {
                        "type": "string",
                        "enum": ["primary", "alternative"],
                        "description": "Optional library root role filter."
                    },
                    "grade": {
                        "type": "string",
                        "enum": ["A", "B", "C", "D", "F"],
                        "description": "Optional quality letter grade filter (A >= 85, B >= 70, C >= 55, D >= 40, F < 40 or severe hard-gate defect)."
                    },
                    "detector": {
                        "type": "string",
                        "description": MCP_DETECTOR_PARAM_HELP
                    },
                    "verdict": {
                        "type": "string",
                        "enum": ["positive", "inconclusive", "negative"],
                        "default": "positive",
                        "description": "Detector verdict to match when 'detector' is specified: 'positive' (defect confirmed), 'inconclusive' (borderline/suspected), or 'negative' (clean). Defaults to 'positive'."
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
            "title": "Explain Track Quality",
            "annotations": readonly_annotations,
            "description": "Return every stored audio quality metric, all 27 audio defect detector verdicts with supporting evidence, overall quality score (0..100) and A-F grade, 5-dimension breakdown (Source Authenticity, Dynamics, Mastering Defects, Channel Authenticity, Resolution), point deductions, analysis timestamps, checksums (full-file Secure Hash Algorithm 256-bit [SHA-256], embedded Free Lossless Audio Codec [FLAC] header Message-Digest 5 [MD5], recomputed decoded-audio Message-Digest 5 [MD5], and detector code checksum), metadata tags, and any replacement recommendations for one track.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "file": {
                        "type": "string",
                        "description": "Full path, relative path, unique path substring, or >=8-character Secure Hash Algorithm 256-bit (SHA-256) prefix."
                    }
                },
                "required": ["file"],
                "additionalProperties": false
            }
        },
        {
            "name": "list_flagged",
            "title": "List Flagged Tracks",
            "annotations": readonly_annotations,
            "description": "List tracks with detected audio defects or better-quality replacement recommendations, mirroring `mqa-detector report --only flagged|mqa|replace`, with bounded pagination.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "only": {
                        "type": "string",
                        "enum": ["flagged", "mqa", "replace"],
                        "default": "flagged",
                        "description": "'flagged' (any positive audio defect detector or quality score below 70), 'mqa' (Master Quality Authenticated audio signal or metadata tag detected), or 'replace' (better-quality replacement recommendations)."
                    },
                    "role": {
                        "type": "string",
                        "enum": ["primary", "alternative"],
                        "description": "Optional library root role filter (for 'flagged' and 'mqa')."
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
            "title": "List Replacement Recommendations",
            "annotations": readonly_annotations,
            "description": "List track-level and album-level better-quality replacement recommendations comparing primary vs alternative library folders, including quality score improvement deltas, whether both copies share the same audio master or are different remasters, current track defect flags, album folder, and human-readable reasons.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "album_only": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true, return only album-level replacement recommendations."
                    },
                    "include_partial_albums": {
                        "type": "boolean",
                        "default": true,
                        "description": "When false, exclude partial-match album recommendations where only a subset of album tracks matched."
                    },
                    "detector": {
                        "type": "string",
                        "description": rec_detector_desc
                    },
                    "min_delta": {
                        "type": "number",
                        "description": "Optional minimum quality score improvement delta."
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

enum ValidatedToolCall {
    Status,
    Stats {
        role: Option<RootRole>,
        top: usize,
    },
    SearchTracks {
        filter: TrackSearchFilter,
        limit: usize,
        offset: usize,
        filter_hash: String,
    },
    ExplainTrack {
        query: String,
    },
    ListFlagged {
        only: String,
        role: Option<RootRole>,
        limit: usize,
        offset: usize,
        filter_hash: String,
    },
    ListRecommendations {
        album_only: bool,
        include_partial: bool,
        detector: Option<String>,
        min_delta: Option<f64>,
        limit: usize,
        offset: usize,
        filter_hash: String,
    },
}

fn reject_unknown_keys(args: &Value, allowed: &[&str]) -> Result<(), String> {
    if let Some(obj) = args.as_object() {
        for key in obj.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(format!("unknown argument '{key}'"));
            }
        }
    }
    Ok(())
}

fn parse_opt_string(args: &Value, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(|s| Some(s.to_string()))
            .ok_or_else(|| format!("parameter '{key}' must be a string")),
    }
}

fn parse_opt_f64(args: &Value, key: &str) -> Result<Option<f64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .filter(|n| n.is_finite())
            .map(Some)
            .ok_or_else(|| format!("parameter '{key}' must be a finite number")),
    }
}

fn parse_opt_bool(args: &Value, key: &str, default: bool) -> Result<bool, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| format!("parameter '{key}' must be a boolean")),
    }
}

/// Validate tool name, allowed argument keys, and strict argument types/bounds BEFORE opening DB.
fn validate_tool_call(name: &str, args: &Value) -> Result<ValidatedToolCall, String> {
    match name {
        "status" => {
            reject_unknown_keys(args, &[])?;
            Ok(ValidatedToolCall::Status)
        }
        "stats" => {
            reject_unknown_keys(args, &["role", "top"])?;
            let role = parse_optional_role(args)?;
            let top = match args.get("top") {
                None | Some(Value::Null) => 10usize,
                Some(v) => {
                    let n = v
                        .as_u64()
                        .ok_or_else(|| "parameter 'top' must be a positive integer".to_string())?;
                    if n == 0 {
                        return Err("parameter 'top' must be >= 1".to_string());
                    }
                    (n as usize).min(50)
                }
            };
            Ok(ValidatedToolCall::Stats { role, top })
        }
        "search_tracks" => {
            reject_unknown_keys(
                args,
                &[
                    "path",
                    "artist_or_title",
                    "role",
                    "grade",
                    "detector",
                    "verdict",
                    "min_score",
                    "max_score",
                    "limit",
                    "cursor",
                ],
            )?;
            let (limit, offset, filter_hash) = parse_pagination(name, args)?;
            let role = parse_optional_role(args)?;
            let path_contains = parse_opt_string(args, "path")?;
            let query = parse_opt_string(args, "artist_or_title")?;
            let grade = match parse_opt_string(args, "grade")? {
                None => None,
                Some(g) => {
                    let gu = g.trim().to_ascii_uppercase();
                    if !matches!(gu.as_str(), "A" | "B" | "C" | "D" | "F") {
                        return Err(format!(
                            "parameter 'grade' must be one of A, B, C, D, F (got '{g}')"
                        ));
                    }
                    Some(gu)
                }
            };
            let detector = parse_opt_string(args, "detector")?;
            let verdict = match parse_opt_string(args, "verdict")? {
                None => None,
                Some(v) => {
                    let vl = v.trim().to_ascii_lowercase();
                    if !matches!(vl.as_str(), "positive" | "inconclusive" | "negative") {
                        return Err(format!(
                            "parameter 'verdict' must be 'positive', 'inconclusive', or 'negative' (got '{v}')"
                        ));
                    }
                    Some(vl)
                }
            };
            let min_score = parse_opt_f64(args, "min_score")?;
            if let Some(s) = min_score
                && !(0.0..=100.0).contains(&s)
            {
                return Err(format!(
                    "parameter 'min_score' must be between 0 and 100 (got {s})"
                ));
            }
            let max_score = parse_opt_f64(args, "max_score")?;
            if let Some(s) = max_score
                && !(0.0..=100.0).contains(&s)
            {
                return Err(format!(
                    "parameter 'max_score' must be between 0 and 100 (got {s})"
                ));
            }
            if let (Some(lo), Some(hi)) = (min_score, max_score)
                && lo > hi
            {
                return Err(format!(
                    "parameter 'min_score' ({lo}) must be <= 'max_score' ({hi})"
                ));
            }
            Ok(ValidatedToolCall::SearchTracks {
                filter: TrackSearchFilter {
                    role,
                    path_contains,
                    query,
                    grade,
                    detector,
                    verdict,
                    min_score,
                    max_score,
                },
                limit,
                offset,
                filter_hash,
            })
        }
        "explain_track" => {
            reject_unknown_keys(args, &["file"])?;
            let query = parse_opt_string(args, "file")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "parameter 'file' is required and must be a non-empty string".to_string()
                })?;
            Ok(ValidatedToolCall::ExplainTrack { query })
        }
        "list_flagged" => {
            reject_unknown_keys(args, &["only", "role", "limit", "cursor"])?;
            let only = parse_opt_string(args, "only")?
                .unwrap_or_else(|| "flagged".to_string())
                .trim()
                .to_ascii_lowercase();
            if !matches!(only.as_str(), "flagged" | "mqa" | "replace") {
                return Err(format!(
                    "invalid 'only' filter '{only}' (expected 'flagged', 'mqa', or 'replace')"
                ));
            }
            let role = parse_optional_role(args)?;
            let (limit, offset, filter_hash) = parse_pagination(name, args)?;
            if only == "replace" {
                if role.is_some() {
                    return Err(
                        "parameter 'role' is only valid when 'only' is 'flagged' or 'mqa' (not 'replace')"
                            .to_string(),
                    );
                }
                Ok(ValidatedToolCall::ListRecommendations {
                    album_only: false,
                    include_partial: true,
                    detector: None,
                    min_delta: None,
                    limit,
                    offset,
                    filter_hash,
                })
            } else {
                Ok(ValidatedToolCall::ListFlagged {
                    only,
                    role,
                    limit,
                    offset,
                    filter_hash,
                })
            }
        }
        "list_recommendations" => {
            reject_unknown_keys(
                args,
                &[
                    "album_only",
                    "include_partial_albums",
                    "detector",
                    "min_delta",
                    "limit",
                    "cursor",
                ],
            )?;
            let (limit, offset, filter_hash) = parse_pagination(name, args)?;
            let album_only = parse_opt_bool(args, "album_only", false)?;
            let include_partial = parse_opt_bool(args, "include_partial_albums", true)?;
            let detector = parse_opt_string(args, "detector")?
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());
            let min_delta = parse_opt_f64(args, "min_delta")?;
            Ok(ValidatedToolCall::ListRecommendations {
                album_only,
                include_partial,
                detector,
                min_delta,
                limit,
                offset,
                filter_hash,
            })
        }
        other => Err(format!("unknown MCP tool '{other}'")),
    }
}

fn dispatch_validated_tool(db_path: &Path, call: ValidatedToolCall) -> Result<Value, String> {
    // Strictly read-only DB open on every validated tool invocation — never creates or mutates SQLite.
    let db = Database::open_readonly(db_path)?;

    match call {
        ValidatedToolCall::Status => tool_status(&db, db_path),
        ValidatedToolCall::Stats { role, top } => tool_stats(&db, role, top),
        ValidatedToolCall::SearchTracks {
            filter,
            limit,
            offset,
            filter_hash,
        } => tool_search_tracks(&db, &filter, limit, offset, &filter_hash),
        ValidatedToolCall::ExplainTrack { query } => tool_explain_track(&db, &query),
        ValidatedToolCall::ListFlagged {
            only,
            role,
            limit,
            offset,
            filter_hash,
        } => tool_list_flagged(&db, &only, role, limit, offset, &filter_hash),
        ValidatedToolCall::ListRecommendations {
            album_only,
            include_partial,
            detector,
            min_delta,
            limit,
            offset,
            filter_hash,
        } => tool_list_recommendations(
            &db,
            album_only,
            include_partial,
            detector.as_deref(),
            min_delta,
            limit,
            offset,
            &filter_hash,
        ),
    }
}

fn fnv1a_update(hash: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *hash ^= u64::from(b);
        *hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
}

fn hash_canonical_json(hash: &mut u64, val: &Value) {
    match val {
        Value::Null => fnv1a_update(hash, b"N"),
        Value::Bool(b) => fnv1a_update(hash, if *b { b"T" } else { b"F" }),
        Value::Number(n) => {
            fnv1a_update(hash, b"D");
            fnv1a_update(hash, n.to_string().as_bytes());
            fnv1a_update(hash, b";");
        }
        Value::String(s) => {
            fnv1a_update(hash, b"S");
            fnv1a_update(hash, s.len().to_le_bytes().as_slice());
            fnv1a_update(hash, s.as_bytes());
        }
        Value::Array(arr) => {
            fnv1a_update(hash, b"[");
            for item in arr {
                hash_canonical_json(hash, item);
                fnv1a_update(hash, b",");
            }
            fnv1a_update(hash, b"]");
        }
        Value::Object(map) => {
            fnv1a_update(hash, b"{");
            let sorted: BTreeMap<&str, &Value> = map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            for (k, v) in sorted {
                fnv1a_update(hash, k.len().to_le_bytes().as_slice());
                fnv1a_update(hash, k.as_bytes());
                fnv1a_update(hash, b"=");
                hash_canonical_json(hash, v);
                fnv1a_update(hash, b";");
            }
            fnv1a_update(hash, b"}");
        }
    }
}

fn cursor_filter_hash(tool_name: &str, args: &Value) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    fnv1a_update(&mut hash, tool_name.as_bytes());
    fnv1a_update(&mut hash, b"\0");
    if let Some(obj) = args.as_object() {
        let sorted: BTreeMap<&str, &Value> = obj
            .iter()
            .filter(|(k, v)| !v.is_null() && k.as_str() != "cursor" && k.as_str() != "limit")
            .map(|(k, v)| (k.as_str(), v))
            .collect();
        for (k, v) in sorted {
            fnv1a_update(&mut hash, k.len().to_le_bytes().as_slice());
            fnv1a_update(&mut hash, k.as_bytes());
            fnv1a_update(&mut hash, b"=");
            hash_canonical_json(&mut hash, v);
            fnv1a_update(&mut hash, b";");
        }
    }
    format!("{hash:016x}")
}

fn parse_pagination(tool_name: &str, args: &Value) -> Result<(usize, usize, String), String> {
    let filter_hash = cursor_filter_hash(tool_name, args);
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
            let trimmed = s.trim();
            if trimmed.is_empty() {
                0usize
            } else if let Some((off_s, hash_s)) = trimmed.split_once(':') {
                let off = off_s
                    .parse::<usize>()
                    .map_err(|_| format!("invalid pagination cursor '{s}'"))?;
                if hash_s != filter_hash {
                    return Err(
                        "pagination cursor does not match the current filter arguments".to_string(),
                    );
                }
                off
            } else {
                return Err(format!(
                    "invalid pagination cursor '{s}' (expected '<offset>:<filter_hash>' returned by 'next_cursor')"
                ));
            }
        }
    };
    Ok((limit, offset, filter_hash))
}

fn next_cursor_for(
    offset: usize,
    returned: usize,
    total: usize,
    filter_hash: &str,
) -> Option<String> {
    let next = offset.saturating_add(returned);
    if next < total {
        Some(format!("{next}:{filter_hash}"))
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

fn tool_stats(db: &Database, role: Option<RootRole>, top: usize) -> Result<Value, String> {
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

fn tool_search_tracks(
    db: &Database,
    filter: &TrackSearchFilter,
    limit: usize,
    offset: usize,
    filter_hash: &str,
) -> Result<Value, String> {
    let (page, total) = db
        .search_tracks_paged(filter, RANKING_VERSION, limit, offset)
        .map_err(|e| format!("search_tracks query failed: {e}"))?;
    let rec_map = load_track_rec_map(db)?;
    let items: Vec<TrackSummary> = page.iter().map(|v| summarize_view(v, &rec_map)).collect();
    let returned = items.len();

    Ok(json!({
        "items": items,
        "total": total,
        "returned": returned,
        "limit": limit,
        "next_cursor": next_cursor_for(offset, returned, total, filter_hash),
    }))
}

fn tool_explain_track(db: &Database, query: &str) -> Result<Value, String> {
    let rec = db
        .find_file_by_query_no_fs(query)?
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

fn tool_list_flagged(
    db: &Database,
    only: &str,
    role_filter: Option<RootRole>,
    limit: usize,
    offset: usize,
    filter_hash: &str,
) -> Result<Value, String> {
    let (page, total) = db
        .list_flagged_paged(only, role_filter, RANKING_VERSION, limit, offset)
        .map_err(|e| format!("failed to list flagged tracks: {e}"))?;
    let rec_map = load_track_rec_map(db)?;
    let items: Vec<TrackSummary> = page.iter().map(|v| summarize_view(v, &rec_map)).collect();
    let returned = items.len();

    Ok(json!({
        "only": only,
        "items": items,
        "total": total,
        "returned": returned,
        "limit": limit,
        "next_cursor": next_cursor_for(offset, returned, total, filter_hash),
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

#[allow(clippy::too_many_arguments)]
fn tool_list_recommendations(
    db: &Database,
    album_only: bool,
    include_partial: bool,
    det_filter: Option<&str>,
    min_delta: Option<f64>,
    limit: usize,
    offset: usize,
    filter_hash: &str,
) -> Result<Value, String> {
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
        if let Some(md) = min_delta
            && r.delta < md
        {
            continue;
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

        if let Some(df) = det_filter {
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
    let items: Vec<EnrichedRecommendation> =
        filtered.into_iter().skip(offset).take(limit).collect();
    let returned = items.len();

    Ok(json!({
        "items": items,
        "total": total,
        "returned": returned,
        "limit": limit,
        "next_cursor": next_cursor_for(offset, returned, total, filter_hash),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn temp_db_path(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("mqd_mcp_unit_{}_{label}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        dir.join("test.db")
    }

    #[test]
    fn initialize_and_tools_list_return_all_six_tools() {
        let path = temp_db_path("list");
        let _ = std::fs::remove_file(&path);
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#,
            "\n"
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
        let instructions = lines[0]["result"]["instructions"].as_str().unwrap();
        assert!(instructions.contains("Master Quality Authenticated"));
        assert!(instructions.contains("Digital Theater Systems"));
        assert!(instructions.contains("High Definition Compatible Digital"));
        assert!(instructions.contains("Direct Current"));
        let tools = lines[1]["result"]["tools"].as_array().unwrap();
        let search_tool = tools.iter().find(|t| t["name"] == "search_tracks").unwrap();
        let det_desc = search_tool["inputSchema"]["properties"]["detector"]["description"]
            .as_str()
            .unwrap();
        assert!(det_desc.contains("Master Quality Authenticated"));
        assert!(det_desc.contains("International Electrotechnical Commission"));
        assert!(det_desc.contains("High Definition Compatible Digital"));
        assert!(det_desc.contains("Modified Discrete Cosine Transform"));
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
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

    #[test]
    fn m26_framing_invalid_utf8_oversized_line_batches_and_envelope_validation() {
        let path = temp_db_path("m26_missing");
        let _ = std::fs::remove_file(&path);

        // Build a raw stdio stream with:
        // 1) Invalid UTF-8 bytes
        // 2) Valid ping (proves server recovers cleanly after invalid UTF-8)
        // 3) Oversized line (> 1 MiB)
        // 4) Valid ping (proves server recovers cleanly after oversized line)
        // 5) Malformed JSON syntax
        // 6) Batch array
        // 7) Non-object JSON scalar
        // 8) Missing 'method' (must return -32600, NOT -32601)
        // 9) Stray client response (must be ignored — no reply)
        // 10) Invalid 'id' (object) -> -32600 with id: null
        // 11) Invalid 'id' (null) -> -32600 with id: null
        // 12) Wrongly typed argument min_score: "70" -> -32602
        // 13) Wrongly typed argument album_only: "true" -> -32602
        // 14) Unknown argument -> -32602
        // 15) Unknown tool on missing DB -> -32602 without creating DB
        let mut raw = Vec::new();
        raw.extend_from_slice(b"\xff\xfe\xfd\n");
        raw.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n");
        raw.extend(std::iter::repeat_n(b'a', MAX_MCP_LINE_BYTES + 128));
        raw.push(b'\n');
        raw.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n");
        raw.extend_from_slice(b"{not json\n");
        raw.extend_from_slice(b"[{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}]\n");
        raw.extend_from_slice(b"42\n");
        raw.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":5}\n");
        raw.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":99,\"result\":{\"ok\":true}}\n");
        raw.extend_from_slice(
            b"{\"jsonrpc\":\"2.0\",\"id\":6,\"error\":{\"code\":-1,\"message\":\"x\"}}\n",
        );
        raw.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":{\"bad\":1},\"method\":\"ping\"}\n");
        raw.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":null,\"method\":\"ping\"}\n");
        raw.extend_from_slice(
            b"{\"jsonrpc\":\"2.0\",\"id\":10,\"method\":\"tools/call\",\"params\":{\"name\":\"search_tracks\",\"arguments\":{\"min_score\":\"70\"}}}\n",
        );
        raw.extend_from_slice(
            b"{\"jsonrpc\":\"2.0\",\"id\":11,\"method\":\"tools/call\",\"params\":{\"name\":\"list_recommendations\",\"arguments\":{\"album_only\":\"true\"}}}\n",
        );
        raw.extend_from_slice(
            b"{\"jsonrpc\":\"2.0\",\"id\":12,\"method\":\"tools/call\",\"params\":{\"name\":\"status\",\"arguments\":{\"unexpected\":1}}}\n",
        );
        raw.extend_from_slice(
            b"{\"jsonrpc\":\"2.0\",\"id\":13,\"method\":\"tools/call\",\"params\":{\"name\":\"no_such_tool\",\"arguments\":{}}}\n",
        );

        let mut out = Vec::new();
        serve_io(&path, Cursor::new(raw), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        let resps: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();

        // 16 inputs - 2 stray client responses = 14 replies
        assert_eq!(resps.len(), 14, "got responses: {resps:#?}");

        // 0: invalid UTF-8 -> -32700
        assert_eq!(resps[0]["error"]["code"], -32700);
        assert!(resps[0]["id"].is_null());
        // 1: recovery ping id=1
        assert_eq!(resps[1]["id"], 1);
        assert!(resps[1]["result"].is_object());
        // 2: oversized line -> -32600
        assert_eq!(resps[2]["error"]["code"], -32600);
        assert!(resps[2]["id"].is_null());
        // 3: recovery ping id=2
        assert_eq!(resps[3]["id"], 2);
        assert!(resps[3]["result"].is_object());
        // 4: parse error
        assert_eq!(resps[4]["error"]["code"], -32700);
        // 5: batch array -> -32600
        assert_eq!(resps[5]["error"]["code"], -32600);
        // 6: scalar -> -32600
        assert_eq!(resps[6]["error"]["code"], -32600);
        // 7: missing method -> -32600 (NOT -32601)
        assert_eq!(resps[7]["id"], 5);
        assert_eq!(resps[7]["error"]["code"], -32600);
        // 8: object id -> -32600 with id: null
        assert!(resps[8]["id"].is_null());
        assert_eq!(resps[8]["error"]["code"], -32600);
        // 9: null id -> -32600 with id: null
        assert!(resps[9]["id"].is_null());
        assert_eq!(resps[9]["error"]["code"], -32600);
        // 10..13: bad args and unknown tool -> -32602
        for (idx, expected_id) in [(10, 10), (11, 11), (12, 12), (13, 13)] {
            assert_eq!(resps[idx]["id"], expected_id);
            assert_eq!(resps[idx]["error"]["code"], -32602);
        }

        // Validation ran before opening SQLite; missing DB must never be created.
        assert!(!path.exists());
    }

    #[test]
    fn m27_protocol_version_negotiation_and_tool_annotations() {
        let path = temp_db_path("m27_unused");
        let _ = std::fs::remove_file(&path);

        for ver in SUPPORTED_PROTOCOL_VERSIONS {
            let resp = handle_jsonrpc_message(
                &path,
                &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion": ver}}),
            )
            .unwrap();
            assert_eq!(resp["result"]["protocolVersion"], *ver);
        }

        // Unsupported version falls back to latest supported version
        let resp = handle_jsonrpc_message(
            &path,
            &json!({"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2099-01-01"}}),
        )
        .unwrap();
        assert_eq!(resp["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);

        // Non-string protocolVersion rejected with -32602
        let resp = handle_jsonrpc_message(
            &path,
            &json!({"jsonrpc":"2.0","id":3,"method":"initialize","params":{"protocolVersion": 123}}),
        )
        .unwrap();
        assert_eq!(resp["error"]["code"], -32602);

        // All 6 tools carry plain-English title + read-only/idempotent annotations
        let list_resp = handle_jsonrpc_message(
            &path,
            &json!({"jsonrpc":"2.0","id":4,"method":"tools/list","params":{}}),
        )
        .unwrap();
        let tools = list_resp["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 6);
        for t in tools {
            assert!(
                t["title"].as_str().is_some_and(|s| !s.is_empty()),
                "tool '{}' missing title",
                t["name"]
            );
            assert_eq!(t["annotations"]["readOnlyHint"], true);
            assert_eq!(t["annotations"]["destructiveHint"], false);
            assert_eq!(t["annotations"]["idempotentHint"], true);
            assert_eq!(t["annotations"]["openWorldHint"], false);
        }
    }

    #[test]
    fn cursor_filter_binding_rejects_mismatched_filter() {
        let path = temp_db_path("cursor_bind");
        let _ = std::fs::remove_file(&path);
        {
            let mut db = Database::open(&path).unwrap();
            let root = db
                .upsert_root("/music/pri", RootRole::Primary, false)
                .unwrap();
            for (i, rel) in ["a.flac", "b.flac"].iter().enumerate() {
                let id = mqa_detector_core::types::FileIdentity {
                    size: 1000 + i as u64,
                    mtime: 100,
                    mtime_subsec_ns: 0,
                    created_at: None,
                    file_sha256: format!("{i:064x}"),
                    head_hash: format!("{i:032x}"),
                };
                db.upsert_failed_file(
                    root.id,
                    rel,
                    &id,
                    "err",
                    None,
                    mqa_detector_core::DETECTOR_VERSION,
                    mqa_detector_core::CURRENT_CODE_CHECKSUM,
                )
                .unwrap();
            }
        }

        // Page 1 with role=primary, limit=1 returns a filter-bound cursor
        let r1 = handle_jsonrpc_message(
            &path,
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"search_tracks","arguments":{"role":"primary","limit":1}}}),
        )
        .unwrap();
        assert_eq!(r1["result"]["isError"], false);
        let p1: Value =
            serde_json::from_str(r1["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        let cursor = p1["next_cursor"].as_str().unwrap().to_string();
        assert!(cursor.starts_with("1:"), "unexpected cursor: {cursor}");

        // Same filter (even with a different limit) accepts the cursor
        let r2 = handle_jsonrpc_message(
            &path,
            &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"search_tracks","arguments":{"role":"primary","limit":2,"cursor":cursor}}}),
        )
        .unwrap();
        assert_eq!(r2["result"]["isError"], false);
        let p2: Value =
            serde_json::from_str(r2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(p2["returned"], 1);
        assert!(p2["next_cursor"].is_null());

        // Mismatched filter returns JSON-RPC -32602
        let r_bad = handle_jsonrpc_message(
            &path,
            &json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"search_tracks","arguments":{"role":"alternative","limit":1,"cursor":cursor}}}),
        )
        .unwrap();
        assert_eq!(r_bad["error"]["code"], -32602);

        let _ = std::fs::remove_file(&path);
    }
}

// Review stage 3 (T3-SYS): cursor encode/decode roundtrip, pagination walks, JSON-RPC id echo,
// and SYS-8 checks (excluding review_sys8_verdict_without_detector_not_silently_ignored TEST_BUG).
#[cfg(test)]
mod review_tests {
    use super::*;
    use std::collections::{BTreeMap, HashSet};
    use std::io::Cursor;
    use std::sync::atomic::{AtomicU64, Ordering};

    use mqa_detector_core::scoring::{DimensionScores, ScoreResult};
    use mqa_detector_core::types::{
        DetectionRecord, DetectorVerdict, FileIdentity, FlacHeaderInfo, QualityGrade, TrackAnalysis,
    };
    use mqa_detector_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION};
    use mqa_detector_db::queries::RecommendationWriteItem;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n.max(1)
        }
    }

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_db(label: &str) -> std::path::PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "mqd_review_mcp_{label}_{}_{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("lib.db")
    }

    /// n primary tracks (score 50, positive mqa_signal) + one alternative, plus one recommendation
    /// whose current file is primary track 0.
    fn build_db(label: &str, n: usize) -> std::path::PathBuf {
        let path = temp_db(label);
        let mut db = Database::open(&path).unwrap();
        let pri = db
            .upsert_root("/music/pri", RootRole::Primary, false)
            .unwrap();
        let alt = db
            .upsert_root("/music/alt", RootRole::Alternative, false)
            .unwrap();
        let analysis = TrackAnalysis {
            header: FlacHeaderInfo {
                channels: 2,
                sample_rate: 44_100,
                bits_per_sample: 16,
                ..Default::default()
            },
            decoded_frames: 441_000,
            duration_s: 10.0,
            audio_md5: None,
            md5_matches: None,
            decode_error: None,
            metrics: BTreeMap::from([("dr".to_string(), 10.0)]),
            detections: vec![DetectionRecord::new(
                "mqa_signal",
                DetectorVerdict::Positive,
                1.0,
                json!({}),
            )],
            loudness_envelope_db: vec![],
            chromaprint_pcm_11025: vec![],
        };
        let sc = ScoreResult {
            score: 50.0,
            grade: QualityGrade::D,
            hard_gate: None,
            dims: DimensionScores {
                source_authenticity: 1.0,
                dynamics: 1.0,
                mastering_defects: 1.0,
                channel_authenticity: 1.0,
                resolution: 1.0,
            },
            deductions: vec![],
            explanation: "e".into(),
        };
        let mut ids = Vec::new();
        for i in 0..n {
            let ident = FileIdentity {
                size: i as u64,
                mtime: 0,
                mtime_subsec_ns: 0,
                created_at: None,
                file_sha256: format!("{i:064x}"),
                head_hash: format!("{i:032x}"),
            };
            let rel = format!("{} ☃/{:02}.flac", ["A", "a", "B", "Ä"][i % 4], i);
            let id = db
                .upsert_track_analysis(
                    pri.id,
                    &rel,
                    &ident,
                    &analysis,
                    None,
                    None,
                    DETECTOR_VERSION,
                    CURRENT_CODE_CHECKSUM,
                )
                .unwrap();
            db.upsert_score(id, RANKING_VERSION, "w", &sc).unwrap();
            ids.push(id);
        }
        let ident = FileIdentity {
            size: 9,
            mtime: 0,
            mtime_subsec_ns: 0,
            created_at: None,
            file_sha256: "f".repeat(64),
            head_hash: "f".repeat(32),
        };
        let alt_id = db
            .upsert_track_analysis(
                alt.id,
                "X/01.flac",
                &ident,
                &analysis,
                None,
                None,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        db.replace_comparisons_atomic(
            RANKING_VERSION,
            &[],
            &[RecommendationWriteItem {
                current_file_id: ids[0],
                candidate_file_id: alt_id,
                delta: 20.0,
                same_master: None,
                reason: "r".into(),
                album_level: false,
                partial_album: false,
            }],
        )
        .unwrap();
        path
    }

    fn call(path: &std::path::Path, name: &str, args: Value) -> Result<Value, Value> {
        let resp = handle_jsonrpc_message(
            path,
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}}),
        )
        .unwrap();
        if resp.get("error").is_some() || resp["result"]["isError"] == true {
            return Err(resp);
        }
        Ok(serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap())
    }

    /// next_cursor_for -> parse_pagination returns the same offset for the same filter, for any
    /// argument key order and any limit.
    #[test]
    fn review_cursor_encode_decode_roundtrip_generated() {
        let mut rng = Rng(0x1234_ABCD);
        let tools = ["search_tracks", "list_flagged", "list_recommendations"];
        for _ in 0..2000 {
            let tool = tools[rng.below(3) as usize];
            let mut obj = serde_json::Map::new();
            for (k, v) in [
                (
                    "role",
                    json!(["primary", "alternative"][rng.below(2) as usize]),
                ),
                (
                    "path",
                    json!(["x", "日本 ☃", "\u{0}\n\"", ""][rng.below(4) as usize]),
                ),
                ("min_score", json!(rng.below(100))),
                ("detector", json!("mqa_signal")),
            ] {
                if rng.below(2) == 0 {
                    obj.insert(k.to_string(), v);
                }
            }
            let total = rng.below(10_000) as usize;
            let offset = rng.below(total as u64 + 1) as usize;
            let returned = rng.below(201) as usize;
            let args = Value::Object(obj.clone());
            let (_, _, hash) = parse_pagination(tool, &args).unwrap();
            let Some(cursor) = next_cursor_for(offset, returned, total, &hash) else {
                assert!(offset + returned >= total);
                continue;
            };
            let mut with_cursor = obj.clone();
            with_cursor.insert("cursor".into(), json!(cursor));
            with_cursor.insert("limit".into(), json!(1 + rng.below(500)));
            let (_, off2, hash2) = parse_pagination(tool, &Value::Object(with_cursor)).unwrap();
            assert_eq!(off2, offset + returned);
            assert_eq!(hash2, hash);
        }
    }

    /// Walking search_tracks / list_flagged through next_cursor visits every row exactly once.
    #[test]
    fn review_mcp_pagination_walk_partitions_results() {
        let path = build_db("walk", 23);
        for (tool, base) in [
            ("search_tracks", json!({"role":"primary"})),
            ("search_tracks", json!({})),
            ("list_flagged", json!({"only":"flagged"})),
        ] {
            for limit in [1u64, 4, 22, 23, 200] {
                let mut seen = Vec::new();
                let mut args = base.clone();
                args["limit"] = json!(limit);
                let mut total = None;
                loop {
                    let page =
                        call(&path, tool, args.clone()).unwrap_or_else(|e| panic!("{tool}: {e}"));
                    total.get_or_insert(page["total"].as_u64().unwrap());
                    for it in page["items"].as_array().unwrap() {
                        seen.push(it.to_string());
                    }
                    match page["next_cursor"].as_str() {
                        Some(c) => args["cursor"] = json!(c),
                        None => break,
                    }
                }
                let uniq: HashSet<&String> = seen.iter().collect();
                assert_eq!(
                    uniq.len(),
                    seen.len(),
                    "{tool} limit {limit}: duplicate items"
                );
                assert_eq!(
                    seen.len() as u64,
                    total.unwrap(),
                    "{tool} limit {limit}: pages do not cover total"
                );
            }
        }
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// JSON-RPC framing: request id -> response id echo for string/integer ids with exotic content,
    /// one response line per request line.
    #[test]
    fn review_jsonrpc_id_echo_roundtrip() {
        let ids = [
            json!(0),
            json!(-1),
            json!(i64::MIN),
            json!(i64::MAX),
            json!(u64::MAX),
            json!(""),
            json!("☃ 日本 🎵"),
            json!("line\nbreak\u{2028}\u{2029}"),
            json!("nul\u{0}ctl\u{1b}[31m"),
            json!("x".repeat(100_000)),
        ];
        let mut input = String::new();
        for id in &ids {
            input.push_str(
                &serde_json::to_string(&json!({"jsonrpc":"2.0","id":id,"method":"ping"})).unwrap(),
            );
            input.push('\n');
        }
        let mut out = Vec::new();
        serve_io(
            std::path::Path::new("/nonexistent/db"),
            Cursor::new(input.into_bytes()),
            &mut out,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), ids.len());
        for (line, id) in lines.iter().zip(&ids) {
            let v: Value = serde_json::from_str(line).unwrap();
            assert_eq!(&v["id"], id);
            assert!(v.get("result").is_some(), "{line}");
        }
    }

    /// SYS-8 (a): a bare-offset cursor bypasses the filter binding.
    #[test]
    fn review_sys8_raw_offset_cursor_rejected() {
        let res = parse_pagination(
            "search_tracks",
            &json!({"role":"alternative","cursor":"50"}),
        );
        assert!(res.is_err(), "unbound raw-offset cursor accepted: {res:?}");
    }

    /// SYS-8 (c): list_flagged {only:'replace', role:'alternative'} rejects unsupported role filter.
    #[test]
    fn review_sys8_list_flagged_replace_honours_role() {
        let path = build_db("replace_role", 2);
        let r = call(
            &path,
            "list_flagged",
            json!({"only":"replace","role":"alternative"}),
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        match r {
            Err(_) => {}
            Ok(page) => assert_eq!(
                page["total"], 0,
                "role=alternative returned primary-side recommendations: {}",
                page["items"]
            ),
        }
    }

    /// Fix check CR2-M26: oversized line -> -32600 and the server keeps serving the next request.
    #[test]
    fn review_fixcheck_m26_oversized_line_then_recovers() {
        let mut input = vec![b'x'; MAX_MCP_LINE_BYTES + 10];
        input.push(b'\n');
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\"}\n");
        input.extend_from_slice(&[0xFF, 0xFE, b'\n']);
        let mut out = Vec::new();
        serve_io(
            std::path::Path::new("/nonexistent/db"),
            Cursor::new(input),
            &mut out,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["error"]["code"], -32600);
        assert_eq!(lines[1]["id"], 7);
        assert_eq!(lines[2]["error"]["code"], -32700);
    }

    /// Fix check CR2-M27: protocol negotiation echoes supported versions, falls back otherwise.
    #[test]
    fn review_fixcheck_m27_protocol_negotiation() {
        for v in SUPPORTED_PROTOCOL_VERSIONS {
            assert_eq!(
                negotiate_protocol_version(&json!({"protocolVersion": v})).unwrap(),
                *v
            );
        }
        assert_eq!(
            negotiate_protocol_version(&json!({"protocolVersion":"1999-01-01"})).unwrap(),
            MCP_PROTOCOL_VERSION
        );
        assert!(negotiate_protocol_version(&json!({"protocolVersion": 5})).is_err());
    }
}
