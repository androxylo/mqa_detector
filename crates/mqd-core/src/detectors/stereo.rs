// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Channel & stereo-image detectors:
//! - Multichannel FLAC (> 2 channels + `WAVEFORMATEXTENSIBLE_CHANNEL_MASK`)
//! - Dual mono (`mono_in_stereo`: bit-exact `L == R` or corr > 0.9999 & Side < -90 dBFS)
//! - Polarity-inverted channel (sustained negative whole-track correlation)
//! - Silent channel & gross L/R channel imbalance
//! - Matrix-encoded surround heuristic (Lt/Rt, Pro Logic: 100 Hz–7 kHz anti-phase Side/Mid)
//! - Pseudo-stereo / delay-based electronically re-channelled stereo (non-zero lag peak)
//! - Atmos / spatial downmix tag evidence

use std::collections::BTreeMap;
use std::f64::consts::PI;

use serde_json::json;

use crate::types::{DetectionRecord, DetectorVerdict, FlacHeaderInfo};

#[derive(Debug, Clone, Copy)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    s1: f64,
    s2: f64,
}

impl Biquad {
    fn butterworth_hp(fs: f64, fc: f64) -> Self {
        let fc = fc.clamp(10.0, fs * 0.45);
        let k = (PI * fc / fs).tan();
        let q = std::f64::consts::FRAC_1_SQRT_2;
        let a0 = 1.0 + k / q + k * k;
        Self {
            b0: 1.0 / a0,
            b1: -2.0 / a0,
            b2: 1.0 / a0,
            a1: 2.0 * (k * k - 1.0) / a0,
            a2: (1.0 - k / q + k * k) / a0,
            s1: 0.0,
            s2: 0.0,
        }
    }

