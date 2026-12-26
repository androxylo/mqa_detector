// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Streaming O(1)-memory detector for digital dropouts, stuck CD read sectors, and impulsive
//! single-sample glitches (`audio_glitch`).

use std::collections::{BTreeMap, VecDeque};

use serde_json::json;

use crate::types::{DetectionRecord, DetectorVerdict};

const CD_SECTOR_FRAMES: usize = 588;
const ACTIVE_THRESH_LIN: f64 = 0.01; // -40 dBFS
const CONTEXT_RMS_SQ_MIN: f64 = 1e-3; // -30 dBFS
const EDGE_RMS_SQ_MIN: f64 = 3.162e-4; // -35 dBFS
const MAX_PENDING_DROPOUTS: usize = 16;

#[derive(Debug, Clone)]
struct PendingDropout {
    pre_ok: bool,
    pre_edge_ok: bool,
    post_sq_sum: f64,
    post_edge_sq_sum: f64,
    post_seen: usize,
}

#[derive(Debug, Clone)]
struct ChannelDropoutState {
    seen_active: bool,
    in_zero_run: bool,
    zero_len: usize,
    zero_pre_ok: bool,
    zero_pre_edge_ok: bool,
    ring_sq: Vec<f64>,
    ring_pos: usize,
    ring_filled: usize,
    ring_sum: f64,
    edge_len: usize,
    ctx_len: usize,
    min_zero_len: usize,
    max_zero_len: usize,
    pending: VecDeque<PendingDropout>,
    confirmed_dropouts: u64,
}

impl ChannelDropoutState {
    fn new(sample_rate: u32) -> Self {
        let sr = sample_rate.max(8_000) as usize;
        let ctx_len = ((sr * 50) / 1000).max(64);
        let edge_len = ((sr * 2) / 1000).max(16);
        let min_zero_len = edge_len;
        let max_zero_len = ((sr * 150) / 1000).max(min_zero_len + 1); // 150 ms
        Self {
            seen_active: false,
            in_zero_run: false,
            zero_len: 0,
            zero_pre_ok: false,
            zero_pre_edge_ok: false,
            ring_sq: vec![0.0; ctx_len],
            ring_pos: 0,
            ring_filled: 0,
            ring_sum: 0.0,
            edge_len,
            ctx_len,
            min_zero_len,
            max_zero_len,
            pending: VecDeque::new(),
            confirmed_dropouts: 0,
        }
    }

    fn recent_edge_rms_sq(&self) -> f64 {
        let take = self.edge_len.min(self.ring_filled);
        if take == 0 {
            return 0.0;
        }
        let len = self.ring_sq.len();
        let mut sum = 0.0;
        for i in 0..take {
            let idx = (self.ring_pos + len - 1 - i) % len;
            sum += self.ring_sq[idx];
        }
        sum / (take as f64)
    }

    #[inline]
    fn push_sample(&mut self, raw: i32, norm: f64) {
        let sq = norm * norm;

        // Advance any dropouts waiting for post-context confirmation.
        if !self.pending.is_empty() {
            let mut finished = 0usize;
            for p in &mut self.pending {
                p.post_sq_sum += sq;
                if p.post_seen < self.edge_len {
                    p.post_edge_sq_sum += sq;
                }
                p.post_seen += 1;
                if p.post_seen >= self.ctx_len {
                    let post_rms_sq = p.post_sq_sum / (self.ctx_len as f64);
                    let post_edge_rms_sq = p.post_edge_sq_sum / (self.edge_len as f64);
                    if p.pre_ok
                        && post_rms_sq >= CONTEXT_RMS_SQ_MIN
                        && p.pre_edge_ok
                        && post_edge_rms_sq >= EDGE_RMS_SQ_MIN
                    {
                        self.confirmed_dropouts += 1;
                    }
                    finished += 1;
                }
            }
            for _ in 0..finished {
                self.pending.pop_front();
            }
        }

        if !self.seen_active && norm.abs() >= ACTIVE_THRESH_LIN {
            self.seen_active = true;
        }

        if raw == 0 && self.seen_active {
            if !self.in_zero_run {
                let pre_rms_sq = if self.ring_filled > 0 {
                    (self.ring_sum / (self.ring_filled as f64)).max(0.0)
                } else {
                    0.0
                };
                self.zero_pre_ok = pre_rms_sq >= CONTEXT_RMS_SQ_MIN;
                self.zero_pre_edge_ok = self.recent_edge_rms_sq() >= EDGE_RMS_SQ_MIN;
                self.in_zero_run = true;
                self.zero_len = 1;
            } else {
                self.zero_len += 1;
            }
        } else if self.in_zero_run {
            if self.zero_len >= self.min_zero_len
                && self.zero_len <= self.max_zero_len
                && self.zero_pre_ok
                && self.pending.len() < MAX_PENDING_DROPOUTS
            {
                self.pending.push_back(PendingDropout {
                    pre_ok: self.zero_pre_ok,
                    pre_edge_ok: self.zero_pre_edge_ok,
                    post_sq_sum: sq,
                    post_edge_sq_sum: sq,
                    post_seen: 1,
                });
            }
            self.in_zero_run = false;
            self.zero_len = 0;
        }

        // Update pre-context ring buffer.
        let old = self.ring_sq[self.ring_pos];
        self.ring_sq[self.ring_pos] = sq;
        self.ring_sum = (self.ring_sum + sq - old).max(0.0);
        self.ring_pos = (self.ring_pos + 1) % self.ctx_len;
        if self.ring_filled < self.ctx_len {
            self.ring_filled += 1;
        }
    }
}

