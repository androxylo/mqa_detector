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

    // Per-1024-sample-frame MDCT HF zero-hole detector (catches 320 kbps AAC-LC / MP3 transcodes
    // even when average spectrum has no 17 kHz brickwall cutoff).
    r2c_1024: Option<Arc<dyn RealToComplex<f64>>>,
    hann_1024: Vec<f64>,
    aac_pending: Vec<f64>,
    aac_time: Vec<f64>,
    aac_spec: Vec<Complex<f64>>,
    aac_scratch: Vec<Complex<f64>>,
    aac_frames_analyzed: u64,
    aac_active_frames: u64,
    aac_dead_75: u64,
    aac_dead_85: u64,
    aac_hf_ratios_db: Vec<f32>,

    // Bounded contiguous active excerpt (~3.0 s at 44.1/48 kHz) for offset-aligned MP3 (576)
    // and AAC (1024) MDCT quantization-sparsity & sfb21 toggling analysis.
    grid_started: bool,
    grid_start_frame: Option<u64>,
    grid_gate_block_start: u64,
    grid_gate_mid: Vec<f64>,
    grid_gate_side: Vec<f64>,
    grid_mid: Vec<f64>,
    grid_side: Vec<f64>,
    grid_mid_energy: f64,
    grid_side_energy: f64,
}

