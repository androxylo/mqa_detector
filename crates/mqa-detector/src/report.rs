// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Report generation in Table, CSV (with formula-injection neutralization), JSON, and HTML formats.

use mqa_detector_core::RANKING_VERSION;
use mqa_detector_db::Database;
use mqa_detector_db::models::RecommendationRow;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportFormat {
    Table,
    Csv,
    Json,
    Html,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportFilter {
    All,
    Flagged,
    Mqa,
    Replace,
}

#[derive(Debug, Serialize)]
struct ReportRow {
    role: String,
    root_path: String,
    rel_path: String,
    format: String,
    dr: Option<f64>,
    lufs_i: Option<f64>,
    score: Option<f64>,
    grade: String,
    flags: Vec<String>,
    explanation: String,
    analyzed_at: String,
    file_sha256: String,
    code_checksum: String,
}

pub fn render_report(
    db: &Database,
    format: ReportFormat,
    filter: ReportFilter,
) -> Result<String, String> {
    if filter == ReportFilter::Replace {
        let recs = db
            .list_recommendations(RANKING_VERSION)
            .map_err(|e| format!("failed to list recommendations: {e}"))?;
        return render_recommendations(&recs, format);
    }

    let only_str = match filter {
        ReportFilter::All => "all",
        ReportFilter::Flagged => "flagged",
        ReportFilter::Mqa => "mqa",
        ReportFilter::Replace => unreachable!(),
    };
    let entries = db
        .load_report_entries(only_str, RANKING_VERSION)
        .map_err(|e| format!("failed to load report entries: {e}"))?;

    let mut rows: Vec<ReportRow> = Vec::with_capacity(entries.len());
    for entry in entries {
        let grade = entry
            .grade
            .map(|g| g.as_str().to_string())
            .unwrap_or_else(|| "-".to_string());
        let fmt_str = if entry.status == "ok" {
            format!(
                "{}ch {}/{:.1}k",
                entry.channels,
                entry.bits_per_sample,
                f64::from(entry.sample_rate) / 1000.0
            )
        } else {
            "error".to_string()
        };

        rows.push(ReportRow {
            role: entry.root_role.as_str().to_string(),
            root_path: entry.root_path,
            rel_path: entry.rel_path,
            format: fmt_str,
            dr: entry.dr,
            lufs_i: entry.lufs_i,
            score: entry.score,
            grade,
            flags: entry.flags,
            explanation: entry.explanation,
            analyzed_at: entry.analyzed_at,
            file_sha256: entry.file_sha256,
            code_checksum: entry.code_checksum,
        });
    }

    match format {
        ReportFormat::Json => {
            serde_json::to_string_pretty(&rows).map_err(|e| format!("JSON serialize error: {e}"))
        }
        ReportFormat::Csv => {
            let mut out = String::from(
                "role,root_path,rel_path,format,dr,lufs_i,score,grade,flags,explanation,analyzed_at,file_sha256,code_checksum\n",
            );
            for r in &rows {
                out.push_str(&format!(
                    "{},{},{},{},{},{},{},{},{},{},{},{},{}\n",
                    csv_escape(&r.role),
                    csv_escape(&r.root_path),
                    csv_escape(&r.rel_path),
                    csv_escape(&r.format),
                    r.dr.map(|v| format!("{v:.1}")).unwrap_or_default(),
                    r.lufs_i.map(|v| format!("{v:.1}")).unwrap_or_default(),
                    r.score.map(|v| format!("{v:.1}")).unwrap_or_default(),
                    csv_escape(&r.grade),
                    csv_escape(&r.flags.join(";")),
                    csv_escape(&r.explanation),
                    csv_escape(&r.analyzed_at),
                    csv_escape(&r.file_sha256),
                    csv_escape(&r.code_checksum),
                ));
            }
            Ok(out)
        }
        ReportFormat::Table => {
            let mut out = format!(
                "{:<5} {:>5} {:>4} {:<13} {:<36} {}\n{}\n",
                "GRADE",
                "SCORE",
                "DR",
                "FORMAT",
                "TRACK",
                "EXPLANATION",
                "-".repeat(100)
            );
            for r in &rows {
                let dr_s =
                    r.dr.map(|v| format!("{v:>4.1}"))
                        .unwrap_or_else(|| "   -".into());
                let sc_s = r
                    .score
                    .map(|v| format!("{v:>5.1}"))
                    .unwrap_or_else(|| "    -".into());
                let track = truncate_left(&sanitize_terminal_single_line(&r.rel_path), 36);
                let exp = sanitize_terminal_single_line(&r.explanation);
                out.push_str(&format!(
                    "{:<5} {} {} {:<13} {:<36} {}\n",
                    r.grade, sc_s, dr_s, r.format, track, exp
                ));
            }
            if rows.is_empty() {
                out.push_str("(no matching files)\n");
            }
            Ok(out)
        }
        ReportFormat::Html => Ok(render_html_files(&rows)),
    }
}

fn master_label(same_master: Option<bool>) -> &'static str {
    match same_master {
        Some(true) => "same",
        Some(false) => "remaster",
        None => "unknown",
    }
}

