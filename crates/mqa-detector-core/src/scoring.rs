// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Two-tier quality ranking engine:
//! 1. **Hard gates** (immediate Grade F, score capped at 39.9: integrity errors, DTS/IEC 61937
//!    bitstream in PCM, polarity-inverted channel, silent channel, confirmed lossy transcode).
//! 2. **Weighted 0..100 score** across five configurable, validated dimensions:
//!    - Source authenticity (30)
//!    - Dynamics (30: DR primary + PLR/LRA/limiter adjustments)
//!    - Mastering defects (20)
//!    - Channel authenticity (15)
//!    - Resolution bonus (5 — granted only when authentic and not fake 24-bit)

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::hash::bytes_to_hex;
use crate::types::{DetectionRecord, DetectorVerdict, QualityGrade, serde_finite};

/// Maximum score assigned to any track hitting a hard gate (H3: ensures gated Grade-F tracks
/// never outscore clean tracks numerically).
pub const HARD_GATE_SCORE_CAP: f64 = 39.9;

/// Configurable scoring weights & penalties (loadable from JSON via `--weights`).
/// Supports partial JSON overrides (`#[serde(default)]`) and rejects typoed keys
/// (`#[serde(deny_unknown_fields)]`) (M5).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScoringWeights {
    pub source_authenticity_max: f64,
    pub dynamics_max: f64,
    pub mastering_defects_max: f64,
    pub channel_authenticity_max: f64,
    pub resolution_max: f64,

    // Source authenticity deductions
    pub mqa_signal_penalty: f64,
    pub mqa_tag_only_penalty: f64,
    pub fake_hires_penalty: f64,
    pub fake_24bit_penalty: f64,
    pub lossy_inconclusive_penalty: f64,
    pub hdcd_undecoded_penalty: f64,

    // Mastering defects deductions
    pub clipping_max_penalty: f64,
    pub intersample_overs_penalty: f64,
    pub broadcast_penalty: f64,
    pub pre_emphasis_penalty: f64,
    pub dc_offset_penalty: f64,
    pub audio_glitch_penalty: f64,

    // Channel authenticity deductions
    pub dual_mono_penalty: f64,
    pub pseudo_stereo_penalty: f64,
    pub matrix_surround_penalty: f64,
    pub atmos_downmix_penalty: f64,
    pub multichannel_penalty: f64,
    pub imbalance_penalty: f64,
}

impl Default for ScoringWeights {
    fn default() -> Self {
        Self {
            source_authenticity_max: 30.0,
            dynamics_max: 30.0,
            mastering_defects_max: 20.0,
            channel_authenticity_max: 15.0,
            resolution_max: 5.0,

            mqa_signal_penalty: 20.0,
            mqa_tag_only_penalty: 3.0,
            fake_hires_penalty: 12.0,
            fake_24bit_penalty: 6.0,
            lossy_inconclusive_penalty: 10.0,
            hdcd_undecoded_penalty: 4.0,

            clipping_max_penalty: 10.0,
            intersample_overs_penalty: 3.0,
            broadcast_penalty: 10.0,
            pre_emphasis_penalty: 5.0,
            dc_offset_penalty: 2.0,
            audio_glitch_penalty: 10.0,

            dual_mono_penalty: 6.0,
            pseudo_stereo_penalty: 7.0,
            matrix_surround_penalty: 6.0,
            atmos_downmix_penalty: 6.0,
            multichannel_penalty: 5.0,
            imbalance_penalty: 6.0,
        }
    }
}