const AAC_FRAME_LEN: usize = 1_024;
const MAX_AAC_CHECK_FRAMES: u64 = 5_200; // ~120 seconds at 44.1 kHz
const FRAME_GRID_CAPTURE_LEN: usize = 131_072; // ~2.97 s at 44.1 kHz, ~2.73 s at 48 kHz
const FRAME_GRID_GATE_BLOCK: usize = 1_024; // Fixed gate block size, invariant to FLAC framing
const FRAME_GRID_MAX_FRAMES: usize = 24;
const FRAME_GRID_MIN_ACTIVE_RMS_SQ: f64 = 3.162e-5; // ~ -45 dBFS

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

        let enable_aac = sr == 44_100 || sr == 48_000;
        let (r2c_1024, hann_1024, aac_time, aac_spec, aac_scratch) = if enable_aac {
            let plan = planner.plan_fft_forward(AAC_FRAME_LEN);
            let h: Vec<f64> = (0..AAC_FRAME_LEN)
                .map(|i| 0.5 * (1.0 - (2.0 * PI * (i as f64) / (AAC_FRAME_LEN as f64)).cos()))
                .collect();
            let spec = plan.make_output_vec();
            let scr = plan.make_scratch_vec();
            (Some(plan), h, vec![0.0; AAC_FRAME_LEN], spec, scr)
        } else {
            (None, Vec::new(), Vec::new(), Vec::new(), Vec::new())
        };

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
            r2c_1024,
            hann_1024,
            aac_pending: Vec::with_capacity(if enable_aac { AAC_FRAME_LEN * 2 } else { 0 }),
            aac_time,
            aac_spec,
            aac_scratch,
            aac_frames_analyzed: 0,
            aac_active_frames: 0,
            aac_dead_75: 0,
            aac_dead_85: 0,
            aac_hf_ratios_db: Vec::new(),
            grid_started: false,
            grid_start_frame: None,
            grid_gate_block_start: 0,
            grid_gate_mid: Vec::with_capacity(if enable_aac { FRAME_GRID_GATE_BLOCK } else { 0 }),
            grid_gate_side: Vec::with_capacity(if enable_aac && !is_mono {
                FRAME_GRID_GATE_BLOCK
            } else {
                0
            }),
            grid_mid: Vec::with_capacity(if enable_aac {
                FRAME_GRID_CAPTURE_LEN
            } else {
                0
            }),
            grid_side: Vec::with_capacity(if enable_aac && !is_mono {
                FRAME_GRID_CAPTURE_LEN
            } else {
                0
            }),
            grid_mid_energy: 0.0,
            grid_side_energy: 0.0,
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
                    .process_with_scratch(
                        &mut self.fft_time,
                        &mut self.fft_spec,
                        &mut self.fft_scratch,
                    )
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
                            for (acc, c) in self.psd_side_sum.iter_mut().zip(self.fft_spec.iter()) {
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

        // Per-1024-sample-frame MDCT HF zero-hole scan (44.1 / 48 kHz, first ~120 s)
        if self.r2c_1024.is_some() && self.aac_frames_analyzed < MAX_AAC_CHECK_FRAMES {
            if self.is_mono {
                self.aac_pending.extend_from_slice(&left[..n]);
            } else {
                self.aac_pending.reserve(n);
                for i in 0..n {
                    self.aac_pending.push(0.5 * (left[i] + right[i]));
                }
            }
            let bin_hz = (self.sample_rate as f64) / (AAC_FRAME_LEN as f64);
            let mid_lo = (1_000.0 / bin_hz).floor() as usize;
            let mid_hi = ((8_000.0 / bin_hz).ceil() as usize).min(AAC_FRAME_LEN / 2);
            let hf_lo = (18_000.0 / bin_hz).floor() as usize;
            let hf_hi = (((self.sample_rate as f64 * 0.5 - 550.0).min(21_500.0) / bin_hz).ceil()
                as usize)
                .min(AAC_FRAME_LEN / 2);

            let mut aoff = 0usize;
            if let Some(plan) = self.r2c_1024.as_ref() {
                while self.aac_pending.len() - aoff >= AAC_FRAME_LEN
                    && self.aac_frames_analyzed < MAX_AAC_CHECK_FRAMES
                {
                    let seg = &self.aac_pending[aoff..aoff + AAC_FRAME_LEN];
                    for j in 0..AAC_FRAME_LEN {
                        self.aac_time[j] = seg[j] * self.hann_1024[j];
                    }
                    if plan
                        .process_with_scratch(
                            &mut self.aac_time,
                            &mut self.aac_spec,
                            &mut self.aac_scratch,
                        )
                        .is_ok()
                    {
                        let mut mid_sum = 0.0;
                        let mid_cnt = (mid_hi - mid_lo + 1).max(1) as f64;
                        for c in &self.aac_spec[mid_lo..=mid_hi] {
                            mid_sum += c.re * c.re + c.im * c.im;
                        }
                        // Normalize roughly to match unscaled FFT magnitude squared -> active frame threshold
                        let e_mid =
                            (mid_sum / mid_cnt) / ((AAC_FRAME_LEN as f64) * (AAC_FRAME_LEN as f64));
                        if e_mid >= 1e-11 && hf_hi > hf_lo {
                            let mut hf_sum = 0.0;
                            let hf_cnt = (hf_hi - hf_lo + 1) as f64;
                            for c in &self.aac_spec[hf_lo..=hf_hi] {
                                hf_sum += c.re * c.re + c.im * c.im;
                            }
                            let e_hf = (hf_sum / hf_cnt)
                                / ((AAC_FRAME_LEN as f64) * (AAC_FRAME_LEN as f64));
                            let ratio_db = 10.0 * ((e_hf + 1e-30) / (e_mid + 1e-30)).log10();
                            self.aac_active_frames += 1;
                            if ratio_db < -75.0 {
                                self.aac_dead_75 += 1;
                            }
                            if ratio_db < -85.0 {
                                self.aac_dead_85 += 1;
                            }
                            self.aac_hf_ratios_db.push(ratio_db as f32);
                        }
                    }
                    self.aac_frames_analyzed += 1;
                    aoff += AAC_FRAME_LEN;
                }
            }
            if aoff > 0 {
                self.aac_pending.drain(..aoff);
            }
            if self.aac_frames_analyzed >= MAX_AAC_CHECK_FRAMES {
                self.aac_pending.clear();
            }
        }

        // Capture a contiguous active excerpt (~3.0 s) at 44.1/48 kHz for MP3 (576) / AAC (1024)
        // offset-aligned MDCT frame-grid analysis. The active-RMS gate runs on fixed-size
        // FRAME_GRID_GATE_BLOCK windows so results are strictly invariant to FLAC block framing.
        if self.r2c_1024.is_some() && self.grid_mid.len() < FRAME_GRID_CAPTURE_LEN && n > 0 {
            for i in 0..n {
                if self.grid_mid.len() >= FRAME_GRID_CAPTURE_LEN {
                    break;
                }
                let m = if self.is_mono {
                    left[i]
                } else {
                    0.5 * (left[i] + right[i])
                };
                let sd = if self.is_mono {
                    0.0
                } else {
                    0.5 * (left[i] - right[i])
                };
                if self.grid_started {
                    self.grid_mid_energy += m * m;
                    self.grid_mid.push(m);
                    if !self.is_mono {
                        self.grid_side_energy += sd * sd;
                        self.grid_side.push(sd);
                    }
                } else {
                    self.grid_gate_mid.push(m);
                    if !self.is_mono {
                        self.grid_gate_side.push(sd);
                    }
                    if self.grid_gate_mid.len() == FRAME_GRID_GATE_BLOCK {
                        let mut sq = 0.0;
                        if self.is_mono {
                            for &gm in &self.grid_gate_mid {
                                sq += gm * gm;
                            }
                        } else {
                            for (&gm, &gs) in self.grid_gate_mid.iter().zip(&self.grid_gate_side) {
                                sq += gm * gm + gs * gs;
                            }
                        }
                        if sq / (FRAME_GRID_GATE_BLOCK as f64) >= FRAME_GRID_MIN_ACTIVE_RMS_SQ {
                            self.grid_started = true;
                            self.grid_start_frame = Some(self.grid_gate_block_start);
                            let take = (FRAME_GRID_CAPTURE_LEN - self.grid_mid.len())
                                .min(self.grid_gate_mid.len());
                            for j in 0..take {
                                let gm = self.grid_gate_mid[j];
                                self.grid_mid_energy += gm * gm;
                                self.grid_mid.push(gm);
                                if !self.is_mono {
                                    let gs = self.grid_gate_side[j];
                                    self.grid_side_energy += gs * gs;
                                    self.grid_side.push(gs);
                                }
                            }
                            self.grid_gate_mid.clear();
                            self.grid_gate_side.clear();
                        } else {
                            self.grid_gate_mid.clear();
                            self.grid_gate_side.clear();
                            self.grid_gate_block_start = self
                                .grid_gate_block_start
                                .saturating_add(FRAME_GRID_GATE_BLOCK as u64);
                        }
                    }
                }
            }
        }
    }

    /// Finalize all spectral detectors; returns `spectral_mqa_hint` for the MQA detector.
    #[allow(clippy::too_many_arguments)]
    pub fn finalize(
        &self,
        header: &FlacHeaderInfo,
        decoded_frames: u64,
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

        let mid_power: f64 = self.psd_mid_sum.iter().copied().sum();
        let side_power: f64 = self.psd_side_sum.iter().copied().sum();
        let using_side_psd = !self.is_mono && side_power > 4.0 * mid_power && side_power > 0.0;
        let primary_psd = if using_side_psd {
            &self.psd_side_sum
        } else {
            &self.psd_mid_sum
        };

        let ref_mid_db =
            band_db(primary_psd, 1_000.0, 10_000.0_f64.min(nyq_f * 0.8)).unwrap_or(-60.0);

        // 1. Fake hi-res: test BOTH 22.05 kHz and 24.0 kHz 1x edges (and both 44.1/48 kHz 2x edges
        // for >= 176.4 kHz) regardless of carrier rate family to catch cross-family upsamples.
        let (fake_hires_verdict, fake_hires_detail);
        let (dsd_verdict, dsd_detail);
        if self.sample_rate >= 88_200 {
            let pre_cliff_db = band_db(primary_psd, 12_000.0, 18_500.0).unwrap_or(-144.0);
            let above_25k_db =
                band_db(primary_psd, 25_500.0, (0.46 * fs).min(44_000.0)).unwrap_or(-144.0);
            let rel_above_25k = ref_mid_db - above_25k_db;

            let drop_thresh = if orig_rate_below { 20.0 } else { 28.0 };
            let floor_thresh = if orig_rate_below { 45.0 } else { 55.0 };

            let edges_1x: &[(f64, f64, f64, f64, u32)] = &[
                (19_000.0, 21_200.0, 22_800.0, 26_500.0, 22_050),
                (19_500.0, 22_800.0, 24_800.0, 29_000.0, 24_000),
            ];
            let mut matched_1x: Option<(f64, u32)> = None;
            let mut best_1x = (0.0_f64, 22_050u32, false);
            for &(pre_lo, pre_hi, post_lo, post_hi, f_eff) in edges_1x {
                let edge_lo_db = band_db(primary_psd, pre_lo, pre_hi).unwrap_or(-144.0);
                let edge_hi_db = band_db(primary_psd, post_lo, post_hi).unwrap_or(-144.0);
                let drop = edge_lo_db - edge_hi_db;
                let has_hf =
                    (pre_cliff_db - ref_mid_db) > -42.0 && (edge_lo_db - ref_mid_db) > -52.0;
                if has_hf && drop > best_1x.0 {
                    best_1x = (drop, f_eff, true);
                }
                // Prefer the tighter 22.05 kHz edge when it already clears the cliff threshold;
                // a 24 kHz window sits farther from a 20.5 kHz skirt and would otherwise win on leakage.
                if matched_1x.is_none() && has_hf && drop >= drop_thresh {
                    matched_1x = Some((drop, f_eff));
                }
            }
            let (cliff_drop_1x, f_eff_1x, has_hf_music) = match matched_1x {
                Some((d, f)) => (d, f, true),
                None => best_1x,
            };

            // Also check BOTH 44.1 / 48 kHz 2x -> 4x upsampling cliffs for >= 176.4 kHz files
            let mut upsampled_2x = false;
            let mut cliff_drop_2x = 0.0;
            let mut f_eff_2x = 44_100u32;
            if self.sample_rate >= 176_400 {
                let edges_2x: &[(f64, f64, f64, f64, u32)] = &[
                    (36_000.0, 42_000.0, 46_000.0, 56_000.0, 44_100),
                    (38_000.0, 45_500.0, 50_000.0, 62_000.0, 48_000),
                ];
                for &(p2_lo, p2_hi, q2_lo, q2_hi, f_eff) in edges_2x {
                    if let (Some(b_pre), Some(b_post)) = (
                        band_db(primary_psd, p2_lo, p2_hi),
                        band_db(primary_psd, q2_lo, q2_hi),
                    ) {
                        let d2 = b_pre - b_post;
                        if !upsampled_2x
                            && (b_pre - ref_mid_db) > -55.0
                            && d2 >= 28.0
                            && (ref_mid_db - b_post) >= 58.0
                        {
                            cliff_drop_2x = d2;
                            f_eff_2x = f_eff;
                            upsampled_2x = true;
                        }
                    }
                }
            }

            if has_hf_music && cliff_drop_1x >= drop_thresh && rel_above_25k >= floor_thresh {
                effective_bandwidth_hz = f_eff_1x;
                fake_hires_verdict = DetectorVerdict::Positive;
            } else if upsampled_2x {
                effective_bandwidth_hz = f_eff_2x;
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
                "using_side_psd": using_side_psd,
            });

            // OQ-37 Ultrasonic ADC/DSD noise shelf
            let (lo_b, hi_b) = if self.sample_rate >= 176_400 {
                (
                    band_db(primary_psd, 22_000.0, 36_000.0).unwrap_or(-144.0),
                    band_db(primary_psd, 45_000.0, (0.48 * fs).max(50_000.0)).unwrap_or(-144.0),
                )
            } else {
                (
                    band_db(primary_psd, 20_000.0, 30_000.0).unwrap_or(-144.0),
                    band_db(primary_psd, 36_000.0, 0.48 * fs).unwrap_or(-144.0),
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

        // 2. Lossy origin cutoff (M18 + M19 spectral cliff + per-frame 1024-sample AAC MDCT HF zero-hole detection)
        let is_lavf_24bit = header.bits_per_sample >= 24
            && (self.sample_rate == 44_100 || self.sample_rate == 48_000)
            && header.tags.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("ENCODER")
                    && v.trim().to_ascii_lowercase().starts_with("lavf")
            });
        let aac_frame_aligned = (self.sample_rate == 44_100 || self.sample_rate == 48_000)
            && decoded_frames >= 44_100
            && decoded_frames.is_multiple_of(AAC_FRAME_LEN as u64);
        let mp3_frame_aligned = (self.sample_rate == 44_100 || self.sample_rate == 48_000)
            && decoded_frames >= 44_100
            && decoded_frames.is_multiple_of(1_152);
        let codec_frame_aligned = aac_frame_aligned || mp3_frame_aligned;

        let (hf_dead_75_pct, hf_dead_85_pct, hf_mid_p05_db, hf_mid_p90_db) =
            if self.aac_active_frames >= 20 {
                let act = self.aac_active_frames as f64;
                let d75 = 100.0 * (self.aac_dead_75 as f64) / act;
                let d85 = 100.0 * (self.aac_dead_85 as f64) / act;
                let mut sorted = self.aac_hf_ratios_db.clone();
                sorted.sort_by(|a, b| a.total_cmp(b));
                let p05_idx = ((sorted.len() - 1) as f64 * 0.05).round() as usize;
                let p90_idx = ((sorted.len() - 1) as f64 * 0.90).round() as usize;
                let p05 = f64::from(sorted[p05_idx]);
                let p90 = f64::from(sorted[p90_idx]);
                metrics.insert("mdct_hf_dead85_pct".into(), d85);
                metrics.insert("mdct_hf_mid_p05_db".into(), p05);
                metrics.insert("mdct_hf_mid_spread_db".into(), p90 - p05);
                (d75, d85, p05, p90)
            } else {
                (0.0, 0.0, 0.0, 0.0)
            };

        // Bimodal MDCT HF zero-holes on codec-frame-aligned audio (AAC 1024 / MP3 1152):
        // active HF exists in loud frames (p90) yet drops by >= 40 dB into <-100 dB digital-zero
        // scalefactor holes on >= 15% of frames.
        let mdct_bimodal_lossy = codec_frame_aligned
            && self.aac_active_frames >= 50
            && hf_dead_85_pct >= 15.0
            && hf_mid_p05_db <= -100.0
            && (hf_mid_p90_db - hf_mid_p05_db) >= 40.0;
        // Combined AAC-in-24-bit-FLAC suspicion: FFmpeg Lavf 24-bit 44.1/48k with exact
        // 1024-sample AAC frame alignment stays Inconclusive unless bimodal MDCT dropouts,
        // confirmed frame-grid sparsity, or a <= 17 kHz brickwall cliff also fire (DSP-8).
        let aac_lavf24_suspected = aac_frame_aligned && is_lavf_24bit;

        // Offset-aligned full-band MDCT frame-grid scan (MP3 576 / AAC 1024).
        let grid_signal = if !self.is_mono
            && self.grid_side_energy > 4.0 * self.grid_mid_energy
            && self.grid_side.len() == self.grid_mid.len()
        {
            &self.grid_side
        } else {
            &self.grid_mid
        };
        let frame_grid = if matches!(self.sample_rate, 44_100 | 48_000) {
            analyze_best_frame_grid(grid_signal, self.sample_rate)
        } else {
            None
        };
        let grid_base = self.grid_start_frame.unwrap_or(0);
        let (
            frame_grid_codec,
            frame_grid_offset,
            frame_grid_sparsity,
            frame_grid_contrast,
            frame_grid_z,
            sfb21_toggle_pct,
            sfb21_toggle_contrast,
        ) = if let Some(ref fg) = frame_grid {
            let file_aligned_off =
                ((grid_base + (fg.best_offset as u64)) % (fg.half_n as u64)) as usize;
            metrics.insert("frame_grid_sparsity".into(), fg.best_sparsity);
            metrics.insert("sfb21_toggle_pct".into(), fg.best_toggle_pct);
            (
                Some(fg.codec),
                Some(file_aligned_off),
                fg.best_sparsity,
                fg.alignment_contrast,
                fg.alignment_z,
                fg.best_toggle_pct,
                fg.toggle_contrast,
            )
        } else {
            (None, None, 0.0, 0.0, 0.0, 0.0, 0.0)
        };
        let frame_grid_confirmed =
            frame_grid_sparsity >= 0.45 && frame_grid_contrast >= 0.18 && frame_grid_z >= 5.0;
        let frame_grid_suspected = !frame_grid_confirmed
            && ((frame_grid_sparsity >= 0.25
                && frame_grid_contrast >= 0.10
                && frame_grid_z >= 3.5)
                || (sfb21_toggle_pct >= 20.0
                    && sfb21_toggle_contrast >= 8.0
                    && frame_grid_sparsity >= 0.15));

        let (lossy_verdict, lossy_conf, cutoff_est, max_steepness_db) = if self.sample_rate < 40_000
        {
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
            // Scan candidate brick-wall MP3/AAC cutoffs (15.5..=20.0 kHz)
            // using narrow adjacent bands (800 Hz below vs 1200 Hz above) to distinguish true
            // codec brickwalls from naturally dark analog recordings.
            let candidates: &[(f64, u32)] = &[
                (15_500.0, 15_500),
                (16_000.0, 16_000),
                (17_000.0, 17_000),
                (17_500.0, 17_500),
                (18_000.0, 18_000),
                (19_000.0, 19_000),
                (19_500.0, 19_500),
                (20_000.0, 20_000),
            ];
            let mut best_cliff: Option<(u32, f64, f64)> = None; // (cutoff_hz, steepness_db, floor_below_mid)
            for &(fc, label_hz) in candidates {
                let Some(below) = band_db(primary_psd, fc - 1_000.0, fc - 200.0) else {
                    continue;
                };
                let Some(above) = band_db(primary_psd, fc + 300.0, fc + 1_500.0) else {
                    continue;
                };
                // Also ensure spectrum stays dead above the shelf up near Nyquist
                let hi_end = (nyq_f - 600.0).min(21_400.0);
                let upper_floor = band_db(primary_psd, fc + 400.0, hi_end).unwrap_or(above);
                let steep = below - above;
                let floor_rel = ref_mid_db - upper_floor;
                let has_below_music = (below - ref_mid_db) > -44.0;
                if has_below_music
                    && steep >= 24.0
                    && floor_rel >= 48.0
                    && best_cliff.is_none_or(|(_, s, _)| steep > s)
                {
                    best_cliff = Some((label_hz, steep, floor_rel));
                }
            }

            if let Some((fc_hz, steep, floor_rel)) = best_cliff {
                effective_bandwidth_hz = effective_bandwidth_hz.min(fc_hz);
                // M2: Metadata tags must NEVER lower the spectral threshold to Positive (hard gate).
                if (fc_hz <= 17_000 && steep >= 30.0 && floor_rel >= 54.0)
                    || mdct_bimodal_lossy
                    || frame_grid_confirmed
                {
                    (
                        DetectorVerdict::Positive,
                        if frame_grid_confirmed && fc_hz > 17_000 {
                            0.91
                        } else {
                            0.92
                        },
                        Some(fc_hz),
                        steep,
                    )
                } else {
                    (DetectorVerdict::Inconclusive, 0.65, Some(fc_hz), steep)
                }
            } else if mdct_bimodal_lossy {
                (DetectorVerdict::Positive, 0.90, None, 0.0)
            } else if frame_grid_confirmed {
                (DetectorVerdict::Positive, 0.91, None, 0.0)
            } else if frame_grid_suspected {
                (DetectorVerdict::Inconclusive, 0.68, None, 0.0)
            } else if aac_lavf24_suspected {
                (DetectorVerdict::Inconclusive, 0.65, None, 0.0)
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
                "mdct_hf_dead85_pct": (hf_dead_85_pct * 10.0).round() / 10.0,
                "mdct_hf_dead75_pct": (hf_dead_75_pct * 10.0).round() / 10.0,
                "mdct_hf_mid_p05_db": (hf_mid_p05_db * 10.0).round() / 10.0,
                "mdct_hf_mid_p90_db": (hf_mid_p90_db * 10.0).round() / 10.0,
                "aac_frame_aligned": aac_frame_aligned,
                "lavf_24bit": is_lavf_24bit,
                "frame_grid_codec": frame_grid_codec,
                "frame_grid_offset": frame_grid_offset,
                "frame_grid_sparsity": (frame_grid_sparsity * 10_000.0).round() / 10_000.0,
                "frame_grid_contrast": (frame_grid_contrast * 10_000.0).round() / 10_000.0,
                "frame_grid_z": (frame_grid_z * 100.0).round() / 100.0,
                "sfb21_toggle_pct": (sfb21_toggle_pct * 10.0).round() / 10.0,
                "sfb21_toggle_contrast": (sfb21_toggle_contrast * 10.0).round() / 10.0,
            }),
        ));

        // 3. Pre-emphasis (M21: CUESHEET flag -> Positive; spectral shelf alone -> Inconclusive only)
        let shelf_diff = match (
            band_db(primary_psd, 1_000.0, 4_000.0),
            band_db(primary_psd, 8_000.0, 18_000.0),
        ) {
            (Some(lm), Some(up)) if lm > -60.0 => Some(up - lm),
            _ => None,
        };
        let shelf_suspected = self.sample_rate <= 48_000 && shelf_diff.is_some_and(|d| d > -2.5);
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
            band_db(primary_psd, 10_000.0, 14_200.0),
            band_db(primary_psd, 15_600.0, 18_200.0),
        ) {
            (Some(b10), Some(b15)) if (b10 - ref_mid_db) > -40.0 => Some(b10 - b15),
            _ => None,
        };
        let has_15k_lpf = lpf_15k_drop.is_some_and(|d| d >= 24.0);

        let pilot_prominence_db = match (
            band_max_db(primary_psd, 18_950.0, 19_050.0),
            band_db(primary_psd, 18_200.0, 18_700.0),
            band_db(primary_psd, 19_300.0, 19_800.0),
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
        if matches!(self.sample_rate, 44_100 | 48_000)
            && let (Some(b_14_17), Some(b_19_22)) = (
                band_db(primary_psd, 14_000.0, 17_000.0),
                band_db(primary_psd, 19_000.0, (nyq_f - 400.0).max(20_000.0)),
            )
            && b_19_22 > b_14_17 + 3.0
            && b_19_22 > -82.0
            && b_19_22 < -42.0
        {
            spectral_mqa_hint = true;
        }

        spectral_mqa_hint
    }
}