fn level_label(r: &RecommendationRow) -> &'static str {
    if r.album_level {
        if r.partial_album { "PARTIAL" } else { "ALBUM" }
    } else {
        "TRACK"
    }
}

fn render_recommendations(
    recs: &[RecommendationRow],
    format: ReportFormat,
) -> Result<String, String> {
    match format {
        ReportFormat::Json => {
            serde_json::to_string_pretty(recs).map_err(|e| format!("JSON serialize error: {e}"))
        }
        ReportFormat::Csv => {
            let mut out = String::from(
                "album_level,partial_album,delta,same_master,current_path,candidate_path,reason\n",
            );
            for r in recs {
                out.push_str(&format!(
                    "{},{},{:.1},{},{},{},{}\n",
                    r.album_level,
                    r.partial_album,
                    r.delta,
                    master_label(r.same_master),
                    csv_escape(&r.current_path),
                    csv_escape(&r.candidate_path),
                    csv_escape(&r.reason),
                ));
            }
            Ok(out)
        }
        ReportFormat::Table => {
            let mut out = format!(
                "{:<8} {:>6} {:<10} {}\n{}\n",
                "LEVEL",
                "DELTA",
                "MASTER",
                "RECOMMENDATION",
                "-".repeat(100)
            );
            for r in recs {
                out.push_str(&format!(
                    "{:<8} {:>+6.1} {:<10} {}\n         current:   {}\n         candidate: {}\n",
                    level_label(r),
                    r.delta,
                    master_label(r.same_master),
                    sanitize_terminal_single_line(&r.reason),
                    sanitize_terminal_single_line(&r.current_path),
                    sanitize_terminal_single_line(&r.candidate_path)
                ));
            }
            if recs.is_empty() {
                out.push_str("(no replacement recommendations)\n");
            }
            Ok(out)
        }
        ReportFormat::Html => {
            let mut body = String::from(
                "<!doctype html><html><head><meta charset='utf-8'><title>MQA Detector — Replacements</title>\
                 <style>body{font-family:system-ui,sans-serif;margin:2rem;background:#111;color:#eee}\
                 table{border-collapse:collapse;width:100%}th,td{border:1px solid #333;padding:.5rem;text-align:left}\
                 th{background:#222}</style></head><body><h1>Replacement Recommendations</h1>\
                 <table><thead><tr><th>Level</th><th>Delta</th><th>Master</th><th>Current</th><th>Candidate</th><th>Reason</th></tr></thead><tbody>",
            );
            for r in recs {
                body.push_str(&format!(
                    "<tr><td>{}</td><td>{:+.1}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                    level_label(r),
                    r.delta,
                    master_label(r.same_master),
                    html_escape(&r.current_path),
                    html_escape(&r.candidate_path),
                    html_escape(&r.reason),
                ));
            }
            body.push_str("</tbody></table></body></html>");
            Ok(body)
        }
    }
}

