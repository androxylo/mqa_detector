// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Report generation in Table, CSV (with formula-injection neutralization), JSON, and HTML formats.

use mqd_core::RANKING_VERSION;
use mqd_db::Database;
use mqd_db::models::RecommendationRow;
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
                let dr_s = r
                    .dr
                    .map(|v| format!("{v:>4.1}"))
                    .unwrap_or_else(|| "   -".into());
                let sc_s = r
                    .score
                    .map(|v| format!("{v:>5.1}"))
                    .unwrap_or_else(|| "    -".into());
                let track = truncate_left(&sanitize_terminal(&r.rel_path), 36);
                let exp = sanitize_terminal(&r.explanation);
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
        if r.partial_album {
            "PARTIAL"
        } else {
            "ALBUM"
        }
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
                    sanitize_terminal(&r.reason),
                    sanitize_terminal(&r.current_path),
                    sanitize_terminal(&r.candidate_path)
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
        let dr_s = r
            .dr
            .map(|v| format!("{v:.1}"))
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

/// Strip ANSI CSI (`\x1b[...<final>`) and OSC (`\x1b]...(\x07|\x1b\\)`) escape sequences plus C0/C1
/// control characters (keeping `\t` and `\n`) so untrusted tags/filenames cannot spoof terminal output.
pub fn sanitize_terminal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        let code = ch as u32;
        if (code < 0x20 && ch != '\t' && ch != '\n') || code == 0x7F || (0x80..=0x9F).contains(&code)
        {
            continue;
        }
        out.push(ch);
    }
    out
}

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
