// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Bit-depth authenticity (`fake_24bit`), DC offset, and FFmpeg `af_hdcd`-compatible
//! 16-bit LSB HDCD control-code packet detector (H7).
//!
//! Real HDCD embeds a scrambled serial bitstream in the LSB of 16-bit 44.1 kHz audio.
//! Descrambling `wbits = (window ^ (window >> 5) ^ (window >> 23)) as u32` reveals:
//! - Type A sync `0x7e0fa005` followed by an 8-bit command validated by `(wbits & 0xc8) == 0`
//! - Type B sync `0x7e0fa006` followed by an 8-bit command and its bitwise complement `~cmd`

use std::collections::BTreeMap;

use serde_json::json;

use crate::types::{DetectionRecord, DetectorVerdict};

const HDCD_SYNC_A: u32 = 0x7e0f_a005;
const HDCD_SYNC_B: u32 = 0x7e0f_a006;

#[derive(Debug, Clone, Default)]
struct HdcdChannelState {
    window: u64,
    bits_seen: u64,
    /// Remaining bits to shift before validating a Type A (8) or Type B (16) payload.
    pending_payload_bits: u8,
    pending_is_type_b: bool,
    valid_packets_a: u32,
    valid_packets_b: u32,
    peak_extend_count: u32,
    transient_filter_count: u32,
    max_gain: u8,
}

impl HdcdChannelState {
    #[inline]
    fn push_lsb(&mut self, bit: u64) {
        self.window = (self.window << 1) | (bit & 1);
        self.bits_seen += 1;
        if self.bits_seen < 32 {
            return;
        }
        let wbits = (self.window ^ (self.window >> 5) ^ (self.window >> 23)) as u32;

        if self.pending_payload_bits > 0 {
            self.pending_payload_bits -= 1;
            if self.pending_payload_bits == 0 {
                let mut valid_control: Option<u8> = None;
                if !self.pending_is_type_b {
                    // Type A: 0x7e0fa005[cmd] -> low 32 bits of descrambled window are 0x0fa005[cmd]
                    if (wbits & 0xFFFF_FF00) == 0x0fa0_0500 && (wbits & 0x0000_00C8) == 0 {
                        let cmd = ((wbits & 0xFF) + (wbits & 7)) as u8;
                        self.valid_packets_a += 1;
                        valid_control = Some(cmd);
                    }
                } else {
                    // Type B: 0x7e0fa006[cmd][~cmd] -> low 32 bits are 0xa006[cmd][~cmd]
                    if (wbits & 0xFFFF_0000) == 0xa006_0000 {
                        let cmd = ((wbits >> 8) & 0xFF) as u8;
                        let comp = (wbits & 0xFF) as u8;
                        if (cmd ^ comp) == 0xFF {
                            self.valid_packets_b += 1;
                            valid_control = Some(cmd);
                        }
                    }
                }
                if let Some(ctrl) = valid_control {
                    if (ctrl & 16) != 0 {
                        self.peak_extend_count += 1;
                    }
                    if (ctrl & 32) != 0 {
                        self.transient_filter_count += 1;
                    }
                    let g = ctrl & 15;
                    if g > self.max_gain {
                        self.max_gain = g;
                    }
                }
            }
        }

        // Check for new packet sync header (only when not mid-payload)
        if self.pending_payload_bits == 0 {
            if wbits == HDCD_SYNC_A {
                self.pending_payload_bits = 8;
                self.pending_is_type_b = false;
            } else if wbits == HDCD_SYNC_B {
                self.pending_payload_bits = 16;
                self.pending_is_type_b = true;
            }
        }
    }

    fn total_packets(&self) -> u32 {
        self.valid_packets_a + self.valid_packets_b
    }
}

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

    // HDCD per-channel descrambled packet detectors
    hdcd_l: HdcdChannelState,
    hdcd_r: HdcdChannelState,
}

impl BitDepthAndHdcdDetector {
    pub fn new(sample_rate: u32, container_bits: u16) -> Self {
        let bits = container_bits.clamp(4, 32);
        Self {
            sample_rate,
            container_bits: bits,
            shift_to_msb32: 32 - u32::from(bits),
            shift_to_16: u32::from(bits.saturating_sub(16)),
            bit_or_mask: 0,
            sum_l: 0.0,
            sum_r: 0.0,
            frames: 0,
            hdcd_l: HdcdChannelState::default(),
            hdcd_r: HdcdChannelState::default(),
        }
    }

    pub fn push(
        &mut self,
        raw_all: &[i32],
        left: &[f64],
        right: &[f64],
        raw_lr_pairs: Option<&[i32]>,
    ) {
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

        // HDCD is strictly 44.1 kHz (16-bit or zero-padded 24-bit) PCM.
        if self.sample_rate == 44_100 {
            if let Some(pairs) = raw_lr_pairs {
                let s16 = self.shift_to_16;
                for pair in pairs.chunks_exact(2) {
                    self.hdcd_l
                        .push_lsb(u64::from(((pair[0] >> s16) & 1) as u32));
                    self.hdcd_r
                        .push_lsb(u64::from(((pair[1] >> s16) & 1) as u32));
                }
            }
        }
    }