    fn butterworth_lp(fs: f64, fc: f64) -> Self {
        let fc = fc.clamp(10.0, fs * 0.45);
        let k = (PI * fc / fs).tan();
        let q = std::f64::consts::FRAC_1_SQRT_2;
        let a0 = 1.0 + k / q + k * k;
        Self {
            b0: (k * k) / a0,
            b1: 2.0 * (k * k) / a0,
            b2: (k * k) / a0,
            a1: 2.0 * (k * k - 1.0) / a0,
            a2: (1.0 - k / q + k * k) / a0,
            s1: 0.0,
            s2: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.s1;
        self.s1 = self.b1 * x - self.a1 * y + self.s2;
        self.s2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// Streaming stereo-image and channel-authenticity detector.
pub struct StereoDetector {
    channels: u8,
    channel_mask: u32,
    sample_rate: u32,
    total_frames: u64,
    bit_exact_equal: bool,

    // Whole-track sums
    sum_l2: f64,
    sum_r2: f64,
    sum_lr: f64,
    sum_mid2: f64,
    sum_side2: f64,

    // 400 ms windowed correlation
    win_frames: usize,
    cur_frames: usize,
    cur_l2: f64,
    cur_r2: f64,
    cur_lr: f64,
    window_corrs: Vec<f64>,

    // Surround band (100 Hz – 7 kHz) for matrix-encoded stereo heuristic
    hp_l: Biquad,
    hp_r: Biquad,
    lp_l: Biquad,
    lp_r: Biquad,
    band_mid2: f64,
    band_side2: f64,
    cur_band_l2: f64,
    cur_band_r2: f64,
    cur_band_lr: f64,
    band_window_corrs: Vec<f64>,

    // Decimated (~11 kHz) sample capture for lag cross-correlation (pseudo-stereo)
    decim_step: usize,
    decim_counter: usize,
    decim_l: Vec<f32>,
    decim_r: Vec<f32>,
    decim_max_samples: usize,
}

impl StereoDetector {
    pub fn new(channels: u8, channel_mask: u32, sample_rate: u32) -> Self {
        let fs = sample_rate.max(8_000) as f64;
        let win_frames = ((fs * 0.4).round() as usize).max(256);
        let decim_step = (sample_rate / 11_025).max(1) as usize;
        // Capture up to 30 seconds at ~11 kHz (~330k samples) for fast lag search.
        let decim_max_samples = 30 * (sample_rate as usize / decim_step).max(1);

        Self {
            channels,
            channel_mask,
            sample_rate: sample_rate.max(8_000),
            total_frames: 0,
            bit_exact_equal: true,
            sum_l2: 0.0,
            sum_r2: 0.0,
            sum_lr: 0.0,
            sum_mid2: 0.0,
            sum_side2: 0.0,
            win_frames,
            cur_frames: 0,
            cur_l2: 0.0,
            cur_r2: 0.0,
            cur_lr: 0.0,
            window_corrs: Vec::new(),
            hp_l: Biquad::butterworth_hp(fs, 100.0),
            hp_r: Biquad::butterworth_hp(fs, 100.0),
            lp_l: Biquad::butterworth_lp(fs, 7_000.0),
            lp_r: Biquad::butterworth_lp(fs, 7_000.0),
            band_mid2: 0.0,
            band_side2: 0.0,
            cur_band_l2: 0.0,
            cur_band_r2: 0.0,
            cur_band_lr: 0.0,
            band_window_corrs: Vec::new(),
            decim_step,
            decim_counter: 0,
            decim_l: Vec::with_capacity(65_536),
            decim_r: Vec::with_capacity(65_536),
            decim_max_samples,
        }
    }

    /// Feed normalized `f64` L/R frames along with raw `i32` L/R for bit-exact dual-mono check.
    pub fn push_stereo(&mut self, left: &[f64], right: &[f64], raw_lr_pairs: Option<&[i32]>) {
        if self.channels < 2 {
            return;
        }
        let n = left.len().min(right.len());
        if let Some(raw) = raw_lr_pairs {
            if self.bit_exact_equal {
                for pair in raw.chunks_exact(2).take(n) {
                    if pair[0] != pair[1] {
                        self.bit_exact_equal = false;
                        break;
                    }
                }
            }
        }

        for i in 0..n {
            let l = left[i];
            let r = right[i];
            self.total_frames += 1;

            self.sum_l2 += l * l;
            self.sum_r2 += r * r;
            self.sum_lr += l * r;
            let mid = 0.5 * (l + r);
            let side = 0.5 * (l - r);
            self.sum_mid2 += mid * mid;
            self.sum_side2 += side * side;

            self.cur_l2 += l * l;
            self.cur_r2 += r * r;
            self.cur_lr += l * r;

            // Band-limited 100 Hz - 7 kHz surround band
            let bl = self.lp_l.process(self.hp_l.process(l));
            let br = self.lp_r.process(self.hp_r.process(r));
            let bmid = 0.5 * (bl + br);
            let bside = 0.5 * (bl - br);
            self.band_mid2 += bmid * bmid;
            self.band_side2 += bside * bside;
            self.cur_band_l2 += bl * bl;
            self.cur_band_r2 += br * br;
            self.cur_band_lr += bl * br;

            self.cur_frames += 1;
            if self.cur_frames >= self.win_frames {
                let denom = (self.cur_l2 * self.cur_r2).sqrt();
                let win_e = (self.cur_l2 + self.cur_r2) / (2.0 * self.cur_frames as f64);
                if win_e > 1e-8 && denom > 1e-18 {
                    self.window_corrs.push((self.cur_lr / denom).clamp(-1.0, 1.0));
                }
                let bdenom = (self.cur_band_l2 * self.cur_band_r2).sqrt();
                let bwin_e = (self.cur_band_l2 + self.cur_band_r2) / (2.0 * self.cur_frames as f64);
                if bwin_e > 1e-8 && bdenom > 1e-18 {
                    self.band_window_corrs
                        .push((self.cur_band_lr / bdenom).clamp(-1.0, 1.0));
                }
                self.cur_frames = 0;
                self.cur_l2 = 0.0;
                self.cur_r2 = 0.0;
                self.cur_lr = 0.0;
                self.cur_band_l2 = 0.0;
                self.cur_band_r2 = 0.0;
                self.cur_band_lr = 0.0;
            }

            if self.decim_l.len() < self.decim_max_samples {
                if self.decim_counter == 0 {
                    self.decim_l.push(l as f32);
                    self.decim_r.push(r as f32);
                }
                self.decim_counter += 1;
                if self.decim_counter >= self.decim_step {
                    self.decim_counter = 0;
                }
            }
        }
    }

    pub fn finalize(
        &self,
        header: &FlacHeaderInfo,
        metrics: &mut BTreeMap<String, f64>,
        detections: &mut Vec<DetectionRecord>,
    ) {
        // 1. Multichannel check
        if self.channels > 2 {
            let layout = classify_multichannel_layout(self.channels, self.channel_mask);
            detections.push(DetectionRecord::new(
                "multichannel",
                DetectorVerdict::Positive,
                1.0,
                json!({
                    "channels": self.channels,
                    "channel_mask": format!("0x{:08x}", self.channel_mask),
                    "layout": layout,
                }),
            ));
        } else {
            detections.push(DetectionRecord::new(
                "multichannel",
                DetectorVerdict::Negative,
                1.0,
                json!({ "channels": self.channels }),
            ));
        }

        // Atmos / spatial tag check (applies to any channel count)
        let atmos_tag = detect_atmos_spatial_tags(header);
        detections.push(DetectionRecord::new(
            "atmos_downmix",
            if atmos_tag.is_some() {
                DetectorVerdict::Positive
            } else {
                DetectorVerdict::Negative
            },
            if atmos_tag.is_some() { 0.85 } else { 0.90 },
            json!({ "matched_tag": atmos_tag }),
        ));

        // Mono source: skip stereo-only defect checks cleanly.
        if self.channels != 2 || self.total_frames == 0 {
            return;
        }

        let inv_n = 1.0 / (self.total_frames as f64);
        let rms_l = (self.sum_l2 * inv_n).sqrt();
        let rms_r = (self.sum_r2 * inv_n).sqrt();
        let rms_mid = (self.sum_mid2 * inv_n).sqrt();
        let rms_side = (self.sum_side2 * inv_n).sqrt();

        let rms_l_db = lin_to_db(rms_l);
        let rms_r_db = lin_to_db(rms_r);
        let rms_mid_db = lin_to_db(rms_mid);
        let rms_side_db = lin_to_db(rms_side);
        let lr_balance_db = rms_l_db - rms_r_db;

        let global_corr = {
            let d = (self.sum_l2 * self.sum_r2).sqrt();
            if d > 1e-18 {
                (self.sum_lr / d).clamp(-1.0, 1.0)
            } else {
                0.0
            }
        };

        let side_mid_db = lin_to_db(rms_side) - lin_to_db(rms_mid);
        let band_side_mid_db =
            lin_to_db((self.band_side2 * inv_n).sqrt()) - lin_to_db((self.band_mid2 * inv_n).sqrt());

        let (corr_mean, corr_p05, corr_p95) = if !self.window_corrs.is_empty() {
            let mut sorted = self.window_corrs.clone();
            sorted.sort_by(|a, b| a.total_cmp(b));
            let mean = sorted.iter().sum::<f64>() / (sorted.len() as f64);
            let p05 = percentile(&sorted, 0.05);
            let p95 = percentile(&sorted, 0.95);
            (mean, p05, p95)
        } else {
            (global_corr, global_corr, global_corr)
        };

        metrics.insert("rms_left_dbfs".into(), rms_l_db);
        metrics.insert("rms_right_dbfs".into(), rms_r_db);
        metrics.insert("lr_balance_db".into(), lr_balance_db);
        metrics.insert("corr_global".into(), global_corr);
        metrics.insert("corr_mean".into(), corr_mean);
        metrics.insert("corr_p05".into(), corr_p05);
        metrics.insert("corr_p95".into(), corr_p95);
        metrics.insert("side_mid_db".into(), side_mid_db);
        metrics.insert("side_mid_surround_db".into(), band_side_mid_db);

        let track_active = rms_l_db > -70.0 || rms_r_db > -70.0;

        // 2. Silent channel (hard gate)
        let left_silent = rms_r_db > -60.0 && (rms_l_db < -90.0 || (rms_r_db - rms_l_db) >= 40.0);
        let right_silent = rms_l_db > -60.0 && (rms_r_db < -90.0 || (rms_l_db - rms_r_db) >= 40.0);
        let silent_verdict = if left_silent || right_silent {
            DetectorVerdict::Positive
        } else {
            DetectorVerdict::Negative
        };
        detections.push(DetectionRecord::new(
            "silent_channel",
            silent_verdict,
            0.99,
            json!({
                "rms_left_dbfs": rms_l_db,
                "rms_right_dbfs": rms_r_db,
                "silent_side": if left_silent { Some("left") } else if right_silent { Some("right") } else { None },
            }),
        ));

        // 3. Channel imbalance (> 6 dB sustained, excluding silent channel already gated)
        let imbalance_db = lr_balance_db.abs();
        let imbalance_verdict = if !left_silent && !right_silent && track_active && imbalance_db > 6.0 {
            DetectorVerdict::Positive
        } else {
            DetectorVerdict::Negative
        };
        detections.push(DetectionRecord::new(
            "channel_imbalance",
            imbalance_verdict,
            if imbalance_db > 10.0 { 0.95 } else { 0.80 },
            json!({ "balance_db": lr_balance_db }),
        ));

        // 4. Dual mono (mono_in_stereo): bit-exact, absolute side < -90 dBFS, or relative side/mid < -60 dB
        let is_dual_mono = track_active
            && !left_silent
            && !right_silent
            && (self.bit_exact_equal
                || (global_corr > 0.9999
                    && rms_mid_db > -70.0
                    && (rms_side_db < -90.0 || side_mid_db < -60.0)));
        detections.push(DetectionRecord::new(
            "dual_mono",
            if is_dual_mono {
                DetectorVerdict::Positive
            } else {
                DetectorVerdict::Negative
            },
            if self.bit_exact_equal { 1.0 } else { 0.98 },
            json!({
                "bit_exact": self.bit_exact_equal,
                "corr_global": global_corr,
                "side_dbfs": rms_side_db,
            }),
        ));

        // 5. Polarity-inverted channel (hard gate)
        let polarity_inverted = track_active && !left_silent && !right_silent && global_corr < -0.5;
        detections.push(DetectionRecord::new(
            "polarity_inverted",
            if polarity_inverted {
                DetectorVerdict::Positive
            } else {
                DetectorVerdict::Negative
            },
            if global_corr < -0.8 { 0.99 } else { 0.90 },
            json!({
                "corr_global": global_corr,
                "corr_mean": corr_mean,
            }),
        ));

        // 6. Matrix-encoded surround heuristic (Lt/Rt, Pro Logic)
        let matrix_tag = detect_matrix_tags(header);
        let neg_band_frac = if !self.band_window_corrs.is_empty() {
            let neg = self
                .band_window_corrs
                .iter()
                .filter(|&&c| c < -0.15)
                .count();
            (neg as f64) / (self.band_window_corrs.len() as f64)
        } else {
            0.0
        };
        // Require sustained anti-phase energy in 100 Hz - 7 kHz without whole-track polarity flip
        // or silent channel. Raised threshold keeps wide-reverb classical (e.g. church organ) clean.
        let matrix_signal_strong = track_active
            && !polarity_inverted
            && !left_silent
            && !right_silent
            && band_side_mid_db > 2.5
            && neg_band_frac >= 0.45;
        let matrix_signal_mild = track_active
            && !polarity_inverted
            && !left_silent
            && !right_silent
            && band_side_mid_db > 0.0
            && neg_band_frac >= 0.25;

        let (matrix_verdict, matrix_conf) = if matrix_signal_strong || (matrix_tag.is_some() && matrix_signal_mild) {
            (DetectorVerdict::Positive, if matrix_tag.is_some() { 0.90 } else { 0.72 })
        } else if matrix_tag.is_some() || matrix_signal_mild {
            (DetectorVerdict::Inconclusive, 0.45)
        } else {
            (DetectorVerdict::Negative, 0.92)
        };
        detections.push(DetectionRecord::new(
            "matrix_surround",
            matrix_verdict,
            matrix_conf,
            json!({
                "band_side_mid_db": band_side_mid_db,
                "neg_corr_window_fraction": neg_band_frac,
                "tag_hint": matrix_tag,
            }),
        ));

        // 7. Pseudo-stereo (delay / Haas comb filter between L and R)
        let eff_fs = (self.sample_rate as f64) / (self.decim_step as f64);
        let (best_lag_ms, best_lag_corr, zero_lag_corr) =
            detect_delay_lag(&self.decim_l, &self.decim_r, eff_fs);
        metrics.insert("pseudo_stereo_lag_ms".into(), best_lag_ms);
        metrics.insert("pseudo_stereo_lag_corr".into(), best_lag_corr);

        let is_pseudo_stereo = track_active
            && !is_dual_mono
            && !polarity_inverted
            && !left_silent
            && !right_silent
            && best_lag_ms.abs() >= 0.5
            && best_lag_corr >= 0.75
            && (best_lag_corr - zero_lag_corr.abs()) >= 0.25;

        detections.push(DetectionRecord::new(
            "pseudo_stereo",
            if is_pseudo_stereo {
                DetectorVerdict::Positive
            } else {
                DetectorVerdict::Negative
            },
            if is_pseudo_stereo { 0.80 } else { 0.92 },
            json!({
                "peak_lag_ms": best_lag_ms,
                "peak_lag_corr": best_lag_corr,
                "zero_lag_corr": zero_lag_corr,
            }),
        ));
    }
}

fn detect_delay_lag(l: &[f32], r: &[f32], fs: f64) -> (f64, f64, f64) {
    let n = l.len().min(r.len());
    let min_lag = ((fs * 0.0005).round() as usize).max(3); // ~0.5 ms
    let max_lag = ((fs * 0.035).round() as usize).min(400); // ~35 ms
    if n < max_lag * 4 + 256 {
        return (0.0, 0.0, 0.0);
    }

    // Use up to 44,100 decimated samples (~4 s) from the active middle segment for speed.
    let start = (n / 4).min(n.saturating_sub(max_lag * 4));
    let len = (n - start - max_lag).min(44_100);
    if len < 512 {
        return (0.0, 0.0, 0.0);
    }

    let mut e_l = 0.0f64;
    let mut e_r = 0.0f64;
    let mut dot0 = 0.0f64;
    for i in 0..len {
        let a = f64::from(l[start + i]);
        let b = f64::from(r[start + i]);
        e_l += a * a;
        e_r += b * b;
        dot0 += a * b;
    }
    let denom = (e_l * e_r).sqrt();
    if denom < 1e-12 {
        return (0.0, 0.0, 0.0);
    }
    let zero_corr = (dot0 / denom).clamp(-1.0, 1.0);

    let mut best_corr = 0.0f64;
    let mut best_lag_signed = 0isize;

    for lag in min_lag..=max_lag {
        let mut dot_pos = 0.0f64;
        let mut dot_neg = 0.0f64;
        for i in 0..len {
            let a = f64::from(l[start + i]);
            dot_pos += a * f64::from(r[start + i + lag]);
            if start + i >= lag {
                dot_neg += a * f64::from(r[start + i - lag]);
            }
        }
        let cp = (dot_pos / denom).abs();
        if cp > best_corr {
            best_corr = cp;
            best_lag_signed = lag as isize;
        }
        let cn = (dot_neg / denom).abs();
        if cn > best_corr {
            best_corr = cn;
            best_lag_signed = -(lag as isize);
        }
    }

    let lag_ms = (best_lag_signed as f64) * 1000.0 / fs;
    (lag_ms, best_corr.clamp(0.0, 1.0), zero_corr)
}

fn classify_multichannel_layout(channels: u8, mask: u32) -> &'static str {
    match (channels, mask) {
        (3, _) => "2.1 / 3.0",
        (4, 0x0033) | (4, 0x0603) => "quad",
        (4, _) => "4.0",
        (5, _) => "5.0",
        (6, _) => "5.1",
        (7, _) => "6.1",
        (8, _) => "7.1",
        _ => "multichannel",
    }
}

fn detect_matrix_tags(header: &FlacHeaderInfo) -> Option<String> {
    for (k, v) in &header.tags {
        let vl = v.to_ascii_lowercase();
        if vl.contains("dolby surround")
            || vl.contains("pro logic")
            || vl.contains("pro-logic")
            || vl.contains("lt/rt")
            || vl.contains("qs quad")
            || vl.contains("sq quad")
        {
            return Some(format!("{k}={v}"));
        }
    }
    None
}

fn detect_atmos_spatial_tags(header: &FlacHeaderInfo) -> Option<String> {
    for (k, v) in &header.tags {
        let vl = v.to_ascii_lowercase();
        if vl.contains("dolby atmos")
            || vl.contains("spatial audio")
            || vl.contains("binaural mix")
            || vl.contains("360 reality audio")
        {
            return Some(format!("{k}={v}"));
        }
    }
    None
}

fn lin_to_db(v: f64) -> f64 {
    if v > 1e-12 {
        20.0 * v.log10()
    } else {
        -144.0
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p.clamp(0.0, 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_stereo(l: &[f64], r: &[f64], fs: u32) -> (BTreeMap<String, f64>, Vec<DetectionRecord>) {
        let mut det = StereoDetector::new(2, 3, fs);
        let raw: Vec<i32> = l
            .iter()
            .zip(r.iter())
            .flat_map(|(&a, &b)| [(a * 32767.0) as i32, (b * 32767.0) as i32])
            .collect();
        det.push_stereo(l, r, Some(&raw));
        let mut metrics = BTreeMap::new();
        let mut dets = Vec::new();
        det.finalize(&FlacHeaderInfo::default(), &mut metrics, &mut dets);
        (metrics, dets)
    }

    fn verdict_of(dets: &[DetectionRecord], name: &str) -> DetectorVerdict {
        dets.iter().find(|d| d.detector == name).unwrap().verdict
    }

    #[test]
    fn detects_dual_mono_polarity_silent_and_pseudo_stereo() {
        let fs = 44_100u32;
        let n = fs as usize * 3;
        // Rich broadband pseudo-random-ish signal (sum of inharmonic sines) so delay lag is unambiguous.
        let sig: Vec<f64> = (0..n)
            .map(|i| {
                let t = i as f64 / fs as f64;
                0.2 * (2.0 * PI * 317.0 * t).sin()
                    + 0.2 * (2.0 * PI * 733.0 * t).sin()
                    + 0.2 * (2.0 * PI * 1481.0 * t).sin()
                    + 0.15 * (2.0 * PI * 2903.0 * t).sin()
            })
            .collect();

        // Dual mono
        let (_, dets) = run_stereo(&sig, &sig, fs);
        assert_eq!(verdict_of(&dets, "dual_mono"), DetectorVerdict::Positive);
        assert_eq!(verdict_of(&dets, "polarity_inverted"), DetectorVerdict::Negative);

        // Polarity inverted
        let inv: Vec<f64> = sig.iter().map(|&x| -x).collect();
        let (_, dets) = run_stereo(&sig, &inv, fs);
        assert_eq!(verdict_of(&dets, "polarity_inverted"), DetectorVerdict::Positive);

        // Silent right channel
        let zero = vec![0.0; n];
        let (_, dets) = run_stereo(&sig, &zero, fs);
        assert_eq!(verdict_of(&dets, "silent_channel"), DetectorVerdict::Positive);

        // Delay-based pseudo-stereo (12 ms delay on right channel)
        let delay = (fs as f64 * 0.012) as usize;
        let mut delayed = vec![0.0; n];
        delayed[delay..].copy_from_slice(&sig[..n - delay]);
        let (_, dets) = run_stereo(&sig, &delayed, fs);
        assert_eq!(verdict_of(&dets, "pseudo_stereo"), DetectorVerdict::Positive);
    }
}