fn render_html_files(rows: &[ReportRow]) -> String {
    let mut out = String::from(
        "<!doctype html><html><head><meta charset='utf-8'><title>MQA Detector Report</title>\
         <style>body{font-family:system-ui,sans-serif;margin:2rem;background:#111;color:#eee}\
         table{border-collapse:collapse;width:100%;font-size:13px}th,td{border:1px solid #333;padding:.45rem;text-align:left}\
         th{background:#1f2937}.gA{color:#4ade80;font-weight:700}.gB{color:#a3e635;font-weight:700}\
         .gC{color:#facc15;font-weight:700}.gD{color:#fb923c;font-weight:700}.gF{color:#f87171;font-weight:700}\
         code{font-size:11px;color:#9ca3af}</style></head><body><h1>MQA Detector Library Report</h1>\
         <table><thead><tr><th>Grade</th><th>Score</th><th>DR</th><th>Format</th><th>Role</th>\
         <th>Track</th><th>Flags</th><th>Explanation</th><th>Analyzed (UTC)</th><th>SHA-256</th></tr></thead><tbody>",
    );
    for r in rows {
        let dr_s =
            r.dr.map(|v| format!("{v:.1}"))
                .unwrap_or_else(|| "-".into());
        let sc_s = r
            .score
            .map(|v| format!("{v:.1}"))
            .unwrap_or_else(|| "-".into());
        let sha_short = &r.file_sha256[..r.file_sha256.len().min(12)];
        out.push_str(&format!(
            "<tr><td class='g{}'>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td>\
             <td>{}</td><td>{}</td><td>{}</td><td>{}</td><td><code>{}</code></td></tr>",
            html_escape(&r.grade),
            html_escape(&r.grade),
            sc_s,
            dr_s,
            html_escape(&r.format),
            html_escape(&r.role),
            html_escape(&r.rel_path),
            html_escape(&r.flags.join(", ")),
            html_escape(&r.explanation),
            html_escape(&r.analyzed_at),
            html_escape(sha_short),
        ));
    }
    out.push_str("</tbody></table></body></html>");
    out
}

/// Escape CSV string cell AND neutralize spreadsheet formula injection (`=`, `+`, `-`, `@`, `\t`, `\r`).
pub fn csv_escape(s: &str) -> String {
    let neutralized = match s.chars().next() {
        Some('=' | '+' | '-' | '@' | '\t' | '\r') => format!("'{s}"),
        _ => s.to_string(),
    };
    if neutralized.contains(',')
        || neutralized.contains('"')
        || neutralized.contains('\n')
        || neutralized.contains('\r')
    {
        format!("\"{}\"", neutralized.replace('"', "\"\""))
    } else {
        neutralized
    }
}

pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

pub use mqa_detector_db::{sanitize_terminal, sanitize_terminal_single_line};

fn truncate_left(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        s.to_string()
    } else {
        let keep = max_chars.saturating_sub(1);
        let tail: String = chars[chars.len() - keep..].iter().collect();
        format!("…{tail}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_escape_neutralizes_formula_injection() {
        assert_eq!(csv_escape("=CMD|' /C calc'!A0"), "'=CMD|' /C calc'!A0");
        assert_eq!(csv_escape("+1+2"), "'+1+2");
        assert_eq!(csv_escape("-weird"), "'-weird");
        assert_eq!(csv_escape("@SUM(A1:A2)"), "'@SUM(A1:A2)");
        assert_eq!(csv_escape("=a,b"), "\"'=a,b\"");
        assert_eq!(csv_escape("normal track.flac"), "normal track.flac");
    }

    #[test]
    fn html_escape_escapes_single_quotes() {
        assert_eq!(
            html_escape("<script>'alert'</script>"),
            "&lt;script&gt;&#39;alert&#39;&lt;/script&gt;"
        );
    }

    #[test]
    fn sanitize_terminal_strips_ansi_and_control_chars() {
        let dirty = "\x1b[31mRed\x1b[0m \x1b]0;EvilTitle\x07\x1b]52;c;abcd\x1b\\Track\x00\x07\x7f\u{0085} – Café\tOK\n";
        assert_eq!(sanitize_terminal(dirty), "Red Track – Café\tOK\n");
    }
}