/// M2: Inspect only encoder provenance tags (`ENCODER`, `ENCODED_BY`, `ENCODEDBY`) for
/// codec-specific encoder identifiers — never `COMMENT`, `DESCRIPTION`, or `SOURCE` where
/// ordinary musical words ("Opus 28", "Flamenco", "Aachen") caused false positives.
fn detect_lossy_tags(header: &FlacHeaderInfo) -> Option<String> {
    for (k, v) in &header.tags {
        if matches!(
            k.to_ascii_uppercase().as_str(),
            "ENCODER" | "ENCODED_BY" | "ENCODEDBY"
        ) {
            let vu = v.to_ascii_uppercase();
            if matches_lossy_encoder_string(&vu) {
                return Some(format!("{k}={v}"));
            }
        }
    }
    None
}

pub(crate) fn matches_lossy_encoder_string(vu: &str) -> bool {
    // Prefix/versioned codec signatures safe against English/musical substrings
    const SUBSTR_PATTERNS: &[&str] = &[
        "LAME3.",
        "LIBMP3LAME",
        "LIBFDK_AAC",
        "FDK-AAC",
        "FDK AAC",
        "NERO AAC",
        "NEROAAC",
        "FRAUNHOFER",
        "LIBVORBIS",
        "OGGENC",
        "LIBOPUS",
        "OPUSENC",
    ];
    if SUBSTR_PATTERNS.iter().any(|p| vu.contains(p)) {
        return true;
    }

    // Check "LAME <digit>" (e.g. "LAME 3.99.5") without matching "Flamenco" / "Lament" / "Blame"
    let tokens: Vec<&str> = vu
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    for (i, &tok) in tokens.iter().enumerate() {
        if matches!(tok, "FDK" | "QAAC" | "FAAC" | "ITUNES") {
            return true;
        }
        if tok == "LAME"
            && tokens
                .get(i + 1)
                .is_some_and(|next| next.chars().next().is_some_and(|c| c.is_ascii_digit()))
        {
            return true;
        }
    }
    false
}

