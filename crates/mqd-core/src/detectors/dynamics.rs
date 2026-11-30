// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Dynamic range, EBU R128 loudness, 4× BS.1770 true-peak, limiter ceiling density,
//! clipping, and inter-sample over detection in a single streaming pass.

use std::collections::BTreeMap;
use std::f64::consts::PI;

use serde_json::json;

use crate::types::{DetectionRecord, DetectorVerdict};

/// Modified Bessel function of the first kind `I_0(x)` (series expansion, full `f64` precision).
fn bessel_i0_f64(x: f64) -> f64 {
    let half_x = 0.5 * x;
    let mut sum = 1.0_f64;
    let mut term = 1.0_f64;
    for k in 1..=32 {
        let kf = k as f64;
        term *= (half_x / kf) * (half_x / kf);
        sum += term;
        if term <= sum * 1e-16 {
            break;
        }
    }
    sum
}

/// 4× oversampling ITU-R BS.1770-4 true-peak meter (48-tap / 12 taps/phase Kaiser-windowed sinc).
struct TruePeakMeter4x {
    bank: [[f64; 12]; 4],
    hist_l: [f64; 12],
    hist_r: [f64; 12],
    pos: usize,
    peak: f64,
    intersample_overs: u64,
}

impl TruePeakMeter4x {
    fn new() -> Self {
        let mut bank = [[0.0_f64; 12]; 4];
        let beta = 7.0_f64;
        let i0_beta = bessel_i0_f64(beta);
        for (p, coeffs) in bank.iter_mut().enumerate() {
            let frac = (p as f64) / 4.0;
            let mut sum = 0.0;
            for (k, slot) in coeffs.iter_mut().enumerate() {
                let j = (k as f64) - 5.0 - frac;
                let sinc = if j.abs() < 1e-12 {
                    1.0
                } else {
                    (PI * j).sin() / (PI * j)
                };
                let x = j / 6.0;
                let win = if x.abs() < 1.0 {
                    bessel_i0_f64(beta * (1.0 - x * x).sqrt()) / i0_beta
                } else {
                    0.0
                };
                let v = sinc * win;
                *slot = v;
                sum += v;
            }
            if sum.abs() > 1e-12 {
                for c in coeffs.iter_mut() {
                    *c /= sum;
                }
            }
        }
        Self {
            bank,
            hist_l: [0.0; 12],
            hist_r: [0.0; 12],
            pos: 0,
            peak: 0.0,
            intersample_overs: 0,
        }
    }

    #[inline]
    fn push_sample(&mut self, l: f64, r: f64) {
        self.peak = self.peak.max(l.abs()).max(r.abs());
        self.hist_l[self.pos] = l;
        self.hist_r[self.pos] = r;
        self.pos = (self.pos + 1) % 12;

        for coeffs in &self.bank {
            let mut acc_l = 0.0;
            let mut acc_r = 0.0;
            let mut idx = self.pos;
            for &c in coeffs {
                acc_l += self.hist_l[idx] * c;
                acc_r += self.hist_r[idx] * c;
                idx += 1;
                if idx == 12 {
                    idx = 0;
                }
            }
            let al = acc_l.abs();
            let ar = acc_r.abs();
            if al > 1.0 {
                self.intersample_overs += 1;
            }
            if ar > 1.0 {
                self.intersample_overs += 1;
            }
            self.peak = self.peak.max(al).max(ar);
        }
    }
}

/// Direct Form II Transposed biquad for ITU-R BS.1770-4 K-weighting at any sample rate.
#[derive(Debug, Clone, Copy)]
struct BiquadF64 {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    s1: f64,
    s2: f64,
}

