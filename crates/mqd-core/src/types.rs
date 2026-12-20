// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Core domain types shared across `mqd-core`, `mqd-db`, `mqd-match`, and `mqd-cli`.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

/// Three-valued outcome returned by every detector.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DetectorVerdict {
    Positive,
    Negative,
    #[default]
    Inconclusive,
}

impl DetectorVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Positive => "positive",
            Self::Negative => "negative",
            Self::Inconclusive => "inconclusive",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "positive" | "true" | "yes" => Self::Positive,
            "negative" | "false" | "no" => Self::Negative,
            _ => Self::Inconclusive,
        }
    }
}

impl fmt::Display for DetectorVerdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured output from an individual detector.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DetectionRecord {
    pub detector: String,
    pub verdict: DetectorVerdict,
    pub confidence: f64,
    pub detail: serde_json::Value,
}

impl DetectionRecord {
    pub fn new(
        detector: impl Into<String>,
        verdict: DetectorVerdict,
        confidence: f64,
        detail: serde_json::Value,
    ) -> Self {
        Self {
            detector: detector.into(),
            verdict,
            confidence: confidence.clamp(0.0, 1.0),
            detail,
        }
    }
}

/// File-level identity and checksums computed before or alongside decoding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileIdentity {
    pub size: u64,
    pub mtime: i64,
    /// OS filesystem creation timestamp (Unix seconds UTC, e.g. NTFS birthtime), if available.
    #[serde(default)]
    pub created_at: Option<i64>,
    /// Full-file SHA-256 lowercase hex digest (64 chars).
    pub file_sha256: String,
    /// FNV-1a 128-bit lowercase hex digest of the first 4 KiB (32 chars).
    pub head_hash: String,
}

/// Compact table of contents extracted from an embedded FLAC `CUESHEET` block.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CuesheetToc {
    pub is_cdda: bool,
    /// Start offsets of audio tracks in samples (relative to start of FLAC stream).
    pub track_offsets_samples: Vec<u64>,
    /// Lead-out offset in samples (relative to start of FLAC stream).
    pub lead_out_samples: u64,
}

/// Metadata parsed from a FLAC file's header blocks (`STREAMINFO`, `VORBIS_COMMENT`, `CUESHEET`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlacHeaderInfo {
    pub channels: u8,
    pub channel_mask: u32,
    pub sample_rate: u32,
    pub bits_per_sample: u16,
    pub total_samples: Option<u64>,
    /// 32-char lowercase hex `STREAMINFO.md5`, or `None` when all-zero/unset.
    pub streaminfo_md5: Option<String>,
    /// Vorbis comment vendor string (e.g. `"reference libFLAC 1.4.3"`, `"Lavf60.16.100"`).
    #[serde(default)]
    pub vendor_string: Option<String>,
    /// Raw Vorbis comment `(KEY_UPPER, value)` pairs.
    pub tags: Vec<(String, String)>,
    /// True if an embedded `CUESHEET` sets the CD-DA pre-emphasis bit on track 1.
    pub cuesheet_pre_emphasis: bool,
    /// Embedded `CUESHEET` disc TOC offsets and lead-out (for AccurateRip Disc ID calculation).
    #[serde(default)]
    pub cuesheet_toc: Option<CuesheetToc>,
}

impl FlacHeaderInfo {
    /// Return all values matching a Vorbis comment key (case-insensitive).
    pub fn tag_values(&self, key: &str) -> impl Iterator<Item = &str> {
        let target = key.to_ascii_uppercase();
        self.tags
            .iter()
            .filter(move |(k, _)| k.eq_ignore_ascii_case(&target))
            .map(|(_, v)| v.as_str())
    }

    /// Return the first value matching a Vorbis comment key (case-insensitive).
    pub fn first_tag(&self, key: &str) -> Option<&str> {
        self.tag_values(key).next()
    }
}

/// Complete single-pass analysis output for one FLAC track.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackAnalysis {
    pub header: FlacHeaderInfo,
    pub decoded_frames: u64,
    pub duration_s: f64,
    /// RFC 9639 §8.2 audio MD5 computed over decoded integer samples (only on clean EOF).
    pub audio_md5: Option<String>,
    /// `Some(true)` if `audio_md5 == streaminfo_md5`, `Some(false)` on mismatch, `None` if unset/error.
    pub md5_matches: Option<bool>,
    /// Fatal decode/CRC error message if the stream failed to decode cleanly.
    pub decode_error: Option<String>,
    /// Flat numeric metric table stored in SQLite `metrics`.
    pub metrics: BTreeMap<String, f64>,
    /// Structured detector verdicts stored in SQLite `detections`.
    pub detections: Vec<DetectionRecord>,
    /// Compact 1-second RMS envelope in dBFS for same-master vs remaster comparison.
    pub loudness_envelope_db: Vec<f32>,
    /// Downsampled 11,025 Hz mono PCM (first 120 s) ready for Chromaprint fingerprinting.
    #[serde(skip)]
    pub chromaprint_pcm_11025: Vec<i16>,
}

impl TrackAnalysis {
    pub fn detection(&self, name: &str) -> Option<&DetectionRecord> {
        self.detections.iter().find(|d| d.detector == name)
    }

    pub fn metric(&self, name: &str) -> Option<f64> {
        self.metrics.get(name).copied()
    }
}

/// Letter grade assigned from hard gates + weighted 0..100 quality score.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum QualityGrade {
    A,
    B,
    C,
    D,
    F,
}

impl QualityGrade {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
            Self::C => "C",
            Self::D => "D",
            Self::F => "F",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_uppercase().as_str() {
            "A" => Self::A,
            "B" => Self::B,
            "C" => Self::C,
            "D" => Self::D,
            _ => Self::F,
        }
    }
}

impl fmt::Display for QualityGrade {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