#[derive(Debug, Clone)]
struct ChannelSpikeState {
    hist: [f64; 6], // [x[n-3], x[n-2], x[n-1], x[n], x[n+1], x[n+2]]
    seen: usize,
    ring_sq: [f64; 256],
    ring_pos: usize,
    ring_filled: usize,
    ring_sum: f64,
    cooldown: usize,
    impulse_spikes: u64,
}

impl Default for ChannelSpikeState {
    fn default() -> Self {
        Self {
            hist: [0.0; 6],
            seen: 0,
            ring_sq: [0.0; 256],
            ring_pos: 0,
            ring_filled: 0,
            ring_sum: 0.0,
            cooldown: 0,
            impulse_spikes: 0,
        }
    }
}

impl ChannelSpikeState {
    #[inline]
    fn push_norm(&mut self, x: f64) {
        self.hist[0] = self.hist[1];
        self.hist[1] = self.hist[2];
        self.hist[2] = self.hist[3];
        self.hist[3] = self.hist[4];
        self.hist[4] = self.hist[5];
        self.hist[5] = x;

        let sq = x * x;
        let old = self.ring_sq[self.ring_pos];
        self.ring_sq[self.ring_pos] = sq;
        self.ring_sum = (self.ring_sum + sq - old).max(0.0);
        self.ring_pos = (self.ring_pos + 1) % 256;
        if self.ring_filled < 256 {
            self.ring_filled += 1;
        }
        self.seen += 1;

        if self.cooldown > 0 {
            self.cooldown -= 1;
            return;
        }
        if self.seen < 64 {
            return;
        }

        let [x_m3, x_m2, x_m1, x_0, x_p1, x_p2] = self.hist;
        let d2 = x_p1 - 2.0 * x_0 + x_m1;
        let abs_d2 = d2.abs();
        if abs_d2 <= 0.35 {
            return;
        }

        // Local RMS excluding the 5-sample spike neighborhood [x_m2..=x_p2].
        let excl_sq = x_m2 * x_m2 + x_m1 * x_m1 + x_0 * x_0 + x_p1 * x_p1 + x_p2 * x_p2;
        let rem_cnt = self.ring_filled.saturating_sub(5).max(1) as f64;
        let local_rms = ((self.ring_sum - excl_sq).max(0.0) / rem_cnt).sqrt();

        let mid = 0.5 * (x_m1 + x_p1);
        let jump = (x_0 - mid).abs();
        let step = (x_0 - x_m1).abs();
        let return_diff = (x_p1 - x_m1).abs();
        let prev_step = (x_m2 - x_m3).abs();
        let next_step = (x_p2 - x_p1).abs();

        if abs_d2 > 18.0 * local_rms
            && jump > 0.25
            && return_diff < 0.30 * step
            && prev_step < 0.25 * step
            && next_step < 0.25 * step
        {
            self.impulse_spikes += 1;
            self.cooldown = 4;
        }
    }
}

fn is_active_varied_pairs(pairs: &[(i32, i32)]) -> bool {
    let mut peak = 0u32;
    let mut distinct = [0i32; 8];
    let mut distinct_len = 0usize;
    for &(l, r) in pairs {
        for s in [l, r] {
            let mag = s.unsigned_abs();
            if mag > peak {
                peak = mag;
            }
            if distinct_len < 8 && !distinct[..distinct_len].contains(&s) {
                distinct[distinct_len] = s;
                distinct_len += 1;
            }
        }
    }
    peak >= 64 && distinct_len >= 8
}

/// Streaming O(1)-memory glitch detector covering digital zero dropouts, stuck 588-sample
/// CD read sectors (shift-invariant across offset-corrected rips), and isolated single-sample
/// impulsive spikes.
#[derive(Debug, Clone)]
pub struct GlitchDetector {
    is_mono: bool,
    check_sectors: bool,
    drop_l: ChannelDropoutState,
    drop_r: ChannelDropoutState,
    spike_l: ChannelSpikeState,
    spike_r: ChannelSpikeState,
    sector_ring: Vec<(i32, i32)>,
    sector_pos: usize,
    sector_filled: usize,
    sector_match_run: usize,
    stuck_sector_repeats: u64,
}

