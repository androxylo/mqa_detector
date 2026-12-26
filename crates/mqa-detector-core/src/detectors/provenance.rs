// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Informational encoder vendor string and ripping provenance detector (`encoder_provenance`).
//!
//! Strictly read-only: inspects Vorbis comment `vendor_string`, standard ripping/encoding tags,
//! and sibling `.cue` / `.log` files in the track's parent directory (reading at most the first
//! 4 KiB of any `.log` file to classify the ripping tool).

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

use serde_json::json;

use crate::detectors::spectral::matches_lossy_encoder_string;
use crate::types::{DetectionRecord, DetectorVerdict, FlacHeaderInfo};

const PROVENANCE_TAGS: &[&str] = &[
    "ENCODER",
    "ENCODED_BY",
    "ENCODEDBY",
    "ENCODER_SETTINGS",
    "SOURCEMEDIA",
    "MEDIA",
    "SOURCE",
    "RIPPING TOOL",
    "RIPPING_TOOL",
    "RIPPER",
    "ACCURATERIPRESULT",
    "ACCURATERIPDISCID",
    "CTDBTRACKCONFIDENCE",
];

const MAX_LOG_SNIFF_BYTES: usize = 4_096;

/// Classify the Vorbis comment vendor string into a canonical encoder family.
pub fn classify_vendor(vendor: &str) -> &'static str {
    let vl = vendor.trim().to_ascii_lowercase();
    if vl.is_empty() {
        "unknown"
    } else if vl.contains("libflac") {
        "reference libFLAC"
    } else if vl.contains("lavf") || vl.contains("ffmpeg") {
        "FFmpeg/Lavf"
    } else if vl.contains("x lossless decoder") || vl.contains("xld") {
        "XLD"
    } else if vl.contains("dbpoweramp") {
        "dBpoweramp"
    } else if vl.contains("cuetools") {
        "CUETools"
    } else if vl.contains("flac-codec") {
        "flac-codec"
    } else if vl.contains("ez cd audio converter") || vl.contains("poikosoft") {
        "EZ CD Audio Converter"
    } else {
        "other"
    }
}

/// Classify a ripping log file from its first 4 KiB of text (case-insensitive).
pub fn classify_log_header(prefix: &str) -> &'static str {
    let pl = prefix.to_ascii_lowercase();
    if pl.contains("exact audio copy") {
        "EAC"
    } else if pl.contains("x lossless decoder") {
        "XLD"
    } else if pl.contains("[cuetools log]") || pl.contains("cuetools") {
        "CUETools"
    } else if pl.contains("whipper") || pl.contains("morituri") {
        "Whipper"
    } else if pl.contains("dbpoweramp") {
        "dBpoweramp"
    } else {
        "unknown_log"
    }
}

fn sniff_log_file(path: &Path) -> Option<&'static str> {
    if !fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let mut buf = vec![0u8; MAX_LOG_SNIFF_BYTES];
    let mut read_total = 0usize;
    while read_total < buf.len() {
        match file.read(&mut buf[read_total..]) {
            Ok(0) => break,
            Ok(n) => read_total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    let text = String::from_utf8_lossy(&buf[..read_total]);
    Some(classify_log_header(&text))
}

/// Scan sibling `.cue` and `.log` files in `track_path`'s parent directory, returning sorted
/// `(cue_files, log_files, rip_log_tools)` strictly read-only.
pub fn scan_sibling_provenance(track_path: &Path) -> (Vec<String>, Vec<String>, Vec<&'static str>) {
    let mut cue_files: Vec<String> = Vec::new();
    let mut log_files: Vec<String> = Vec::new();
    let mut rip_log_tools: Vec<&'static str> = Vec::new();

    if let Some(parent) = track_path.parent()
        && let Ok(entries) = fs::read_dir(parent)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase());
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.to_string());
            match (ext.as_deref(), name) {
                (Some("cue"), Some(n)) if fs::metadata(&path).is_ok_and(|m| m.is_file()) => {
                    cue_files.push(n);
                }
                (Some("log"), Some(n)) if fs::metadata(&path).is_ok_and(|m| m.is_file()) => {
                    if let Some(tool) = sniff_log_file(&path)
                        && !rip_log_tools.contains(&tool)
                    {
                        rip_log_tools.push(tool);
                    }
                    log_files.push(n);
                }
                _ => {}
            }
        }
    }
    cue_files.sort();
    log_files.sort();
    rip_log_tools.sort_unstable();
    (cue_files, log_files, rip_log_tools)
}

