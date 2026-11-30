// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Deterministic detection of encoded surround bitstreams hidden inside PCM FLAC containers:
//! - DTS-CD / DTS-in-WAV (16-bit BE/LE and 14-bit BE/LE sync words)
//! - IEC 61937 (S/PDIF burst framing for AC-3, E-AC-3, DTS, TrueHD: `Pa=0xF872, Pb=0x4E1F`)
//!
//! Because raw 32-bit patterns such as `0xFE7F_0180` (`-385`, `+384` in signed 16-bit PCM)
//! occur routinely at zero crossings in ordinary music, confirmation requires **exact periodic
//! frame-stride repetition** (`>= 2` identical inter-sync intervals in `256..=32768` words,
//! i.e. 3+ evenly spaced sync frames) at a valid PCM carrier rate (`<= 48 kHz`).

use serde_json::json;

use crate::types::{DetectionRecord, DetectorVerdict};

/// Minimum & maximum valid inter-sync spacing (in 16-bit words) for DTS / IEC 61937 bursts.
/// DTS-CD frames repeat every 1024/2048/4096 words; AC-3 IEC 61937 bursts repeat every 3072 words.
const MIN_FRAME_STRIDE_WORDS: u64 = 256;
const MAX_FRAME_STRIDE_WORDS: u64 = 32_768;

#[derive(Debug, Clone, Default)]
struct PeriodicTracker {
    total_hits: u32,
    last_pos: Option<u64>,
    last_stride: Option<u64>,
    periodic_matches: u32,
    confirmed_stride: Option<u64>,
}

impl PeriodicTracker {
    /// Returns `true` when this hit matched the previous inter-sync stride.
    fn record_hit(&mut self, pos: u64) -> bool {
        self.total_hits += 1;
        let mut matched = false;
        if let Some(prev) = self.last_pos {
            let stride = pos.saturating_sub(prev);
            if (MIN_FRAME_STRIDE_WORDS..=MAX_FRAME_STRIDE_WORDS).contains(&stride) {
                if self.last_stride == Some(stride) {
                    self.periodic_matches += 1;
                    self.confirmed_stride = Some(stride);
                    matched = true;
                }
                self.last_stride = Some(stride);
            }
        }
        self.last_pos = Some(pos);
        matched
    }
}

/// Streaming detector for DTS and IEC 61937 encoded bitstreams hidden in PCM.
#[derive(Debug, Clone)]
pub struct BitstreamDetector {
    sample_rate: u32,
    shift_bits: u32,
    word_reg: u64,
    words_seen: u64,
    dts_16be: PeriodicTracker,
    dts_16le: PeriodicTracker,
    dts_14be: PeriodicTracker,
    dts_14le: PeriodicTracker,
    iec_be: PeriodicTracker,
    iec_le: PeriodicTracker,
    expect_iec_pc: Option<bool>,
    iec_data_type: Option<u8>,
}

impl BitstreamDetector {
    pub fn new(sample_rate: u32, bits_per_sample: u16) -> Self {
        let shift_bits = u32::from(bits_per_sample.saturating_sub(16));
        Self {
            sample_rate,
            shift_bits,
            word_reg: 0,
            words_seen: 0,
            dts_16be: PeriodicTracker::default(),
            dts_16le: PeriodicTracker::default(),
            dts_14be: PeriodicTracker::default(),
            dts_14le: PeriodicTracker::default(),
            iec_be: PeriodicTracker::default(),
            iec_le: PeriodicTracker::default(),
            expect_iec_pc: None,
            iec_data_type: None,
        }
    }

    pub fn push_raw_i32(&mut self, interleaved: &[i32]) {
        // DTS-CD and S/PDIF IEC 61937 streams are exclusively 44.1 or 48 kHz PCM carriers.
        if self.sample_rate > 48_000 {
            return;
        }
        for &raw in interleaved {
            let word = ((raw >> self.shift_bits) as i16) as u16;
            self.words_seen += 1;
            let pos = self.words_seen;

            if let Some(normal_endian) = self.expect_iec_pc.take() {
                let pc = if normal_endian { word } else { word.swap_bytes() };
                let dtype = (pc & 0x001F) as u8;
                if self.iec_data_type.is_none() && dtype != 0 {
                    self.iec_data_type = Some(dtype);
                }
            }

            self.word_reg = (self.word_reg << 16) | u64::from(word);

            if pos >= 2 {
                let low32 = (self.word_reg & 0xFFFF_FFFF) as u32;
                match low32 {
                    0x7FFE_8001 => {
                        self.dts_16be.record_hit(pos);
                    }
                    0xFE7F_0180 => {
                        self.dts_16le.record_hit(pos);
                    }
                    0xF872_4E1F => {
                        if self.iec_be.record_hit(pos) {
                            self.expect_iec_pc = Some(true);
                        }
                    }
                    0x72F8_1F4E => {
                        if self.iec_le.record_hit(pos) {
                            self.expect_iec_pc = Some(false);
                        }
                    }
                    _ => {}
                }
            }

            if pos >= 3 {
                let low48 = self.word_reg & 0xFFFF_FFFF_FFFF;
                if (low48 & 0xFFFF_FFFF_FFF0) == 0x1FFF_E800_07F0 {
                    self.dts_14be.record_hit(pos);
                } else if (low48 & 0xFFFF_FFFF_F0FF) == 0xFF1F_00E8_F007 {
                    self.dts_14le.record_hit(pos);
                }
            }
        }
    }

