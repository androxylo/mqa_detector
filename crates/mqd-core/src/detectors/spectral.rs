// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Welch PSD spectral detectors (calibrated for M17–M22):
//! - Effective bandwidth & fake hi-res (narrow adjacent bands around 22.05/24 kHz AND 44.1/48 kHz)
//! - Lossy origin cutoff (measured local cliff steepness, Nyquist-safe for <= 32 kHz)
//! - Ultrasonic DSD / ADC noise shelf (> 36 / 45 kHz)
//! - Pre-emphasis (Positive on CUESHEET flag; spectral shelf alone reports Inconclusive)
//! - Broadcast / FM processing (15 kHz LPF + max-bin 19 kHz pilot + HF mono only for true stereo;
//!   capped at Inconclusive without 19 kHz pilot when lossy_origin is Positive)

use std::collections::BTreeMap;
use std::f64::consts::PI;
use std::sync::Arc;

use realfft::num_complex::Complex;
use realfft::{RealFftPlanner, RealToComplex};
use serde_json::json;

use crate::types::{DetectionRecord, DetectorVerdict, FlacHeaderInfo};

pub struct SpectralAnalyzer {
    sample_rate: u32,
    is_mono: bool,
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
    pub fn new(sample_rate: u32, is_mono: bool) -> Self {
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
            is_mono,
            fft_len,
            fft_spec: r2c.make_output_vec(),
            fft_scratch: r2c.make_scratch_vec(),
            r2c,
            hann,
            hann_power_norm: hann_power_norm.max(1.0),
            pending_mid: Vec::with_capacity(fft_len * 2),
            pending_side: Vec::with_capacity(if is_mono { 0 } else { fft_len * 2 }),
            fft_time: vec![0.0; fft_len],
            psd_mid_sum: vec![0.0; bins],
            psd_side_sum: vec![0.0; if is_mono { 0 } else { bins }],
            psd_frames: 0,
        }
    }

    pub fn push_stereo(&mut self, left: &[f64], right: &[f64]) {
        let n = left.len().min(right.len());
        self.pending_mid.reserve(n);
        if self.is_mono {
            self.pending_mid.extend_from_slice(&left[..n]);
        } else {
            self.pending_side.reserve(n);
            for i in 0..n {
                self.pending_mid.push(0.5 * (left[i] + right[i]));
                self.pending_side.push(0.5 * (left[i] - right[i]));
            }
        }

        let hop = self.fft_len / 2;
        let mut off = 0usize;
        while self.pending_mid.len() - off >= self.fft_len {
            let frame_m = &self.pending_mid[off..off + self.fft_len];
            let mut sq = 0.0;
            for j in 0..self.fft_len {
                let s = frame_m[j];
                sq += s * s;
                if !self.is_mono {
                    let sd = self.pending_side[off + j];
                    sq += sd * sd;
                }
                self.fft_time[j] = s * self.hann[j];
            }
            let rms_sq = sq / (self.fft_len as f64);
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
                    if !self.is_mono {
                        let frame_s = &self.pending_side[off..off + self.fft_len];
                        for j in 0..self.fft_len {
                            self.fft_time[j] = frame_s[j] * self.hann[j];
                        }
                        if self
                            .r2c
                            .process_with_scratch(
                                &mut self.fft_time,
                                &mut self.fft_spec,
                                &mut self.fft_scratch,
                            )
                            .is_ok()
                        {
                            for (acc, c) in
                                self.psd_side_sum.iter_mut().zip(self.fft_spec.iter())
                            {
                                *acc += (c.re * c.re + c.im * c.im) * inv_norm;
                            }
                        }
                    }
                    self.psd_frames += 1;
                }
            }
            off += hop;
        }
        if off > 0 {
            self.pending_mid.drain(..off);
            if !self.is_mono {
                self.pending_side.drain(..off);
            }
        }
    }

    /// Finalize all spectral detectors; returns `spectral_mqa_hint` for the MQA detector.
    pub fn finalize(
        &self,
        header: &FlacHeaderInfo,
        duration_s: f64,
        lra: Option<f64>,
        is_dual_mono: bool,
        metrics: &mut BTreeMap<String, f64>,
        detections: &mut Vec<DetectionRecord>,
    ) -> bool {
        let fs = self.sample_rate as f64;
        let nyq_hz = self.sample_rate / 2;
        let nyq_f = fs * 0.5;
        let mut effective_bandwidth_hz = nyq_hz;
        let mut spectral_mqa_hint = false;

        let lossy_tag_hint = detect_lossy_tags(header);
        let dsd_tag_hint = detect_dsd_tags(header);
        let orig_rate_below = header
            .first_tag("ORIGINALSAMPLERATE")
            .and_then(|s| crate::detectors::mqa::parse_sample_rate_tag(&s.to_ascii_uppercase()))
            .is_some_and(|r| r > 0 && r < self.sample_rate);

        if self.psd_frames < 4 || duration_s < 1.5 {
            metrics.insert(
                "effective_bandwidth_hz".into(),
                f64::from(effective_bandwidth_hz),
            );
            detections.push(DetectionRecord::new(
                "fake_hires",
                DetectorVerdict::Inconclusive,
                0.3,
                json!({ "reason": "track too short or silent" }),
            ));
            detections.push(DetectionRecord::new(
                "lossy_origin",
                DetectorVerdict::Inconclusive,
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
                if header.cuesheet_pre_emphasis {
                    0.95
                } else {
                    0.5
                },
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

        // M18: Nyquist-safe band average — returns `None` when band exceeds 0.96*Nyquist!
        let band_db = |psd: &[f64], f_lo: f64, f_hi: f64| -> Option<f64> {
            if psd.is_empty() || f_lo >= f_hi || f_hi > nyq_f * 0.97 {
                return None;
            }
            let lo = ((f_lo / bin_hz).floor() as usize).clamp(1, psd.len() - 1);
            let hi = ((f_hi / bin_hz).ceil() as usize).clamp(lo, psd.len() - 1);
            let mut sum = 0.0;
            for &p in &psd[lo..=hi] {
                sum += p * inv_frames;
            }
            let mean = sum / ((hi - lo + 1) as f64);
            Some(10.0 * mean.max(1e-24).log10())
        };

        // Narrowband peak bin power (used for 19 kHz pilot tone to avoid 15-bin dilution)
        let band_max_db = |psd: &[f64], f_lo: f64, f_hi: f64| -> Option<f64> {
            if psd.is_empty() || f_lo >= f_hi || f_hi > nyq_f * 0.97 {
                return None;
            }
            let lo = ((f_lo / bin_hz).floor() as usize).clamp(1, psd.len() - 1);
            let hi = ((f_hi / bin_hz).ceil() as usize).clamp(lo, psd.len() - 1);
            let mut mx = 0.0_f64;
            for &p in &psd[lo..=hi] {
                mx = mx.max(p * inv_frames);
            }
            Some(10.0 * mx.max(1e-24).log10())
        };

        let ref_mid_db = band_db(&self.psd_mid_sum, 1_000.0, 10_000.0_f64.min(nyq_f * 0.8))
            .unwrap_or(-60.0);

        // 1. Fake hi-res (M22: narrow adjacent bands around 22.05/24 kHz AND 44.1/48 kHz for 4x)
        let (fake_hires_verdict, fake_hires_detail);
        let (dsd_verdict, dsd_detail);
        if self.sample_rate >= 88_200 {
            let is_44_family = self.sample_rate % 44_100 == 0;
            let (pre_lo, pre_hi, post_lo, post_hi, f_eff_1x) = if is_44_family {
                (19_000.0, 21_200.0, 22_800.0, 26_500.0, 22_050u32)
            } else {
                (19_500.0, 22_800.0, 24_800.0, 29_000.0, 24_000u32)
            };
            let pre_cliff_db = band_db(&self.psd_mid_sum, 12_000.0, 18_500.0).unwrap_or(-144.0);
            let edge_lo_db = band_db(&self.psd_mid_sum, pre_lo, pre_hi).unwrap_or(-144.0);
            let edge_hi_db = band_db(&self.psd_mid_sum, post_lo, post_hi).unwrap_or(-144.0);
            let above_25k_db =
                band_db(&self.psd_mid_sum, 25_500.0, (0.46 * fs).min(44_000.0)).unwrap_or(-144.0);

            let cliff_drop_1x = edge_lo_db - edge_hi_db;
            let rel_above_25k = ref_mid_db - above_25k_db;
            let has_hf_music = (pre_cliff_db - ref_mid_db) > -42.0 && (edge_lo_db - ref_mid_db) > -52.0;

            let drop_thresh = if orig_rate_below { 20.0 } else { 28.0 };
            let floor_thresh = if orig_rate_below { 45.0 } else { 55.0 };

            // Also check 2x -> 4x upsampling cliff around 44.1 / 48 kHz for >= 176.4 kHz files
            let mut upsampled_2x = false;
            let mut cliff_drop_2x = 0.0;
            if self.sample_rate >= 176_400 {
                let (p2_lo, p2_hi, q2_lo, q2_hi) = if is_44_family {
                    (36_000.0, 42_000.0, 46_000.0, 56_000.0)
                } else {
                    (38_000.0, 45_500.0, 50_000.0, 62_000.0)
                };
                if let (Some(b_pre), Some(b_post)) = (
                    band_db(&self.psd_mid_sum, p2_lo, p2_hi),
                    band_db(&self.psd_mid_sum, q2_lo, q2_hi),
                ) {
                    cliff_drop_2x = b_pre - b_post;
                    if (b_pre - ref_mid_db) > -55.0 && cliff_drop_2x >= 28.0 && (ref_mid_db - b_post) >= 58.0 {
                        upsampled_2x = true;
                    }
                }
            }

            if has_hf_music && cliff_drop_1x >= drop_thresh && rel_above_25k >= floor_thresh {
                effective_bandwidth_hz = f_eff_1x;
                fake_hires_verdict = DetectorVerdict::Positive;
            } else if upsampled_2x {
                effective_bandwidth_hz = if is_44_family { 44_100 } else { 48_000 };
                fake_hires_verdict = DetectorVerdict::Positive;
            } else if rel_above_25k < 42.0 {
                fake_hires_verdict = DetectorVerdict::Negative;
            } else {
                fake_hires_verdict = DetectorVerdict::Inconclusive;
            }
            fake_hires_detail = json!({
                "cliff_drop_1x_db": cliff_drop_1x,
                "cliff_drop_2x_db": cliff_drop_2x,
                "rel_above_25k_db": rel_above_25k,
                "effective_bandwidth_hz": effective_bandwidth_hz,
            });

            // OQ-37 Ultrasonic ADC/DSD noise shelf
            let (lo_b, hi_b) = if self.sample_rate >= 176_400 {
                (
                    band_db(&self.psd_mid_sum, 22_000.0, 36_000.0).unwrap_or(-144.0),
                    band_db(&self.psd_mid_sum, 45_000.0, (0.48 * fs).max(50_000.0)).unwrap_or(-144.0),
                )
            } else {
                (
                    band_db(&self.psd_mid_sum, 20_000.0, 30_000.0).unwrap_or(-144.0),
                    band_db(&self.psd_mid_sum, 36_000.0, 0.48 * fs).unwrap_or(-144.0),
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
            if fake_hires_verdict == DetectorVerdict::Positive {
                0.90
            } else {
                0.85
            },
            fake_hires_detail,
        ));
        detections.push(DetectionRecord::new(
            "dsd_ultrasonic",
            dsd_verdict,
            0.85,
            dsd_detail,
        ));

        // 2. Lossy origin cutoff (M18 + M19: Nyquist-safe local adjacent-band cliff steepness)
        let (lossy_verdict, lossy_conf, cutoff_est, max_steepness_db) = if self.sample_rate < 40_000 {
            // Low sample rate (<= 32 kHz): cannot evaluate 16–20 kHz lossy cutoffs against Nyquist
            (
                if lossy_tag_hint.is_some() {
                    DetectorVerdict::Inconclusive
                } else {
                    DetectorVerdict::Negative
                },
                0.50,
                None,
                0.0,
            )
        } else {
            // Scan candidate brick-wall MP3/AAC cutoffs (15.5, 16.0, 17.0, 18.0, 19.0, 19.5 kHz)
            // using narrow adjacent bands (800 Hz below vs 1000 Hz above) to distinguish true
            // codec brickwalls from naturally dark analog recordings.
            let candidates: &[(f64, u32)] = &[
                (15_500.0, 15_500),
                (16_000.0, 16_000),
                (17_000.0, 17_000),
                (18_000.0, 18_000),
                (19_000.0, 19_000),
                (19_500.0, 19_500),
            ];
            let mut best_cliff: Option<(u32, f64, f64)> = None; // (cutoff_hz, steepness_db, floor_below_mid)
            for &(fc, label_hz) in candidates {
                let Some(below) = band_db(&self.psd_mid_sum, fc - 1_000.0, fc - 200.0) else {
                    continue;
                };
                let Some(above) = band_db(&self.psd_mid_sum, fc + 300.0, fc + 1_500.0) else {
                    continue;
                };
                // Also ensure spectrum stays dead above the shelf up near Nyquist
                let hi_end = (nyq_f - 600.0).min(21_400.0);
                let upper_floor = band_db(&self.psd_mid_sum, fc + 400.0, hi_end).unwrap_or(above);
                let steep = below - above;
                let floor_rel = ref_mid_db - upper_floor;
                let has_below_music = (below - ref_mid_db) > -44.0;
                if has_below_music && steep >= 24.0 && floor_rel >= 48.0 {
                    if best_cliff.is_none_or(|(_, s, _)| steep > s) {
                        best_cliff = Some((label_hz, steep, floor_rel));
                    }
                }
            }

            if let Some((fc_hz, steep, floor_rel)) = best_cliff {
                effective_bandwidth_hz = effective_bandwidth_hz.min(fc_hz);
                if (fc_hz <= 17_000 && steep >= 30.0 && floor_rel >= 54.0)
                    || (lossy_tag_hint.is_some() && steep >= 24.0)
                {
                    (DetectorVerdict::Positive, 0.92, Some(fc_hz), steep)
                } else {
                    (DetectorVerdict::Inconclusive, 0.65, Some(fc_hz), steep)
                }
            } else if lossy_tag_hint.is_some() {
                (DetectorVerdict::Inconclusive, 0.55, None, 0.0)
            } else {
                (DetectorVerdict::Negative, 0.90, None, 0.0)
            }
        };

        detections.push(DetectionRecord::new(
            "lossy_origin",
            lossy_verdict,
            lossy_conf,
            json!({
                "cutoff_hz": cutoff_est,
                "cliff_steepness_db": max_steepness_db,
                "tag_hint": lossy_tag_hint,
            }),
        ));

        // 3. Pre-emphasis (M21: CUESHEET flag -> Positive; spectral shelf alone -> Inconclusive only)
        let shelf_diff = match (
            band_db(&self.psd_mid_sum, 1_000.0, 4_000.0),
            band_db(&self.psd_mid_sum, 8_000.0, 18_000.0),
        ) {
            (Some(lm), Some(up)) if lm > -60.0 => Some(up - lm),
            _ => None,
        };
        let shelf_suspected =
            self.sample_rate <= 48_000 && shelf_diff.is_some_and(|d| d > -2.5);
        let pre_verdict = if header.cuesheet_pre_emphasis {
            DetectorVerdict::Positive
        } else if shelf_suspected {
            DetectorVerdict::Inconclusive
        } else {
            DetectorVerdict::Negative
        };
        detections.push(DetectionRecord::new(
            "pre_emphasis",
            pre_verdict,
            if header.cuesheet_pre_emphasis {
                0.98
            } else if shelf_suspected {
                0.50
            } else {
                0.90
            },
            json!({
                "cuesheet_flag": header.cuesheet_pre_emphasis,
                "shelf_8_18k_vs_1_4k_db": shelf_diff,
                "shelf_suspected": shelf_suspected,
            }),
        ));

        // 4. Broadcast / FM processing (M17, M18, M20 + peak-bin 19 kHz pilot)
        let lpf_15k_drop = match (
            band_db(&self.psd_mid_sum, 10_000.0, 14_200.0),
            band_db(&self.psd_mid_sum, 15_600.0, 18_200.0),
        ) {
            (Some(b10), Some(b15)) if (b10 - ref_mid_db) > -40.0 => Some(b10 - b15),
            _ => None,
        };
        let has_15k_lpf = lpf_15k_drop.is_some_and(|d| d >= 24.0);

        let pilot_prominence_db = match (
            band_max_db(&self.psd_mid_sum, 18_950.0, 19_050.0),
            band_db(&self.psd_mid_sum, 18_200.0, 18_700.0),
            band_db(&self.psd_mid_sum, 19_300.0, 19_800.0),
        ) {
            (Some(p19), Some(adj_lo), Some(adj_hi)) if p19 > -85.0 => {
                Some(p19 - 0.5 * (adj_lo + adj_hi))
            }
            _ => None,
        };
        let has_19k_pilot = pilot_prominence_db.is_some_and(|p| p >= 18.0);

        // M17: HF-mono check ONLY applies to true stereo files (never mono or dual-mono!)
        let hf_side_mid_db = if !self.is_mono && !is_dual_mono {
            match (
                band_db(&self.psd_mid_sum, 12_000.0, 15_000.0),
                band_db(&self.psd_side_sum, 12_000.0, 15_000.0),
            ) {
                (Some(hm), Some(hs)) => Some(hs - hm),
                _ => None,
            }
        } else {
            None
        };
        let has_hf_mono = hf_side_mid_db.is_some_and(|d| d < -20.0);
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

        let (mut bc_verdict, mut bc_conf) = if has_19k_pilot && has_15k_lpf {
            (DetectorVerdict::Positive, 0.94)
        } else if bc_score >= 4 {
            (DetectorVerdict::Positive, 0.78)
        } else if has_19k_pilot || bc_score == 3 {
            (DetectorVerdict::Inconclusive, 0.55)
        } else {
            (DetectorVerdict::Negative, 0.92)
        };

        // M20: Without a 19 kHz pilot tone, cap broadcast at Inconclusive when lossy is Positive
        // so low-bitrate MP3s are never double-penalized as broadcast.
        if !has_19k_pilot
            && lossy_verdict == DetectorVerdict::Positive
            && bc_verdict == DetectorVerdict::Positive
        {
            bc_verdict = DetectorVerdict::Inconclusive;
            bc_conf = 0.50;
        }

        if let Some(p) = pilot_prominence_db {
            metrics.insert("pilot_19k_prominence_db".into(), p);
        }
        if let Some(d) = lpf_15k_drop {
            metrics.insert("lpf_15k_drop_db".into(), d);
        }
        metrics.insert(
            "effective_bandwidth_hz".into(),
            f64::from(effective_bandwidth_hz),
        );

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
            if let (Some(b_14_17), Some(b_19_22)) = (
                band_db(&self.psd_mid_sum, 14_000.0, 17_000.0),
                band_db(&self.psd_mid_sum, 19_000.0, (nyq_f - 400.0).max(20_000.0)),
            ) {
                if b_19_22 > b_14_17 + 3.0 && b_19_22 > -82.0 && b_19_22 < -42.0 {
                    spectral_mqa_hint = true;
                }
            }
        }

        spectral_mqa_hint
    }
}

fn detect_lossy_tags(header: &FlacHeaderInfo) -> Option<String> {
    for (k, v) in &header.tags {
        if matches!(k.as_str(), "ENCODER" | "COMMENT" | "DESCRIPTION" | "SOURCE") {
            let vu = v.to_ascii_uppercase();
            for pat in [
                "LAME",
                "MP3",
                "AAC",
                "FDK-AAC",
                "OPUS",
                "VORBIS",
                "M4A",
                "FRAUNHOFER",
            ] {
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
            || (matches!(k.as_str(), "ENCODER" | "COMMENT" | "SOURCE")
                && (vu.contains("DSD") || vu.contains("SACD")))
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
        for i in 0..n {
            let t = i as f64 / fs as f64;
            let mut v = 0.0;
            for f in [500.0, 1500.0, 4000.0, 8000.0, 11_000.0, 13_000.0] {
                v += 0.12 * (2.0 * PI * f * t).sin();
            }
            v += 0.04 * (2.0 * PI * 19_000.0 * t).sin();
            sig[i] = v;
        }
        let mut sa = SpectralAnalyzer::new(fs, false);
        sa.push_stereo(&sig, &sig);
        let mut m = BTreeMap::new();
        let mut d = Vec::new();
        sa.finalize(&FlacHeaderInfo::default(), 3.0, Some(3.0), false, &mut m, &mut d);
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
        for i in 0..n {
            let t = i as f64 / fs as f64;
            sig[i] = 0.2 * (2.0 * PI * 2_000.0 * t).sin()
                + 0.15 * (2.0 * PI * 15_000.0 * t).sin()
                + 0.12 * (2.0 * PI * 20_500.0 * t).sin();
        }
        let mut sa = SpectralAnalyzer::new(fs, false);
        sa.push_stereo(&sig, &sig);
        let mut m = BTreeMap::new();
        let mut d = Vec::new();
        sa.finalize(&FlacHeaderInfo::default(), 3.0, Some(8.0), false, &mut m, &mut d);
        let fh = d.iter().find(|x| x.detector == "fake_hires").unwrap();
        assert_eq!(fh.verdict, DetectorVerdict::Positive);
    }

    #[test]
    fn low_sample_rate_32khz_does_not_falsely_trigger_lossy_or_broadcast() {
        let fs = 32_000u32;
        let n = fs as usize * 3;
        let sig: Vec<f64> = (0..n)
            .map(|i| {
                let t = i as f64 / fs as f64;
                0.2 * (2.0 * PI * 1_000.0 * t).sin() + 0.15 * (2.0 * PI * 12_000.0 * t).sin()
            })
            .collect();
        let mut sa = SpectralAnalyzer::new(fs, true);
        sa.push_stereo(&sig, &sig);
        let mut m = BTreeMap::new();
        let mut d = Vec::new();
        sa.finalize(&FlacHeaderInfo::default(), 3.0, Some(3.0), false, &mut m, &mut d);
        assert_eq!(
            d.iter().find(|x| x.detector == "lossy_origin").unwrap().verdict,
            DetectorVerdict::Negative
        );
        assert_eq!(
            d.iter().find(|x| x.detector == "broadcast_processed").unwrap().verdict,
            DetectorVerdict::Negative
        );
    }
}