impl ScoringWeights {
    /// Validate that all weights/penalties are finite, non-negative, and total max > 0 (M5).
    pub fn validate(&self) -> Result<(), String> {
        let fields = [
            ("source_authenticity_max", self.source_authenticity_max),
            ("dynamics_max", self.dynamics_max),
            ("mastering_defects_max", self.mastering_defects_max),
            ("channel_authenticity_max", self.channel_authenticity_max),
            ("resolution_max", self.resolution_max),
            ("mqa_signal_penalty", self.mqa_signal_penalty),
            ("mqa_tag_only_penalty", self.mqa_tag_only_penalty),
            ("fake_hires_penalty", self.fake_hires_penalty),
            ("fake_24bit_penalty", self.fake_24bit_penalty),
            (
                "lossy_inconclusive_penalty",
                self.lossy_inconclusive_penalty,
            ),
            ("hdcd_undecoded_penalty", self.hdcd_undecoded_penalty),
            ("clipping_max_penalty", self.clipping_max_penalty),
            ("intersample_overs_penalty", self.intersample_overs_penalty),
            ("broadcast_penalty", self.broadcast_penalty),
            ("pre_emphasis_penalty", self.pre_emphasis_penalty),
            ("dc_offset_penalty", self.dc_offset_penalty),
            ("audio_glitch_penalty", self.audio_glitch_penalty),
            ("dual_mono_penalty", self.dual_mono_penalty),
            ("pseudo_stereo_penalty", self.pseudo_stereo_penalty),
            ("matrix_surround_penalty", self.matrix_surround_penalty),
            ("atmos_downmix_penalty", self.atmos_downmix_penalty),
            ("multichannel_penalty", self.multichannel_penalty),
            ("imbalance_penalty", self.imbalance_penalty),
        ];
        for (name, val) in fields {
            if !val.is_finite() || val < 0.0 {
                return Err(format!(
                    "invalid weight '{name}': must be finite and >= 0.0 (got {val})"
                ));
            }
        }
        let max_sum = self.source_authenticity_max
            + self.dynamics_max
            + self.mastering_defects_max
            + self.channel_authenticity_max
            + self.resolution_max;
        if max_sum <= 0.0 {
            return Err("sum of dimension weights must be > 0.0".into());
        }
        Ok(())
    }

    /// Deterministic 16-char SHA-256 fingerprint of this weight configuration.
    pub fn weights_hash(&self) -> String {
        let json = serde_json::to_string(self).unwrap_or_default();
        let digest = Sha256::digest(json.as_bytes());
        bytes_to_hex(&digest)[..16].to_string()
    }
}

/// Safe non-panicking clamp `[lo, hi]` even if `hi < lo` (returns `hi` when `hi < lo`).
#[inline]
fn safe_bound(val: f64, lo: f64, hi: f64) -> f64 {
    val.max(lo).min(hi)
}

/// Per-dimension score breakdown stored in SQLite `scores.dims_json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DimensionScores {
    #[serde(with = "serde_finite::f64_val")]
    pub source_authenticity: f64,
    #[serde(with = "serde_finite::f64_val")]
    pub dynamics: f64,
    #[serde(with = "serde_finite::f64_val")]
    pub mastering_defects: f64,
    #[serde(with = "serde_finite::f64_val")]
    pub channel_authenticity: f64,
    #[serde(with = "serde_finite::f64_val")]
    pub resolution: f64,
}

/// Single deduction item used to build human-readable explanations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Deduction {
    pub label: String,
    #[serde(with = "serde_finite::f64_val")]
    pub points: f64,
}

/// Complete scoring output for a single file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoreResult {
    #[serde(with = "serde_finite::f64_val")]
    pub score: f64,
    pub grade: QualityGrade,
    pub hard_gate: Option<String>,
    pub dims: DimensionScores,
    pub deductions: Vec<Deduction>,
    /// Concise top-3 deductions summary (e.g. `"MQA signal (-20), DR5 (-21), clipping (-8)"`).
    pub explanation: String,
}

/// Lightweight input view so `mqa-detector-db` rows can be re-scored in milliseconds without re-decoding.
#[derive(Debug, Clone)]
pub struct ScoringInput {
    pub channels: u8,
    pub sample_rate: u32,
    pub bits_per_sample: u16,
    pub metrics: BTreeMap<String, f64>,
    pub detections: Vec<DetectionRecord>,
}

