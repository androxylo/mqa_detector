// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Welch PSD spectral detectors:
//! - Effective bandwidth & fake hi-res (upsampled from 44.1/48 kHz)
//! - Lossy transcode origin (16–19.5 kHz steep cutoff + tag hints)
//! - Ultrasonic DSD / ADC noise shelf (> 36 / 45 kHz)
//! - Unflagged pre-emphasis shelf heuristic
//! - Broadcast / FM processing (15 kHz brick-wall LPF + 19 kHz pilot tone + HF mono collapse + low LRA)
//! - Secondary MQA spectral folding hint (used only to raise Inconclusive if no sync word found)

use std::collections::BTreeMap;
use std::f64::consts::PI;
use std::sync::Arc;

use realfft::num_complex::Complex;
use realfft::{RealFftPlanner, RealToComplex};
use serde_json::json;

use crate::types::{DetectionRecord, DetectorVerdict, FlacHeaderInfo};

pub struct SpectralAnalyzer {
    sample_rate: u32,
    fft_len: usize,
    r2c: Arc<dyn RealToComplex<f64>>,
    hann: Vec<f64>,
    hann_power_norm: f64,
    pending_mid: Vec<f64>,
    pending_side: Vec<f64>,
    fft_time: Vec<f64>,
    fft_spec: Vec<Complex<f64>>,
    fft_scratch: Vec<Complex<f64>>,
    psd_mid_sum: Vec<f64>,
    psd_side_sum: Vec<f64>,
    psd_frames: u64,
}

impl SpectralAnalyzer {
    pub fn new(sample_rate: u32) -> Self {
        let sr = sample_rate.max(8_000);
        let fft_len = if sr >= 176_400 {
            16_384
        } else if sr >= 88_200 {
            8_192
        } else {
            4_096
        };
        let mut planner = RealFftPlanner::<f64>::new();
        let r2c = planner.plan_fft_forward(fft_len);
        let hann: Vec<f64> = (0..fft_len)
            .map(|i| 0.5 * (1.0 - (2.0 * PI * (i as f64) / (fft_len as f64)).cos()))
            .collect();
        let hann_power_norm = hann.iter().map(|w| w * w).sum::<f64>() * (fft_len as f64);

        let bins = fft_len / 2 + 1;
        Self {
            sample_rate: sr,
            fft_len,
            fft_spec: r2c.make_output_vec(),
            fft_scratch: r2c.make_scratch_vec(),
            r2c,
            hann,
            hann_power_norm: hann_power_norm.max(1.0),
            pending_mid: Vec::with_capacity(fft_len * 2),
            pending_side: Vec::with_capacity(fft_len * 2),
            fft_time: vec![0.0; fft_len],
            psd_mid_sum: vec![0.0; bins],
            psd_side_sum: vec![0.0; bins],
            psd_frames: 0,
        }
    }

    pub fn push_stereo(&mut self, left: &[f64], right: &[f64]) {
        let n = left.len().min(right.len());
        self.pending_mid.reserve(n);
        self.pending_side.reserve(n);
        for i in 0..n {
            self.pending_mid.push(0.5 * (left[i] + right[i]));
            self.pending_side.push(0.5 * (left[i] - right[i]));
        }

        let hop = self.fft_len / 2;
        let mut off = 0usize;
        while self.pending_mid.len() - off >= self.fft_len {
            let frame_m = &self.pending_mid[off..off + self.fft_len];
            let frame_s = &self.pending_side[off..off + self.fft_len];

            let mut sq = 0.0;
            for j in 0..self.fft_len {
                let s = frame_m[j];
                sq += s * s + frame_s[j] * frame_s[j];
                self.fft_time[j] = s * self.hann[j];
            }
            let rms_sq = sq / (self.fft_len as f64);
            // Skip digital silence frames (< -70 dBFS)
            if rms_sq > 1e-7 {
                let inv_norm = 2.0 / self.hann_power_norm;
                if self
                    .r2c
                    .process_with_scratch(&mut self.fft_time, &mut self.fft_spec, &mut self.fft_scratch)
                    .is_ok()
                {
                    for (acc, c) in self.psd_mid_sum.iter_mut().zip(self.fft_spec.iter()) {
                        *acc += (c.re * c.re + c.im * c.im) * inv_norm;
                    }
                    // Also compute Side PSD for >12 kHz stereo collapse check (FM/broadcast).
                    for j in 0..self.fft_len {
                        self.fft_time[j] = frame_s[j] * self.hann[j];
                    }
                    if self
                        .r2c
                        .process_with_scratch(&mut self.fft_time, &mut self.fft_spec, &mut self.fft_scratch)
                        .is_ok()
                    {
                        for (acc, c) in self.psd_side_sum.iter_mut().zip(self.fft_spec.iter()) {
                            *acc += (c.re * c.re + c.im * c.im) * inv_norm;
                        }
                    }
                    self.psd_frames += 1;
                }
            }
            off += hop;
        }
        if off > 0 {
            self.pending_mid.drain(..off);
            self.pending_side.drain(..off);
        }
    }