    pub fn finalize(&self) -> (DetectionRecord, DetectionRecord) {
        let variants = [
            ("dts_14bit_be", &self.dts_14be),
            ("dts_14bit_le", &self.dts_14le),
            ("dts_16bit_be", &self.dts_16be),
            ("dts_16bit_le", &self.dts_16le),
        ];

        let best_dts = variants
            .iter()
            .max_by_key(|(_, t)| (t.periodic_matches, t.total_hits))
            .unwrap();

        let dts_periodic = best_dts.1.periodic_matches;
        let dts_verdict = if dts_periodic >= 2 {
            DetectorVerdict::Positive
        } else if dts_periodic == 1 {
            DetectorVerdict::Inconclusive
        } else {
            DetectorVerdict::Negative
        };

        let dts_rec = DetectionRecord::new(
            "dts_bitstream",
            dts_verdict,
            if dts_periodic >= 2 { 0.99 } else { 0.98 },
            json!({
                "periodic_matches": dts_periodic,
                "stride_words": best_dts.1.confirmed_stride,
                "variant": if dts_periodic > 0 { Some(best_dts.0) } else { None },
                "raw_hits_16be": self.dts_16be.total_hits,
                "raw_hits_16le": self.dts_16le.total_hits,
                "raw_hits_14be": self.dts_14be.total_hits,
                "raw_hits_14le": self.dts_14le.total_hits,
            }),
        );

        let best_iec = if self.iec_be.periodic_matches >= self.iec_le.periodic_matches {
            &self.iec_be
        } else {
            &self.iec_le
        };
        let iec_periodic = best_iec.periodic_matches;
        let iec_verdict = if iec_periodic >= 2 {
            DetectorVerdict::Positive
        } else if iec_periodic == 1 {
            DetectorVerdict::Inconclusive
        } else {
            DetectorVerdict::Negative
        };

        let codec_name = self.iec_data_type.map(|dt| match dt {
            1 => "AC-3",
            11 => "DTS-I",
            12 => "DTS-II",
            13 => "DTS-III",
            17 => "DTS-IV",
            21 => "E-AC-3",
            22 => "Dolby TrueHD / MLP",
            _ => "IEC61937-Other",
        });

        let iec_rec = DetectionRecord::new(
            "iec61937_bitstream",
            iec_verdict,
            if iec_periodic >= 2 { 0.99 } else { 0.98 },
            json!({
                "periodic_matches": iec_periodic,
                "stride_words": best_iec.confirmed_stride,
                "raw_hits": self.iec_be.total_hits + self.iec_le.total_hits,
                "data_type_code": self.iec_data_type,
                "codec": codec_name,
            }),
        );

        (dts_rec, iec_rec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_periodic_dts_14bit_and_rejects_random_zero_crossings() {
        // Real periodic DTS 14-bit BE frames every 1024 words (4 frames => 2 periodic stride matches)
        let mut buf = vec![0i32; 8192];
        for k in 0..4 {
            let pos = 100 + k * 1024;
            buf[pos] = 0x1FFF_u16 as i16 as i32;
            buf[pos + 1] = 0xE800_u16 as i16 as i32;
            buf[pos + 2] = 0x07F1_u16 as i16 as i32;
        }
        let mut det = BitstreamDetector::new(44_100, 16);
        det.push_raw_i32(&buf);
        let (dts, iec) = det.finalize();
        assert_eq!(dts.verdict, DetectorVerdict::Positive);
        assert_eq!(dts.detail["variant"], "dts_14bit_be");
        assert_eq!(dts.detail["stride_words"], 1024);
        assert_eq!(iec.verdict, DetectorVerdict::Negative);

        // Random non-periodic 0xFE7F_0180 zero crossings must NOT trigger DTS!
        let mut music = vec![0i32; 16_000];
        for &pos in &[300usize, 1741usize, 5029usize, 11312usize] {
            music[pos] = 0xFE7F_u16 as i16 as i32;
            music[pos + 1] = 0x0180_u16 as i16 as i32;
        }
        let mut det2 = BitstreamDetector::new(44_100, 16);
        det2.push_raw_i32(&music);
        let (dts2, _) = det2.finalize();
        assert_eq!(dts2.verdict, DetectorVerdict::Negative);
    }

    #[test]
    fn detects_periodic_iec61937_ac3_bursts() {
        let mut buf = vec![0i32; 16_384];
        for k in 0..4 {
            let pos = 64 + k * 3072;
            buf[pos] = 0xF872_u16 as i16 as i32;
            buf[pos + 1] = 0x4E1F_u16 as i16 as i32;
            buf[pos + 2] = 0x0001_u16 as i16 as i32; // Pc = AC-3
            buf[pos + 3] = 0x0800_u16 as i16 as i32; // Pd
        }
        let mut det = BitstreamDetector::new(48_000, 16);
        det.push_raw_i32(&buf);
        let (dts, iec) = det.finalize();
        assert_eq!(dts.verdict, DetectorVerdict::Negative);
        assert_eq!(iec.verdict, DetectorVerdict::Positive);
        assert_eq!(iec.detail["codec"], "AC-3");
        assert_eq!(iec.detail["stride_words"], 3072);
    }
}