impl GlitchDetector {
    pub fn new(sample_rate: u32, _bits_per_sample: u16, channels: u8) -> Self {
        let is_mono = channels == 1;
        let check_sectors = sample_rate == 44_100 && channels == 2;
        let sector_ring = if check_sectors {
            vec![(0, 0); CD_SECTOR_FRAMES]
        } else {
            Vec::new()
        };
        Self {
            is_mono,
            check_sectors,
            drop_l: ChannelDropoutState::new(sample_rate),
            drop_r: ChannelDropoutState::new(sample_rate),
            spike_l: ChannelSpikeState::default(),
            spike_r: ChannelSpikeState::default(),
            sector_ring,
            sector_pos: 0,
            sector_filled: 0,
            sector_match_run: 0,
            stuck_sector_repeats: 0,
        }
    }

    pub fn push_stereo(&mut self, left: &[f64], right: &[f64], raw_lr_pairs: Option<&[i32]>) {
        let n = left.len().min(right.len());
        if self.is_mono {
            for (i, &l) in left.iter().enumerate().take(n) {
                let raw_l = raw_lr_pairs
                    .and_then(|p| p.get(i))
                    .copied()
                    .unwrap_or_else(|| (l * 32768.0).round() as i32);
                self.drop_l.push_sample(raw_l, l);
                self.spike_l.push_norm(l);
            }
            return;
        }

        if let Some(pairs) = raw_lr_pairs {
            let frames = n.min(pairs.len() / 2);
            for i in 0..frames {
                let rl = pairs[i * 2];
                let rr = pairs[i * 2 + 1];
                self.drop_l.push_sample(rl, left[i]);
                self.drop_r.push_sample(rr, right[i]);
                self.spike_l.push_norm(left[i]);
                self.spike_r.push_norm(right[i]);

                if self.check_sectors {
                    if self.sector_filled == CD_SECTOR_FRAMES {
                        if (rl, rr) == self.sector_ring[self.sector_pos] {
                            self.sector_match_run += 1;
                        } else {
                            self.sector_match_run = 0;
                        }
                    }
                    self.sector_ring[self.sector_pos] = (rl, rr);
                    self.sector_pos = (self.sector_pos + 1) % CD_SECTOR_FRAMES;
                    if self.sector_filled < CD_SECTOR_FRAMES {
                        self.sector_filled += 1;
                    }
                    if self.sector_match_run == CD_SECTOR_FRAMES {
                        if is_active_varied_pairs(&self.sector_ring) {
                            self.stuck_sector_repeats += 1;
                        }
                        self.sector_match_run = 0;
                    }
                }
            }
        }
    }

    pub fn finalize(
        &self,
        metrics: &mut BTreeMap<String, f64>,
        detections: &mut Vec<DetectionRecord>,
    ) {
        let zero_dropouts = self.drop_l.confirmed_dropouts + self.drop_r.confirmed_dropouts;
        let impulse_spikes = self.spike_l.impulse_spikes + self.spike_r.impulse_spikes;
        let stuck_sectors = self.stuck_sector_repeats;

        metrics.insert("glitch_zero_dropouts".into(), zero_dropouts as f64);
        metrics.insert("glitch_stuck_sectors".into(), stuck_sectors as f64);
        metrics.insert("glitch_impulse_spikes".into(), impulse_spikes as f64);

        let (verdict, confidence) = if zero_dropouts >= 1 || stuck_sectors >= 1 {
            (DetectorVerdict::Positive, 0.95)
        } else if impulse_spikes >= 8 {
            (DetectorVerdict::Positive, 0.85)
        } else if (2..=7).contains(&impulse_spikes) {
            (DetectorVerdict::Inconclusive, 0.55)
        } else {
            (DetectorVerdict::Negative, 0.95)
        };

        detections.push(DetectionRecord::new(
            "audio_glitch",
            verdict,
            confidence,
            json!({
                "zero_dropouts": zero_dropouts,
                "zero_dropouts_left": self.drop_l.confirmed_dropouts,
                "zero_dropouts_right": self.drop_r.confirmed_dropouts,
                "stuck_sector_repeats": stuck_sectors,
                "impulse_spikes": impulse_spikes,
            }),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    fn run_stereo_raw(sr: u32, raw_lr: &[i32]) -> (BTreeMap<String, f64>, DetectionRecord) {
        let norm_l: Vec<f64> = raw_lr
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| p[0] as f64 / 32768.0)
            .collect();
        let norm_r: Vec<f64> = raw_lr
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| p[1] as f64 / 32768.0)
            .collect();
        let mut det = GlitchDetector::new(sr, 16, 2);
        det.push_stereo(&norm_l, &norm_r, Some(raw_lr));
        let mut m = BTreeMap::new();
        let mut d = Vec::new();
        det.finalize(&mut m, &mut d);
        (m, d.pop().unwrap())
    }

    fn gen_clean_music_like(sr: u32, dur_s: usize) -> Vec<i32> {
        let frames = sr as usize * dur_s;
        let mut out = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f64 / sr as f64;
            let l = 0.25 * (2.0 * PI * 440.0 * t).sin() + 0.15 * (2.0 * PI * 1_120.0 * t).sin();
            let r = 0.25 * (2.0 * PI * 554.37 * t).cos() + 0.15 * (2.0 * PI * 1_318.5 * t).sin();
            out.push((l * 32767.0).round() as i32);
            out.push((r * 32767.0).round() as i32);
        }
        out
    }

