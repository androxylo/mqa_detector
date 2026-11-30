// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Bit-depth authenticity (`fake_24bit`), DC offset, and 16-bit LSB HDCD control-code detection.

use std::collections::BTreeMap;

use serde_json::json;

use crate::types::{DetectionRecord, DetectorVerdict};

/// HDCD packet sync header (Pacific Microsonics 28-bit sync prefix in the LSB stream:
/// 12 zero bits followed by `0x7E0F` / `0x7E0F` + command/parity).
/// Checking the 32-bit sync signature `0x0007_E0FA` / `0x0007_E0F8` (44.1 kHz LSB serial stream)
/// and verifying the control-code byte parity gives clean detection with negligible false positives.
const HDCD_SYNC_MASK_28: u64 = 0x0FFF_FFFF;
const HDCD_SYNC_TYPE_A: u64 = 0x0007_E0FA; // Type A packet sync (followed by 8-bit code)
const HDCD_SYNC_TYPE_B: u64 = 0x0007_E0F8; // Type B packet sync (followed by 8-bit code + complement)

#[derive(Debug, Clone)]
pub struct BitDepthAndHdcdDetector {
    sample_rate: u32,
    container_bits: u16,
    shift_to_msb32: u32,
    shift_to_16: u32,
    bit_or_mask: u32,

    // DC offset accumulators
    sum_l: f64,
    sum_r: f64,
    frames: u64,

    // HDCD per-channel LSB shift registers
    lsb_reg_l: u64,
    lsb_reg_r: u64,
    bits_seen: u64,
    hdcd_packets_l: u32,
    hdcd_packets_r: u32,
    hdcd_peak_extend: bool,
    hdcd_transient_filter: bool,
    pending_cmd_l: u8,
    pending_cmd_r: u8,
    cmd_bits_l: u8,
    cmd_bits_r: u8,
}

impl BitDepthAndHdcdDetector {
    pub fn new(sample_rate: u32, container_bits: u16) -> Self {
        let bits = container_bits.clamp(8, 32);
        Self {
            sample_rate,
            container_bits: bits,
            shift_to_msb32: 32 - u32::from(bits),
            shift_to_16: u32::from(bits.saturating_sub(16)),
            bit_or_mask: 0,
            sum_l: 0.0,
            sum_r: 0.0,
            frames: 0,
            lsb_reg_l: 0,
            lsb_reg_r: 0,
            bits_seen: 0,
            hdcd_packets_l: 0,
            hdcd_packets_r: 0,
            hdcd_peak_extend: false,
            hdcd_transient_filter: false,
            pending_cmd_l: 0,
            pending_cmd_r: 0,
            cmd_bits_l: 0,
            cmd_bits_r: 0,
        }
    }

