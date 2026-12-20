// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Deterministic detection of encoded surround bitstreams hidden inside PCM FLAC containers:
//! - DTS-CD / DTS-in-WAV (16-bit BE/LE and 14-bit BE/LE sync words)
//! - IEC 61937 (S/PDIF burst framing for AC-3, E-AC-3, DTS, TrueHD: `Pa=0xF872, Pb=0x4E1F`)
//!
//! Because raw 32-bit patterns such as `0xFE7F_0180` (`-385`, `+384` in signed 16-bit PCM)
//! occur routinely at zero crossings or bit-exact electronic music loops, confirmation requires
//! **validated frame headers** (DTS `FTYPE=1`, `SHORT=31`, `NBLKS>=5`, `FSIZE` consistent with
//! stride; IEC 61937 valid `Pc` data type and `Pd` burst length fitting inside the stride),
//! **exact periodic frame-stride repetition** (`>= 2` stride matches = 3+ bursts), AND **>= 50%
//! expected burst coverage** across the stream at a valid PCM carrier rate (`<= 48 kHz`) (M5).

use serde_json::json;

use crate::types::{DetectionRecord, DetectorVerdict};

/// Minimum & maximum valid inter-sync spacing (in 16-bit words) for DTS / IEC 61937 bursts.
/// DTS-CD frames repeat every 1024/2048/4096 words; AC-3 IEC 61937 bursts repeat every 3072 words.
const MIN_FRAME_STRIDE_WORDS: u64 = 256;
const MAX_FRAME_STRIDE_WORDS: u64 = 32_768;

/// Minimum fraction of expected periodic bursts across the stream required for a Positive hard gate.
const MIN_BURST_COVERAGE: f64 = 0.50;

#[derive(Debug, Clone, Default)]
struct PeriodicTracker {
    raw_hits: u32,
    valid_hits: u32,
    last_pos: Option<u64>,
    last_payload_words: u64,
    last_stride: Option<u64>,
    periodic_matches: u32,
    confirmed_stride: Option<u64>,
}

impl PeriodicTracker {
    /// Record a sync hit whose frame header has already been validated, along with the minimum
    /// number of 16-bit words occupied by that frame/burst payload so stride consistency can be
    /// verified against both the previous and current frames.
    fn record_valid_hit(&mut self, pos: u64, min_stride_words: u64) -> bool {
        self.valid_hits += 1;
        let mut matched = false;
        if let Some(prev) = self.last_pos {
            let stride = pos.saturating_sub(prev);
            let fits_stride = stride >= min_stride_words && stride >= self.last_payload_words;
            if (MIN_FRAME_STRIDE_WORDS..=MAX_FRAME_STRIDE_WORDS).contains(&stride) && fits_stride {
                if self.last_stride == Some(stride) {
                    self.periodic_matches += 1;
                    self.confirmed_stride = Some(stride);
                    matched = true;
                }
                self.last_stride = Some(stride);
            }
        }
        self.last_pos = Some(pos);
        self.last_payload_words = min_stride_words;
        matched
    }

    fn burst_coverage(&self, words_seen: u64) -> f64 {
        let Some(stride) = self.confirmed_stride else {
            return 0.0;
        };
        if stride == 0 {
            return 0.0;
        }
        let expected = (words_seen / stride).max(1) as f64;
        (f64::from(self.valid_hits) / expected).min(1.0)
    }
}

#[derive(Debug, Clone, Copy)]
struct PendingHeader {
    sync_pos: u64,
    extra_w2: u16,
    collected: u8,
    w0: u16,
}

impl PendingHeader {
    fn new(sync_pos: u64, extra_w2: u16) -> Self {
        Self {
            sync_pos,
            extra_w2,
            collected: 0,
            w0: 0,
        }
    }

    /// Feed next 16-bit word; returns `Some((sync_pos, extra_w2, w0, w1))` once 2 words arrive.
    fn push(&mut self, word: u16) -> Option<(u64, u16, u16, u16)> {
        if self.collected == 0 {
            self.w0 = word;
            self.collected = 1;
            None
        } else {
            Some((self.sync_pos, self.extra_w2, self.w0, word))
        }
    }
}