    /// Return the currently observed effective bit depth (0 if all samples are silent).
    pub fn effective_bits(&self) -> u16 {
        if self.bit_or_mask == 0 {
            0
        } else {
            (32 - self.bit_or_mask.trailing_zeros()).min(u32::from(self.container_bits)) as u16
        }
    }

    pub fn finalize(
        &self,
        metrics: &mut BTreeMap<String, f64>,
        detections: &mut Vec<DetectionRecord>,
    ) {
        let effective_bits: u16 = self.effective_bits();
        metrics.insert("effective_bits".into(), f64::from(effective_bits));

        // Fake 24-bit detection: 24/32-bit container with <= 16 effective bits.
        // An all-silent file (`effective_bits == 0`) carries no information to confirm or rule out
        // padding, so report Inconclusive with 0.0 confidence rather than Negative at 1.0.
        let (fake24_verdict, fake24_conf, fake24_detail) =
            if self.container_bits >= 24 && effective_bits == 0 {
                (
                    DetectorVerdict::Inconclusive,
                    0.0,
                    json!({
                        "container_bits": self.container_bits,
                        "effective_bits": effective_bits,
                        "reason": "all_samples_silent",
                    }),
                )
            } else {
                let is_fake_24 =
                    self.container_bits >= 24 && effective_bits > 0 && effective_bits <= 16;
                (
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
                )
            };
        detections.push(DetectionRecord::new(
            "fake_24bit",
            fake24_verdict,
            fake24_conf,
            fake24_detail,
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

        // HDCD: require valid descrambled packets on both channels (>= 2 each) or >= 4 total
        let pkts_l = self.hdcd_l.total_packets();
        let pkts_r = self.hdcd_r.total_packets();
        let pkts_total = pkts_l + pkts_r;
        let peak_extend = self.hdcd_l.peak_extend_count > 0 || self.hdcd_r.peak_extend_count > 0;
        let transient_filter =
            self.hdcd_l.transient_filter_count > 0 || self.hdcd_r.transient_filter_count > 0;
        let max_gain = self.hdcd_l.max_gain.max(self.hdcd_r.max_gain);

        let hdcd_verdict = if self.sample_rate == 44_100
            && effective_bits <= 16
            && ((pkts_l >= 2 && pkts_r >= 2) || pkts_total >= 4)
        {
            DetectorVerdict::Positive
        } else if self.sample_rate == 44_100 && effective_bits <= 16 && pkts_total >= 2 {
            DetectorVerdict::Inconclusive
        } else {
            DetectorVerdict::Negative
        };

        detections.push(DetectionRecord::new(
            "hdcd",
            hdcd_verdict,
            if hdcd_verdict == DetectorVerdict::Positive {
                0.96
            } else {
                0.98
            },
            json!({
                "packets_left": pkts_l,
                "packets_right": pkts_r,
                "packets_type_a": self.hdcd_l.valid_packets_a + self.hdcd_r.valid_packets_a,
                "packets_type_b": self.hdcd_l.valid_packets_b + self.hdcd_r.valid_packets_b,
                "peak_extend": peak_extend,
                "transient_filter": transient_filter,
                "max_gain_steps": max_gain,
            }),
        ));
    }
}

/// Scramble a desired descrambled HDCD bit sequence into raw LSBs matching FFmpeg's
/// `wbits = window ^ (window >> 5) ^ (window >> 23)` descrambler (used for tests).
pub fn scramble_hdcd_bits(descrambled: &[u8]) -> Vec<u8> {
    let mut raw = Vec::with_capacity(descrambled.len());
    for (i, &d) in descrambled.iter().enumerate() {
        let p5 = if i >= 5 { raw[i - 5] } else { 0 };
        let p23 = if i >= 23 { raw[i - 23] } else { 0 };
        raw.push((d & 1) ^ p5 ^ p23);
    }
    raw
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_bits_msb(out: &mut Vec<u8>, val: u64, width: usize) {
        for i in (0..width).rev() {
            out.push(((val >> i) & 1) as u8);
        }
    }

    #[test]
    fn detects_zero_padded_fake_24bit() {
        let raw: Vec<i32> = (0..1000).map(|i| ((i * 37) as i16 as i32) << 8).collect();
        let norm: Vec<f64> = raw
            .iter()
            .map(|&s| (s as f64) / ((1u64 << 23) as f64))
            .collect();
        let mut det = BitDepthAndHdcdDetector::new(96_000, 24);
        det.push(&raw, &norm[..500], &norm[..500], Some(&raw));
        let mut m = BTreeMap::new();
        let mut d = Vec::new();
        det.finalize(&mut m, &mut d);
        assert_eq!(m["effective_bits"], 16.0);
        assert_eq!(
            d.iter()
                .find(|x| x.detector == "fake_24bit")
                .unwrap()
                .verdict,
            DetectorVerdict::Positive
        );
    }

    #[test]
    fn detects_ffmpeg_compatible_scrambled_hdcd_type_a_and_b_packets() {
        // Build a descrambled stream containing 2 Type A (PE=1, TF=0) + 2 Type B (PE=1, TF=1) packets
        let mut descr = vec![0u8; 64];
        // Type A: 0x7e0fa005 + cmd 0x10 (PE=1, bits 3,6,7 == 0)
        for _ in 0..2 {
            push_bits_msb(&mut descr, u64::from(HDCD_SYNC_A), 32);
            push_bits_msb(&mut descr, 0x10, 8);
            descr.extend_from_slice(&[0u8; 64]);
        }
        // Type B: 0x7e0fa006 + cmd 0x34 (PE=1, TF=1, gain=4) + ~cmd 0xCB
        for _ in 0..2 {
            push_bits_msb(&mut descr, u64::from(HDCD_SYNC_B), 32);
            push_bits_msb(&mut descr, 0x34, 8);
            push_bits_msb(&mut descr, (!0x34u8) as u64, 8);
            descr.extend_from_slice(&[0u8; 64]);
        }

        let raw_lsbs = scramble_hdcd_bits(&descr);
        let mut raw_pcm = vec![200i32; raw_lsbs.len() * 2];
        for (i, &b) in raw_lsbs.iter().enumerate() {
            raw_pcm[i * 2] = (raw_pcm[i * 2] & !1) | i32::from(b);
            raw_pcm[i * 2 + 1] = (raw_pcm[i * 2 + 1] & !1) | i32::from(b);
        }
        let f = vec![0.01; raw_lsbs.len()];
        let mut det = BitDepthAndHdcdDetector::new(44_100, 16);
        det.push(&raw_pcm, &f, &f, Some(&raw_pcm));
        let mut m = BTreeMap::new();
        let mut d = Vec::new();
        det.finalize(&mut m, &mut d);

        let hdcd = d.iter().find(|x| x.detector == "hdcd").unwrap();
        assert_eq!(hdcd.verdict, DetectorVerdict::Positive);
        assert_eq!(hdcd.detail["packets_type_a"], 4);
        assert_eq!(hdcd.detail["packets_type_b"], 4);
        assert_eq!(hdcd.detail["peak_extend"], true);
        assert_eq!(hdcd.detail["transient_filter"], true);
        assert_eq!(hdcd.detail["max_gain_steps"], 4);
    }

    #[test]
    fn clean_unscrambled_stream_is_negative_for_hdcd() {
        let raw_pcm: Vec<i32> = (0..10_000)
            .map(|i| (((i as f64) * 0.13).sin() * 25_000.0) as i32)
            .collect();
        let f = vec![0.1; 5_000];
        let mut det = BitDepthAndHdcdDetector::new(44_100, 16);
        det.push(&raw_pcm, &f, &f, Some(&raw_pcm));
        let mut m = BTreeMap::new();
        let mut d = Vec::new();
        det.finalize(&mut m, &mut d);
        assert_eq!(
            d.iter().find(|x| x.detector == "hdcd").unwrap().verdict,
            DetectorVerdict::Negative
        );
    }

    #[test]
    fn silent_24bit_is_inconclusive_and_6bit_depth_is_aligned() {
        let silent = vec![0i32; 512];
        let zeros = vec![0.0f64; 256];
        let mut det_silent = BitDepthAndHdcdDetector::new(48_000, 24);
        det_silent.push(&silent, &zeros, &zeros, Some(&silent));
        let mut m = BTreeMap::new();
        let mut d = Vec::new();
        det_silent.finalize(&mut m, &mut d);
        let f24 = d.iter().find(|x| x.detector == "fake_24bit").unwrap();
        assert_eq!(f24.verdict, DetectorVerdict::Inconclusive);
        assert_eq!(f24.confidence, 0.0);
        assert_eq!(f24.detail["reason"], "all_samples_silent");

        // 6-bit sample values using full 6-bit dynamic range (LSB set -> effective_bits = 6).
        let raw6: Vec<i32> = vec![1, 3, -5, 15, -31, 31];
        let norm6: Vec<f64> = raw6.iter().map(|&s| (s as f64) / 32.0).collect();
        let mut det6 = BitDepthAndHdcdDetector::new(44_100, 6);
        det6.push(&raw6, &norm6[..3], &norm6[3..], None);
        assert_eq!(det6.effective_bits(), 6);
    }
}