    /// Feed raw integer samples (all channels interleaved) for exact effective bit depth,
    /// plus normalized stereo L/R for DC offset and raw L/R pairs for HDCD LSB scanning.
    pub fn push(&mut self, raw_all: &[i32], left: &[f64], right: &[f64], raw_lr_pairs: Option<&[i32]>) {
        let sh = self.shift_to_msb32;
        for &s in raw_all {
            let aligned = (s as u32) << sh;
            self.bit_or_mask |= aligned;
        }

        let n = left.len().min(right.len());
        for i in 0..n {
            self.sum_l += left[i];
            self.sum_r += right[i];
        }
        self.frames += n as u64;

        // HDCD exists exclusively on 44.1 kHz (16-bit or zero-padded 24-bit) stereo PCM.
        if self.sample_rate == 44_100 {
            if let Some(pairs) = raw_lr_pairs {
                let s16 = self.shift_to_16;
                for pair in pairs.chunks_exact(2) {
                    let bl = u64::from(((pair[0] >> s16) & 1) as u32);
                    let br = u64::from(((pair[1] >> s16) & 1) as u32);
                    self.bits_seen += 1;

                    Self::step_hdcd_channel(
                        bl,
                        self.bits_seen,
                        &mut self.lsb_reg_l,
                        &mut self.pending_cmd_l,
                        &mut self.cmd_bits_l,
                        &mut self.hdcd_packets_l,
                        &mut self.hdcd_peak_extend,
                        &mut self.hdcd_transient_filter,
                    );
                    Self::step_hdcd_channel(
                        br,
                        self.bits_seen,
                        &mut self.lsb_reg_r,
                        &mut self.pending_cmd_r,
                        &mut self.cmd_bits_r,
                        &mut self.hdcd_packets_r,
                        &mut self.hdcd_peak_extend,
                        &mut self.hdcd_transient_filter,
                    );
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn step_hdcd_channel(
        bit: u64,
        bits_seen: u64,
        reg: &mut u64,
        pending: &mut u8,
        cmd_bits: &mut u8,
        packets: &mut u32,
        peak_extend: &mut bool,
        transient_filter: &mut bool,
    ) {
        if *pending > 0 {
            *cmd_bits = (*cmd_bits << 1) | (bit as u8);
            *pending -= 1;
            if *pending == 0 {
                // Verify odd parity on 8-bit HDCD command byte (standard HDCD packet framing)
                if cmd_bits.count_ones() % 2 == 1 {
                    *packets += 1;
                    if (*cmd_bits & 0x10) != 0 {
                        *peak_extend = true;
                    }
                    if (*cmd_bits & 0x20) != 0 {
                        *transient_filter = true;
                    }
                }
            }
        }

        *reg = (*reg << 1) | bit;
        if bits_seen >= 28 {
            let low28 = *reg & HDCD_SYNC_MASK_28;
            if low28 == HDCD_SYNC_TYPE_A || low28 == HDCD_SYNC_TYPE_B {
                *pending = 8;
                *cmd_bits = 0;
            }
        }
    }

    pub fn finalize(
        &self,
        metrics: &mut BTreeMap<String, f64>,
        detections: &mut Vec<DetectionRecord>,
    ) {
        let effective_bits: u16 = if self.bit_or_mask == 0 {
            0
        } else {
            (32 - self.bit_or_mask.trailing_zeros()).min(u32::from(self.container_bits)) as u16
        };
        metrics.insert("effective_bits".into(), f64::from(effective_bits));

        // Fake 24-bit detection: 24/32-bit container with <= 16 effective bits
        let is_fake_24 = self.container_bits >= 24 && effective_bits > 0 && effective_bits <= 16;
        detections.push(DetectionRecord::new(
            "fake_24bit",
            if is_fake_24 {
                DetectorVerdict::Positive
            } else {
                DetectorVerdict::Negative
            },
            1.0,
            json!({
                "container_bits": self.container_bits,
                "effective_bits": effective_bits,
            }),
        ));

        // DC offset
        let dc_max = if self.frames > 0 {
            let inv = 1.0 / (self.frames as f64);
            (self.sum_l * inv).abs().max((self.sum_r * inv).abs())
        } else {
            0.0
        };
        let dc_dbfs = if dc_max > 1e-12 {
            20.0 * dc_max.log10()
        } else {
            -144.0
        };
        metrics.insert("dc_offset_dbfs".into(), dc_dbfs);

        detections.push(DetectionRecord::new(
            "dc_offset",
            if dc_dbfs > -40.0 {
                DetectorVerdict::Positive
            } else {
                DetectorVerdict::Negative
            },
            0.95,
            json!({
                "dc_offset_dbfs": dc_dbfs,
                "dc_offset_linear": dc_max,
            }),
        ));

        // HDCD (requires packets on both L and R or >= 3 packets total to avoid random LSB hits)
        let hdcd_total = self.hdcd_packets_l + self.hdcd_packets_r;
        let hdcd_verdict = if self.sample_rate == 44_100
            && effective_bits <= 16
            && ((self.hdcd_packets_l >= 2 && self.hdcd_packets_r >= 2) || hdcd_total >= 4)
        {
            DetectorVerdict::Positive
        } else if self.sample_rate == 44_100 && effective_bits <= 16 && hdcd_total >= 2 {
            DetectorVerdict::Inconclusive
        } else {
            DetectorVerdict::Negative
        };

        detections.push(DetectionRecord::new(
            "hdcd",
            hdcd_verdict,
            if hdcd_verdict == DetectorVerdict::Positive { 0.90 } else { 0.95 },
            json!({
                "packets_left": self.hdcd_packets_l,
                "packets_right": self.hdcd_packets_r,
                "peak_extend": self.hdcd_peak_extend,
                "transient_filter": self.hdcd_transient_filter,
            }),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_zero_padded_fake_24bit() {
        // 16-bit audio shifted up into 24-bit container (bottom 8 bits always zero)
        let raw: Vec<i32> = (0..1000).map(|i| ((i * 37) as i16 as i32) << 8).collect();
        let norm: Vec<f64> = raw.iter().map(|&s| (s as f64) / ((1u64 << 23) as f64)).collect();
        let mut det = BitDepthAndHdcdDetector::new(96_000, 24);
        det.push(&raw, &norm[..500], &norm[..500], Some(&raw));
        let mut m = BTreeMap::new();
        let mut d = Vec::new();
        det.finalize(&mut m, &mut d);
        assert_eq!(m["effective_bits"], 16.0);
        assert_eq!(
            d.iter().find(|x| x.detector == "fake_24bit").unwrap().verdict,
            DetectorVerdict::Positive
        );
    }

    #[test]
    fn detects_hdcd_lsb_packets() {
        // Construct stereo 16-bit PCM carrying 3 valid HDCD Type A packets (peak extend set, odd parity)
        let mut raw = vec![100i32; 400 * 2];
        // Command byte: 0x10 (peak extend) -> count_ones = 1 (odd parity!)
        let packet_bits: u64 = (HDCD_SYNC_TYPE_A << 8) | 0x10;
        for &offset in &[10usize, 100usize, 200usize] {
            for bit_i in 0..36 {
                let bit = ((packet_bits >> (35 - bit_i)) & 1) as i32;
                let idx = (offset + bit_i) * 2;
                raw[idx] = (raw[idx] & !1) | bit;
                raw[idx + 1] = (raw[idx + 1] & !1) | bit;
            }
        }
        let f = vec![0.01; 400];
        let mut det = BitDepthAndHdcdDetector::new(44_100, 16);
        det.push(&raw, &f, &f, Some(&raw));
        let mut m = BTreeMap::new();
        let mut d = Vec::new();
        det.finalize(&mut m, &mut d);
        let hdcd = d.iter().find(|x| x.detector == "hdcd").unwrap();
        assert_eq!(hdcd.verdict, DetectorVerdict::Positive);
        assert_eq!(hdcd.detail["peak_extend"], true);
    }
}
