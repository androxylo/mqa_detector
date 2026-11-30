// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Two-tier quality ranking engine:
//! 1. **Hard gates** (immediate Grade F: integrity errors, DTS/IEC 61937 bitstream in PCM,
//!    polarity-inverted channel, silent channel, confirmed lossy transcode).
//! 2. **Weighted 0..100 score** across five configurable dimensions:
//!    - Source authenticity (30)
//!    - Dynamics (30)
//!    - Mastering defects (20)
//!    - Channel authenticity (15)
//!    - Resolution bonus (5 — granted only when authentic)
//!
//! Design invariant: Resolution (max 5 pts) can never outweigh dynamics (30) or authenticity (30).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::types::{DetectionRecord, DetectorVerdict, QualityGrade};

/// Configurable scoring weights & penalties (loadable from JSON via `--weights`).
#[derive(Debug, Clone, Serialize, Deserialize)]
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

            dual_mono_penalty: 6.0,
            pseudo_stereo_penalty: 7.0,
            matrix_surround_penalty: 6.0,
            atmos_downmix_penalty: 6.0,
            multichannel_penalty: 5.0,
            imbalance_penalty: 6.0,
        }
    }
}

/// Per-dimension score breakdown stored in SQLite `scores.dims_json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DimensionScores {
    pub source_authenticity: f64,
    pub dynamics: f64,
    pub mastering_defects: f64,
    pub channel_authenticity: f64,
    pub resolution: f64,
}

/// Single deduction item used to build human-readable explanations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Deduction {
    pub label: String,
    pub points: f64,
}

/// Complete scoring output for a single file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoreResult {
    pub score: f64,
    pub grade: QualityGrade,
    pub hard_gate: Option<String>,
    pub dims: DimensionScores,
    pub deductions: Vec<Deduction>,
    /// Concise top-3 deductions summary (e.g. `"MQA signal (-20), DR5 (-21), clipping (-8)"`).
    pub explanation: String,
}

/// Lightweight input view so `mqd-db` rows can be re-scored in milliseconds without re-decoding.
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

    // 1. Hard gates -> immediate Grade F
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
    if lossy == DetectorVerdict::Positive {
        auth = 0.0;
        deductions.push(Deduction {
            label: "lossy transcode".into(),
            points: w.source_authenticity_max,
        });
    } else if lossy == DetectorVerdict::Inconclusive {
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
            label: if pe { "HDCD (peak extend)" } else { "HDCD undecoded" }.into(),
            points: pen,
        });
    }
    let source_authenticity = auth.clamp(0.0, w.source_authenticity_max);

    // 3. Dynamics (default 30) — piecewise-linear DR curve saturating at DR 14
    let dr = input.metric("dr");
    let limiter_01 = input.metric("limiter_pct_01db").unwrap_or(0.0);
    let dynamics = if let Some(dr_val) = dr {
        // DR >= 14 -> 100%, DR 10 -> 78%, DR 7 -> 45%, DR 4 -> 12%, DR <= 2 -> 0%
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
            pts -= 2.0;
        }
        let clamped = pts.clamp(0.0, w.dynamics_max);
        let lost = w.dynamics_max - clamped;
        if lost >= 3.0 {
            deductions.push(Deduction {
                label: format!("DR{:.0}", dr_val.round()),
                points: lost,
            });
        }
        clamped
    } else {
        w.dynamics_max * 0.75
    };

    // 4. Mastering defects (default 20)
    let mut master = w.mastering_defects_max;
    let clipped_pct = input.metric("clipped_pct").unwrap_or(0.0);
    let clipped_runs = input.metric("clipped_runs").unwrap_or(0.0);
    if input.verdict("clipping") == DetectorVerdict::Positive {
        let pct_pen = clipped_pct * 35.0; // 0.1% -> 3.5 pts, 0.3%+ -> 10 pts
        let run_pen = (clipped_runs / 25.0).min(6.0);
        let clip_pen = pct_pen.max(run_pen).clamp(2.0, w.clipping_max_penalty);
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
    let mastering_defects = master.clamp(0.0, w.mastering_defects_max);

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
    let channel_authenticity = chan.clamp(0.0, w.channel_authenticity_max);

    // 6. Resolution bonus (default max 5 — granted ONLY when authentic)
    let authentic_source = mqa_sig != DetectorVerdict::Positive
        && lossy != DetectorVerdict::Positive
        && fake_hires != DetectorVerdict::Positive;
    let eff_bits = input.metric("effective_bits").unwrap_or(f64::from(input.bits_per_sample));
    let resolution = if !authentic_source {
        0.0
    } else {
        let mut r: f64 = 2.0; // authentic 16/44.1 baseline
        if input.bits_per_sample >= 24 && fake_24 != DetectorVerdict::Positive && eff_bits > 16.0 {
            r += 1.5;
        }
        if input.sample_rate >= 88_200 {
            r += 1.5;
        }
        r.clamp(0.0, w.resolution_max)
    };

    let raw_total =
        source_authenticity + dynamics + mastering_defects + channel_authenticity + resolution;
    let max_possible = w.source_authenticity_max
        + w.dynamics_max
        + w.mastering_defects_max
        + w.channel_authenticity_max
        + w.resolution_max;
    let score = if max_possible > 0.0 {
        (raw_total * 100.0 / max_possible).clamp(0.0, 100.0)
    } else {
        0.0
    };

    let hard_gate = if hard_gates.is_empty() {
        None
    } else {
        Some(hard_gates.join(", "))
    };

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
        score: (score * 10.0).round() / 10.0,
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

/// Compute album-level aggregate score (median track score) and grade (downgraded to F if any track hits a hard gate).
pub fn aggregate_album_score(track_scores: &[ScoreResult]) -> (f64, QualityGrade, Option<String>) {
    if track_scores.is_empty() {
        return (0.0, QualityGrade::F, None);
    }
    let mut vals: Vec<f64> = track_scores.iter().map(|s| s.score).collect();
    vals.sort_by(|a, b| a.total_cmp(b));
    let mid = vals.len() / 2;
    let median = if vals.len() % 2 == 1 {
        vals[mid]
    } else {
        0.5 * (vals[mid - 1] + vals[mid])
    };
    let worst_gate = track_scores
        .iter()
        .find_map(|s| s.hard_gate.clone());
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
    ((median * 10.0).round() / 10.0, grade, worst_gate)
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
        assert!(
            s_cd.score > s_hr.score + 10.0,
            "16/44 DR13 ({}) must clearly outrank 24/192 DR6 ({})",
            s_cd.score,
            s_hr.score
        );
        assert_eq!(s_cd.grade, QualityGrade::A);
    }

    #[test]
    fn hard_gate_forces_grade_f() {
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
        assert!(res.hard_gate.as_deref().unwrap().contains("dts_bitstream"));
    }
}