/// Inspect vendor string, provenance tags, and sibling `.cue`/`.log` files strictly read-only.
///
/// Emits `Inconclusive` (confidence `0.55`, zero score penalty) only when FFmpeg/Lavf or
/// lossy-encoder provenance is present without a ripping log; otherwise emits `Negative` (1.0)
/// so clean tracks are never flagged.
pub fn inspect_encoder_provenance(track_path: &Path, header: &FlacHeaderInfo) -> DetectionRecord {
    let vendor_raw = header.vendor_string.as_deref().unwrap_or("");
    let vendor_family = classify_vendor(vendor_raw);

    let mut prov_tags: BTreeMap<String, String> = BTreeMap::new();
    let mut has_lossy_encoder_tag = false;
    let mut is_lavf_tag = false;

    for (k, v) in &header.tags {
        let ku = k.to_ascii_uppercase();
        if PROVENANCE_TAGS.contains(&ku.as_str()) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                prov_tags
                    .entry(ku.clone())
                    .or_insert_with(|| trimmed.to_string());
                if matches!(ku.as_str(), "ENCODER" | "ENCODED_BY" | "ENCODEDBY") {
                    let vu = trimmed.to_ascii_uppercase();
                    if matches_lossy_encoder_string(&vu) {
                        has_lossy_encoder_tag = true;
                    }
                    if vu.starts_with("LAVF") || vu.starts_with("FFMPEG") {
                        is_lavf_tag = true;
                    }
                }
            }
        }
    }

    let (cue_files, log_files, rip_log_tools) = scan_sibling_provenance(track_path);

    let is_lavf = vendor_family == "FFmpeg/Lavf" || is_lavf_tag;
    let suspicious_without_log = (is_lavf || has_lossy_encoder_tag) && log_files.is_empty();

    let (verdict, confidence) = if suspicious_without_log {
        (DetectorVerdict::Inconclusive, 0.55)
    } else {
        (DetectorVerdict::Negative, 1.0)
    };

    DetectionRecord::new(
        "encoder_provenance",
        verdict,
        confidence,
        json!({
            "vendor_string": header.vendor_string,
            "vendor_family": vendor_family,
            "provenance_tags": prov_tags,
            "lossy_encoder_tag": has_lossy_encoder_tag,
            "lavf_origin": is_lavf,
            "has_cue_file": !cue_files.is_empty(),
            "has_log_file": !log_files.is_empty(),
            "cue_files": cue_files,
            "log_files": log_files,
            "rip_log_tools": rip_log_tools,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn classifies_vendor_strings_and_detects_sibling_rip_log_and_cue() {
        assert_eq!(
            classify_vendor("reference libFLAC 1.4.3 20230623"),
            "reference libFLAC"
        );
        assert_eq!(classify_vendor("Lavf60.16.100"), "FFmpeg/Lavf");
        assert_eq!(classify_vendor("X Lossless Decoder 20231015"), "XLD");
        assert_eq!(classify_vendor("dBpoweramp Release 17.7"), "dBpoweramp");
        assert_eq!(classify_vendor("CUETools 2.2.5"), "CUETools");
        assert_eq!(classify_vendor(""), "unknown");

        let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mqd_prov_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let track_path = dir.join("01_track.flac");
        fs::write(dir.join("Album.cue"), "FILE \"01_track.flac\" WAVE\n").unwrap();
        fs::write(
            dir.join("Album.log"),
            "Exact Audio Copy V1.6 from 23. October 2020\nEAC extraction logfile\n",
        )
        .unwrap();

        let hdr_clean = FlacHeaderInfo {
            vendor_string: Some("reference libFLAC 1.4.3".into()),
            tags: vec![("SOURCEMEDIA".into(), "CD".into())],
            ..Default::default()
        };
        let rec = inspect_encoder_provenance(&track_path, &hdr_clean);
        assert_eq!(rec.verdict, DetectorVerdict::Negative);
        assert_eq!(rec.detail["vendor_family"], "reference libFLAC");
        assert_eq!(rec.detail["has_cue_file"], true);
        assert_eq!(rec.detail["has_log_file"], true);
        assert_eq!(rec.detail["rip_log_tools"], json!(["EAC"]));

        // FFmpeg/Lavf without a sibling rip log -> Inconclusive informational verdict
        let no_log_track = dir.join("sub").join("02_lavf.flac");
        let hdr_lavf = FlacHeaderInfo {
            vendor_string: Some("Lavf61.7.100".into()),
            tags: vec![("ENCODER".into(), "Lavf61.7.100".into())],
            ..Default::default()
        };
        let rec_lavf = inspect_encoder_provenance(&no_log_track, &hdr_lavf);
        assert_eq!(rec_lavf.verdict, DetectorVerdict::Inconclusive);
        assert_eq!(rec_lavf.detail["lavf_origin"], true);
        assert_eq!(rec_lavf.detail["has_log_file"], false);

        let _ = fs::remove_dir_all(&dir);
    }
}