    /// Finalize all spectral detectors; returns `spectral_mqa_hint` for the MQA detector.
    pub fn finalize(
        &self,
        header: &FlacHeaderInfo,
        duration_s: f64,
        lra: Option<f64>,
        metrics: &mut BTreeMap<String, f64>,
        detections: &mut Vec<DetectionRecord>,
    ) -> bool {
        let fs = self.sample_rate as f64;
        let nyq_hz = self.sample_rate / 2;
        let mut effective_bandwidth_hz = nyq_hz;
        let mut spectral_mqa_hint = false;

        let lossy_tag_hint = detect_lossy_tags(header);
        let dsd_tag_hint = detect_dsd_tags(header);
        let orig_rate_below = header
            .first_tag("ORIGINALSAMPLERATE")
            .and_then(|s| s.trim().trim_end_matches("Hz").trim().parse::<u32>().ok())
            .is_some_and(|r| r > 0 && r < self.sample_rate);

        if self.psd_frames < 4 || duration_s < 1.5 {
            metrics.insert("effective_bandwidth_hz".into(), f64::from(effective_bandwidth_hz));
            detections.push(DetectionRecord::new(
                "fake_hires",
                DetectorVerdict::Inconclusive,
                0.3,
                json!({ "reason": "track too short or silent" }),
            ));
            detections.push(DetectionRecord::new(
                "lossy_origin",
                if lossy_tag_hint.is_some() {
                    DetectorVerdict::Inconclusive
                } else {
                    DetectorVerdict::Inconclusive
                },
                0.3,
                json!({ "tag_hint": lossy_tag_hint }),
            ));
            detections.push(DetectionRecord::new(
                "dsd_ultrasonic",
                DetectorVerdict::Negative,
                0.5,
                json!({}),
            ));
            detections.push(DetectionRecord::new(
                "pre_emphasis",
                if header.cuesheet_pre_emphasis {
                    DetectorVerdict::Positive
                } else {
                    DetectorVerdict::Negative
                },
                if header.cuesheet_pre_emphasis { 0.95 } else { 0.5 },
                json!({ "cuesheet_flag": header.cuesheet_pre_emphasis }),
            ));
            detections.push(DetectionRecord::new(
                "broadcast_processed",
                DetectorVerdict::Inconclusive,
                0.3,
                json!({}),
            ));
            return false;
        }

        let inv_frames = 1.0 / (self.psd_frames as f64);
        let bin_hz = fs / (self.fft_len as f64);
        let band_db = |psd: &[f64], f_lo: f64, f_hi: f64| -> f64 {
            let lo = ((f_lo / bin_hz).floor() as usize).clamp(1, psd.len() - 1);
            let hi = ((f_hi / bin_hz).ceil() as usize).clamp(lo, psd.len() - 1);
            let mut sum = 0.0;
            for &p in &psd[lo..=hi] {
                sum += p * inv_frames;
            }
            let mean = sum / ((hi - lo + 1) as f64);
            10.0 * mean.max(1e-24).log10()
        };

        let ref_mid_db = band_db(&self.psd_mid_sum, 1_000.0, 10_000.0);

        // 1. Fake hi-res & DSD ultrasonic (>= 88.2 kHz)
        let (fake_hires_verdict, fake_hires_detail);
        let (dsd_verdict, dsd_detail);
        if self.sample_rate >= 88_200 {
            let pre_cliff_db = band_db(&self.psd_mid_sum, 12_000.0, 18_500.0);
            let edge_lo_db = band_db(&self.psd_mid_sum, 19_000.0, 20_500.0);
            let above_25k_db = band_db(&self.psd_mid_sum, 25_500.0, (0.46 * fs).min(44_000.0));
            let cliff_drop = edge_lo_db - above_25k_db;
            let rel_above_25k = ref_mid_db - above_25k_db;
            let has_hf_music = (pre_cliff_db - ref_mid_db) > -42.0;

            let drop_thresh = if orig_rate_below { 22.0 } else { 30.0 };
            let floor_thresh = if orig_rate_below { 45.0 } else { 55.0 };

            if has_hf_music && cliff_drop >= drop_thresh && rel_above_25k >= floor_thresh {
                let f_eff = if self.sample_rate % 44_100 == 0 {
                    22_050
                } else {
                    24_000
                };
                effective_bandwidth_hz = f_eff;
                fake_hires_verdict = DetectorVerdict::Positive;
            } else if rel_above_25k < 42.0 {
                fake_hires_verdict = DetectorVerdict::Negative;
            } else {
                fake_hires_verdict = DetectorVerdict::Inconclusive;
            }
            fake_hires_detail = json!({
                "cliff_drop_db": cliff_drop,
                "rel_above_25k_db": rel_above_25k,
                "effective_bandwidth_hz": effective_bandwidth_hz,
            });

            // OQ-37 Ultrasonic ADC/DSD noise shelf
            let (lo_b, hi_b) = if self.sample_rate >= 176_400 {
                (
                    band_db(&self.psd_mid_sum, 22_000.0, 36_000.0),
                    band_db(&self.psd_mid_sum, 45_000.0, (0.48 * fs).max(50_000.0)),
                )
            } else {
                (
                    band_db(&self.psd_mid_sum, 20_000.0, 30_000.0),
                    band_db(&self.psd_mid_sum, 36_000.0, 0.48 * fs),
                )
            };
            let rise_db = hi_b - lo_b;
            metrics.insert("ultrasonic_rise_db".into(), rise_db);
            metrics.insert("ultrasonic_level_dbfs".into(), hi_b);
            let rise_thresh = if dsd_tag_hint { 3.0 } else { 6.0 };
            dsd_verdict = if rise_db >= rise_thresh && hi_b > -95.0 {
                DetectorVerdict::Positive
            } else {
                DetectorVerdict::Negative
            };
            dsd_detail = json!({
                "rise_db": rise_db,
                "level_dbfs": hi_b,
                "dsd_tag_hint": dsd_tag_hint,
            });
        } else {
            fake_hires_verdict = DetectorVerdict::Negative;
            fake_hires_detail = json!({ "sample_rate": self.sample_rate });
            dsd_verdict = DetectorVerdict::Negative;
            dsd_detail = json!({ "sample_rate": self.sample_rate });
        }

        detections.push(DetectionRecord::new(
            "fake_hires",
            fake_hires_verdict,
            if fake_hires_verdict == DetectorVerdict::Positive { 0.90 } else { 0.85 },
            fake_hires_detail,
        ));
        detections.push(DetectionRecord::new(
            "dsd_ultrasonic",
            dsd_verdict,
            0.85,
            dsd_detail,
        ));

        // 2. Lossy origin cutoff (16 kHz / 19 kHz shelf) — applicable to 44.1/48 kHz and also catches low-passed hi-res
        let pre_15k = band_db(&self.psd_mid_sum, 10_000.0, 14_800.0);
        let band_16_18 = band_db(&self.psd_mid_sum, 16_200.0, 18_500.0);
        let hi_19_21 = band_db(&self.psd_mid_sum, 19_600.0, (nyq_hz as f64 - 400.0).max(20_000.0));
        let has_upper_mid = (pre_15k - ref_mid_db) > -42.0;
        let drop_16k = pre_15k - band_16_18;
        let drop_19k = pre_15k - hi_19_21;

        let (lossy_verdict, lossy_conf, cutoff_est) = if has_upper_mid && drop_16k >= 38.0 && (ref_mid_db - band_16_18) >= 52.0 {
            effective_bandwidth_hz = effective_bandwidth_hz.min(16_000);
            (DetectorVerdict::Positive, 0.92, Some(16_000))
        } else if has_upper_mid && drop_19k >= 35.0 && (ref_mid_db - hi_19_21) >= 50.0 {
            effective_bandwidth_hz = effective_bandwidth_hz.min(19_500);
            if lossy_tag_hint.is_some() {
                (DetectorVerdict::Positive, 0.90, Some(19_500))
            } else {
                (DetectorVerdict::Inconclusive, 0.65, Some(19_500))
            }
        } else if lossy_tag_hint.is_some() {
            (DetectorVerdict::Inconclusive, 0.55, None)
        } else {
            (DetectorVerdict::Negative, 0.90, None)
        };

        detections.push(DetectionRecord::new(
            "lossy_origin",
            lossy_verdict,
            lossy_conf,
            json!({
                "drop_16k_db": drop_16k,
                "drop_19k_db": drop_19k,
                "cutoff_hz": cutoff_est,
                "tag_hint": lossy_tag_hint,
            }),
        ));

        // 3. Pre-emphasis shelf (report-only / soft defect if unflagged)
        let low_mid = band_db(&self.psd_mid_sum, 1_000.0, 4_000.0);
        let upper = band_db(&self.psd_mid_sum, 8_000.0, 18_000.0);
        let shelf_diff = upper - low_mid;
        let shelf_suspected = self.sample_rate <= 48_000 && shelf_diff > -2.5 && low_mid > -60.0;
        let pre_verdict = if header.cuesheet_pre_emphasis || shelf_suspected {
            DetectorVerdict::Positive
        } else {
            DetectorVerdict::Negative
        };
        detections.push(DetectionRecord::new(
            "pre_emphasis",
            pre_verdict,
            if header.cuesheet_pre_emphasis { 0.98 } else { 0.65 },
            json!({
                "cuesheet_flag": header.cuesheet_pre_emphasis,
                "shelf_8_18k_vs_1_4k_db": shelf_diff,
                "shelf_suspected": shelf_suspected,
            }),
        ));

        // 4. Broadcast / FM processing: 15 kHz LPF + 19 kHz pilot tone + HF mono collapse + low LRA
        let band_10_14 = band_db(&self.psd_mid_sum, 10_000.0, 14_200.0);
        let band_15_18 = band_db(&self.psd_mid_sum, 15_600.0, 18_200.0);
        let lpf_15k_drop = band_10_14 - band_15_18;
        let has_15k_lpf = (band_10_14 - ref_mid_db) > -40.0 && lpf_15k_drop >= 24.0;

        let pilot_19k = band_db(&self.psd_mid_sum, 18_920.0, 19_080.0);
        let pilot_adj = 0.5
            * (band_db(&self.psd_mid_sum, 18_200.0, 18_700.0)
                + band_db(&self.psd_mid_sum, 19_300.0, 19_800.0));
        let pilot_prominence_db = pilot_19k - pilot_adj;
        let has_19k_pilot = pilot_prominence_db >= 14.0 && pilot_19k > -85.0;

        let hf_mid = band_db(&self.psd_mid_sum, 12_000.0, 15_000.0);
        let hf_side = band_db(&self.psd_side_sum, 12_000.0, 15_000.0);
        let hf_side_mid_db = hf_side - hf_mid;
        let has_hf_mono = hf_side_mid_db < -20.0;
        let has_low_lra = lra.is_some_and(|v| v < 4.0);

        let mut bc_score = 0u32;
        if has_19k_pilot {
            bc_score += 2;
        }
        if has_15k_lpf {
            bc_score += 2;
        }
        if has_hf_mono {
            bc_score += 1;
        }
        if has_low_lra {
            bc_score += 1;
        }

        let (bc_verdict, bc_conf) = if has_19k_pilot && has_15k_lpf {
            (DetectorVerdict::Positive, 0.94)
        } else if bc_score >= 4 {
            (DetectorVerdict::Positive, 0.78)
        } else if has_19k_pilot || bc_score == 3 {
            (DetectorVerdict::Inconclusive, 0.55)
        } else {
            (DetectorVerdict::Negative, 0.92)
        };

        metrics.insert("pilot_19k_prominence_db".into(), pilot_prominence_db);
        metrics.insert("lpf_15k_drop_db".into(), lpf_15k_drop);
        metrics.insert("effective_bandwidth_hz".into(), f64::from(effective_bandwidth_hz));

        detections.push(DetectionRecord::new(
            "broadcast_processed",
            bc_verdict,
            bc_conf,
            json!({
                "has_15k_lpf": has_15k_lpf,
                "lpf_15k_drop_db": lpf_15k_drop,
                "has_19k_pilot": has_19k_pilot,
                "pilot_19k_prominence_db": pilot_prominence_db,
                "hf_side_mid_db": hf_side_mid_db,
                "low_lra": has_low_lra,
            }),
        ));

        // 5. Secondary MQA folded-noise spectral hint for 44.1/48 kHz
        if matches!(self.sample_rate, 44_100 | 48_000) {
            let b_14_17 = band_db(&self.psd_mid_sum, 14_000.0, 17_000.0);
            let b_19_22 = band_db(&self.psd_mid_sum, 19_000.0, (nyq_hz as f64 - 400.0).max(20_000.0));
            // Flat or rising noise shelf in top octave when music is rolling off.
            if b_19_22 > b_14_17 + 3.0 && b_19_22 > -82.0 && b_19_22 < -42.0 {
                spectral_mqa_hint = true;
            }
        }

        spectral_mqa_hint
    }
}

