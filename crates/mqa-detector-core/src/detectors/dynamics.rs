// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Dynamic range, EBU R128 loudness, ITU-R BS.1770-4 Annex 2 4× true-peak,
//! limiter ceiling density, clipping, and inter-sample over detection in a single streaming pass.

use std::collections::BTreeMap;
use std::f64::consts::PI;

use serde_json::json;

use crate::types::{DetectionRecord, DetectorVerdict};

/// Official ITU-R BS.1770-4 Annex 2 Table 4 4× oversampling 48-tap polyphase FIR coefficients
/// (4 phases × 12 taps/phase), ordered chronologically across each input sample interval
/// (sub-sample fractional offsets +0.125, +0.375, +0.625, +0.875) so rising-edge inter-sample
/// over counting never splits a single excursion across a sample boundary.
///
/// Used unmodified as published (passband response is −1.26 dB at 0.45·fs; phases are NOT
/// individually DC-renormalized, avoiding the +0.24 to +0.41 dBTP overshoot bias).
const BS1770_4X_POLYPHASE: [[f64; 12]; 4] = [
    // Chronological sub-sample 0 (Table 4 column 3: +0.125)
    [
        -0.008_300_781_250_0,
        0.014_892_578_125_0,
        -0.026_611_328_125_0,
        0.047_607_421_875_0,
        -0.102_294_921_875_0,
        0.972_167_968_750_0,
        0.137_329_101_562_5,
        -0.059_448_242_187_5,
        0.033_203_125_000_0,
        -0.019_653_320_312_5,
        0.010_986_328_125_0,
        0.001_708_984_375_0,
    ],
    // Chronological sub-sample 1 (Table 4 column 2: +0.375)
    [
        -0.018_920_898_437_5,
        0.033_081_054_687_5,
        -0.058_227_539_062_5,
        0.101_562_500_000_0,
        -0.200_317_382_812_5,
        0.779_785_156_250_0,
        0.465_087_890_625_0,
        -0.166_503_906_250_0,
        0.089_111_328_125_0,
        -0.051_757_812_500_0,
        0.029_296_875_000_0,
        -0.029_174_804_687_5,
    ],
    // Chronological sub-sample 2 (Table 4 column 1: +0.625)
    [
        -0.029_174_804_687_5,
        0.029_296_875_000_0,
        -0.051_757_812_500_0,
        0.089_111_328_125_0,
        -0.166_503_906_250_0,
        0.465_087_890_625_0,
        0.779_785_156_250_0,
        -0.200_317_382_812_5,
        0.101_562_500_000_0,
        -0.058_227_539_062_5,
        0.033_081_054_687_5,
        -0.018_920_898_437_5,
    ],
    // Chronological sub-sample 3 (Table 4 column 0: +0.875)
    [
        0.001_708_984_375_0,
        0.010_986_328_125_0,
        -0.019_653_320_312_5,
        0.033_203_125_000_0,
        -0.059_448_242_187_5,
        0.137_329_101_562_5,
        0.972_167_968_750_0,
        -0.102_294_921_875_0,
        0.047_607_421_875_0,
        -0.026_611_328_125_0,
        0.014_892_578_125_0,
        -0.008_300_781_250_0,
    ],
];

/// Single-channel ITU-R BS.1770-4 Annex 2 4× oversampling 48-tap polyphase FIR true-peak state.
#[derive(Debug, Clone)]
struct TruePeakChannel4x {
    hist: [f64; 12],
    pos: usize,
    in_over: bool,
}

impl TruePeakChannel4x {
    fn new() -> Self {
        Self {
            hist: [0.0; 12],
            pos: 0,
            in_over: false,
        }
    }

    #[inline]
    fn push(&mut self, x: f64) -> (f64, u64) {
        let mut max_peak = x.abs();
        let mut overs = 0u64;
        self.hist[self.pos] = x;
        self.pos = (self.pos + 1) % 12;

        for coeffs in &BS1770_4X_POLYPHASE {
            let mut acc = 0.0;
            let mut idx = self.pos;
            for &c in coeffs {
                acc += self.hist[idx] * c;
                idx += 1;
                if idx == 12 {
                    idx = 0;
                }
            }
            let a = acc.abs();
            if a > 1.0 {
                if !self.in_over {
                    overs += 1;
                    self.in_over = true;
                }
            } else {
                self.in_over = false;
            }
            max_peak = max_peak.max(a);
        }
        (max_peak, overs)
    }
}

/// ITU-R BS.1770-4 Annex 2 4× oversampling 48-tap polyphase FIR true-peak meter.
///
/// Uses the official Table 4 coefficients unmodified (response −1.26 dB at 0.45·fs)
/// and counts inter-sample overs as rising-edge excursion events rather than raw oversampled points.
struct TruePeakMeter4x {
    ch_l: TruePeakChannel4x,
    ch_r: TruePeakChannel4x,
    peak: f64,
    intersample_overs: u64,
}

impl TruePeakMeter4x {
    fn new() -> Self {
        Self {
            ch_l: TruePeakChannel4x::new(),
            ch_r: TruePeakChannel4x::new(),
            peak: 0.0,
            intersample_overs: 0,
        }
    }

    #[inline]
    fn push_sample(&mut self, l: f64, r: f64, is_mono: bool) {
        let (pl, ol) = self.ch_l.push(l);
        self.peak = self.peak.max(pl);
        self.intersample_overs += ol;
        if !is_mono {
            let (pr, or) = self.ch_r.push(r);
            self.peak = self.peak.max(pr);
            self.intersample_overs += or;
        }
    }
}