impl BiquadF64 {
    fn bs1770_shelf(fs: f64) -> Self {
        let f0 = 1681.974_450_955_533_f64;
        let g_db = 3.999_843_853_973_347_f64;
        let q = 0.707_175_236_955_419_6_f64;
        let k = (PI * f0 / fs).tan();
        let vh = 10.0_f64.powf(g_db / 20.0);
        let vb = vh.powf(0.499_666_774_154_541_6);
        let a0 = 1.0 + k / q + k * k;
        Self {
            b0: (vh + vb * k / q + k * k) / a0,
            b1: 2.0 * (k * k - vh) / a0,
            b2: (vh - vb * k / q + k * k) / a0,
            a1: 2.0 * (k * k - 1.0) / a0,
            a2: (1.0 - k / q + k * k) / a0,
            s1: 0.0,
            s2: 0.0,
        }
    }

    fn bs1770_rlb_hp(fs: f64) -> Self {
        let f0 = 38.135_470_876_024_44_f64;
        let q = 0.500_327_037_323_877_3_f64;
        let k = (PI * f0 / fs).tan();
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

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.s1;
        self.s1 = self.b1 * x - self.a1 * y + self.s2;
        self.s2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// Number of 0.1 dB amplitude histogram bins from 0 dBFS down to -40 dBFS (400 bins).
const HIST_BINS: usize = 400;

/// Streaming dynamics, loudness, limiter, and clipping analyzer.
pub struct DynamicsAnalyzer {
    sample_rate: u32,
    is_mono: bool,
    total_frames: u64,

    // TT DR Meter (3 s blocks)
    dr_block_frames: usize,
    dr_cur_frames: usize,
    dr_sum_l2: f64,
    dr_sum_r2: f64,
    dr_peak_l: f64,
    dr_peak_r: f64,
    dr_rms_l: Vec<f64>,
    dr_rms_r: Vec<f64>,
    dr_peaks_l: Vec<f64>,
    dr_peaks_r: Vec<f64>,

    // 1 s crest factor + loudness envelope
    sec_frames: usize,
    sec_cur_frames: usize,
    sec_sum_sq: f64,
    sec_peak: f64,
    crest_1s_db: Vec<f64>,
    envelope_1s_db: Vec<f32>,

    // EBU R128 (BS.1770 K-weighted 100 ms hops -> 400 ms integrated & 3 s LRA)
    k_shelf_l: BiquadF64,
    k_shelf_r: BiquadF64,
    k_hp_l: BiquadF64,
    k_hp_r: BiquadF64,
    hop_frames_100ms: usize,
    cur_hop_frames: usize,
    cur_hop_energy: f64,
    recent_hops_4: [f64; 4],
    recent_hops_4_filled: usize,
    recent_hops_30: [f64; 30],
    recent_hops_30_pos: usize,
    recent_hops_30_filled: usize,
    blocks_400ms: Vec<f64>,
    blocks_3s: Vec<f64>,

    // True peak, sample peak, clipping & limiter histogram
    sample_peak_linear: f64,
    true_peak_meter: TruePeakMeter4x,
    clip_thresh: f64,
    clip_run_l: u32,
    clip_run_r: u32,
    clipped_runs: u32,
    clipped_samples: u64,
    active_samples: u64,
    /// Histogram of `|sample|` in 0.1 dB buckets (`bin = (-db * 10).floor()`, clamped `0..HIST_BINS`).
    amp_hist: [u64; HIST_BINS],
}

impl DynamicsAnalyzer {
    pub fn new(sample_rate: u32, container_bits: u16, is_mono: bool) -> Self {
        let fs = sample_rate.max(8_000) as f64;
        let bits = container_bits.clamp(8, 32);
        let lsb = 1.0 / ((1_u64 << (bits - 1)) as f64);
        let clip_thresh = (1.0 - 2.5 * lsb).max(0.99);

        Self {
            sample_rate: sample_rate.max(8_000),
            is_mono,
            total_frames: 0,
            dr_block_frames: (sample_rate.max(8_000) as usize) * 3,
            dr_cur_frames: 0,
            dr_sum_l2: 0.0,
            dr_sum_r2: 0.0,
            dr_peak_l: 0.0,
            dr_peak_r: 0.0,
            dr_rms_l: Vec::new(),
            dr_rms_r: Vec::new(),
            dr_peaks_l: Vec::new(),
            dr_peaks_r: Vec::new(),
            sec_frames: sample_rate.max(8_000) as usize,
            sec_cur_frames: 0,
            sec_sum_sq: 0.0,
            sec_peak: 0.0,
            crest_1s_db: Vec::new(),
            envelope_1s_db: Vec::new(),
            k_shelf_l: BiquadF64::bs1770_shelf(fs),
            k_shelf_r: BiquadF64::bs1770_shelf(fs),
            k_hp_l: BiquadF64::bs1770_rlb_hp(fs),
            k_hp_r: BiquadF64::bs1770_rlb_hp(fs),
            hop_frames_100ms: ((fs * 0.1).round() as usize).max(64),
            cur_hop_frames: 0,
            cur_hop_energy: 0.0,
            recent_hops_4: [0.0; 4],
            recent_hops_4_filled: 0,
            recent_hops_30: [0.0; 30],
            recent_hops_30_pos: 0,
            recent_hops_30_filled: 0,
            blocks_400ms: Vec::new(),
            blocks_3s: Vec::new(),
            sample_peak_linear: 0.0,
            true_peak_meter: TruePeakMeter4x::new(),
            clip_thresh,
            clip_run_l: 0,
            clip_run_r: 0,
            clipped_runs: 0,
            clipped_samples: 0,
            active_samples: 0,
            amp_hist: [0u64; HIST_BINS],
        }
    }

    pub fn push_stereo(&mut self, left: &[f64], right: &[f64]) {
        let n = left.len().min(right.len());
        for i in 0..n {
            let l = left[i];
            let r = right[i];
            let al = l.abs();
            let ar = r.abs();
            self.total_frames += 1;

            // Sample peak & 4x true peak
            self.sample_peak_linear = self.sample_peak_linear.max(al).max(ar);
            self.true_peak_meter.push_sample(l, r);

            // Amplitude histogram for limiter ceiling density (count active samples > -60 dBFS)
            for a in [al, ar] {
                if a > 1e-3 {
                    self.active_samples += 1;
                    let db = 20.0 * a.min(1.0).log10(); // <= 0.0
                    let bin = ((-db) * 10.0).floor() as isize;
                    if bin >= 0 && (bin as usize) < HIST_BINS {
                        self.amp_hist[bin as usize] += 1;
                    }
                }
            }

            // Clipping runs (>= 3 consecutive full-scale samples)
            if al >= self.clip_thresh {
                self.clipped_samples += 1;
                self.clip_run_l += 1;
                if self.clip_run_l == 3 {
                    self.clipped_runs += 1;
                }
            } else {
                self.clip_run_l = 0;
            }
            if ar >= self.clip_thresh {
                self.clipped_samples += 1;
                self.clip_run_r += 1;
                if self.clip_run_r == 3 {
                    self.clipped_runs += 1;
                }
            } else {
                self.clip_run_r = 0;
            }

            // 3-second TT DR Meter block accumulation
            self.dr_sum_l2 += l * l;
            self.dr_sum_r2 += r * r;
            self.dr_peak_l = self.dr_peak_l.max(al);
            self.dr_peak_r = self.dr_peak_r.max(ar);
            self.dr_cur_frames += 1;
            if self.dr_cur_frames >= self.dr_block_frames {
                self.flush_dr_block();
            }

            // 1-second crest factor & envelope
            self.sec_sum_sq += 0.5 * (l * l + r * r);
            self.sec_peak = self.sec_peak.max(al).max(ar);
            self.sec_cur_frames += 1;
            if self.sec_cur_frames >= self.sec_frames {
                self.flush_1s_block();
            }

            // BS.1770 K-weighting
            let kl = self.k_hp_l.process(self.k_shelf_l.process(l));
            let kr = self.k_hp_r.process(self.k_shelf_r.process(r));
            self.cur_hop_energy += kl * kl + kr * kr;
            self.cur_hop_frames += 1;
            if self.cur_hop_frames >= self.hop_frames_100ms {
                let hop_ms = self.cur_hop_energy / (self.cur_hop_frames as f64);

                // 400 ms sliding block (4 hops)
                self.recent_hops_4.rotate_left(1);
                self.recent_hops_4[3] = hop_ms;
                self.recent_hops_4_filled = (self.recent_hops_4_filled + 1).min(4);
                if self.recent_hops_4_filled == 4 {
                    let b400 = 0.25 * self.recent_hops_4.iter().sum::<f64>();
                    self.blocks_400ms.push(b400);
                }

                // 3 s sliding short-term block (30 hops) for LRA
                self.recent_hops_30[self.recent_hops_30_pos] = hop_ms;
                self.recent_hops_30_pos = (self.recent_hops_30_pos + 1) % 30;
                self.recent_hops_30_filled = (self.recent_hops_30_filled + 1).min(30);
                if self.recent_hops_30_filled == 30 {
                    let b3s = self.recent_hops_30.iter().sum::<f64>() / 30.0;
                    self.blocks_3s.push(b3s);
                }

                self.cur_hop_energy = 0.0;
                self.cur_hop_frames = 0;
            }
        }
    }

    fn flush_dr_block(&mut self) {
        if self.dr_cur_frames == 0 {
            return;
        }
        let inv = 1.0 / (self.dr_cur_frames as f64);
        // TT DR Meter convention: RMS scaled by sqrt(2) so a full-scale sine wave reads DR 0.
        let rms_l = (2.0 * self.dr_sum_l2 * inv).sqrt();
        let rms_r = (2.0 * self.dr_sum_r2 * inv).sqrt();
        self.dr_rms_l.push(rms_l);
        self.dr_rms_r.push(rms_r);
        self.dr_peaks_l.push(self.dr_peak_l);
        self.dr_peaks_r.push(self.dr_peak_r);
        self.dr_cur_frames = 0;
        self.dr_sum_l2 = 0.0;
        self.dr_sum_r2 = 0.0;
        self.dr_peak_l = 0.0;
        self.dr_peak_r = 0.0;
    }

    fn flush_1s_block(&mut self) {
        if self.sec_cur_frames == 0 {
            return;
        }
        let rms = (self.sec_sum_sq / (self.sec_cur_frames as f64)).sqrt();
        let env_db = if rms > 1e-12 {
            20.0 * rms.log10()
        } else {
            -120.0
        };
        self.envelope_1s_db.push(env_db as f32);
        if rms > 1e-5 && self.sec_peak > rms {
            self.crest_1s_db.push(20.0 * (self.sec_peak / rms).log10());
        }
        self.sec_cur_frames = 0;
        self.sec_sum_sq = 0.0;
        self.sec_peak = 0.0;
    }

    pub fn finalize(
        mut self,
        metrics: &mut BTreeMap<String, f64>,
        detections: &mut Vec<DetectionRecord>,
    ) -> (Option<f64>, Vec<f32>) {
        // Flush trailing partial blocks if substantial (>= 1 s for DR, >= 0.5 s for 1 s stats).
        if self.dr_cur_frames >= (self.sample_rate as usize) || self.dr_rms_l.is_empty() {
            self.flush_dr_block();
        }
        if self.sec_cur_frames >= (self.sample_rate as usize) / 2 || self.envelope_1s_db.is_empty() {
            self.flush_1s_block();
        }

        let duration_s = (self.total_frames as f64) / (self.sample_rate as f64);

        let dr_l = compute_tt_dr(&self.dr_rms_l, &self.dr_peaks_l);
        let dr_r = compute_tt_dr(&self.dr_rms_r, &self.dr_peaks_r);
        let dr = match (dr_l, dr_r) {
            (Some(l), Some(r)) if !self.is_mono => Some(0.5 * (l + r)),
            (Some(l), _) => Some(l),
            (_, Some(r)) => Some(r),
            _ => None,
        };

        let lufs_i = compute_bs1770_integrated_lufs(&self.blocks_400ms);
        let lra = compute_ebu_lra(&self.blocks_3s);

        let sample_peak_dbfs = lin_to_db(self.sample_peak_linear);
        let true_peak_lin = self.true_peak_meter.peak.max(self.sample_peak_linear);
        let true_peak_dbtp = lin_to_db(true_peak_lin);
        let plr = lufs_i.map(|l| true_peak_dbtp - l);

        // Limiter ceiling density: % of active samples within 0.1 dB and 0.5 dB of track sample peak.
        let peak_bin = if self.sample_peak_linear > 1e-3 {
            ((-sample_peak_dbfs) * 10.0).floor().clamp(0.0, (HIST_BINS - 1) as f64) as usize
        } else {
            HIST_BINS - 1
        };
        let (limiter_pct_01db, limiter_pct_05db) = if self.active_samples > 0 {
            let hi_01 = (peak_bin + 1).min(HIST_BINS - 1);
            let hi_05 = (peak_bin + 5).min(HIST_BINS - 1);
            let c01: u64 = self.amp_hist[peak_bin..=hi_01].iter().sum();
            let c05: u64 = self.amp_hist[peak_bin..=hi_05].iter().sum();
            (
                100.0 * (c01 as f64) / (self.active_samples as f64),
                100.0 * (c05 as f64) / (self.active_samples as f64),
            )
        } else {
            (0.0, 0.0)
        };

        let crest_mean_db = if !self.crest_1s_db.is_empty() {
            Some(self.crest_1s_db.iter().sum::<f64>() / (self.crest_1s_db.len() as f64))
        } else {
            None
        };

        let total_samples_both = (self.total_frames * 2).max(1) as f64;
        let clipped_pct = 100.0 * (self.clipped_samples as f64) / total_samples_both;

        if let Some(v) = dr {
            metrics.insert("dr".into(), v);
        }
        if let Some(v) = dr_l {
            metrics.insert("dr_left".into(), v);
        }
        if let Some(v) = dr_r {
            metrics.insert("dr_right".into(), v);
        }
        if let Some(v) = lufs_i {
            metrics.insert("lufs_i".into(), v);
        }
        if let Some(v) = lra {
            metrics.insert("lra".into(), v);
        }
        if let Some(v) = plr {
            metrics.insert("plr".into(), v);
        }
        if let Some(v) = crest_mean_db {
            metrics.insert("crest_factor_db".into(), v);
        }
        metrics.insert("sample_peak_dbfs".into(), sample_peak_dbfs);
        metrics.insert("true_peak_dbtp".into(), true_peak_dbtp);
        metrics.insert("clipped_runs".into(), f64::from(self.clipped_runs));
        metrics.insert("clipped_samples".into(), self.clipped_samples as f64);
        metrics.insert("clipped_pct".into(), clipped_pct);
        metrics.insert(
            "intersample_overs".into(),
            self.true_peak_meter.intersample_overs as f64,
        );
        metrics.insert("limiter_pct_01db".into(), limiter_pct_01db);
        metrics.insert("limiter_pct_05db".into(), limiter_pct_05db);

        // Dynamic class & loudness_war detection
        let (dyn_class, lw_verdict, lw_conf) = if duration_s < 2.0 || dr.is_none() {
            ("unknown", DetectorVerdict::Inconclusive, 0.3)
        } else {
            let dr_v = dr.unwrap();
            let plr_v = plr.unwrap_or(dr_v + 2.0);
            if dr_v <= 5.0 || (clipped_pct >= 0.5 && self.clipped_runs >= 10) {
                ("destroyed", DetectorVerdict::Positive, 0.95)
            } else if dr_v <= 7.0 && (plr_v <= 9.5 || limiter_pct_01db >= 0.1) {
                ("loudness_war", DetectorVerdict::Positive, 0.88)
            } else if dr_v <= 7.5 {
                ("loudness_war", DetectorVerdict::Inconclusive, 0.65)
            } else if dr_v < 12.0 {
                ("moderate", DetectorVerdict::Negative, 0.90)
            } else {
                ("natural", DetectorVerdict::Negative, 0.95)
            }
        };

        detections.push(DetectionRecord::new(
            "loudness_war",
            lw_verdict,
            lw_conf,
            json!({
                "class": dyn_class,
                "dr": dr,
                "lra": lra,
                "plr": plr,
                "lufs_i": lufs_i,
                "limiter_pct_01db": limiter_pct_01db,
                "limiter_pct_05db": limiter_pct_05db,
            }),
        ));

        // Clipping detection: require meaningful clipping rate so isolated transient touches
        // on long live recordings don't trigger a full clipping flag.
        let clips_per_min = if duration_s > 1.0 {
            f64::from(self.clipped_runs) / (duration_s / 60.0)
        } else {
            0.0
        };
        let clip_verdict = if clipped_pct >= 0.02 || (self.clipped_runs >= 10 && clips_per_min >= 5.0) {
            DetectorVerdict::Positive
        } else if self.clipped_runs >= 3 || clipped_pct >= 0.002 {
            DetectorVerdict::Inconclusive
        } else {
            DetectorVerdict::Negative
        };
        detections.push(DetectionRecord::new(
            "clipping",
            clip_verdict,
            if self.clipped_runs >= 5 { 0.96 } else { 0.85 },
            json!({
                "clipped_runs": self.clipped_runs,
                "clipped_samples": self.clipped_samples,
                "clipped_pct": clipped_pct,
                "clips_per_min": clips_per_min,
            }),
        ));

        // Inter-sample overs (> 0.0 dBTP)
        let iso_verdict = if true_peak_dbtp > 0.3 && self.true_peak_meter.intersample_overs >= 4 {
            DetectorVerdict::Positive
        } else if true_peak_dbtp > 0.05 && self.true_peak_meter.intersample_overs >= 1 {
            DetectorVerdict::Inconclusive
        } else {
            DetectorVerdict::Negative
        };
        detections.push(DetectionRecord::new(
            "intersample_overs",
            iso_verdict,
            0.92,
            json!({
                "true_peak_dbtp": true_peak_dbtp,
                "overs_count": self.true_peak_meter.intersample_overs,
            }),
        ));

        (lra, self.envelope_1s_db)
    }
}

/// TT / foobar2000 DR Meter algorithm on per-3s block RMS & peak arrays.
fn compute_tt_dr(rms_blocks: &[f64], peak_blocks: &[f64]) -> Option<f64> {
    if rms_blocks.is_empty() || peak_blocks.is_empty() {
        return None;
    }
    let mut rms_sorted = rms_blocks.to_vec();
    rms_sorted.sort_by(|a, b| b.total_cmp(a)); // descending
    let top_count = (rms_sorted.len() / 5).max(1);
    let top_mean_sq = rms_sorted[..top_count]
        .iter()
        .map(|&v| v * v)
        .sum::<f64>()
        / (top_count as f64);
    let top_rms = top_mean_sq.sqrt();

    let mut peaks_sorted = peak_blocks.to_vec();
    peaks_sorted.sort_by(|a, b| b.total_cmp(a)); // descending
    let ref_peak = if peaks_sorted.len() >= 2 {
        peaks_sorted[1]
    } else {
        peaks_sorted[0]
    };

    if top_rms <= 1e-12 || ref_peak <= 1e-12 {
        return None;
    }
    Some((20.0 * (ref_peak / top_rms).log10()).max(0.0))
}

fn compute_bs1770_integrated_lufs(blocks: &[f64]) -> Option<f64> {
    if blocks.is_empty() {
        return None;
    }
    let abs_gate = 10.0_f64.powf((-70.0 + 0.691) / 10.0);
    let mut sum_abs = 0.0;
    let mut cnt_abs = 0usize;
    for &z in blocks {
        if z >= abs_gate {
            sum_abs += z;
            cnt_abs += 1;
        }
    }
    if cnt_abs == 0 {
        return None;
    }
    let rel_gate = (sum_abs / (cnt_abs as f64)) * 0.1; // -10 LU
    let mut sum_rel = 0.0;
    let mut cnt_rel = 0usize;
    for &z in blocks {
        if z >= abs_gate && z >= rel_gate {
            sum_rel += z;
            cnt_rel += 1;
        }
    }
    if cnt_rel == 0 {
        return None;
    }
    Some(-0.691 + 10.0 * (sum_rel / (cnt_rel as f64)).max(1e-24).log10())
}

/// EBU Tech 3342 Loudness Range (LRA) in LU from 3 s short-term K-weighted blocks.
fn compute_ebu_lra(blocks_3s: &[f64]) -> Option<f64> {
    if blocks_3s.len() < 2 {
        return None;
    }
    let abs_gate = 10.0_f64.powf((-70.0 + 0.691) / 10.0);
    let mut sum_abs = 0.0;
    let mut cnt_abs = 0usize;
    for &z in blocks_3s {
        if z >= abs_gate {
            sum_abs += z;
            cnt_abs += 1;
        }
    }
    if cnt_abs == 0 {
        return None;
    }
    let rel_gate = (sum_abs / (cnt_abs as f64)) * 0.01; // -20 LU
    let mut lufs_vals: Vec<f64> = blocks_3s
        .iter()
        .copied()
        .filter(|&z| z >= abs_gate && z >= rel_gate)
        .map(|z| -0.691 + 10.0 * z.max(1e-24).log10())
        .collect();
    if lufs_vals.len() < 2 {
        return Some(0.0);
    }
    lufs_vals.sort_by(|a, b| a.total_cmp(b));
    let p10 = percentile(&lufs_vals, 0.10);
    let p95 = percentile(&lufs_vals, 0.95);
    Some((p95 - p10).max(0.0))
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    let idx = ((sorted.len() - 1) as f64 * p.clamp(0.0, 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn lin_to_db(v: f64) -> f64 {
    if v > 1e-12 {
        20.0 * v.log10()
    } else {
        -144.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dr_distinguishes_dynamic_vs_brickwall_crushed() {
        let fs = 44_100u32;
        let dur_s = 12usize;
        let n = fs as usize * dur_s;

        // Dynamic signal: quiet base (-22 dBFS) with crisp transient peaks near -1 dBFS every 0.5 s
        let mut dyn_l = vec![0.0; n];
        for i in 0..n {
            let t = i as f64 / fs as f64;
            let phase_in_half = i % (fs as usize / 2);
            let env = if phase_in_half < 400 {
                0.9 * (-(phase_in_half as f64) / 80.0).exp()
            } else {
                0.08
            };
            dyn_l[i] = env * (2.0 * PI * 440.0 * t).sin();
        }

        let mut a1 = DynamicsAnalyzer::new(fs, 16, false);
        a1.push_stereo(&dyn_l, &dyn_l);
        let mut m1 = BTreeMap::new();
        let mut d1 = Vec::new();
        a1.finalize(&mut m1, &mut d1);

        // Brickwall-crushed square-ish limited signal (hard clipped at full scale 1.0)
        let crushed: Vec<f64> = (0..n)
            .map(|i| {
                let t = i as f64 / fs as f64;
                ((2.0 * PI * 440.0 * t).sin() * 8.0).clamp(-1.0, 1.0)
            })
            .collect();
        let mut a2 = DynamicsAnalyzer::new(fs, 16, false);
        a2.push_stereo(&crushed, &crushed);
        let mut m2 = BTreeMap::new();
        let mut d2 = Vec::new();
        a2.finalize(&mut m2, &mut d2);

        let dr_dyn = m1["dr"];
        let dr_crushed = m2["dr"];
        assert!(dr_dyn >= 12.0, "expected dynamic DR >= 12, got {dr_dyn}");
        assert!(dr_crushed <= 4.0, "expected crushed DR <= 4, got {dr_crushed}");
        assert_eq!(
            d2.iter().find(|d| d.detector == "loudness_war").unwrap().verdict,
            DetectorVerdict::Positive
        );
        assert_eq!(
            d2.iter().find(|d| d.detector == "clipping").unwrap().verdict,
            DetectorVerdict::Positive
        );
    }
}