/// Validate DTS 16-bit header (two 16-bit big-endian words immediately after `0x7FFE_8001`).
/// Returns `Some(required_stride_words)` when `FTYPE == 1`, `SHORT == 31`, `NBLKS >= 5`,
/// and `FSIZE + 1 >= 96`.
fn validate_dts_16bit_header(w0_be: u16, w1_be: u16) -> Option<u64> {
    let bits32 = (u32::from(w0_be) << 16) | u32::from(w1_be);
    let ftype = (bits32 >> 31) & 1;
    let short_cnt = (bits32 >> 26) & 0x1F;
    let nblks = (bits32 >> 18) & 0x7F;
    let fsize_bytes = ((bits32 >> 4) & 0x3FFF) + 1;
    if ftype != 1 || short_cnt != 31 || nblks < 5 || fsize_bytes < 96 {
        return None;
    }
    // 16-bit packing: 2 bytes per 16-bit word
    let min_words = u64::from(fsize_bytes).div_ceil(2);
    Some(min_words)
}

/// Validate DTS 14-bit header (`w2_be` is the 3rd sync word `0x07F*` which already encodes
/// `FTYPE == 1` and `SHORT == 31`, followed by `w3_be` and `w4_be` carrying 14 payload bits each).
fn validate_dts_14bit_header(w2_be: u16, w3_be: u16, w4_be: u16) -> Option<u64> {
    let nblks = ((u32::from(w2_be & 0x0007)) << 4) | u32::from((w3_be >> 10) & 0x000F);
    let fsize_bytes =
        (((u32::from(w3_be & 0x03FF)) << 4) | u32::from((w4_be >> 10) & 0x000F)) + 1;
    if nblks < 5 || fsize_bytes < 96 {
        return None;
    }
    // 14-bit packing: 14 payload bits per 16-bit word
    let min_words = (u64::from(fsize_bytes) * 8).div_ceil(14);
    Some(min_words)
}