    #[test]
    fn detects_mid_track_zero_dropout() {
        let sr = 44_100u32;
        let mut raw = gen_clean_music_like(sr, 2);
        // Zero out 5 ms (220 frames) right in the middle of active audio.
        let start = sr as usize;
        for f in start..start + 220 {
            raw[f * 2] = 0;
            raw[f * 2 + 1] = 0;
        }
        let (m, rec) = run_stereo_raw(sr, &raw);
        assert_eq!(rec.verdict, DetectorVerdict::Positive);
        assert!(m["glitch_zero_dropouts"] >= 1.0);
    }

    #[test]
    fn detects_stuck_588_sample_cd_sector_repeat() {
        let sr = 44_100u32;
        let mut raw = gen_clean_music_like(sr, 1);
        // Copy sector 10 verbatim onto sector 11.
        let s10 = 10 * CD_SECTOR_FRAMES * 2;
        let s11 = 11 * CD_SECTOR_FRAMES * 2;
        let sector: Vec<i32> = raw[s10..s10 + CD_SECTOR_FRAMES * 2].to_vec();
        raw[s11..s11 + CD_SECTOR_FRAMES * 2].copy_from_slice(&sector);
        let (m, rec) = run_stereo_raw(sr, &raw);
        assert_eq!(rec.verdict, DetectorVerdict::Positive);
        assert_eq!(m["glitch_stuck_sectors"], 1.0);
    }

    #[test]
    fn detects_isolated_impulse_spike_cluster() {
        let sr = 44_100u32;
        let mut raw = vec![0i32; sr as usize * 2];
        // Quiet low-level bed + 4 isolated full-scale single-sample spikes (both L/R = 4 hits -> Inconclusive)
        for i in 0..sr as usize {
            let bed = (0.01 * (2.0 * PI * 220.0 * (i as f64) / (sr as f64)).sin() * 32767.0) as i32;
            raw[i * 2] = bed;
            raw[i * 2 + 1] = bed;
        }
        for k in 0..4 {
            let idx = 5_000 + k * 4_000;
            raw[idx * 2] = 30_000;
        }
        let (m, rec) = run_stereo_raw(sr, &raw);
        assert_eq!(m["glitch_impulse_spikes"], 4.0);
        assert_eq!(rec.verdict, DetectorVerdict::Inconclusive);
    }

    #[test]
    fn clean_audio_with_smooth_fade_and_silence_is_negative() {
        let sr = 44_100u32;
        let mut raw = gen_clean_music_like(sr, 2);
        // Smooth 0.4 s fade-out to silence and smooth 0.4 s fade-in — must NOT trigger zero dropout.
        let fade_len = (sr as usize * 4) / 10;
        let mid = sr as usize;
        for i in 0..fade_len {
            let g = 1.0 - (i as f64) / (fade_len as f64);
            let f = mid - fade_len + i;
            raw[f * 2] = ((raw[f * 2] as f64) * g) as i32;
            raw[f * 2 + 1] = ((raw[f * 2 + 1] as f64) * g) as i32;
        }
        for f in mid..mid + 4_000 {
            raw[f * 2] = 0;
            raw[f * 2 + 1] = 0;
        }
        for i in 0..fade_len {
            let g = (i as f64) / (fade_len as f64);
            let f = mid + 4_000 + i;
            raw[f * 2] = ((raw[f * 2] as f64) * g) as i32;
            raw[f * 2 + 1] = ((raw[f * 2 + 1] as f64) * g) as i32;
        }
        let (m, rec) = run_stereo_raw(sr, &raw);
        assert_eq!(rec.verdict, DetectorVerdict::Negative);
        assert_eq!(m["glitch_zero_dropouts"], 0.0);
        assert_eq!(m["glitch_stuck_sectors"], 0.0);
        assert_eq!(m["glitch_impulse_spikes"], 0.0);
    }
}