fn detect_lossy_tags(header: &FlacHeaderInfo) -> Option<String> {
    for (k, v) in &header.tags {
        if matches!(k.as_str(), "ENCODER" | "COMMENT" | "DESCRIPTION" | "SOURCE") {
            let vu = v.to_ascii_uppercase();
            for pat in ["LAME", "MP3", "AAC", "FDK-AAC", "OPUS", "VORBIS", "M4A", "FRAUNHOFER"] {
                if vu.contains(pat) {
                    return Some(format!("{k}={v}"));
                }
            }
        }
    }
    None
}

fn detect_dsd_tags(header: &FlacHeaderInfo) -> bool {
    header.tags.iter().any(|(k, v)| {
        let vu = v.to_ascii_uppercase();
        (k == "MEDIA" && vu.contains("SACD"))
            || (matches!(k.as_str(), "ENCODER" | "COMMENT" | "SOURCE") && (vu.contains("DSD") || vu.contains("SACD")))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_broadcast_15k_lpf_and_19k_pilot() {
        let fs = 44_100u32;
        let n = fs as usize * 3;
        let mut sig = vec![0.0; n];
        // Broadband multi-tone content up to 13.5 kHz + strong 19 kHz pilot tone, nothing in 15.6..18.2 kHz
        for i in 0..n {
            let t = i as f64 / fs as f64;
            let mut v = 0.0;
            for f in [500.0, 1500.0, 4000.0, 8000.0, 11_000.0, 13_000.0] {
                v += 0.12 * (2.0 * PI * f * t).sin();
            }
            v += 0.04 * (2.0 * PI * 19_000.0 * t).sin();
            sig[i] = v;
        }
        let mut sa = SpectralAnalyzer::new(fs);
        sa.push_stereo(&sig, &sig);
        let mut m = BTreeMap::new();
        let mut d = Vec::new();
        sa.finalize(&FlacHeaderInfo::default(), 3.0, Some(3.0), &mut m, &mut d);
        let bc = d.iter().find(|x| x.detector == "broadcast_processed").unwrap();
        assert_eq!(bc.verdict, DetectorVerdict::Positive);
        assert_eq!(bc.detail["has_19k_pilot"], true);
        assert_eq!(bc.detail["has_15k_lpf"], true);
    }

    #[test]
    fn detects_fake_hires_96k_cliff() {
        let fs = 96_000u32;
        let n = fs as usize * 3;
        let mut sig = vec![0.0; n];
        // Tones up to 20 kHz, completely silent above 25 kHz (simulating 44.1 -> 96 upsample)
        for i in 0..n {
            let t = i as f64 / fs as f64;
            sig[i] = 0.2 * (2.0 * PI * 2_000.0 * t).sin()
                + 0.15 * (2.0 * PI * 15_000.0 * t).sin()
                + 0.12 * (2.0 * PI * 19_800.0 * t).sin();
        }
        let mut sa = SpectralAnalyzer::new(fs);
        sa.push_stereo(&sig, &sig);
        let mut m = BTreeMap::new();
        let mut d = Vec::new();
        sa.finalize(&FlacHeaderInfo::default(), 3.0, Some(8.0), &mut m, &mut d);
        let fh = d.iter().find(|x| x.detector == "fake_hires").unwrap();
        assert_eq!(fh.verdict, DetectorVerdict::Positive);
    }
}