fn detect_dsd_tags(header: &FlacHeaderInfo) -> bool {
    header.tags.iter().any(|(k, v)| {
        let vu = v.to_ascii_uppercase();
        (k == "MEDIA" && vu.contains("SACD"))
            || (matches!(k.as_str(), "ENCODER" | "COMMENT" | "SOURCE")
                && (vu.contains("DSD") || vu.contains("SACD")))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MdctWindow {
    Sine,
    KbdAlpha4,
}

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    for k in 1..60 {
        let r = x / (2.0 * (k as f64));
        term *= r * r;
        sum += term;
    }
    sum
}

/// ISO/IEC 13818-7 / 14496-3 AAC long-block Kaiser-Bessel-Derived (KBD) window of length `2N`.
fn kbd_window(half_n: usize, alpha: f64) -> Vec<f64> {
    let n = half_n;
    let mut kaiser = Vec::with_capacity(n + 1);
    let mut total = 0.0;
    for j in 0..=n {
        let r = 2.0 * (j as f64) / (n as f64) - 1.0;
        let v = bessel_i0(PI * alpha * (1.0 - r * r).max(0.0).sqrt());
        kaiser.push(v);
        total += v;
    }
    let mut w = vec![0.0; 2 * n];
    let mut acc = 0.0;
    for i in 0..n {
        acc += kaiser[i];
        let val = (acc / total).sqrt();
        w[i] = val;
        w[2 * n - 1 - i] = val;
    }
    w
}

/// Exact fast Type-IV MDCT over `2N` samples using two `RealFft(2N)` transforms with either a
/// sine window (`w[n] = sin(pi * (n + 0.5) / (2N))`) or a KBD (`alpha = 4`) window, producing
/// `N` MDCT coefficients.
struct MdctPlan {
    half_n: usize,
    fft_len: usize,
    r2c: Arc<dyn RealToComplex<f64>>,
    pre_cos: Vec<f64>,
    pre_sin: Vec<f64>,
    post_cos: Vec<f64>,
    post_sin: Vec<f64>,
    buf_a: Vec<f64>,
    buf_b: Vec<f64>,
    spec_a: Vec<Complex<f64>>,
    spec_b: Vec<Complex<f64>>,
    scratch: Vec<Complex<f64>>,
}

impl MdctPlan {
    #[cfg(test)]
    fn new(planner: &mut RealFftPlanner<f64>, half_n: usize) -> Self {
        Self::new_with_window(planner, half_n, MdctWindow::Sine)
    }

    fn new_with_window(
        planner: &mut RealFftPlanner<f64>,
        half_n: usize,
        window: MdctWindow,
    ) -> Self {
        let fft_len = half_n * 2;
        let r2c = planner.plan_fft_forward(fft_len);
        let n_f = half_n as f64;
        let two_n = fft_len as f64;

        let win_vals: Vec<f64> = match window {
            MdctWindow::Sine => (0..fft_len)
                .map(|n| (PI * ((n as f64) + 0.5) / two_n).sin())
                .collect(),
            MdctWindow::KbdAlpha4 => kbd_window(half_n, 4.0),
        };

        let mut pre_cos = Vec::with_capacity(fft_len);
        let mut pre_sin = Vec::with_capacity(fft_len);
        for (n, &w) in win_vals.iter().enumerate() {
            let ang = PI * (n as f64) / two_n;
            pre_cos.push(w * ang.cos());
            pre_sin.push(-w * ang.sin());
        }

        let n0 = (n_f + 1.0) * 0.5;
        let mut post_cos = Vec::with_capacity(half_n);
        let mut post_sin = Vec::with_capacity(half_n);
        for k in 0..half_n {
            let ang = -PI * n0 * ((k as f64) + 0.5) / n_f;
            post_cos.push(ang.cos());
            post_sin.push(ang.sin());
        }

        Self {
            half_n,
            fft_len,
            spec_a: r2c.make_output_vec(),
            spec_b: r2c.make_output_vec(),
            scratch: r2c.make_scratch_vec(),
            r2c,
            pre_cos,
            pre_sin,
            post_cos,
            post_sin,
            buf_a: vec![0.0; fft_len],
            buf_b: vec![0.0; fft_len],
        }
    }

    fn forward(&mut self, block_2n: &[f64], out_n: &mut [f64]) {
        debug_assert_eq!(block_2n.len(), self.fft_len);
        debug_assert_eq!(out_n.len(), self.half_n);
        for n in 0..self.fft_len {
            let x = block_2n[n];
            self.buf_a[n] = x * self.pre_cos[n];
            self.buf_b[n] = x * self.pre_sin[n];
        }
        let _ = self
            .r2c
            .process_with_scratch(&mut self.buf_a, &mut self.spec_a, &mut self.scratch);
        let _ = self
            .r2c
            .process_with_scratch(&mut self.buf_b, &mut self.spec_b, &mut self.scratch);
        for k in 0..self.half_n {
            let zr = self.spec_a[k].re - self.spec_b[k].im;
            let zi = self.spec_a[k].im + self.spec_b[k].re;
            out_n[k] = zr * self.post_cos[k] - zi * self.post_sin[k];
        }
    }
}

#[derive(Debug, Clone)]
struct FrameGridResult {
    codec: &'static str,
    half_n: usize,
    best_offset: usize,
    best_sparsity: f64,
    alignment_contrast: f64,
    alignment_z: f64,
    best_toggle_pct: f64,
    toggle_contrast: f64,
}

fn median_slice(vals: &mut [f64]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    let mid = vals.len() / 2;
    if vals.len() % 2 == 1 {
        vals[mid]
    } else {
        0.5 * (vals[mid - 1] + vals[mid])
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_grid_offset(
    signal: &[f64],
    plan: &mut MdctPlan,
    coeffs: &mut [f64],
    start_base: usize,
    offset: usize,
    max_frames: usize,
    min_frames: usize,
    mid_lo: usize,
    mid_hi: usize,
    hf_lo: usize,
    hf_hi: usize,
    sfb21_lo: usize,
    sfb21_hi: usize,
) -> Option<(f64, f64)> {
    let n = plan.half_n;
    let two_n = plan.fft_len;
    if start_base + offset + two_n > signal.len() || hf_hi < hf_lo || mid_hi < mid_lo {
        return None;
    }
    let mid_count = (mid_hi - mid_lo + 1) as f64;
    let hf_count = (hf_hi - hf_lo + 1) as f64;
    let sfb21_count = (sfb21_hi.saturating_sub(sfb21_lo) + 1) as f64;

    let mut pos = start_base + offset;
    let mut evaluated = 0usize;
    let mut total_hf_bins = 0usize;
    let mut sparse_hf_bins = 0usize;
    let mut prev_sfb21_rel_db: Option<f64> = None;
    let mut toggle_pairs = 0usize;
    let mut toggle_hits = 0usize;

    while pos + two_n <= signal.len() && evaluated < max_frames {
        plan.forward(&signal[pos..pos + two_n], coeffs);
        let mut mid_sq = 0.0;
        for &c in &coeffs[mid_lo..=mid_hi] {
            mid_sq += c * c;
        }
        let mid_rms = (mid_sq / mid_count).sqrt();
        // Normalize against sqrt(N) so frame energy threshold is invariant between N=576 and N=1024
        let norm_rms = mid_rms / (n as f64).sqrt();
        if norm_rms >= 1e-4 {
            let zero_thresh = 1e-3 * mid_rms; // -60 dB below this frame's 1–8 kHz MDCT RMS
            for &c in &coeffs[hf_lo..=hf_hi] {
                if c.abs() < zero_thresh {
                    sparse_hf_bins += 1;
                }
            }
            total_hf_bins += hf_count as usize;

            if sfb21_hi >= sfb21_lo {
                let mut sfb_sq = 0.0;
                for &c in &coeffs[sfb21_lo..=sfb21_hi] {
                    sfb_sq += c * c;
                }
                let rel_db =
                    10.0 * ((sfb_sq / sfb21_count + 1e-30) / (mid_rms * mid_rms + 1e-30)).log10();
                if let Some(prev) = prev_sfb21_rel_db {
                    toggle_pairs += 1;
                    if (rel_db - prev).abs() >= 18.0 && rel_db.min(prev) <= -65.0 {
                        toggle_hits += 1;
                    }
                }
                prev_sfb21_rel_db = Some(rel_db);
            }
            evaluated += 1;
        }
        pos += n;
    }

    if evaluated < min_frames || total_hf_bins == 0 {
        return None;
    }
    let sparsity = (sparse_hf_bins as f64) / (total_hf_bins as f64);
    let toggle_pct = if toggle_pairs > 0 {
        100.0 * (toggle_hits as f64) / (toggle_pairs as f64)
    } else {
        0.0
    };
    Some((sparsity, toggle_pct))
}

fn scan_frame_grid_for_codec(
    planner: &mut RealFftPlanner<f64>,
    signal: &[f64],
    sample_rate: u32,
    half_n: usize,
    window: MdctWindow,
    codec: &'static str,
) -> Option<FrameGridResult> {
    if signal.len() < 28 * half_n {
        return None;
    }
    let nyq = (sample_rate as f64) * 0.5;
    let freq_per_bin = nyq / (half_n as f64);
    let max_bin = half_n - 1;

    let mid_lo = ((1_000.0 / freq_per_bin).floor() as usize).clamp(1, max_bin);
    let mid_hi = ((8_000.0 / freq_per_bin).ceil() as usize).clamp(mid_lo, max_bin);
    let hf_upper = 20_500.0_f64.min(0.47 * (sample_rate as f64));
    let hf_lo = ((12_000.0 / freq_per_bin).floor() as usize).clamp(1, max_bin);
    let hf_hi = ((hf_upper / freq_per_bin).ceil() as usize).clamp(hf_lo, max_bin);
    let sfb21_lo = ((16_000.0 / freq_per_bin).floor() as usize).clamp(1, max_bin);
    let sfb21_hi = ((hf_upper / freq_per_bin).ceil() as usize).clamp(sfb21_lo, max_bin);

    let mut plan = MdctPlan::new_with_window(planner, half_n, window);
    let mut coeffs = vec![0.0; half_n];
    // Start at `half_n` so every tested frame has full two-sided TDAC overlap-add coverage.
    let start_base = half_n;

    // Stage 1: Fast scan of EVERY offset `0..half_n` over 2 active frames purely to pick the
    // top 3 candidate offsets (never used for the baseline contrast/MAD — DSP-1).
    let mut stage1: Vec<(usize, f64)> = Vec::with_capacity(half_n);
    for off in 0..half_n {
        if let Some((sp, _)) = evaluate_grid_offset(
            signal,
            &mut plan,
            &mut coeffs,
            start_base,
            off,
            2,
            2,
            mid_lo,
            mid_hi,
            hf_lo,
            hf_hi,
            sfb21_lo,
            sfb21_hi,
        ) {
            stage1.push((off, sp));
        }
    }
    if stage1.len() < 16 {
        return None;
    }

    stage1.sort_by(|a, b| b.1.total_cmp(&a.1));

    // Stage 2: Verify the top 3 Stage-1 offsets across 24 active frames.
    let mut best: Option<(usize, f64, f64)> = None;
    for &(cand_off, _) in stage1.iter().take(3) {
        if let Some((sp, tog)) = evaluate_grid_offset(
            signal,
            &mut plan,
            &mut coeffs,
            start_base,
            cand_off,
            FRAME_GRID_MAX_FRAMES,
            8,
            mid_lo,
            mid_hi,
            hf_lo,
            hf_hi,
            sfb21_lo,
            sfb21_hi,
        ) && best.is_none_or(|(_, bsp, _)| sp > bsp)
        {
            best = Some((cand_off, sp, tog));
        }
    }
    let (best_offset, best_sparsity, best_toggle_pct) = best?;

    // Baseline sparsity and sfb21 toggling across 32 evenly spaced offsets using the exact same
    // frame count and start_base as Stage 2 so non-stationary lossless audio never spikes contrast.
    let base_step = (half_n / 32).max(1);
    let mut base_sp_vals: Vec<f64> = Vec::with_capacity(32);
    let mut base_tog_vals: Vec<f64> = Vec::with_capacity(32);
    for idx in 0..32 {
        let off = idx * base_step;
        if off == best_offset || off >= half_n {
            continue;
        }
        if let Some((sp, tog)) = evaluate_grid_offset(
            signal,
            &mut plan,
            &mut coeffs,
            start_base,
            off,
            FRAME_GRID_MAX_FRAMES,
            8,
            mid_lo,
            mid_hi,
            hf_lo,
            hf_hi,
            sfb21_lo,
            sfb21_hi,
        ) {
            base_sp_vals.push(sp);
            base_tog_vals.push(tog);
        }
    }
    if base_sp_vals.len() < 8 {
        return None;
    }

    let med_sp = median_slice(&mut base_sp_vals);
    let mut abs_devs: Vec<f64> = base_sp_vals.iter().map(|&v| (v - med_sp).abs()).collect();
    let mad = median_slice(&mut abs_devs);
    let scale = (1.4826 * mad).max(0.005);
    let med_tog = median_slice(&mut base_tog_vals);

    let alignment_contrast = (best_sparsity - med_sp).max(0.0);
    let alignment_z = alignment_contrast / scale;
    let toggle_contrast = (best_toggle_pct - med_tog).max(0.0);

    Some(FrameGridResult {
        codec,
        half_n,
        best_offset,
        best_sparsity,
        alignment_contrast,
        alignment_z,
        best_toggle_pct,
        toggle_contrast,
    })
}

/// Scan candidate MDCT frame grids across MP3 (576-point) and AAC (1024-point, sine and KBD
/// alpha=4 windows).
///
/// Note: MP3 Layer III actually uses a 32-band PQMF followed by 18-point MDCTs (hybrid
/// filterbank) rather than a single 576-point MDCT of the PCM, so `mp3_576` only detects plain
/// 576-point sine-window MDCT alignment.
fn analyze_best_frame_grid(signal: &[f64], sample_rate: u32) -> Option<FrameGridResult> {
    let mut planner = RealFftPlanner::<f64>::new();
    let candidates = [
        scan_frame_grid_for_codec(
            &mut planner,
            signal,
            sample_rate,
            576,
            MdctWindow::Sine,
            "mp3_576",
        ),
        scan_frame_grid_for_codec(
            &mut planner,
            signal,
            sample_rate,
            1024,
            MdctWindow::Sine,
            "aac_1024",
        ),
        scan_frame_grid_for_codec(
            &mut planner,
            signal,
            sample_rate,
            1024,
            MdctWindow::KbdAlpha4,
            "aac_1024_kbd",
        ),
    ];
    candidates.into_iter().flatten().max_by(|a, b| {
        a.alignment_contrast
            .total_cmp(&b.alignment_contrast)
            .then_with(|| a.alignment_z.total_cmp(&b.alignment_z))
    })
}

#[cfg(test)]
fn imdct_direct(coeffs_n: &[f64], out_2n: &mut [f64]) {
    let half_n = coeffs_n.len();
    let two_n = half_n * 2;
    debug_assert_eq!(out_2n.len(), two_n);
    let n_f = half_n as f64;
    let n0 = (n_f + 1.0) * 0.5;
    let norm = 2.0 / n_f;
    for (n, dst) in out_2n.iter_mut().enumerate() {
        let w = (PI * ((n as f64) + 0.5) / (two_n as f64)).sin();
        let mut acc = 0.0;
        for (k, &xk) in coeffs_n.iter().enumerate() {
            acc += xk * (PI * ((n as f64) + n0) * ((k as f64) + 0.5) / n_f).cos();
        }
        *dst = norm * w * acc;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_broadcast_15k_lpf_and_19k_pilot() {
        let fs = 44_100u32;
        let n = fs as usize * 3;
        let mut sig = vec![0.0; n];
        for (i, sample) in sig.iter_mut().enumerate() {
            let t = i as f64 / fs as f64;
            let mut v = 0.0;
            for f in [500.0, 1500.0, 4000.0, 8000.0, 11_000.0, 13_000.0] {
                v += 0.12 * (2.0 * PI * f * t).sin();
            }
            v += 0.04 * (2.0 * PI * 19_000.0 * t).sin();
            *sample = v;
        }
        let mut sa = SpectralAnalyzer::new(fs, false);
        sa.push_stereo(&sig, &sig);
        let mut m = BTreeMap::new();
        let mut d = Vec::new();
        sa.finalize(
            &FlacHeaderInfo::default(),
            n as u64,
            3.0,
            Some(3.0),
            false,
            &mut m,
            &mut d,
        );
        let bc = d
            .iter()
            .find(|x| x.detector == "broadcast_processed")
            .unwrap();
        assert_eq!(bc.verdict, DetectorVerdict::Positive);
        assert_eq!(bc.detail["has_19k_pilot"], true);
        assert_eq!(bc.detail["has_15k_lpf"], true);
    }

    #[test]
    fn detects_fake_hires_96k_cliff() {
        let fs = 96_000u32;
        let n = fs as usize * 3;
        let mut sig = vec![0.0; n];
        for (i, sample) in sig.iter_mut().enumerate() {
            let t = i as f64 / fs as f64;
            *sample = 0.2 * (2.0 * PI * 2_000.0 * t).sin()
                + 0.15 * (2.0 * PI * 15_000.0 * t).sin()
                + 0.12 * (2.0 * PI * 20_500.0 * t).sin();
        }
        let mut sa = SpectralAnalyzer::new(fs, false);
        sa.push_stereo(&sig, &sig);
        let mut m = BTreeMap::new();
        let mut d = Vec::new();
        sa.finalize(
            &FlacHeaderInfo::default(),
            n as u64,
            3.0,
            Some(8.0),
            false,
            &mut m,
            &mut d,
        );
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
        sa.finalize(
            &FlacHeaderInfo::default(),
            n as u64,
            3.0,
            Some(3.0),
            false,
            &mut m,
            &mut d,
        );
        assert_eq!(
            d.iter()
                .find(|x| x.detector == "lossy_origin")
                .unwrap()
                .verdict,
            DetectorVerdict::Negative
        );
        assert_eq!(
            d.iter()
                .find(|x| x.detector == "broadcast_processed")
                .unwrap()
                .verdict,
            DetectorVerdict::Negative
        );
    }

    #[test]
    fn detects_320kbps_aac_mdct_hf_holes_without_17k_average_cliff() {
        // Simulate a 320 kbps AAC-LC track decoded to 24/44.1k FLAC:
        // 70% of 1024-sample frames have full 19.5 kHz HF energy (so average PSD has NO 17 kHz cliff!),
        // while 30% of frames drop their HF band completely (MDCT zero-holes).
        let fs = 44_100u32;
        let n_frames_1024 = 120usize; // ~2.8 s, exact multiple of 1024
        let n = n_frames_1024 * 1024;
        let mut sig = vec![0.0; n];
        for blk in 0..n_frames_1024 {
            let drop_hf = blk % 3 == 0; // 33% MDCT HF zero-holes
            for j in 0..1024 {
                let i = blk * 1024 + j;
                let t = i as f64 / fs as f64;
                let mut v =
                    0.25 * (2.0 * PI * 2_200.0 * t).sin() + 0.15 * (2.0 * PI * 5_500.0 * t).sin();
                if !drop_hf {
                    v += 0.08 * (2.0 * PI * 19_500.0 * t).sin();
                }
                sig[i] = v;
            }
        }
        let mut sa = SpectralAnalyzer::new(fs, false);
        sa.push_stereo(&sig, &sig);
        let hdr = FlacHeaderInfo {
            channels: 2,
            sample_rate: fs,
            bits_per_sample: 24,
            total_samples: Some(n as u64),
            tags: vec![("ENCODER".into(), "Lavf62.8.102".into())],
            ..Default::default()
        };
        let mut m = BTreeMap::new();
        let mut d = Vec::new();
        sa.finalize(
            &hdr,
            n as u64,
            (n as f64) / (fs as f64),
            Some(8.0),
            false,
            &mut m,
            &mut d,
        );
        let lossy = d.iter().find(|x| x.detector == "lossy_origin").unwrap();
        assert_eq!(lossy.verdict, DetectorVerdict::Positive);
        assert_eq!(lossy.detail["aac_frame_aligned"], true);
        assert!(lossy.detail["mdct_hf_dead85_pct"].as_f64().unwrap() >= 20.0);
    }

    #[test]
    fn m2_lossy_tags_ignore_musical_words_and_never_promote_to_positive_hard_gate() {
        // Musical prose in COMMENT/DESCRIPTION/SOURCE must NEVER match lossy tags
        let musical = FlacHeaderInfo {
            channels: 2,
            sample_rate: 44_100,
            bits_per_sample: 16,
            tags: vec![
                (
                    "COMMENT".into(),
                    "Chopin Preludes Opus 28 live in Aachen".into(),
                ),
                (
                    "DESCRIPTION".into(),
                    "Flamenco Lament — No Blame, recorded with LAME3.100 note".into(),
                ),
                ("SOURCE".into(), "Analog master, not MP3 or AAC".into()),
                ("ENCODER".into(), "reference libFLAC 1.4.3 20230623".into()),
            ],
            ..Default::default()
        };
        assert_eq!(detect_lossy_tags(&musical), None);

        // Codec-specific tokens in ENCODER / ENCODED_BY DO match
        for (k, v) in [
            ("ENCODER", "LAME3.100"),
            ("ENCODER", "LAME 3.99.5"),
            ("ENCODED_BY", "libmp3lame"),
            ("ENCODER", "Nero AAC codec 1.5.4"),
            ("ENCODER", "FDK-AAC 2.0"),
            ("ENCODED_BY", "iTunes 12.10"),
        ] {
            let hdr = FlacHeaderInfo {
                tags: vec![(k.into(), v.into())],
                ..Default::default()
            };
            assert!(
                detect_lossy_tags(&hdr).is_some(),
                "expected lossy encoder tag hit for {k}={v}"
            );
        }

        // Even with a lossy ENCODER tag + a 19 kHz spectral cliff (above the 17 kHz Positive
        // spectral threshold), the tag must NEVER escalate lossy_origin to Positive (hard gate).
        let fs = 44_100u32;
        let n = fs as usize * 3;
        let sig: Vec<f64> = (0..n)
            .map(|i| {
                let t = i as f64 / fs as f64;
                0.20 * (2.0 * PI * 2_000.0 * t).sin()
                    + 0.15 * (2.0 * PI * 12_000.0 * t).sin()
                    + 0.10 * (2.0 * PI * 18_300.0 * t).sin()
            })
            .collect();
        let mut sa = SpectralAnalyzer::new(fs, false);
        sa.push_stereo(&sig, &sig);
        let hdr = FlacHeaderInfo {
            channels: 2,
            sample_rate: fs,
            bits_per_sample: 16,
            tags: vec![("ENCODER".into(), "LAME3.100".into())],
            ..Default::default()
        };
        let mut m = BTreeMap::new();
        let mut d = Vec::new();
        sa.finalize(&hdr, n as u64, 3.0, Some(8.0), false, &mut m, &mut d);
        let lossy = d.iter().find(|x| x.detector == "lossy_origin").unwrap();
        assert_eq!(
            lossy.verdict,
            DetectorVerdict::Inconclusive,
            "lossy tag hint must never lower spectral threshold to Positive hard gate"
        );
        assert!(lossy.detail["tag_hint"].is_string());
    }

    fn gen_broadband_noise(len: usize, mut seed: u64) -> Vec<f64> {
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let u = ((seed >> 33) as f64) / ((1u64 << 31) as f64); // 0..1
            out.push((u - 0.5) * 0.5);
        }
        out
    }

    fn make_mdct_quantized_signal(
        src: &[f64],
        sample_rate: u32,
        half_n: usize,
        offset: usize,
    ) -> Vec<f64> {
        let two_n = half_n * 2;
        let mut planner = RealFftPlanner::<f64>::new();
        let mut mdct = MdctPlan::new(&mut planner, half_n);
        let mut coeffs = vec![0.0; half_n];
        let mut synth = vec![0.0; two_n];
        let mut out = vec![0.0; src.len()];

        let nyq = (sample_rate as f64) * 0.5;
        let freq_per_bin = nyq / (half_n as f64);
        let hf_lo = (12_000.0 / freq_per_bin).floor() as usize;
        let hf_hi = ((20_500.0 / freq_per_bin).ceil() as usize).min(half_n - 1);

        let mut pos = offset;
        while pos + two_n <= src.len() {
            mdct.forward(&src[pos..pos + two_n], &mut coeffs);
            // Keep only the loudest 15% of bins in 12-20.5 kHz (full-band sparse quantization, no cutoff cliff).
            let mut mags: Vec<(usize, f64)> =
                (hf_lo..=hf_hi).map(|k| (k, coeffs[k].abs())).collect();
            mags.sort_by(|a, b| a.1.total_cmp(&b.1));
            let zero_cnt = (mags.len() * 85) / 100;
            for &(k, _) in &mags[..zero_cnt] {
                coeffs[k] = 0.0;
            }
            imdct_direct(&coeffs, &mut synth);
            for n in 0..two_n {
                out[pos + n] += synth[n];
            }
            pos += half_n;
        }
        out
    }

    #[test]
    fn mdct_plan_achieves_princen_bradley_perfect_reconstruction() {
        let half_n = 576usize;
        let two_n = half_n * 2;
        let x = gen_broadband_noise(half_n * 8, 42);
        let mut planner = RealFftPlanner::<f64>::new();
        let mut mdct = MdctPlan::new(&mut planner, half_n);
        let mut coeffs = vec![0.0; half_n];
        let mut synth = vec![0.0; two_n];
        let mut recon = vec![0.0; x.len()];

        let mut pos = 0usize;
        while pos + two_n <= x.len() {
            mdct.forward(&x[pos..pos + two_n], &mut coeffs);
            imdct_direct(&coeffs, &mut synth);
            for n in 0..two_n {
                recon[pos + n] += synth[n];
            }
            pos += half_n;
        }

        // Interior samples (where adjacent blocks overlap) reconstruct to machine precision.
        let max_err = recon[half_n..x.len() - half_n]
            .iter()
            .zip(&x[half_n..x.len() - half_n])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f64, f64::max);
        assert!(
            max_err < 1e-10,
            "MDCT/IMDCT max reconstruction error={max_err:e}"
        );
    }

    #[test]
    fn detects_offset_aligned_mp3_and_aac_frame_grids_without_false_positives() {
        let fs = 44_100u32;
        let noise = gen_broadband_noise(fs as usize * 3, 2026);

        // 1. Clean unquantized broadband noise must stay Negative with near-zero contrast.
        let clean_fg = analyze_best_frame_grid(&noise, fs).expect("grid result");
        assert!(
            clean_fg.alignment_contrast < 0.10,
            "clean noise must not align to any MDCT frame grid: {clean_fg:?}"
        );

        // 2. MP3 576-sample MDCT-quantized full-band signal at non-zero offset 173.
        let mp3_sig = make_mdct_quantized_signal(&noise, fs, 576, 173);
        let mut sa_mp3 = SpectralAnalyzer::new(fs, true);
        sa_mp3.push_stereo(&mp3_sig, &mp3_sig);
        let mut m = BTreeMap::new();
        let mut d = Vec::new();
        sa_mp3.finalize(
            &FlacHeaderInfo::default(),
            mp3_sig.len() as u64,
            3.0,
            Some(8.0),
            false,
            &mut m,
            &mut d,
        );
        let lossy_mp3 = d.iter().find(|x| x.detector == "lossy_origin").unwrap();
        assert_eq!(
            lossy_mp3.verdict,
            DetectorVerdict::Positive,
            "mp3 lossy={}",
            lossy_mp3.detail
        );
        assert_eq!(lossy_mp3.detail["frame_grid_codec"], "mp3_576");
        assert_eq!(lossy_mp3.detail["frame_grid_offset"], 173);
        assert!(m["frame_grid_sparsity"] >= 0.45);

        // 3. AAC 1024-sample MDCT-quantized full-band signal at non-zero offset 319.
        let aac_sig = make_mdct_quantized_signal(&noise, fs, 1024, 319);
        let mut sa_aac = SpectralAnalyzer::new(fs, true);
        sa_aac.push_stereo(&aac_sig, &aac_sig);
        let mut m2 = BTreeMap::new();
        let mut d2 = Vec::new();
        sa_aac.finalize(
            &FlacHeaderInfo::default(),
            aac_sig.len() as u64,
            3.0,
            Some(8.0),
            false,
            &mut m2,
            &mut d2,
        );
        let lossy_aac = d2.iter().find(|x| x.detector == "lossy_origin").unwrap();
        assert_eq!(
            lossy_aac.verdict,
            DetectorVerdict::Positive,
            "aac lossy={}",
            lossy_aac.detail
        );
        assert_eq!(lossy_aac.detail["frame_grid_codec"], "aac_1024");
        assert_eq!(lossy_aac.detail["frame_grid_offset"], 319);
    }

    #[test]
    fn detects_polarity_inverted_and_cross_family_fake_hires() {
        let fs = 96_000u32;
        let n = fs as usize * 3;
        let mut left = vec![0.0; n];
        let mut right = vec![0.0; n];
        for i in 0..n {
            let t = i as f64 / fs as f64;
            // Content up to 20.5 kHz (44.1 -> 96 kHz cross-family upsample) with L = -R polarity inversion!
            let s = 0.2 * (2.0 * PI * 2_000.0 * t).sin()
                + 0.15 * (2.0 * PI * 15_000.0 * t).sin()
                + 0.12 * (2.0 * PI * 20_500.0 * t).sin();
            left[i] = s;
            right[i] = -s;
        }
        let mut sa = SpectralAnalyzer::new(fs, false);
        sa.push_stereo(&left, &right);
        let mut m = BTreeMap::new();
        let mut d = Vec::new();
        sa.finalize(
            &FlacHeaderInfo::default(),
            n as u64,
            3.0,
            Some(8.0),
            false,
            &mut m,
            &mut d,
        );
        let fh = d.iter().find(|x| x.detector == "fake_hires").unwrap();
        assert_eq!(fh.verdict, DetectorVerdict::Positive, "fh={}", fh.detail);
        assert_eq!(fh.detail["using_side_psd"], true);
        assert_eq!(fh.detail["effective_bandwidth_hz"], 22_050);
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn uni(&mut self) -> f64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            ((x >> 11) as f64) / ((1u64 << 53) as f64) - 0.5
        }
    }

    /// Dark lossless program: tones only below 3 kHz (HF 12-20.5 kHz far below -60 dB re 1-8 kHz).
    fn dark_program(len: usize, fs: f64) -> Vec<f64> {
        let tones = [
            (110.0, 0.20, 0.3),
            (220.0, 0.12, 1.1),
            (440.0, 0.08, 2.0),
            (1_250.0, 0.05, 0.7),
            (1_900.0, 0.03, 2.9),
            (2_600.0, 0.02, 1.7),
        ];
        (0..len)
            .map(|i| {
                let t = i as f64 / fs;
                let env = 0.8 + 0.2 * (2.0 * PI * 0.7 * t).sin();
                env * tones
                    .iter()
                    .map(|&(f, a, ph)| a * (2.0 * PI * f * t + ph).sin())
                    .sum::<f64>()
            })
            .collect()
    }

    /// DSP-1: a short broadband onset followed by dark lossless program must not create an
    /// apparent MDCT frame-grid alignment (stage-1 baseline uses only the first 2 frames).
    #[test]
    fn review_dsp1_bright_onset_then_dark_program_has_no_grid_contrast() {
        let fs = 44_100u32;
        let len = FRAME_GRID_CAPTURE_LEN;
        let dark = dark_program(len, fs as f64);
        let fg_dark = analyze_best_frame_grid(&dark, fs).expect("grid result (dark only)");

        let mut rng = Rng(0xC1A5);
        let onset = (0.110 * fs as f64) as usize;
        let sig: Vec<f64> = (0..len)
            .map(|i| if i < onset { 0.6 * rng.uni() } else { dark[i] })
            .collect();
        let fg = analyze_best_frame_grid(&sig, fs).expect("grid result");
        let confirmed =
            fg.best_sparsity >= 0.45 && fg.alignment_contrast >= 0.18 && fg.alignment_z >= 5.0;
        assert!(
            !confirmed && fg.alignment_contrast < 0.18,
            "non-codec signal reads as a confirmed codec grid: {fg:?} (dark-only control: {fg_dark:?})"
        );
    }

    fn lossy_verdict(sig: &[f64], fs: u32) -> DetectionRecord {
        let mut sa = SpectralAnalyzer::new(fs, true);
        for c in sig.chunks(4096) {
            sa.push_stereo(c, c);
        }
        let mut m = BTreeMap::new();
        let mut d = Vec::new();
        let hdr = FlacHeaderInfo {
            channels: 2,
            sample_rate: fs,
            bits_per_sample: 16,
            ..Default::default()
        };
        sa.finalize(
            &hdr,
            sig.len() as u64,
            sig.len() as f64 / fs as f64,
            Some(8.0),
            false,
            &mut m,
            &mut d,
        );
        d.into_iter()
            .find(|x| x.detector == "lossy_origin")
            .unwrap()
    }

    /// DSP-1 end to end: the onset+dark track must not be a lossy_origin Positive (hard gate)
    /// when the same dark program without the onset is not.
    #[test]
    fn review_dsp1_end_to_end_lossy_origin_not_positive() {
        let fs = 44_100u32;
        let len = fs as usize * 10;
        let dark = dark_program(len, fs as f64);
        let dark_only = lossy_verdict(&dark, fs);
        let mut rng = Rng(0xC1A5);
        let onset = (0.110 * fs as f64) as usize;
        let sig: Vec<f64> = (0..len)
            .map(|i| if i < onset { 0.6 * rng.uni() } else { dark[i] })
            .collect();
        let v = lossy_verdict(&sig, fs);
        assert!(
            !(v.verdict == DetectorVerdict::Positive
                && dark_only.verdict != DetectorVerdict::Positive),
            "bright onset flips lossy_origin to Positive: {} ; dark-only: {:?} {}",
            v.detail,
            dark_only.verdict,
            dark_only.detail
        );
    }

    fn sine_window(half_n: usize) -> Vec<f64> {
        (0..2 * half_n)
            .map(|n| (PI * (n as f64 + 0.5) / (2 * half_n) as f64).sin())
            .collect()
    }

    /// Direct windowed MDCT -> keep loudest 15% of 12-20.5 kHz bins -> IMDCT, overlap-add.
    /// The same window is used for analysis and synthesis (Princen-Bradley).
    fn quantise_with_window(
        src: &[f64],
        fs: f64,
        half_n: usize,
        offset: usize,
        win: &[f64],
    ) -> Vec<f64> {
        let n = half_n;
        let two_n = 2 * n;
        let n0 = (n as f64 + 1.0) * 0.5;
        let cos_tab: Vec<f64> = (0..two_n * n)
            .map(|idx| {
                let (i, k) = (idx / n, idx % n);
                (PI * (i as f64 + n0) * (k as f64 + 0.5) / n as f64).cos()
            })
            .collect();
        let bin_hz = fs * 0.5 / n as f64;
        let hf_lo = (12_000.0 / bin_hz).floor() as usize;
        let hf_hi = ((20_500.0 / bin_hz).ceil() as usize).min(n - 1);
        let mut out = vec![0.0; src.len()];
        let mut coeffs = vec![0.0; n];
        let mut pos = offset;
        while pos + two_n <= src.len() {
            for (k, c) in coeffs.iter_mut().enumerate() {
                let mut acc = 0.0;
                for i in 0..two_n {
                    acc += win[i] * src[pos + i] * cos_tab[i * n + k];
                }
                *c = acc;
            }
            let mut mags: Vec<(usize, f64)> =
                (hf_lo..=hf_hi).map(|k| (k, coeffs[k].abs())).collect();
            mags.sort_by(|a, b| a.1.total_cmp(&b.1));
            for &(k, _) in &mags[..(mags.len() * 85) / 100] {
                coeffs[k] = 0.0;
            }
            for i in 0..two_n {
                let mut acc = 0.0;
                for (k, &c) in coeffs.iter().enumerate() {
                    acc += c * cos_tab[i * n + k];
                }
                out[pos + i] += (2.0 / n as f64) * win[i] * acc;
            }
            pos += n;
        }
        out
    }

    fn to_16bit(x: &[f64]) -> Vec<f64> {
        x.iter()
            .map(|v| (v * 32768.0).round().clamp(-32768.0, 32767.0) / 32768.0)
            .collect()
    }

    /// DSP-2: KBD-windowed AAC quantisation (same quantiser that the sine-window fixture uses)
    /// must still be found by the frame-grid scan.
    #[test]
    fn review_dsp2_kbd_window_aac_quantisation_is_detected() {
        let fs = 44_100u32;
        let half_n = 1024usize;
        let offset = 319usize;
        let mut rng = Rng(2026);
        let noise: Vec<f64> = (0..FRAME_GRID_CAPTURE_LEN)
            .map(|_| 0.5 * rng.uni())
            .collect();

        let sine = to_16bit(&quantise_with_window(
            &noise,
            fs as f64,
            half_n,
            offset,
            &sine_window(half_n),
        ));
        let fg_sine = analyze_best_frame_grid(&sine, fs).expect("sine grid");
        assert!(
            fg_sine.alignment_contrast >= 0.18 && fg_sine.alignment_z >= 5.0,
            "control: sine-window quantisation should be detected: {fg_sine:?}"
        );

        let kbd = to_16bit(&quantise_with_window(
            &noise,
            fs as f64,
            half_n,
            offset,
            &kbd_window(half_n, 4.0),
        ));
        let fg = analyze_best_frame_grid(&kbd, fs).expect("kbd grid");
        assert!(
            fg.best_sparsity >= 0.45 && fg.alignment_contrast >= 0.18 && fg.alignment_z >= 5.0,
            "KBD-window AAC quantisation missed: {fg:?} (sine control: {fg_sine:?})"
        );
    }

    /// Self-check of the test's KBD MDCT: without quantisation the KBD TDAC is perfect.
    #[test]
    fn review_kbd_window_satisfies_princen_bradley() {
        let n = 1024;
        let w = kbd_window(n, 4.0);
        for i in 0..n {
            let s = w[i] * w[i] + w[i + n] * w[i + n];
            assert!((s - 1.0).abs() < 1e-12, "PB violated at {i}: {s}");
        }
    }

    /// Regression test: frame-grid active-RMS gating must be strictly invariant to incoming FLAC
    /// block sizes (e.g. 4096 vs 1152 samples) even on tracks with a quiet fade-in intro.
    #[test]
    fn frame_grid_capture_invariant_to_chunk_size_with_quiet_intro() {
        let fs = 44_100u32;
        let total = 200_000usize;
        let mut left = vec![0.0f64; total];
        let mut right = vec![0.0f64; total];
        // ~0.12 s quiet fade-in crossing -45 dBFS mid-block, followed by broadband music-like content.
        for i in 0..total {
            let env = if i < 6_000 {
                (i as f64 / 6_000.0).powi(3) * 0.25
            } else {
                0.25
            };
            let t = i as f64 / fs as f64;
            left[i] = env * ((2.0 * PI * 440.0 * t).sin() + 0.5 * (2.0 * PI * 6_311.0 * t).sin());
            right[i] = env * ((2.0 * PI * 660.0 * t).sin() + 0.5 * (2.0 * PI * 8_191.0 * t).sin());
        }

        let run_chunked = |chunk: usize| {
            let mut sa = SpectralAnalyzer::new(fs, false);
            let mut pos = 0;
            while pos < total {
                let end = (pos + chunk).min(total);
                sa.push_stereo(&left[pos..end], &right[pos..end]);
                pos = end;
            }
            (sa.grid_start_frame, sa.grid_mid, sa.grid_side)
        };

        let (start_4096, mid_4096, side_4096) = run_chunked(4096);
        let (start_1152, mid_1152, side_1152) = run_chunked(1152);
        let (start_333, mid_333, side_333) = run_chunked(333);

        assert!(start_4096.is_some(), "expected active gate to trigger");
        assert_eq!(start_4096, start_1152);
        assert_eq!(start_4096, start_333);
        assert_eq!(mid_4096, mid_1152);
        assert_eq!(side_4096, side_1152);
        assert_eq!(mid_4096, mid_333);
        assert_eq!(side_4096, side_333);
    }
}