// Review stage 3 (T3-SYS): render -> parse roundtrips for the CSV / JSON / HTML report formats and
// properties of the terminal sanitiser, with generated hostile strings.
#[cfg(test)]
mod review_tests {
    use super::*;
    use std::collections::BTreeMap;

    use mqa_detector_core::scoring::{DimensionScores, ScoreResult};
    use mqa_detector_core::types::{
        DetectionRecord, DetectorVerdict, FileIdentity, FlacHeaderInfo, QualityGrade, TrackAnalysis,
    };
    use mqa_detector_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION};
    use mqa_detector_db::models::RootRole;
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
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
        fn string(&mut self) -> String {
            const P: [&str; 23] = [
                "a",
                " ",
                ",",
                ";",
                "\"",
                "'",
                "\n",
                "\r\n",
                "\r",
                "\t",
                "=",
                "+",
                "-",
                "@",
                "<",
                ">",
                "&",
                "☃",
                "日本",
                "\u{1b}[31m",
                "\u{1b}]0;t\u{7}",
                "\u{85}",
                "\u{202E}",
            ];
            (0..1 + self.below(10))
                .map(|_| P[self.below(P.len())])
                .collect()
        }
    }

    /// Minimal RFC 4180 parser (quoted fields, "" escapes, embedded CR/LF).
    fn parse_csv(s: &str) -> Vec<Vec<String>> {
        let mut rows = Vec::new();
        let mut row = Vec::new();
        let mut cell = String::new();
        let mut chars = s.chars().peekable();
        let mut quoted = false;
        while let Some(c) = chars.next() {
            if quoted {
                if c == '"' {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        cell.push('"');
                    } else {
                        quoted = false;
                    }
                } else {
                    cell.push(c);
                }
            } else {
                match c {
                    '"' if cell.is_empty() => quoted = true,
                    ',' => row.push(std::mem::take(&mut cell)),
                    '\n' => {
                        row.push(std::mem::take(&mut cell));
                        rows.push(std::mem::take(&mut row));
                    }
                    _ => cell.push(c),
                }
            }
        }
        assert!(!quoted, "unterminated quoted CSV field");
        if !cell.is_empty() || !row.is_empty() {
            row.push(cell);
            rows.push(row);
        }
        rows
    }

    fn neutralized(s: &str) -> String {
        match s.chars().next() {
            Some('=' | '+' | '-' | '@' | '\t' | '\r') => format!("'{s}"),
            _ => s.to_string(),
        }
    }

    fn html_unescape(s: &str) -> String {
        s.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&amp;", "&")
    }

    /// Builds a DB with tracks whose rel_path / explanation / reason are hostile strings.
    fn build_db(rng: &mut Rng, n: usize) -> (Database, Vec<(String, String)>, Vec<String>) {
        let mut db = Database::open_in_memory().unwrap();
        let pri = db
            .upsert_root("/pri, \"q\"", RootRole::Primary, false)
            .unwrap();
        let alt = db
            .upsert_root("/alt", RootRole::Alternative, false)
            .unwrap();
        let mut a = TrackAnalysis {
            header: FlacHeaderInfo {
                channels: 2,
                sample_rate: 44_100,
                bits_per_sample: 16,
                ..Default::default()
            },
            decoded_frames: 1,
            duration_s: 1.0,
            audio_md5: None,
            md5_matches: None,
            decode_error: None,
            metrics: BTreeMap::from([("dr".to_string(), 11.0), ("lufs_i".to_string(), -9.04)]),
            detections: vec![DetectionRecord::new(
                "mqa_signal",
                DetectorVerdict::Positive,
                1.0,
                serde_json::json!({}),
            )],
            loudness_envelope_db: vec![],
            chromaprint_pcm_11025: vec![],
        };
        let mut tracks = Vec::new();
        let mut ids = Vec::new();
        for i in 0..n {
            let rel = format!("{}{i}.flac", rng.string());
            let exp = rng.string();
            let ident = FileIdentity {
                size: i as u64,
                mtime: 0,
                mtime_subsec_ns: 0,
                created_at: None,
                file_sha256: format!("{i:064x}"),
                head_hash: "0".repeat(32),
            };
            a.header.tags = vec![];
            let id = db
                .upsert_track_analysis(
                    pri.id,
                    &rel,
                    &ident,
                    &a,
                    None,
                    None,
                    DETECTOR_VERSION,
                    CURRENT_CODE_CHECKSUM,
                )
                .unwrap();
            let sc = ScoreResult {
                score: 42.25,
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
                explanation: exp.clone(),
            };
            db.upsert_score(id, RANKING_VERSION, "w", &sc).unwrap();
            tracks.push((rel, exp));
            ids.push(id);
        }
        let ident = FileIdentity {
            size: 99,
            mtime: 0,
            mtime_subsec_ns: 0,
            created_at: None,
            file_sha256: "f".repeat(64),
            head_hash: "0".repeat(32),
        };
        let alt_id = db
            .upsert_track_analysis(
                alt.id,
                "-alt.flac",
                &ident,
                &a,
                None,
                None,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        let mut reasons = Vec::new();
        let recs: Vec<RecommendationWriteItem> = ids
            .iter()
            .map(|&id| {
                let reason = rng.string();
                reasons.push(reason.clone());
                RecommendationWriteItem {
                    current_file_id: id,
                    candidate_file_id: alt_id,
                    delta: 10.0,
                    same_master: None,
                    reason,
                    album_level: false,
                    partial_album: false,
                }
            })
            .collect();
        db.replace_comparisons_atomic(RANKING_VERSION, &[], &recs)
            .unwrap();
        (db, tracks, reasons)
    }

    #[test]
    fn review_csv_report_parse_roundtrip_generated() {
        let mut rng = Rng(0x00C5_7001);
        let (db, tracks, reasons) = build_db(&mut rng, 80);
        let csv = render_report(&db, ReportFormat::Csv, ReportFilter::All).unwrap();
        let rows = parse_csv(&csv);
        assert_eq!(rows[0].len(), 13);
        assert_eq!(rows.len(), 1 + tracks.len() + 1, "header + rows (one alt)");
        for row in &rows[1..] {
            assert_eq!(
                row.len(),
                13,
                "column count broken by a hostile cell: {row:?}"
            );
        }
        for (rel, exp) in &tracks {
            let row = rows
                .iter()
                .find(|r| r[2] == neutralized(rel))
                .unwrap_or_else(|| panic!("rel_path {rel:?} not recovered from CSV"));
            assert_eq!(row[1], "/pri, \"q\"");
            assert_eq!(row[9], neutralized(exp));
            assert_eq!(row[4], "11.0");
            assert_eq!(
                row[5], "-9.0",
                "numeric cells are written raw (not neutralised)"
            );
        }
        let rcsv = render_report(&db, ReportFormat::Csv, ReportFilter::Replace).unwrap();
        let rrows = parse_csv(&rcsv);
        assert_eq!(rrows.len(), 1 + reasons.len());
        for r in &rrows[1..] {
            assert_eq!(r.len(), 7, "{r:?}");
        }
        for reason in &reasons {
            assert!(
                rrows.iter().any(|r| r[6] == neutralized(reason)),
                "reason {reason:?} not recovered"
            );
        }
    }

    #[test]
    fn review_json_report_parse_roundtrip_generated() {
        let mut rng = Rng(0x0015_0002);
        let (db, tracks, reasons) = build_db(&mut rng, 60);
        let json = render_report(&db, ReportFormat::Json, ReportFilter::All).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let arr = v.as_array().unwrap();
        for (rel, exp) in &tracks {
            let row = arr
                .iter()
                .find(|r| r["rel_path"] == *rel)
                .unwrap_or_else(|| panic!("{rel:?} lost in JSON"));
            assert_eq!(row["explanation"], *exp);
            assert_eq!(row["score"], 42.25);
            assert_eq!(row["lufs_i"], -9.04);
        }
        let rj: serde_json::Value = serde_json::from_str(
            &render_report(&db, ReportFormat::Json, ReportFilter::Replace).unwrap(),
        )
        .unwrap();
        for reason in &reasons {
            assert!(
                rj.as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["reason"] == *reason)
            );
        }
    }

    #[test]
    fn review_html_report_escape_roundtrip_generated() {
        let mut rng = Rng(0x0047_0003);
        let (db, tracks, _) = build_db(&mut rng, 60);
        let html = render_report(&db, ReportFormat::Html, ReportFilter::All).unwrap();
        let body = html.split("<tbody>").nth(1).unwrap();
        let mut cells = Vec::new();
        for cell in body.split("<td").skip(1) {
            let inner = &cell[cell.find('>').unwrap() + 1..cell.find("</td>").unwrap()];
            cells.push(html_unescape(
                inner
                    .trim_start_matches("<code>")
                    .trim_end_matches("</code>"),
            ));
        }
        for (rel, exp) in &tracks {
            assert!(cells.contains(rel), "{rel:?} not recovered from HTML");
            assert!(cells.contains(exp), "{exp:?} not recovered from HTML");
        }
        for _ in 0..2000 {
            let s = rng.string();
            assert_eq!(html_unescape(&html_escape(&s)), s);
            assert!(!html_escape(&s).contains(['<', '>', '"', '\'']));
        }
    }

    #[test]
    fn review_sanitize_terminal_properties_generated() {
        let mut rng = Rng(0x5A11_7E57);
        for _ in 0..20_000 {
            let mut s = rng.string();
            if rng.below(5) == 0 {
                s.push(char::from_u32(rng.below(0x100) as u32).unwrap());
            }
            let out = sanitize_terminal(&s);
            for c in out.chars() {
                let code = c as u32;
                assert!(
                    !((code < 0x20 && c != '\t' && c != '\n')
                        || code == 0x7F
                        || (0x80..=0x9F).contains(&code)
                        || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')),
                    "control {code:#x} survived in {out:?} (input {s:?})"
                );
            }
            assert_eq!(sanitize_terminal(&out), out, "not idempotent for {s:?}");

            let single = sanitize_terminal_single_line(&s);
            for c in single.chars() {
                let code = c as u32;
                assert!(
                    !(code < 0x20
                        || code == 0x7F
                        || (0x80..=0x9F).contains(&code)
                        || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')),
                    "single-line control {code:#x} survived in {single:?} (input {s:?})"
                );
            }
            assert_eq!(
                sanitize_terminal_single_line(&single),
                single,
                "single-line sanitizer not idempotent for {s:?}"
            );
        }
        assert_eq!(
            sanitize_terminal_single_line("a\nb\rc\td\u{202E}e\u{1b}]52;c;xx\x07f"),
            "a\\nb\\rc\\td\\u{202E}ef"
        );
    }

    /// Fix check CR2-Low "HTML flags column": the flags column is escaped like every other cell.
    #[test]
    fn review_fixcheck_html_flags_column_escaped() {
        let row = ReportRow {
            role: "primary".into(),
            root_path: "/r".into(),
            rel_path: "x.flac".into(),
            format: "2ch".into(),
            dr: None,
            lufs_i: None,
            score: None,
            grade: "A".into(),
            flags: vec!["<img src=x onerror=alert(1)>".into()],
            explanation: String::new(),
            analyzed_at: String::new(),
            file_sha256: "abc".into(),
            code_checksum: String::new(),
        };
        let html = render_html_files(&[row]);
        assert!(!html.contains("<img"), "{html}");
        assert!(html.contains("&lt;img src=x onerror=alert(1)&gt;"));
    }
}