/// Validate IEC 61937 `Pc` and `Pd` words (in big-endian byte order).
/// Returns `Some((data_type, min_stride_words))` when `Pc` carries a valid non-null, non-error
/// IEC 61937 data type and `Pd` specifies a plausible non-zero payload size.
fn validate_iec_header(pc: u16, pd: u16) -> Option<(u8, u64)> {
    let error_flag = (pc & 0x0080) != 0;
    let dtype = (pc & 0x001F) as u8;
    // Valid IEC 61937 data types: 1 (AC-3), 3 (pause), 4..=22 (MPEG/AAC/DTS/ATRAC/WMA/EAC3/TrueHD)
    let valid_dtype = dtype == 1 || (3..=22).contains(&dtype);
    if error_flag || !valid_dtype || pd == 0 {
        return None;
    }
    let payload_words = if matches!(dtype, 17 | 21 | 22) {
        // DTS-IV, E-AC-3, TrueHD express Pd in bytes
        if pd < 8 {
            return None;
        }
        u64::from(pd).div_ceil(2)
    } else {
        // AC-3, DTS-I/II/III, MPEG express Pd in bits
        if pd < 64 {
            return None;
        }
        u64::from(pd).div_ceil(16)
    };
    Some((dtype, payload_words.saturating_add(4)))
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
    pend_dts_16be: Option<PendingHeader>,
    pend_dts_16le: Option<PendingHeader>,
    pend_dts_14be: Option<PendingHeader>,
    pend_dts_14le: Option<PendingHeader>,
    pend_iec_be: Option<PendingHeader>,
    pend_iec_le: Option<PendingHeader>,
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
            pend_dts_16be: None,
            pend_dts_16le: None,
            pend_dts_14be: None,
            pend_dts_14le: None,
            pend_iec_be: None,
            pend_iec_le: None,
            iec_data_type: None,
        }
    }

    pub fn push_raw_i32(&mut self, interleaved: &[i32]) {
        // DTS-CD is strictly <= 48 kHz; IEC 61937 also carries HBR E-AC-3/DTS-HD/TrueHD at 192 kHz.
        let allow_dts = self.sample_rate <= 48_000;
        let allow_iec = allow_dts || self.sample_rate == 192_000;
        if !allow_iec {
            return;
        }
        for &raw in interleaved {
            let word = ((raw >> self.shift_bits) as i16) as u16;
            self.words_seen += 1;
            let pos = self.words_seen;

            // Advance any pending 2-word header validations BEFORE matching new syncs
            if allow_dts {
                if let Some(mut p) = self.pend_dts_16be.take() {
                    if let Some((spos, _, w0, w1)) = p.push(word) {
                        if let Some(min_w) = validate_dts_16bit_header(w0, w1) {
                            self.dts_16be.record_valid_hit(spos, min_w);
                        }
                    } else {
                        self.pend_dts_16be = Some(p);
                    }
                }
                if let Some(mut p) = self.pend_dts_16le.take() {
                    if let Some((spos, _, w0, w1)) = p.push(word) {
                        if let Some(min_w) =
                            validate_dts_16bit_header(w0.swap_bytes(), w1.swap_bytes())
                        {
                            self.dts_16le.record_valid_hit(spos, min_w);
                        }
                    } else {
                        self.pend_dts_16le = Some(p);
                    }
                }
                if let Some(mut p) = self.pend_dts_14be.take() {
                    if let Some((spos, w2, w3, w4)) = p.push(word) {
                        if let Some(min_w) = validate_dts_14bit_header(w2, w3, w4) {
                            self.dts_14be.record_valid_hit(spos, min_w);
                        }
                    } else {
                        self.pend_dts_14be = Some(p);
                    }
                }
                if let Some(mut p) = self.pend_dts_14le.take() {
                    if let Some((spos, w2_le, w3, w4)) = p.push(word) {
                        if let Some(min_w) = validate_dts_14bit_header(
                            w2_le.swap_bytes(),
                            w3.swap_bytes(),
                            w4.swap_bytes(),
                        ) {
                            self.dts_14le.record_valid_hit(spos, min_w);
                        }
                    } else {
                        self.pend_dts_14le = Some(p);
                    }
                }
            }
            if let Some(mut p) = self.pend_iec_be.take() {
                if let Some((spos, _, pc, pd)) = p.push(word) {
                    if let Some((dtype, min_w)) = validate_iec_header(pc, pd) {
                        if self.iec_be.record_valid_hit(spos, min_w) || self.iec_data_type.is_none()
                        {
                            self.iec_data_type = Some(dtype);
                        }
                    }
                } else {
                    self.pend_iec_be = Some(p);
                }
            }
            if let Some(mut p) = self.pend_iec_le.take() {
                if let Some((spos, _, pc_le, pd_le)) = p.push(word) {
                    if let Some((dtype, min_w)) =
                        validate_iec_header(pc_le.swap_bytes(), pd_le.swap_bytes())
                    {
                        if self.iec_le.record_valid_hit(spos, min_w) || self.iec_data_type.is_none()
                        {
                            self.iec_data_type = Some(dtype);
                        }
                    }
                } else {
                    self.pend_iec_le = Some(p);
                }
            }

            self.word_reg = (self.word_reg << 16) | u64::from(word);

            if pos >= 2 {
                let low32 = (self.word_reg & 0xFFFF_FFFF) as u32;
                match low32 {
                    0x7FFE_8001 if allow_dts => {
                        self.dts_16be.raw_hits += 1;
                        if self.pend_dts_16be.is_none() {
                            self.pend_dts_16be = Some(PendingHeader::new(pos, 0));
                        }
                    }
                    0xFE7F_0180 if allow_dts => {
                        self.dts_16le.raw_hits += 1;
                        if self.pend_dts_16le.is_none() {
                            self.pend_dts_16le = Some(PendingHeader::new(pos, 0));
                        }
                    }
                    0xF872_4E1F => {
                        self.iec_be.raw_hits += 1;
                        if self.pend_iec_be.is_none() {
                            self.pend_iec_be = Some(PendingHeader::new(pos, 0));
                        }
                    }
                    0x72F8_1F4E => {
                        self.iec_le.raw_hits += 1;
                        if self.pend_iec_le.is_none() {
                            self.pend_iec_le = Some(PendingHeader::new(pos, 0));
                        }
                    }
                    _ => {}
                }
            }

            if allow_dts && pos >= 3 {
                let low48 = self.word_reg & 0xFFFF_FFFF_FFFF;
                if (low48 & 0xFFFF_FFFF_FFF0) == 0x1FFF_E800_07F0 {
                    self.dts_14be.raw_hits += 1;
                    if self.pend_dts_14be.is_none() {
                        self.pend_dts_14be = Some(PendingHeader::new(pos, word));
                    }
                } else if (low48 & 0xFFFF_FFFF_F0FF) == 0xFF1F_00E8_F007 {
                    self.dts_14le.raw_hits += 1;
                    if self.pend_dts_14le.is_none() {
                        self.pend_dts_14le = Some(PendingHeader::new(pos, word));
                    }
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
            .max_by_key(|(_, t)| (t.periodic_matches, t.valid_hits, t.raw_hits))
            .unwrap();

        let dts_periodic = best_dts.1.periodic_matches;
        let dts_cov = best_dts.1.burst_coverage(self.words_seen);
        let dts_verdict = if dts_periodic >= 2 && dts_cov >= MIN_BURST_COVERAGE {
            DetectorVerdict::Positive
        } else if dts_periodic >= 1 {
            DetectorVerdict::Inconclusive
        } else {
            DetectorVerdict::Negative
        };

        let dts_rec = DetectionRecord::new(
            "dts_bitstream",
            dts_verdict,
            if dts_verdict == DetectorVerdict::Positive {
                0.99
            } else if dts_verdict == DetectorVerdict::Inconclusive {
                0.60
            } else {
                0.98
            },
            json!({
                "periodic_matches": dts_periodic,
                "valid_header_hits": best_dts.1.valid_hits,
                "burst_coverage": (dts_cov * 1000.0).round() / 1000.0,
                "stride_words": best_dts.1.confirmed_stride,
                "variant": if dts_periodic > 0 { Some(best_dts.0) } else { None },
                "raw_hits_16be": self.dts_16be.raw_hits,
                "raw_hits_16le": self.dts_16le.raw_hits,
                "raw_hits_14be": self.dts_14be.raw_hits,
                "raw_hits_14le": self.dts_14le.raw_hits,
            }),
        );

        let best_iec = if (self.iec_be.periodic_matches, self.iec_be.valid_hits)
            >= (self.iec_le.periodic_matches, self.iec_le.valid_hits)
        {
            &self.iec_be
        } else {
            &self.iec_le
        };
        let iec_periodic = best_iec.periodic_matches;
        let iec_cov = best_iec.burst_coverage(self.words_seen);
        let iec_verdict = if iec_periodic >= 2 && iec_cov >= MIN_BURST_COVERAGE {
            DetectorVerdict::Positive
        } else if iec_periodic >= 1 {
            DetectorVerdict::Inconclusive
        } else {
            DetectorVerdict::Negative
        };

        let codec_name = if iec_periodic > 0 {
            self.iec_data_type.map(|dt| match dt {
                1 => "AC-3",
                11 => "DTS-I",
                12 => "DTS-II",
                13 => "DTS-III",
                17 => "DTS-IV",
                21 => "E-AC-3",
                22 => "Dolby TrueHD / MLP",
                _ => "IEC61937-Other",
            })
        } else {
            None
        };

        let iec_rec = DetectionRecord::new(
            "iec61937_bitstream",
            iec_verdict,
            if iec_verdict == DetectorVerdict::Positive {
                0.99
            } else if iec_verdict == DetectorVerdict::Inconclusive {
                0.60
            } else {
                0.98
            },
            json!({
                "periodic_matches": iec_periodic,
                "valid_header_hits": best_iec.valid_hits,
                "burst_coverage": (iec_cov * 1000.0).round() / 1000.0,
                "stride_words": best_iec.confirmed_stride,
                "raw_hits": self.iec_be.raw_hits + self.iec_le.raw_hits,
                "data_type_code": if iec_periodic > 0 { self.iec_data_type } else { None },
                "codec": codec_name,
            }),
        );

        (dts_rec, iec_rec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build two 16-bit big-endian DTS header words (`FTYPE=1`, `SHORT=31`, `CPF=0`, `nblks`, `fsize_bytes-1`).
    fn make_dts_16be_header(nblks: u32, fsize_bytes: u32) -> (u16, u16) {
        let fsize = (fsize_bytes - 1) & 0x3FFF;
        let bits32 = (1u32 << 31) | (31u32 << 26) | ((nblks & 0x7F) << 18) | (fsize << 4);
        ((bits32 >> 16) as u16, (bits32 & 0xFFFF) as u16)
    }

    /// Build 14-bit BE words `(w2, w3, w4)` for sync+header (`FTYPE=1`, `SHORT=31`, `nblks`, `fsize_bytes-1`).
    fn make_dts_14be_header(nblks: u32, fsize_bytes: u32) -> (u16, u16, u16) {
        let fsize = (fsize_bytes - 1) & 0x3FFF;
        let w2 = 0x07F0 | (((nblks >> 4) & 0x07) as u16);
        let w3 = (((nblks & 0x0F) << 10) | ((fsize >> 4) & 0x03FF)) as u16;
        let w4 = ((fsize & 0x0F) << 10) as u16;
        (w2, w3, w4)
    }

    #[test]
    fn detects_periodic_dts_14bit_and_rejects_random_zero_crossings() {
        // Real periodic DTS 14-bit BE frames every 1024 words (6 frames in 8192 words => 75% coverage)
        let mut buf = vec![0i32; 8192];
        let (w2, w3, w4) = make_dts_14be_header(15, 1792);
        for k in 0..6 {
            let pos = 100 + k * 1024;
            buf[pos] = 0x1FFF_u16 as i16 as i32;
            buf[pos + 1] = 0xE800_u16 as i16 as i32;
            buf[pos + 2] = w2 as i16 as i32;
            buf[pos + 3] = w3 as i16 as i32;
            buf[pos + 4] = w4 as i16 as i32;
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
            buf[pos + 3] = 0x0800_u16 as i16 as i32; // Pd = 2048 bits (128 words <= 3068)
        }
        let mut det = BitstreamDetector::new(48_000, 16);
        det.push_raw_i32(&buf);
        let (dts, iec) = det.finalize();
        assert_eq!(dts.verdict, DetectorVerdict::Negative);
        assert_eq!(iec.verdict, DetectorVerdict::Positive);
        assert_eq!(iec.detail["codec"], "AC-3");
        assert_eq!(iec.detail["stride_words"], 3072);
    }

    #[test]
    fn m5_rejects_bare_loop_sync_invalid_headers_and_low_coverage() {
        // 1) Bit-exact electronic loop repeating bare 0xFE7F_0180 at fixed stride 1024 with
        // invalid DTS header fields (FTYPE=0 / SHORT!=31 / FSIZE=0) -> Negative!
        let mut loop_buf = vec![0i32; 16_384];
        for k in 0..10 {
            let pos = 100 + k * 1024;
            loop_buf[pos] = 0xFE7F_u16 as i16 as i32;
            loop_buf[pos + 1] = 0x0180_u16 as i16 as i32;
            loop_buf[pos + 2] = 0x1234_u16 as i16 as i32; // invalid header
            loop_buf[pos + 3] = 0x5678_u16 as i16 as i32;
        }
        let mut det_loop = BitstreamDetector::new(44_100, 16);
        det_loop.push_raw_i32(&loop_buf);
        let (dts_loop, _) = det_loop.finalize();
        assert_eq!(
            dts_loop.verdict,
            DetectorVerdict::Negative,
            "bare periodic sync hits with invalid DTS header must not hard-gate"
        );

        // 2) Valid DTS 16-bit LE frames covering >50% of buffer -> Positive!
        let mut dts_valid = vec![0i32; 8_192];
        let (h0, h1) = make_dts_16be_header(15, 2048);
        for k in 0..6 {
            let pos = 64 + k * 1024;
            dts_valid[pos] = 0xFE7F_u16 as i16 as i32;
            dts_valid[pos + 1] = 0x0180_u16 as i16 as i32;
            dts_valid[pos + 2] = h0.swap_bytes() as i16 as i32;
            dts_valid[pos + 3] = h1.swap_bytes() as i16 as i32;
        }
        let mut det_ok = BitstreamDetector::new(44_100, 16);
        det_ok.push_raw_i32(&dts_valid);
        let (dts_ok, _) = det_ok.finalize();
        assert_eq!(dts_ok.verdict, DetectorVerdict::Positive);
        assert_eq!(dts_ok.detail["variant"], "dts_16bit_le");

        // 3) Valid DTS frames covering < 50% of a long stream (3 bursts in 65536 words) -> Inconclusive
        let mut sparse = vec![0i32; 65_536];
        for k in 0..3 {
            let pos = 64 + k * 1024;
            sparse[pos] = 0xFE7F_u16 as i16 as i32;
            sparse[pos + 1] = 0x0180_u16 as i16 as i32;
            sparse[pos + 2] = h0.swap_bytes() as i16 as i32;
            sparse[pos + 3] = h1.swap_bytes() as i16 as i32;
        }
        let mut det_sparse = BitstreamDetector::new(44_100, 16);
        det_sparse.push_raw_i32(&sparse);
        let (dts_sparse, _) = det_sparse.finalize();
        assert_eq!(dts_sparse.verdict, DetectorVerdict::Inconclusive);

        // 4) IEC 61937 sync words with invalid Pc (null/reserved) or Pd=0 -> Negative!
        let mut bad_iec = vec![0i32; 16_384];
        for k in 0..4 {
            let pos = 64 + k * 3072;
            bad_iec[pos] = 0xF872_u16 as i16 as i32;
            bad_iec[pos + 1] = 0x4E1F_u16 as i16 as i32;
            bad_iec[pos + 2] = 0x0002_u16 as i16 as i32; // reserved data type
            bad_iec[pos + 3] = 0x0000_u16 as i16 as i32; // Pd = 0
        }
        let mut det_iec = BitstreamDetector::new(48_000, 16);
        det_iec.push_raw_i32(&bad_iec);
        let (_, iec_bad) = det_iec.finalize();
        assert_eq!(iec_bad.verdict, DetectorVerdict::Negative);
    }

    #[test]
    fn detects_192khz_iec61937_eac3_while_ignoring_dts_at_192khz() {
        // E-AC-3 (Pc = 0x0015, Pd in bytes = 256 -> 128 payload words + 4 header words)
        let mut buf = vec![0i32; 16_384];
        for k in 0..8 {
            let pos = 64 + k * 2048;
            buf[pos] = 0xF872_u16 as i16 as i32;
            buf[pos + 1] = 0x4E1F_u16 as i16 as i32;
            buf[pos + 2] = 0x0015_u16 as i16 as i32; // E-AC-3
            buf[pos + 3] = 256i32; // 256 bytes
        }
        let mut det = BitstreamDetector::new(192_000, 16);
        det.push_raw_i32(&buf);
        let (dts, iec) = det.finalize();
        assert_eq!(dts.verdict, DetectorVerdict::Negative);
        assert_eq!(iec.verdict, DetectorVerdict::Positive);
        assert_eq!(iec.detail["codec"], "E-AC-3");

        // DTS-CD sync at 192 kHz must stay Negative (DTS-CD is strictly <= 48 kHz).
        let (h0, h1) = make_dts_16be_header(15, 2048);
        let mut dts192 = vec![0i32; 16_384];
        for k in 0..8 {
            let pos = 64 + k * 1024;
            dts192[pos] = 0x7FFE_u16 as i16 as i32;
            dts192[pos + 1] = 0x8001_u16 as i16 as i32;
            dts192[pos + 2] = h0 as i16 as i32;
            dts192[pos + 3] = h1 as i16 as i32;
        }
        let mut det_dts = BitstreamDetector::new(192_000, 16);
        det_dts.push_raw_i32(&dts192);
        let (dts_res, _) = det_dts.finalize();
        assert_eq!(dts_res.verdict, DetectorVerdict::Negative);
    }
}