/// ITU-R BS.1770-4 Table 3 channel weighting factors `G_i` (FL/FR/FC = 1.0, LFE = 0.0,
/// surround/back = 1.41).
fn bs1770_channel_weights(channels: u8, channel_mask: u32) -> Vec<f64> {
    let ch = usize::from(channels);
    if ch == 0 {
        return vec![1.0];
    }
    if channel_mask != 0 {
        let has_side_surrounds = (channel_mask & 0x0600) != 0;
        let mut weights = Vec::with_capacity(ch);
        let mut mask = channel_mask;
        for bit in 0..32u32 {
            if weights.len() >= ch {
                break;
            }
            let flag = 1u32 << bit;
            if (mask & flag) != 0 {
                mask &= !flag;
                let g = match flag {
                    0x0008 => 0.0,
                    0x0200 | 0x0400 => 1.41,
                    0x0010 | 0x0020 if !has_side_surrounds => 1.41,
                    _ => 1.0,
                };
                weights.push(g);
            }
        }
        weights.resize(ch, 1.0);
        return weights;
    }
    match ch {
        1 => vec![1.0],
        2 => vec![1.0, 1.0],
        3 => vec![1.0, 1.0, 1.0],
        4 => vec![1.0, 1.0, 1.41, 1.41],
        5 => vec![1.0, 1.0, 1.0, 1.41, 1.41],
        6 => vec![1.0, 1.0, 1.0, 0.0, 1.41, 1.41],
        7 => vec![1.0, 1.0, 1.0, 0.0, 1.0, 1.41, 1.41],
        8 => vec![1.0, 1.0, 1.0, 0.0, 1.0, 1.0, 1.41, 1.41],
        _ => {
            let mut w = vec![1.0; ch];
            w[3] = 0.0;
            w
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
        let f0 = 1_681.974_450_955_533_f64;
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
        // Exact libebur128 / ITU-R BS.1770-4 Stage 2 RLB filter (unnormalized numerator = 1.0)
        let f0 = 38.135_470_876_024_44_f64;
        let q = 0.500_327_037_323_877_3_f64;
        let k = (PI * f0 / fs).tan();
        let a0 = 1.0 + k / q + k * k;
        Self {
            b0: 1.0,
            b1: -2.0,
            b2: 1.0,
            a1: 2.0 * (k * k - 1.0) / a0,
            a2: (1.0 - k / q + k * k) / a0,
            s1: 0.0,
            s2: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.s1;
        let s1 = self.b1 * x - self.a1 * y + self.s2;
        let s2 = self.b2 * x - self.a2 * y;
        // M8: Flush both states together when below 1e-30 so digital silence settles cleanly
        // to exact 0.0 without subnormal slowdowns or single-state cancellation bounce.
        if s1.abs() < 1e-30 && s2.abs() < 1e-30 {
            self.s1 = 0.0;
            self.s2 = 0.0;
        } else {
            self.s1 = s1;
            self.s2 = s2;
        }
        y
    }
}

/// Number of 0.1 dB amplitude histogram bins from 0 dBFS down to -40 dBFS (400 bins).
const HIST_BINS: usize = 400;

/// Number of 0.05 dB ceiling flat-run bins covering 0.00 dBFS down to -3.00 dBFS (60 bins).
const FLAT_CEIL_BINS: usize = 60;
/// Minimum linear amplitude (-3.0 dBFS) eligible for flat-top ceiling clipping tracking.
const FLAT_CEIL_MIN_LINEAR: f64 = 0.707_945_784_384_137_9;

/// Per-channel flat-top run tracker (M7) that records `>= 3` consecutive flat samples at
/// high amplitudes (`>= -3 dBFS`) bucketed in 0.05 dB bins so clipping at 16-in-24 positive
/// full scale (`0x7FFF00`) or brickwall ceilings (e.g. -0.1 / -0.3 dBFS) is detected cleanly
/// once the channel's observed peak is known at finalize(), while rejecting smooth bass crests
/// via tight per-step tolerance and an edge corner-discontinuity check (DSP-3).
#[derive(Debug, Clone)]
struct ChannelFlatRunTracker {
    tol: f64,
    corner_thresh: f64,
    anchor: f64,
    prev_sample: f64,
    has_prev: bool,
    pre_run_sample: Option<f64>,
    run_len: u32,
    runs_by_bin: [u32; FLAT_CEIL_BINS],
    samples_by_bin: [u64; FLAT_CEIL_BINS],
}

impl ChannelFlatRunTracker {
    fn new(lsb: f64) -> Self {
        Self {
            tol: 1.05 * lsb,
            corner_thresh: (16.0 * lsb).max(0.0005),
            anchor: 0.0,
            prev_sample: 0.0,
            has_prev: false,
            pre_run_sample: None,
            run_len: 0,
            runs_by_bin: [0; FLAT_CEIL_BINS],
            samples_by_bin: [0; FLAT_CEIL_BINS],
        }
    }

    #[inline]
    fn push(&mut self, x: f64) {
        let ax = x.abs();
        if ax >= FLAT_CEIL_MIN_LINEAR {
            if self.run_len > 0
                && (x.is_sign_positive() == self.anchor.is_sign_positive())
                && (x - self.anchor).abs() <= self.tol
                && (x - self.prev_sample).abs() <= self.tol
            {
                self.run_len += 1;
                self.prev_sample = x;
                self.has_prev = true;
                return;
            }
            self.flush_with_next(Some(x));
            self.anchor = x;
            self.pre_run_sample = self.has_prev.then_some(self.prev_sample);
            self.run_len = 1;
        } else if self.run_len > 0 {
            self.flush_with_next(Some(x));
        }
        self.prev_sample = x;
        self.has_prev = true;
    }

    #[inline]
    fn flush(&mut self) {
        self.flush_with_next(None);
    }

    #[inline]
    fn flush_with_next(&mut self, next_x: Option<f64>) {
        if self.run_len >= 3 {
            let entry_jump = self.pre_run_sample.map_or(0.0, |p| (self.anchor - p).abs());
            let exit_jump = next_x.map_or(0.0, |n| (n - self.prev_sample).abs());
            if entry_jump >= self.corner_thresh
                || exit_jump >= self.corner_thresh
                || self.run_len >= 16
            {
                let db = 20.0 * self.anchor.abs().min(1.0).log10(); // <= 0.0
                let bin = ((-db) * 20.0).floor() as isize;
                if bin >= 0 && (bin as usize) < FLAT_CEIL_BINS {
                    let b = bin as usize;
                    self.runs_by_bin[b] = self.runs_by_bin[b].saturating_add(1);
                    self.samples_by_bin[b] =
                        self.samples_by_bin[b].saturating_add(u64::from(self.run_len));
                }
            }
        }
        self.run_len = 0;
        self.anchor = 0.0;
        self.pre_run_sample = None;
    }

    /// Count flat runs within `<= 0.10 dB` of this channel's observed sample peak.
    fn counts_near_peak(&self, channel_peak_linear: f64) -> (u32, u64) {
        if channel_peak_linear < FLAT_CEIL_MIN_LINEAR {
            return (0, 0);
        }
        let peak_db = 20.0 * channel_peak_linear.min(1.0).log10();
        let peak_bin = ((-peak_db) * 20.0)
            .floor()
            .clamp(0.0, (FLAT_CEIL_BINS - 1) as f64) as usize;
        let lo = peak_bin.saturating_sub(1);
        let hi = (peak_bin + 1).min(FLAT_CEIL_BINS - 1);
        let mut runs = 0u32;
        let mut samples = 0u64;
        for b in lo..=hi {
            runs = runs.saturating_add(self.runs_by_bin[b]);
            samples = samples.saturating_add(self.samples_by_bin[b]);
        }
        (runs, samples)
    }
}

/// Streaming dynamics, loudness, limiter, and clipping analyzer.
pub struct DynamicsAnalyzer {
    sample_rate: u32,
    container_bits: u16,
    channels: u8,
    is_mono: bool,
    total_frames: u64,
    mc_weights: Vec<f64>,
    mc_k_shelf: Vec<BiquadF64>,
    mc_k_hp: Vec<BiquadF64>,
    mc_tp: Vec<TruePeakChannel4x>,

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
    sample_peak_l: f64,
    sample_peak_r: f64,
    sample_peak_linear: f64,
    true_peak_meter: TruePeakMeter4x,
    clip_thresh: f64,
    clip_run_l: u32,
    clip_run_r: u32,
    clipped_runs: u32,
    clipped_run_samples: u64,
    // Secondary 16-bit full-scale & flat-top trackers for 16-in-24 padded masters (M7)
    clip_thresh_16: f64,
    clip_run_l_16: u32,
    clip_run_r_16: u32,
    clipped_runs_16: u32,
    clipped_run_samples_16: u64,
    flat_l: ChannelFlatRunTracker,
    flat_r: ChannelFlatRunTracker,
    flat_l_16: Option<ChannelFlatRunTracker>,
    flat_r_16: Option<ChannelFlatRunTracker>,
    active_samples: u64,
    amp_hist: [u64; HIST_BINS],
}

impl DynamicsAnalyzer {
    pub fn new(sample_rate: u32, container_bits: u16, is_mono: bool) -> Self {
        Self::new_multichannel(sample_rate, container_bits, if is_mono { 1 } else { 2 }, 0)
    }

    pub fn new_multichannel(
        sample_rate: u32,
        container_bits: u16,
        channels: u8,
        channel_mask: u32,
    ) -> Self {
        let ch = channels.max(1);
        let is_mono = ch == 1;
        let fs = sample_rate.max(8_000) as f64;
        let bits = container_bits.clamp(8, 32);
        let lsb = 1.0 / ((1_u64 << (bits - 1)) as f64);
        let clip_thresh = (1.0 - 1.5 * lsb).max(0.99);
        let lsb_16 = 1.0 / 32_768.0;
        let clip_thresh_16 = 1.0 - 1.5 * lsb_16;
        let track_16_secondary = bits > 16;
        let (mc_weights, mc_k_shelf, mc_k_hp, mc_tp) = if ch >= 3 {
            let n = usize::from(ch);
            (
                bs1770_channel_weights(ch, channel_mask),
                vec![BiquadF64::bs1770_shelf(fs); n],
                vec![BiquadF64::bs1770_rlb_hp(fs); n],
                vec![TruePeakChannel4x::new(); n],
            )
        } else {
            (Vec::new(), Vec::new(), Vec::new(), Vec::new())
        };

        Self {
            sample_rate: sample_rate.max(8_000),
            container_bits: bits,
            channels: ch,
            is_mono,
            total_frames: 0,
            mc_weights,
            mc_k_shelf,
            mc_k_hp,
            mc_tp,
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
            sample_peak_l: 0.0,
            sample_peak_r: 0.0,
            sample_peak_linear: 0.0,
            true_peak_meter: TruePeakMeter4x::new(),
            clip_thresh,
            clip_run_l: 0,
            clip_run_r: 0,
            clipped_runs: 0,
            clipped_run_samples: 0,
            clip_thresh_16,
            clip_run_l_16: 0,
            clip_run_r_16: 0,
            clipped_runs_16: 0,
            clipped_run_samples_16: 0,
            flat_l: ChannelFlatRunTracker::new(lsb),
            flat_r: ChannelFlatRunTracker::new(lsb),
            flat_l_16: track_16_secondary.then(|| ChannelFlatRunTracker::new(lsb_16)),
            flat_r_16: track_16_secondary.then(|| ChannelFlatRunTracker::new(lsb_16)),
            active_samples: 0,
            amp_hist: [0u64; HIST_BINS],
        }
    }

    pub fn push_stereo(&mut self, left: &[f64], right: &[f64]) {
        let n = left.len().min(right.len());
        let is_mono = self.is_mono;
        for i in 0..n {
            let l = left[i];
            let r = right[i];
            let al = l.abs();
            let ar = r.abs();
            self.total_frames += 1;

            // Sample peak & 4x true peak
            self.sample_peak_linear = self.sample_peak_linear.max(al);
            if !is_mono {
                self.sample_peak_linear = self.sample_peak_linear.max(ar);
            }
            self.true_peak_meter.push_sample(l, r, is_mono);

            self.push_frame_basics(l, r, is_mono);

            // BS.1770 K-weighting: M16 fix — mono sums ONE channel (kl²), stereo sums kl² + kr²!
            let kl = self.k_hp_l.process(self.k_shelf_l.process(l));
            let frame_energy = if is_mono {
                kl * kl
            } else {
                let kr = self.k_hp_r.process(self.k_shelf_r.process(r));
                kl * kl + kr * kr
            };
            self.push_r128_energy(frame_energy);
        }
    }

    /// Streaming multichannel update: uses BS.1770-4 channel weights (excluding LFE from loudness
    /// only) for integrated loudness and loudness range, while updating sample peak, 4x true peak,
    /// and inter-sample overs across every channel including LFE (DSP-6).
    pub fn push_multichannel(
        &mut self,
        interleaved: &[i32],
        scale: f64,
        left: &[f64],
        right: &[f64],
    ) {
        if self.channels <= 2 {
            self.push_stereo(left, right);
            return;
        }
        let ch = usize::from(self.channels);
        let n = left.len().min(right.len()).min(interleaved.len() / ch);
        for i in 0..n {
            let l = left[i];
            let r = right[i];
            self.total_frames += 1;

            self.push_frame_basics(l, r, false);

            let frame = &interleaved[i * ch..(i + 1) * ch];
            let mut frame_energy = 0.0;
            for c in 0..ch {
                let s = (frame[c] as f64) * scale;
                self.sample_peak_linear = self.sample_peak_linear.max(s.abs());
                let (pk, ov) = self.mc_tp[c].push(s);
                self.true_peak_meter.peak = self.true_peak_meter.peak.max(pk);
                self.true_peak_meter.intersample_overs += ov;
                let w = self.mc_weights[c];
                if w > 0.0 {
                    let kc = self.mc_k_hp[c].process(self.mc_k_shelf[c].process(s));
                    frame_energy += w * kc * kc;
                }
            }
            self.push_r128_energy(frame_energy);
        }
    }

    #[inline]
    fn push_frame_basics(&mut self, l: f64, r: f64, is_mono: bool) {
        let al = l.abs();
        let ar = r.abs();
        self.sample_peak_l = self.sample_peak_l.max(al);
        if !is_mono {
            self.sample_peak_r = self.sample_peak_r.max(ar);
        }

        // Amplitude histogram for limiter ceiling density (count active samples > -60 dBFS)
        let mut push_hist = |a: f64| {
            if a > 1e-3 {
                self.active_samples += 1;
                let db = 20.0 * a.min(1.0).log10(); // <= 0.0
                let bin = ((-db) * 10.0).floor() as isize;
                if bin >= 0 && (bin as usize) < HIST_BINS {
                    self.amp_hist[bin as usize] += 1;
                }
            }
        };
        push_hist(al);
        if !is_mono {
            push_hist(ar);
        }

        // Clipping runs (>= 3 consecutive full-scale samples; single channel for mono)
        if al >= self.clip_thresh {
            self.clip_run_l += 1;
            if self.clip_run_l == 3 {
                self.clipped_runs += 1;
                self.clipped_run_samples += 3;
            } else if self.clip_run_l > 3 {
                self.clipped_run_samples += 1;
            }
        } else {
            self.clip_run_l = 0;
        }
        if !is_mono {
            if ar >= self.clip_thresh {
                self.clip_run_r += 1;
                if self.clip_run_r == 3 {
                    self.clipped_runs += 1;
                    self.clipped_run_samples += 3;
                } else if self.clip_run_r > 3 {
                    self.clipped_run_samples += 1;
                }
            } else {
                self.clip_run_r = 0;
            }
        }

        // M7: 16-bit full-scale fallback for 16-in-24 padded files + flat-top ceiling trackers
        self.flat_l.push(l);
        if !is_mono {
            self.flat_r.push(r);
        }
        if self.container_bits > 16 {
            if al >= self.clip_thresh_16 {
                self.clip_run_l_16 += 1;
                if self.clip_run_l_16 == 3 {
                    self.clipped_runs_16 += 1;
                    self.clipped_run_samples_16 += 3;
                } else if self.clip_run_l_16 > 3 {
                    self.clipped_run_samples_16 += 1;
                }
            } else {
                self.clip_run_l_16 = 0;
            }
            if let Some(f16) = &mut self.flat_l_16 {
                f16.push(l);
            }
            if !is_mono {
                if ar >= self.clip_thresh_16 {
                    self.clip_run_r_16 += 1;
                    if self.clip_run_r_16 == 3 {
                        self.clipped_runs_16 += 1;
                        self.clipped_run_samples_16 += 3;
                    } else if self.clip_run_r_16 > 3 {
                        self.clipped_run_samples_16 += 1;
                    }
                } else {
                    self.clip_run_r_16 = 0;
                }
                if let Some(f16) = &mut self.flat_r_16 {
                    f16.push(r);
                }
            }
        }

        // 3-second TT DR Meter block accumulation
        self.dr_sum_l2 += l * l;
        self.dr_peak_l = self.dr_peak_l.max(al);
        if !is_mono {
            self.dr_sum_r2 += r * r;
            self.dr_peak_r = self.dr_peak_r.max(ar);
        }
        self.dr_cur_frames += 1;
        if self.dr_cur_frames >= self.dr_block_frames {
            self.flush_dr_block();
        }

        // 1-second crest factor & envelope
        if is_mono {
            self.sec_sum_sq += l * l;
            self.sec_peak = self.sec_peak.max(al);
        } else {
            self.sec_sum_sq += 0.5 * (l * l + r * r);
            self.sec_peak = self.sec_peak.max(al).max(ar);
        }
        self.sec_cur_frames += 1;
        if self.sec_cur_frames >= self.sec_frames {
            self.flush_1s_block();
        }
    }

    #[inline]
    fn push_r128_energy(&mut self, frame_energy: f64) {
        self.cur_hop_energy += frame_energy;
        self.cur_hop_frames += 1;
        if self.cur_hop_frames >= self.hop_frames_100ms {
            let hop_ms = self.cur_hop_energy / (self.cur_hop_frames as f64);

            self.recent_hops_4.rotate_left(1);
            self.recent_hops_4[3] = hop_ms;
            self.recent_hops_4_filled = (self.recent_hops_4_filled + 1).min(4);
            if self.recent_hops_4_filled == 4 {
                let b400 = 0.25 * self.recent_hops_4.iter().sum::<f64>();
                self.blocks_400ms.push(b400);
            }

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

    fn flush_dr_block(&mut self) {
        if self.dr_cur_frames == 0 {
            return;
        }
        let inv = 1.0 / (self.dr_cur_frames as f64);
        let rms_l = (2.0 * self.dr_sum_l2 * inv).sqrt();
        self.dr_rms_l.push(rms_l);
        self.dr_peaks_l.push(self.dr_peak_l);
        if !self.is_mono {
            let rms_r = (2.0 * self.dr_sum_r2 * inv).sqrt();
            self.dr_rms_r.push(rms_r);
            self.dr_peaks_r.push(self.dr_peak_r);
        }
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
        self,
        metrics: &mut BTreeMap<String, f64>,
        detections: &mut Vec<DetectionRecord>,
    ) -> (Option<f64>, Vec<f32>) {
        self.finalize_with_effective_bits(None, metrics, detections)
    }

    pub fn finalize_with_effective_bits(
        mut self,
        effective_bits: Option<u16>,
        metrics: &mut BTreeMap<String, f64>,
        detections: &mut Vec<DetectionRecord>,
    ) -> (Option<f64>, Vec<f32>) {
        if self.dr_cur_frames >= (self.sample_rate as usize) || self.dr_rms_l.is_empty() {
            self.flush_dr_block();
        }
        if self.sec_cur_frames >= (self.sample_rate as usize) / 2 || self.envelope_1s_db.is_empty()
        {
            self.flush_1s_block();
        }
        self.flat_l.flush();
        if !self.is_mono {
            self.flat_r.flush();
        }
        if let Some(f16) = &mut self.flat_l_16 {
            f16.flush();
        }
        if let Some(f16) = &mut self.flat_r_16 {
            f16.flush();
        }

        // M7: Derive clipping runs from effective_bits (catching 16-in-24 padded 0x7FFF00 peaks)
        // and from flat-top runs at each channel's observed ceiling (catching -0.1 / -0.3 dBFS
        // brickwall-clipped masters at any bit depth).
        let use_16bit_lsb =
            self.container_bits > 16 && effective_bits.is_some_and(|eb| eb > 0 && eb <= 16);
        let (fs_runs, fs_samples) = if use_16bit_lsb {
            (self.clipped_runs_16, self.clipped_run_samples_16)
        } else {
            (self.clipped_runs, self.clipped_run_samples)
        };
        let (flat_runs_l, flat_samples_l) = if use_16bit_lsb {
            self.flat_l_16
                .as_ref()
                .map_or((0, 0), |f| f.counts_near_peak(self.sample_peak_l))
        } else {
            self.flat_l.counts_near_peak(self.sample_peak_l)
        };
        let (flat_runs_r, flat_samples_r) = if self.is_mono {
            (0, 0)
        } else if use_16bit_lsb {
            self.flat_r_16
                .as_ref()
                .map_or((0, 0), |f| f.counts_near_peak(self.sample_peak_r))
        } else {
            self.flat_r.counts_near_peak(self.sample_peak_r)
        };
        let ceiling_flat_runs = flat_runs_l.saturating_add(flat_runs_r);
        let ceiling_flat_samples = flat_samples_l.saturating_add(flat_samples_r);
        let (clipped_runs, clipped_run_samples) = if ceiling_flat_runs > fs_runs
            || (ceiling_flat_runs == fs_runs && ceiling_flat_samples > fs_samples)
        {
            (ceiling_flat_runs, ceiling_flat_samples)
        } else {
            (fs_runs, fs_samples)
        };

        let duration_s = (self.total_frames as f64) / (self.sample_rate as f64);

        let dr_l = compute_tt_dr(&self.dr_rms_l, &self.dr_peaks_l);
        let dr_r = if self.is_mono {
            None
        } else {
            compute_tt_dr(&self.dr_rms_r, &self.dr_peaks_r)
        };
        let dr = match (dr_l, dr_r) {
            (Some(l), Some(r)) => Some(0.5 * (l + r)),
            (Some(l), None) => Some(l),
            (None, Some(r)) => Some(r),
            _ => None,
        };

        let lufs_i = compute_bs1770_integrated_lufs(&self.blocks_400ms);
        let lra = compute_ebu_lra(&self.blocks_3s);

        let sample_peak_dbfs = lin_to_db(self.sample_peak_linear);
        let true_peak_lin = self.true_peak_meter.peak.max(self.sample_peak_linear);
        let true_peak_dbtp = lin_to_db(true_peak_lin);
        let plr = lufs_i.map(|l| true_peak_dbtp - l);

        // Exact 0.1 dB (1 bin) and 0.5 dB (5 bins) limiter ceiling windows anchored to the
        // 99.95th percentile of active samples so a single stray spike cannot mask a shelf.
        let peak_bin = if self.sample_peak_linear > 1e-3 {
            ((-sample_peak_dbfs) * 10.0)
                .floor()
                .clamp(0.0, (HIST_BINS - 1) as f64) as usize
        } else {
            HIST_BINS - 1
        };
        let ceiling_bin = if self.active_samples >= 2_000 {
            let mut cum = 0u64;
            let mut found = peak_bin;
            for b in 0..HIST_BINS {
                cum = cum.saturating_add(self.amp_hist[b]);
                if cum.saturating_mul(2_000) >= self.active_samples {
                    found = b;
                    break;
                }
            }
            found
        } else {
            peak_bin
        };
        let (limiter_pct_01db, limiter_pct_05db) = if self.active_samples > 0 {
            let hi_01 = ceiling_bin.min(HIST_BINS - 1);
            let hi_05 = (ceiling_bin + 4).min(HIST_BINS - 1);
            let c01: u64 = self.amp_hist[ceiling_bin..=hi_01].iter().sum();
            let c05: u64 = self.amp_hist[ceiling_bin..=hi_05].iter().sum();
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

        let total_samples_counted = if self.is_mono {
            self.total_frames.max(1) as f64
        } else {
            (self.total_frames * 2).max(1) as f64
        };
        let clipped_pct = 100.0 * (clipped_run_samples as f64) / total_samples_counted;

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
        metrics.insert("clipped_runs".into(), f64::from(clipped_runs));
        metrics.insert("clipped_samples".into(), clipped_run_samples as f64);
        metrics.insert("clipped_pct".into(), clipped_pct);
        metrics.insert(
            "intersample_overs".into(),
            self.true_peak_meter.intersample_overs as f64,
        );
        metrics.insert("limiter_pct_01db".into(), limiter_pct_01db);
        metrics.insert("limiter_pct_05db".into(), limiter_pct_05db);

        let (dyn_class, lw_verdict, lw_conf) = if let Some(dr_v) = dr
            && duration_s >= 2.0
        {
            let plr_v = plr.unwrap_or(dr_v + 2.0);
            if dr_v <= 5.0 || (clipped_pct >= 0.5 && clipped_runs >= 10) {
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
        } else {
            ("unknown", DetectorVerdict::Inconclusive, 0.3)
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

        let clips_per_min = if duration_s > 1.0 {
            f64::from(clipped_runs) / (duration_s / 60.0)
        } else {
            0.0
        };
        let clip_verdict = if clipped_pct >= 0.02 || (clipped_runs >= 10 && clips_per_min >= 5.0) {
            DetectorVerdict::Positive
        } else if clipped_runs >= 3 || clipped_pct >= 0.002 {
            DetectorVerdict::Inconclusive
        } else {
            DetectorVerdict::Negative
        };
        detections.push(DetectionRecord::new(
            "clipping",
            clip_verdict,
            if clipped_runs >= 5 { 0.96 } else { 0.85 },
            json!({
                "clipped_runs": clipped_runs,
                "clipped_samples": clipped_run_samples,
                "clipped_pct": clipped_pct,
                "clips_per_min": clips_per_min,
            }),
        ));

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

fn compute_tt_dr(rms_blocks: &[f64], peak_blocks: &[f64]) -> Option<f64> {
    if rms_blocks.is_empty() || peak_blocks.is_empty() {
        return None;
    }
    let mut rms_sorted = rms_blocks.to_vec();
    rms_sorted.sort_by(|a, b| b.total_cmp(a));
    let top_count = (rms_sorted.len() / 5).max(1);
    let top_mean_sq =
        rms_sorted[..top_count].iter().map(|&v| v * v).sum::<f64>() / (top_count as f64);
    let top_rms = top_mean_sq.sqrt();

    let mut peaks_sorted = peak_blocks.to_vec();
    peaks_sorted.sort_by(|a, b| b.total_cmp(a));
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
    let rel_gate = (sum_abs / (cnt_abs as f64)) * 0.1;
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
    let rel_gate = (sum_abs / (cnt_abs as f64)) * 0.01;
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
    if v > 1e-12 { 20.0 * v.log10() } else { -144.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dr_distinguishes_dynamic_vs_brickwall_crushed() {
        let fs = 44_100u32;
        let dur_s = 12usize;
        let n = fs as usize * dur_s;

        let mut dyn_l = vec![0.0; n];
        for (i, sample) in dyn_l.iter_mut().enumerate() {
            let t = i as f64 / fs as f64;
            let phase_in_half = i % (fs as usize / 2);
            let env = if phase_in_half < 400 {
                0.9 * (-(phase_in_half as f64) / 80.0).exp()
            } else {
                0.08
            };
            *sample = env * (2.0 * PI * 440.0 * t).sin();
        }

        let mut a1 = DynamicsAnalyzer::new(fs, 16, false);
        a1.push_stereo(&dyn_l, &dyn_l);
        let mut m1 = BTreeMap::new();
        let mut d1 = Vec::new();
        a1.finalize(&mut m1, &mut d1);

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

        assert!(m1["dr"] >= 12.0);
        assert!(m2["dr"] <= 4.0);
        assert_eq!(
            d2.iter()
                .find(|d| d.detector == "loudness_war")
                .unwrap()
                .verdict,
            DetectorVerdict::Positive
        );
        assert_eq!(
            d2.iter()
                .find(|d| d.detector == "clipping")
                .unwrap()
                .verdict,
            DetectorVerdict::Positive
        );
    }

    #[test]
    fn mono_1khz_lufs_is_not_inflated_by_3db() {
        // ITU-R BS.1770-4 reference: 0 dBFS 997 Hz mono sine wave reads ~ -3.01 LUFS
        // (whereas dual-channel identical stereo reads ~ 0.00 LUFS, +3.01 LU louder).
        let fs = 48_000u32;
        let n = fs as usize * 3;
        let sine: Vec<f64> = (0..n)
            .map(|i| (2.0 * PI * 997.0 * (i as f64) / (fs as f64)).sin())
            .collect();

        let mut mono = DynamicsAnalyzer::new(fs, 24, true);
        mono.push_stereo(&sine, &sine);
        let mut mm = BTreeMap::new();
        let mut dm = Vec::new();
        mono.finalize(&mut mm, &mut dm);

        let mut stereo = DynamicsAnalyzer::new(fs, 24, false);
        stereo.push_stereo(&sine, &sine);
        let mut ms = BTreeMap::new();
        let mut ds = Vec::new();
        stereo.finalize(&mut ms, &mut ds);

        let diff = ms["lufs_i"] - mm["lufs_i"];
        assert!(
            (diff - 3.01).abs() < 0.05,
            "expected stereo - mono = ~3.01 LU, got mono={} stereo={} diff={}",
            mm["lufs_i"],
            ms["lufs_i"],
            diff
        );
        assert!(
            (mm["lufs_i"] - (-3.01)).abs() < 0.2,
            "expected 0 dBFS mono 997 Hz sine ~ -3.01 LUFS, got {}",
            mm["lufs_i"]
        );
    }

    #[test]
    fn m1_true_peak_meter_is_unbiased_on_0dbfs_sine_and_counts_rising_edges() {
        let fs = 48_000u32;
        let n = fs as usize;
        // 0.1*fs (4.8 kHz) and 0.25*fs (12 kHz) exact 0 dBFS sines must NOT read +0.32..+0.41 dBTP
        // or falsely trigger Positive intersample_overs (> 0.3 dBTP).
        for &(freq, max_expected_dbtp) in &[(0.1 * fs as f64, 0.20), (0.25 * fs as f64, 0.10)] {
            let sine: Vec<f64> = (0..n)
                .map(|i| (2.0 * PI * freq * (i as f64) / (fs as f64) + PI / 4.0).sin())
                .collect();
            let mut a = DynamicsAnalyzer::new(fs, 24, true);
            a.push_stereo(&sine, &sine);
            let mut m = BTreeMap::new();
            let mut d = Vec::new();
            a.finalize(&mut m, &mut d);
            let tp = m["true_peak_dbtp"];
            assert!(
                tp <= max_expected_dbtp && tp >= -0.25,
                "0 dBFS sine at {freq} Hz should read within BS.1770-4 tolerance (<= {max_expected_dbtp} dBTP), got {tp:.4} dBTP"
            );
            assert_ne!(
                d.iter()
                    .find(|x| x.detector == "intersample_overs")
                    .unwrap()
                    .verdict,
                DetectorVerdict::Positive,
                "pure 0 dBFS sine at {freq} Hz must not falsely trigger Positive intersample_overs"
            );
        }

        // Single isolated inter-sample over (2 consecutive +1.0 samples producing a >1.0 peak
        // across multiple 4x sub-samples) must count as ONE rising-edge event, not 3+ raw points.
        let mut pulse = vec![0.0; 256];
        pulse[100] = 0.5;
        pulse[101] = 1.0;
        pulse[102] = 1.0;
        pulse[103] = 0.5;
        let mut meter = TruePeakMeter4x::new();
        for &s in &pulse {
            meter.push_sample(s, s, true);
        }
        assert!(
            meter.peak > 1.05,
            "isolated [+1, +1] step should produce real inter-sample over (>1.05), got {}",
            meter.peak
        );
        assert_eq!(
            meter.intersample_overs, 1,
            "single excursion spanning multiple 4x sub-samples must count as 1 rising-edge event"
        );
    }

    #[test]
    fn m7_clipping_detects_padded_16_in_24_and_minus_03_dbfs_flat_ceiling() {
        let fs = 44_100u32;
        let n = fs as usize * 3;
        let scale24 = 1.0 / ((1u64 << 23) as f64);

        // 1) 16-bit master padded into 24-bit hitting positive full scale 0x7FFF00 (0.9999695):
        let padded_pos_clip: Vec<f64> = (0..n)
            .map(|i| {
                let t = i as f64 / fs as f64;
                let raw16 = ((2.0 * PI * 300.0 * t).sin() * 2.5 * 32767.0)
                    .round()
                    .clamp(0.0, 32767.0) as i32; // positive-only clips at +32767 << 8
                ((raw16 << 8) as f64) * scale24
            })
            .collect();
        let mut a1 = DynamicsAnalyzer::new(fs, 24, true);
        a1.push_stereo(&padded_pos_clip, &padded_pos_clip);
        let mut m1 = BTreeMap::new();
        let mut d1 = Vec::new();
        a1.finalize_with_effective_bits(Some(16), &mut m1, &mut d1);
        assert_eq!(
            d1.iter()
                .find(|x| x.detector == "clipping")
                .unwrap()
                .verdict,
            DetectorVerdict::Positive,
            "16-in-24 positive full-scale clipping (0x7FFF00) must be detected"
        );

        // 2) Native 24-bit master hard-clipped at -0.3 dBFS (0.96605):
        let ceil = 10.0_f64.powf(-0.3 / 20.0);
        let limited_03: Vec<f64> = (0..n)
            .map(|i| {
                let t = i as f64 / fs as f64;
                ((2.0 * PI * 300.0 * t).sin() * 2.5).clamp(-ceil, ceil)
            })
            .collect();
        let mut a2 = DynamicsAnalyzer::new(fs, 24, true);
        a2.push_stereo(&limited_03, &limited_03);
        let mut m2 = BTreeMap::new();
        let mut d2 = Vec::new();
        a2.finalize_with_effective_bits(Some(24), &mut m2, &mut d2);
        assert_eq!(
            d2.iter()
                .find(|x| x.detector == "clipping")
                .unwrap()
                .verdict,
            DetectorVerdict::Positive,
            "hard-clipped -0.3 dBFS flat-top ceiling must be detected"
        );

        // 3) Clean unclipped -0.3 dBFS 440 Hz sine must NOT trigger clipping:
        let clean_sine: Vec<f64> = (0..n)
            .map(|i| ceil * (2.0 * PI * 440.0 * (i as f64) / (fs as f64)).sin())
            .collect();
        let mut a3 = DynamicsAnalyzer::new(fs, 24, true);
        a3.push_stereo(&clean_sine, &clean_sine);
        let mut m3 = BTreeMap::new();
        let mut d3 = Vec::new();
        a3.finalize_with_effective_bits(Some(24), &mut m3, &mut d3);
        assert_eq!(
            d3.iter()
                .find(|x| x.detector == "clipping")
                .unwrap()
                .verdict,
            DetectorVerdict::Negative
        );
        assert_eq!(m3["clipped_runs"], 0.0);
    }

    #[test]
    fn m8_biquad_flushes_subnormals_to_zero_during_silence() {
        let mut shelf = BiquadF64::bs1770_shelf(48_000.0);
        let mut hp = BiquadF64::bs1770_rlb_hp(48_000.0);
        let _ = hp.process(shelf.process(1.0));
        for _ in 0..100_000 {
            let y = hp.process(shelf.process(0.0));
            assert!(!y.is_subnormal(), "output must never be subnormal: {y:e}");
            assert!(!shelf.s1.is_subnormal() && !shelf.s2.is_subnormal());
            assert!(!hp.s1.is_subnormal() && !hp.s2.is_subnormal());
        }
        assert_eq!(shelf.s1, 0.0);
        assert_eq!(shelf.s2, 0.0);
        assert_eq!(hp.s1, 0.0);
        assert_eq!(hp.s2, 0.0);
    }

    #[test]
    fn multichannel_bs1770_weights_center_surround_and_ignores_lfe() {
        let fs = 48_000u32;
        let frames = fs as usize * 2;
        let scale = 1.0 / 32_768.0;
        let amp = 0.25_f64;
        let zeros = vec![0.0_f64; frames];

        let run_single_ch = |ch_idx: usize, amp_val: f64| -> BTreeMap<String, f64> {
            let mut inter = vec![0i32; frames * 6];
            for i in 0..frames {
                let s = (amp_val * (2.0 * PI * 1_000.0 * (i as f64) / (fs as f64)).sin() * 32_768.0)
                    .round() as i32;
                inter[i * 6 + ch_idx] = s;
            }
            let mut da = DynamicsAnalyzer::new_multichannel(fs, 16, 6, 0);
            da.push_multichannel(&inter, scale, &zeros, &zeros);
            let mut m = BTreeMap::new();
            let mut d = Vec::new();
            da.finalize(&mut m, &mut d);
            m
        };

        // Mono reference (1 kHz sine at amp = 0.25)
        let mono_sig: Vec<f64> = (0..frames)
            .map(|i| amp * (2.0 * PI * 1_000.0 * (i as f64) / (fs as f64)).sin())
            .collect();
        let mut da_mono = DynamicsAnalyzer::new(fs, 16, true);
        da_mono.push_stereo(&mono_sig, &mono_sig);
        let mut m_mono = BTreeMap::new();
        let mut d_mono = Vec::new();
        da_mono.finalize(&mut m_mono, &mut d_mono);

        // Center (idx 2, G=1.0) matches mono LUFS & TP
        let m_c = run_single_ch(2, amp);
        assert!(
            (m_c["lufs_i"] - m_mono["lufs_i"]).abs() < 0.05,
            "center={} mono={}",
            m_c["lufs_i"],
            m_mono["lufs_i"]
        );
        assert!((m_c["true_peak_dbtp"] - m_mono["true_peak_dbtp"]).abs() < 0.05);

        // Surround (idx 4, G=1.41) is ~+1.49 dB louder than Center while TP matches Center
        let m_ls = run_single_ch(4, amp);
        let diff_ls = m_ls["lufs_i"] - m_c["lufs_i"];
        assert!(
            (diff_ls - 10.0 * 1.41_f64.log10()).abs() < 0.05,
            "surround diff={diff_ls}"
        );
        assert!((m_ls["true_peak_dbtp"] - m_c["true_peak_dbtp"]).abs() < 0.05);

        // LFE (idx 3, G=0.0) contributes nothing to LUFS, but IS included in sample peak and TP.
        let m_lfe = run_single_ch(3, 0.9);
        assert!(
            !m_lfe.contains_key("lufs_i"),
            "LFE must not produce lufs_i: {m_lfe:?}"
        );
        let expected_db = 20.0 * 0.9_f64.log10();
        assert!(
            (m_lfe["sample_peak_dbfs"] - expected_db).abs() < 0.15,
            "LFE must contribute to sample_peak_dbfs: {} vs {expected_db}",
            m_lfe["sample_peak_dbfs"]
        );
        assert!(
            (m_lfe["true_peak_dbtp"] - expected_db).abs() < 0.15,
            "LFE must contribute to true_peak_dbtp: {} vs {expected_db}",
            m_lfe["true_peak_dbtp"]
        );
    }

    #[test]
    fn limiter_ceiling_ignores_single_stray_spike_above_brickwall_shelf() {
        let fs = 48_000u32;
        let n = fs as usize;
        let shelf = 10.0_f64.powf(-1.05 / 20.0); // cleanly inside [-1.1, -1.0) dBFS bin
        let mut sig = vec![shelf; n];
        sig[n / 2] = 1.0; // single stray 0.0 dBFS impulse
        let mut da = DynamicsAnalyzer::new(fs, 24, true);
        da.push_stereo(&sig, &sig);
        let mut m = BTreeMap::new();
        let mut d = Vec::new();
        da.finalize(&mut m, &mut d);
        assert!(
            m["limiter_pct_01db"] > 99.0,
            "expected >99% at shelf, got {}",
            m["limiter_pct_01db"]
        );
        assert!(
            m["limiter_pct_05db"] > 99.0,
            "expected >99% in 0.5 dB shelf window, got {}",
            m["limiter_pct_05db"]
        );
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;

    /// DSP-7: BS.1770-4 gives 1.41 only to surround channels at 60..120 deg azimuth (side/
    /// "surround" L/R); back L/R (~135-150 deg), back centre and front-of-centre get 1.0.
    /// 7.1 mask 0x63F = FL FR FC LFE BL BR SL SR.
    #[test]
    fn review_dsp7_bs1770_weights_for_7_1_back_channels() {
        let w = bs1770_channel_weights(8, 0x63F);
        assert_eq!(
            w,
            vec![1.0, 1.0, 1.0, 0.0, 1.0, 1.0, 1.41, 1.41],
            "7.1 weights"
        );
    }

    #[test]
    fn review_dsp7_bs1770_weights_back_centre_is_unity() {
        // 6.1: FL FR FC LFE BC SL SR = 0x60F | 0x100 -> 0x70F
        let w = bs1770_channel_weights(7, 0x70F);
        assert_eq!(
            w,
            vec![1.0, 1.0, 1.0, 0.0, 1.0, 1.41, 1.41],
            "6.1 weights (BC must be 1.0)"
        );
    }

    /// Fix check: 5.1 (side or back mask) keeps the 1.41 surround weighting and ignores LFE.
    #[test]
    fn review_fixcheck_bs1770_weights_5_1_masks() {
        assert_eq!(
            bs1770_channel_weights(6, 0x3F),
            vec![1.0, 1.0, 1.0, 0.0, 1.41, 1.41]
        );
        assert_eq!(
            bs1770_channel_weights(6, 0x60F),
            vec![1.0, 1.0, 1.0, 0.0, 1.41, 1.41]
        );
        assert_eq!(bs1770_channel_weights(2, 0x3), vec![1.0, 1.0]);
    }
}