impl ScoringInput {
    fn verdict(&self, detector: &str) -> DetectorVerdict {
        self.detections
            .iter()
            .find(|d| d.detector == detector)
            .map(|d| d.verdict)
            .unwrap_or(DetectorVerdict::Negative)
    }

    fn detection(&self, detector: &str) -> Option<&DetectionRecord> {
        self.detections.iter().find(|d| d.detector == detector)
    }

    fn metric(&self, name: &str) -> Option<f64> {
        self.metrics.get(name).copied()
    }
}

/// Score a track from its stored metrics & detections using the provided weights.
pub fn score_track(input: &ScoringInput, w: &ScoringWeights) -> ScoreResult {
    let mut hard_gates: Vec<String> = Vec::new();
    let mut deductions: Vec<Deduction> = Vec::new();

    // 1. Hard gates -> immediate Grade F (ordered by severity)
    if input.verdict("integrity_error") == DetectorVerdict::Positive {
        hard_gates.push("integrity_error".to_string());
    }
    if input.verdict("dts_bitstream") == DetectorVerdict::Positive {
        hard_gates.push("dts_bitstream".to_string());
    }
    if input.verdict("iec61937_bitstream") == DetectorVerdict::Positive {
        hard_gates.push("iec61937_bitstream".to_string());
    }
    if input.verdict("polarity_inverted") == DetectorVerdict::Positive {
        hard_gates.push("polarity_inverted".to_string());
    }
    if input.verdict("silent_channel") == DetectorVerdict::Positive {
        hard_gates.push("silent_channel".to_string());
    }
    if input.verdict("lossy_origin") == DetectorVerdict::Positive {
        hard_gates.push("confirmed_lossy".to_string());
    }

    // 2. Source Authenticity (default 30)
    let mut auth = w.source_authenticity_max;
    let mqa_sig = input.verdict("mqa_signal");
    let mqa_tag = input.verdict("mqa_tag");
    let fake_hires = input.verdict("fake_hires");
    let fake_24 = input.verdict("fake_24bit");
    let lossy = input.verdict("lossy_origin");
    let hdcd = input.verdict("hdcd");

    if mqa_sig == DetectorVerdict::Positive {
        auth -= w.mqa_signal_penalty;
        deductions.push(Deduction {
            label: "MQA signal".into(),
            points: w.mqa_signal_penalty,
        });
    } else if mqa_tag == DetectorVerdict::Positive {
        auth -= w.mqa_tag_only_penalty;
        deductions.push(Deduction {
            label: "MQA tag only".into(),
            points: w.mqa_tag_only_penalty,
        });
    }
    if fake_hires == DetectorVerdict::Positive {
        auth -= w.fake_hires_penalty;
        deductions.push(Deduction {
            label: "fake hi-res".into(),
            points: w.fake_hires_penalty,
        });
    }
    if fake_24 == DetectorVerdict::Positive {
        auth -= w.fake_24bit_penalty;
        deductions.push(Deduction {
            label: "fake 24-bit".into(),
            points: w.fake_24bit_penalty,
        });
    }
    let lossy_partial = input
        .detection("lossy_origin")
        .and_then(|d| d.detail.get("partial_decode"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if lossy == DetectorVerdict::Positive {
        auth = 0.0;
        deductions.push(Deduction {
            label: "lossy transcode".into(),
            points: w.source_authenticity_max,
        });
    } else if lossy == DetectorVerdict::Inconclusive && !lossy_partial {
        auth -= w.lossy_inconclusive_penalty;
        deductions.push(Deduction {
            label: "lossy suspected".into(),
            points: w.lossy_inconclusive_penalty,
        });
    }
    if hdcd == DetectorVerdict::Positive {
        let pe = input
            .detection("hdcd")
            .and_then(|d| d.detail.get("peak_extend"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let pen = if pe {
            w.hdcd_undecoded_penalty
        } else {
            w.hdcd_undecoded_penalty * 0.5
        };
        auth -= pen;
        deductions.push(Deduction {
            label: if pe {
                "HDCD (peak extend)"
            } else {
                "HDCD undecoded"
            }
            .into(),
            points: pen,
        });
    }
    let source_authenticity = safe_bound(auth, 0.0, w.source_authenticity_max);

    // 3. Dynamics (default 30) — DR piecewise-linear curve + PLR/LRA/limiter refinements
    let dr = input.metric("dr");
    let plr = input.metric("plr");
    let lra = input.metric("lra");
    let limiter_01 = input.metric("limiter_pct_01db").unwrap_or(0.0);
    let dyn_scale = w.dynamics_max / 30.0;
    let dynamics = if let Some(dr_val) = dr {
        let frac = if dr_val >= 14.0 {
            1.0
        } else if dr_val >= 10.0 {
            0.78 + (dr_val - 10.0) / 4.0 * 0.22
        } else if dr_val >= 7.0 {
            0.45 + (dr_val - 7.0) / 3.0 * 0.33
        } else if dr_val >= 4.0 {
            0.12 + (dr_val - 4.0) / 3.0 * 0.33
        } else if dr_val > 2.0 {
            (dr_val - 2.0) / 2.0 * 0.12
        } else {
            0.0
        };
        let mut pts = frac * w.dynamics_max;
        if limiter_01 >= 0.2 {
            pts -= 2.0 * dyn_scale;
        }
        if plr.is_some_and(|p| p < 8.5) {
            pts -= 1.5 * dyn_scale;
        }
        if lra.is_some_and(|l| l < 3.0) && dr_val < 9.0 {
            pts -= 1.0 * dyn_scale;
        }
        let clamped = safe_bound(pts, 0.0, w.dynamics_max);
        let lost = w.dynamics_max - clamped;
        if lost >= 3.0 * dyn_scale {
            deductions.push(Deduction {
                label: format!("DR{:.0}", dr_val.round()),
                points: lost,
            });
        }
        clamped
    } else {
        w.dynamics_max * 0.50
    };

    // 4. Mastering defects (default 20)
    let mut master = w.mastering_defects_max;
    let clipped_pct = input.metric("clipped_pct").unwrap_or(0.0);
    let clipped_runs = input.metric("clipped_runs").unwrap_or(0.0);
    if input.verdict("clipping") == DetectorVerdict::Positive && w.clipping_max_penalty > 0.0 {
        let pct_pen = clipped_pct * 35.0;
        let run_pen = (clipped_runs / 25.0).min(6.0);
        let clip_pen = safe_bound(pct_pen.max(run_pen), 2.0, w.clipping_max_penalty);
        master -= clip_pen;
        let label = if clipped_pct >= 0.01 {
            format!("{clipped_pct:.2}% clipped")
        } else {
            format!("{} clipped runs", clipped_runs.round() as u64)
        };
        deductions.push(Deduction {
            label,
            points: clip_pen,
        });
    }
    if input.verdict("intersample_overs") == DetectorVerdict::Positive {
        master -= w.intersample_overs_penalty;
        deductions.push(Deduction {
            label: "inter-sample overs".into(),
            points: w.intersample_overs_penalty,
        });
    }
    if input.verdict("broadcast_processed") == DetectorVerdict::Positive {
        master -= w.broadcast_penalty;
        deductions.push(Deduction {
            label: "broadcast processed".into(),
            points: w.broadcast_penalty,
        });
    }
    if input.verdict("pre_emphasis") == DetectorVerdict::Positive {
        master -= w.pre_emphasis_penalty;
        deductions.push(Deduction {
            label: "pre-emphasis".into(),
            points: w.pre_emphasis_penalty,
        });
    }
    if input.verdict("dc_offset") == DetectorVerdict::Positive {
        master -= w.dc_offset_penalty;
        deductions.push(Deduction {
            label: "DC offset".into(),
            points: w.dc_offset_penalty,
        });
    }
    if input.verdict("audio_glitch") == DetectorVerdict::Positive {
        master -= w.audio_glitch_penalty;
        deductions.push(Deduction {
            label: "audio glitches/dropouts".into(),
            points: w.audio_glitch_penalty,
        });
    }
    let mastering_defects = safe_bound(master, 0.0, w.mastering_defects_max);

    // 5. Channel authenticity (default 15)
    let mut chan = w.channel_authenticity_max;
    if input.verdict("multichannel") == DetectorVerdict::Positive {
        chan -= w.multichannel_penalty;
        deductions.push(Deduction {
            label: format!("{}ch surround", input.channels),
            points: w.multichannel_penalty,
        });
    }
    if input.verdict("dual_mono") == DetectorVerdict::Positive {
        chan -= w.dual_mono_penalty;
        deductions.push(Deduction {
            label: "dual mono".into(),
            points: w.dual_mono_penalty,
        });
    }
    if input.verdict("pseudo_stereo") == DetectorVerdict::Positive {
        chan -= w.pseudo_stereo_penalty;
        deductions.push(Deduction {
            label: "pseudo-stereo".into(),
            points: w.pseudo_stereo_penalty,
        });
    }
    if input.verdict("matrix_surround") == DetectorVerdict::Positive {
        chan -= w.matrix_surround_penalty;
        deductions.push(Deduction {
            label: "matrix surround".into(),
            points: w.matrix_surround_penalty,
        });
    }
    if input.verdict("atmos_downmix") == DetectorVerdict::Positive {
        chan -= w.atmos_downmix_penalty;
        deductions.push(Deduction {
            label: "Atmos/spatial mix".into(),
            points: w.atmos_downmix_penalty,
        });
    }
    if input.verdict("channel_imbalance") == DetectorVerdict::Positive {
        chan -= w.imbalance_penalty;
        deductions.push(Deduction {
            label: "channel imbalance".into(),
            points: w.imbalance_penalty,
        });
    }
    let channel_authenticity = safe_bound(chan, 0.0, w.channel_authenticity_max);

    // 6. Resolution bonus (default max 5 — granted ONLY when authentic and not suspected/confirmed lossy or fake 24-bit)
    let authentic_source = mqa_sig != DetectorVerdict::Positive
        && lossy == DetectorVerdict::Negative
        && fake_hires != DetectorVerdict::Positive
        && fake_24 != DetectorVerdict::Positive;
    let eff_bits = input
        .metric("effective_bits")
        .unwrap_or(f64::from(input.bits_per_sample));
    let res_scale = w.resolution_max / 5.0;
    let resolution = if !authentic_source {
        0.0
    } else {
        let mut r: f64 = 2.0 * res_scale; // authentic 16/44.1 baseline
        if input.bits_per_sample >= 24 && eff_bits > 16.0 {
            r += 1.5 * res_scale;
        }
        if input.sample_rate >= 88_200 {
            r += 1.5 * res_scale;
        }
        safe_bound(r, 0.0, w.resolution_max)
    };

    let raw_total =
        source_authenticity + dynamics + mastering_defects + channel_authenticity + resolution;
    let max_possible = w.source_authenticity_max
        + w.dynamics_max
        + w.mastering_defects_max
        + w.channel_authenticity_max
        + w.resolution_max;
    let mut score_unrounded = if max_possible > 0.0 {
        safe_bound(raw_total * 100.0 / max_possible, 0.0, 100.0)
    } else {
        0.0
    };

    let hard_gate = if hard_gates.is_empty() {
        None
    } else {
        score_unrounded = score_unrounded.min(HARD_GATE_SCORE_CAP);
        Some(hard_gates.join(", "))
    };

    // Round BEFORE assigning letter grade so a stored 85.0 is always Grade A.
    let score = (score_unrounded * 10.0).round() / 10.0;

    let grade = if hard_gate.is_some() || score < 40.0 {
        QualityGrade::F
    } else if score >= 85.0 {
        QualityGrade::A
    } else if score >= 70.0 {
        QualityGrade::B
    } else if score >= 55.0 {
        QualityGrade::C
    } else {
        QualityGrade::D
    };

    deductions.sort_by(|a, b| b.points.total_cmp(&a.points));
    let mut parts: Vec<String> = Vec::new();
    if let Some(gate) = &hard_gate {
        parts.push(format!("GATE: {gate}"));
    }
    for d in deductions.iter().take(3) {
        if d.points >= 0.5 {
            parts.push(format!("{} (-{:.0})", d.label, d.points.round()));
        }
    }
    let explanation = if parts.is_empty() {
        "Clean stereo PCM".to_string()
    } else {
        parts.join(", ")
    };

    ScoreResult {
        score,
        grade,
        hard_gate,
        dims: DimensionScores {
            source_authenticity,
            dynamics,
            mastering_defects,
            channel_authenticity,
            resolution,
        },
        deductions,
        explanation,
    }
}

fn gate_severity(gate: &str) -> u8 {
    let first = gate.split(',').next().unwrap_or(gate).trim();
    match first {
        "integrity_error" => 5,
        "dts_bitstream" | "iec61937_bitstream" => 4,
        "polarity_inverted" => 3,
        "silent_channel" => 2,
        "confirmed_lossy" => 1,
        _ => 0,
    }
}

/// Compute album-level aggregate score (median track score) and grade (downgraded to F with
/// the most severe gate hit across the album).
pub fn aggregate_album_score(track_scores: &[ScoreResult]) -> (f64, QualityGrade, Option<String>) {
    if track_scores.is_empty() {
        return (0.0, QualityGrade::F, None);
    }
    let mut vals: Vec<f64> = track_scores.iter().map(|s| s.score).collect();
    vals.sort_by(|a, b| a.total_cmp(b));
    let mid = vals.len() / 2;
    let median_raw = if vals.len() % 2 == 1 {
        vals[mid]
    } else {
        0.5 * (vals[mid - 1] + vals[mid])
    };
    let median = (median_raw * 10.0).round() / 10.0;
    let worst_gate = track_scores
        .iter()
        .filter_map(|s| s.hard_gate.as_deref())
        .max_by_key(|g| gate_severity(g))
        .map(str::to_string);
    let grade = if worst_gate.is_some() || median < 40.0 {
        QualityGrade::F
    } else if median >= 85.0 {
        QualityGrade::A
    } else if median >= 70.0 {
        QualityGrade::B
    } else if median >= 55.0 {
        QualityGrade::C
    } else {
        QualityGrade::D
    };
    (median, grade, worst_gate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dynamic_16_44_outranks_crushed_24_192() {
        let mut m_cd = BTreeMap::new();
        m_cd.insert("dr".into(), 13.0);
        m_cd.insert("effective_bits".into(), 16.0);
        let cd = ScoringInput {
            channels: 2,
            sample_rate: 44_100,
            bits_per_sample: 16,
            metrics: m_cd,
            detections: vec![],
        };

        let mut m_hr = BTreeMap::new();
        m_hr.insert("dr".into(), 6.0);
        m_hr.insert("effective_bits".into(), 24.0);
        let hr = ScoringInput {
            channels: 2,
            sample_rate: 192_000,
            bits_per_sample: 24,
            metrics: m_hr,
            detections: vec![],
        };

        let w = ScoringWeights::default();
        let s_cd = score_track(&cd, &w);
        let s_hr = score_track(&hr, &w);
        assert!(s_cd.score > s_hr.score + 10.0);
        assert_eq!(s_cd.grade, QualityGrade::A);
    }

    #[test]
    fn hard_gate_forces_grade_f_and_caps_score() {
        let mut m = BTreeMap::new();
        m.insert("dr".into(), 14.0);
        let input = ScoringInput {
            channels: 2,
            sample_rate: 44_100,
            bits_per_sample: 16,
            metrics: m,
            detections: vec![DetectionRecord::new(
                "dts_bitstream",
                DetectorVerdict::Positive,
                0.99,
                serde_json::json!({}),
            )],
        };
        let res = score_track(&input, &ScoringWeights::default());
        assert_eq!(res.grade, QualityGrade::F);
        assert!(res.score <= HARD_GATE_SCORE_CAP);
        assert!(res.hard_gate.as_deref().unwrap().contains("dts_bitstream"));
    }

    #[test]
    fn weights_validation_and_zero_clipping_penalty_never_panics() {
        // Partial JSON overrides work via #[serde(default)]
        let w: ScoringWeights = serde_json::from_str(r#"{"clipping_max_penalty": 0.0}"#).unwrap();
        assert!(w.validate().is_ok());

        // Unknown field is rejected
        let bad_key: Result<ScoringWeights, _> = serde_json::from_str(r#"{"mqa_typo": 10.0}"#);
        assert!(bad_key.is_err());

        // Negative weight is rejected
        let neg: ScoringWeights = serde_json::from_str(r#"{"mqa_signal_penalty": -5.0}"#).unwrap();
        assert!(neg.validate().is_err());

        // Scoring clipped track with clipping_max_penalty=0 must not panic!
        let mut m = BTreeMap::new();
        m.insert("dr".into(), 10.0);
        m.insert("clipped_pct".into(), 0.25);
        m.insert("clipped_runs".into(), 50.0);
        let input = ScoringInput {
            channels: 2,
            sample_rate: 44_100,
            bits_per_sample: 16,
            metrics: m,
            detections: vec![DetectionRecord::new(
                "clipping",
                DetectorVerdict::Positive,
                0.95,
                serde_json::json!({}),
            )],
        };
        let res = score_track(&input, &w);
        assert_eq!(res.dims.mastering_defects, w.mastering_defects_max);
    }

    #[test]
    fn missing_dr_does_not_outrank_dr8_and_custom_max_scales_deductions() {
        let def = ScoringWeights::default();
        let no_dr = ScoringInput {
            channels: 2,
            sample_rate: 44_100,
            bits_per_sample: 16,
            metrics: BTreeMap::new(),
            detections: vec![],
        };
        let mut m8 = BTreeMap::new();
        m8.insert("dr".into(), 8.0);
        let dr8 = ScoringInput {
            metrics: m8,
            ..no_dr.clone()
        };
        let s_none = score_track(&no_dr, &def);
        let s_dr8 = score_track(&dr8, &def);
        assert!(
            s_none.dims.dynamics < s_dr8.dims.dynamics,
            "missing DR ({}) must score below DR8 ({})",
            s_none.dims.dynamics,
            s_dr8.dims.dynamics
        );
        assert!(s_none.score < s_dr8.score);

        // Doubling dynamics_max and resolution_max scales sub-deductions and resolution bonus
        let mut m_lim = BTreeMap::new();
        m_lim.insert("dr".into(), 8.0);
        m_lim.insert("limiter_pct_01db".into(), 0.5);
        m_lim.insert("plr".into(), 7.0);
        m_lim.insert("lra".into(), 2.0);
        let limited = ScoringInput {
            channels: 2,
            sample_rate: 96_000,
            bits_per_sample: 24,
            metrics: m_lim,
            detections: vec![],
        };
        let mut doubled = def.clone();
        doubled.dynamics_max = 60.0;
        doubled.resolution_max = 10.0;
        let r_def = score_track(&limited, &def);
        let r_dbl = score_track(&limited, &doubled);
        assert!(
            (r_dbl.dims.dynamics - 2.0 * r_def.dims.dynamics).abs() < 1e-6,
            "dyn def={} dbl={}",
            r_def.dims.dynamics,
            r_dbl.dims.dynamics
        );
        assert!(
            (r_dbl.dims.resolution - 2.0 * r_def.dims.resolution).abs() < 1e-6,
            "res def={} dbl={}",
            r_def.dims.resolution,
            r_dbl.dims.resolution
        );
    }
}
