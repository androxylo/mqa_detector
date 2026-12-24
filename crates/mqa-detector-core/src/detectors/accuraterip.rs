// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Offline streaming AccurateRip v1/v2 checksum computation, CD-DA Disc ID / lookup URL
//! derivation (from embedded FLAC `CUESHEET` TOC), and offline tag CRC cross-checking
//! (`accuraterip`). Zero network requests are performed during scanning.

use std::collections::VecDeque;

use serde_json::json;

use crate::types::{CuesheetToc, DetectionRecord, DetectorVerdict, FlacHeaderInfo};

const CD_SAMPLES_PER_FRAME: u64 = 588;
const AR_FIRST_SKIP_FRAMES: u64 = 2_939;
const AR_LAST_SKIP_FRAMES: usize = 2_940;

/// Official AccurateRip Disc ID and lookup URL derived from a CD-DA table of contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccurateRipDiscId {
    pub track_count: usize,
    pub disc_id1: u32,
    pub disc_id2: u32,
    pub cddb_id: u32,
    pub formatted: String,
    pub lookup_url: String,
}

fn sum_digits(mut n: u32) -> u32 {
    let mut s = 0u32;
    while n > 0 {
        s += n % 10;
        n /= 10;
    }
    s
}

/// Compute official AccurateRip Disc ID (`NNN-DDDDDDDD-DDDDDDDD-CCCCCCCC`) and lookup URL
/// from an embedded CD-DA FLAC `CUESHEET` block.
pub fn compute_disc_id(toc: &CuesheetToc) -> Option<AccurateRipDiscId> {
    if !toc.is_cdda || toc.track_offsets_samples.is_empty() {
        return None;
    }
    let track_count = toc.track_offsets_samples.len();
    let lead_out_frame = (toc.lead_out_samples / CD_SAMPLES_PER_FRAME) as u32;
    let first_frame = (toc.track_offsets_samples[0] / CD_SAMPLES_PER_FRAME) as u32;

    let mut disc_id1: u32 = 0;
    let mut disc_id2: u32 = 0;
    let mut cddb_sum: u32 = 0;

    for (i, &sample_off) in toc.track_offsets_samples.iter().enumerate() {
        let frame = (sample_off / CD_SAMPLES_PER_FRAME) as u32;
        let track_num = (i + 1) as u32;
        disc_id1 = disc_id1.wrapping_add(frame);
        disc_id2 = disc_id2.wrapping_add(frame.max(1).wrapping_mul(track_num));
        cddb_sum = cddb_sum.wrapping_add(sum_digits(frame / 75 + 2));
    }
    disc_id1 = disc_id1.wrapping_add(lead_out_frame);
    disc_id2 = disc_id2.wrapping_add(lead_out_frame.max(1).wrapping_mul((track_count + 1) as u32));

    let total_secs = (lead_out_frame / 75).saturating_sub(first_frame / 75);
    let cddb_id = ((cddb_sum % 0xFF) << 24) | (total_secs << 8) | (track_count as u32);

    let formatted = format!("{track_count:03}-{disc_id1:08x}-{disc_id2:08x}-{cddb_id:08x}");
    let lookup_url = format!(
        "http://www.accuraterip.com/accuraterip/{:x}/{:x}/{:x}/dBAR-{formatted}.bin",
        disc_id1 & 0xF,
        (disc_id1 >> 4) & 0xF,
        (disc_id1 >> 8) & 0xF
    );

    Some(AccurateRipDiscId {
        track_count,
        disc_id1,
        disc_id2,
        cddb_id,
        formatted,
        lookup_url,
    })
}

fn parse_track_position(header: &FlacHeaderInfo) -> (Option<bool>, Option<bool>) {
    if let Some(toc) = &header.cuesheet_toc {
        if toc.track_offsets_samples.len() == 1 {
            return (Some(true), Some(true));
        }
    }
    let mut track_num: Option<u32> = None;
    let mut track_total: Option<u32> = None;

    if let Some(raw) = header.first_tag("TRACKNUMBER") {
        let t = raw.trim();
        if let Some((a, b)) = t.split_once('/') {
            track_num = a.trim().parse::<u32>().ok();
            track_total = b.trim().parse::<u32>().ok();
        } else {
            track_num = t.parse::<u32>().ok();
        }
    }
    if track_total.is_none() {
        track_total = header
            .first_tag("TRACKTOTAL")
            .or_else(|| header.first_tag("TOTALTRACKS"))
            .and_then(|s| s.trim().parse::<u32>().ok());
    }

    let is_first = track_num.map(|n| n == 1);
    let is_last = match (track_num, track_total) {
        (Some(n), Some(tot)) if tot >= 1 => Some(n == tot),
        _ => None,
    };
    (is_first, is_last)
}

fn parse_hex8(s: &str) -> Option<u32> {
    let t = s.trim();
    if t.len() == 8 && t.chars().all(|c| c.is_ascii_hexdigit()) {
        u32::from_str_radix(t, 16).ok()
    } else {
        None
    }
}

fn extract_tag_crcs(header: &FlacHeaderInfo) -> (Vec<u32>, bool) {
    let mut crcs = Vec::new();
    let mut says_inaccurate = false;

    for key in ["ACCURATERIPCRC", "ACCURATERIPCRCV2"] {
        for val in header.tag_values(key) {
            if let Some(crc) = parse_hex8(val) {
                crcs.push(crc);
            }
        }
    }

    for val in header.tag_values("ACCURATERIPRESULT") {
        if val.to_ascii_lowercase().contains("inaccurate") {
            says_inaccurate = true;
        }
        // Extract `[XXXXXXXX]` CRC tokens.
        let bytes = val.as_bytes();
        let mut i = 0usize;
        while i + 9 < bytes.len() {
            if bytes[i] == b'[' && bytes[i + 9] == b']' {
                if let Ok(inner) = std::str::from_utf8(&bytes[i + 1..i + 9]) {
                    if let Some(crc) = parse_hex8(inner) {
                        crcs.push(crc);
                    }
                }
                i += 10;
            } else {
                i += 1;
            }
        }
        // Also support `CRC XXXXXXXX` tokens.
        let tokens: Vec<&str> = val
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|t| !t.is_empty())
            .collect();
        for pair in tokens.windows(2) {
            if pair[0].eq_ignore_ascii_case("CRC") {
                if let Some(crc) = parse_hex8(pair[1]) {
                    if !crcs.contains(&crc) {
                        crcs.push(crc);
                    }
                }
            }
        }
    }

    (crcs, says_inaccurate)
}

/// Streaming O(1)-memory AccurateRip v1/v2 checksum calculator computing all four track-position
/// variants (`middle`, `first`, `last`, `only`) simultaneously in a single pass.
#[derive(Debug, Clone)]
pub struct AccurateRipDetector {
    applicable: bool,
    frame_idx: u64,
    full_v1: u32,
    full_v2: u32,
    first_v1: u32,
    first_v2: u32,
    last_v1: u32,
    last_v2: u32,
    only_v1: u32,
    only_v2: u32,
    tail_ring: VecDeque<(u32, u32, u64)>,
}

impl AccurateRipDetector {
    pub fn new(sample_rate: u32, bits_per_sample: u16, channels: u8) -> Self {
        let applicable = sample_rate == 44_100 && bits_per_sample == 16 && channels == 2;
        Self {
            applicable,
            frame_idx: 0,
            full_v1: 0,
            full_v2: 0,
            first_v1: 0,
            first_v2: 0,
            last_v1: 0,
            last_v2: 0,
            only_v1: 0,
            only_v2: 0,
            tail_ring: VecDeque::with_capacity(if applicable {
                AR_LAST_SKIP_FRAMES + 1
            } else {
                0
            }),
        }
    }

    pub fn push_stereo_i32(&mut self, interleaved: &[i32]) {
        if !self.applicable {
            return;
        }
        for pair in interleaved.chunks_exact(2) {
            let idx = self.frame_idx;
            self.frame_idx += 1;

            let word = u32::from(pair[0] as u16) | (u32::from(pair[1] as u16) << 16);
            let mult = (idx + 1) as u32;
            let v1_c = word.wrapping_mul(mult);
            let prod = u64::from(word) * u64::from(mult);
            let v2_c = (prod as u32).wrapping_add((prod >> 32) as u32);

            self.full_v1 = self.full_v1.wrapping_add(v1_c);
            self.full_v2 = self.full_v2.wrapping_add(v2_c);

            if idx >= AR_FIRST_SKIP_FRAMES {
                self.first_v1 = self.first_v1.wrapping_add(v1_c);
                self.first_v2 = self.first_v2.wrapping_add(v2_c);
            }

            self.tail_ring.push_back((v1_c, v2_c, idx));
            if self.tail_ring.len() > AR_LAST_SKIP_FRAMES {
                if let Some((ov1, ov2, oidx)) = self.tail_ring.pop_front() {
                    self.last_v1 = self.last_v1.wrapping_add(ov1);
                    self.last_v2 = self.last_v2.wrapping_add(ov2);
                    if oidx >= AR_FIRST_SKIP_FRAMES {
                        self.only_v1 = self.only_v1.wrapping_add(ov1);
                        self.only_v2 = self.only_v2.wrapping_add(ov2);
                    }
                }
            }
        }
    }

    pub fn finalize(&self, header: &FlacHeaderInfo) -> DetectionRecord {
        if !self.applicable {
            return DetectionRecord::new(
                "accuraterip",
                DetectorVerdict::Negative,
                1.0,
                json!({ "applicable": false }),
            );
        }

        let (is_first, is_last) = parse_track_position(header);
        let (crc_v1, crc_v2, position_variant) = match (is_first, is_last) {
            (Some(true), Some(true)) => (self.only_v1, self.only_v2, "single"),
            (Some(true), _) => (self.first_v1, self.first_v2, "first"),
            (_, Some(true)) => (self.last_v1, self.last_v2, "last"),
            _ => (self.full_v1, self.full_v2, "middle"),
        };

        let sector_aligned = self.frame_idx > 0 && (self.frame_idx % CD_SAMPLES_PER_FRAME) == 0;
        let disc_info = header.cuesheet_toc.as_ref().and_then(compute_disc_id);
        let (recorded_crcs, tag_says_inaccurate) = extract_tag_crcs(header);

        let all_variants = [
            self.full_v1,
            self.full_v2,
            self.first_v1,
            self.first_v2,
            self.last_v1,
            self.last_v2,
            self.only_v1,
            self.only_v2,
        ];

        let tag_crc_matches = if recorded_crcs.is_empty() {
            None
        } else {
            Some(recorded_crcs.iter().any(|c| all_variants.contains(c)))
        };

        let (verdict, confidence) = if tag_crc_matches == Some(false) {
            (DetectorVerdict::Positive, 0.95)
        } else if tag_crc_matches.is_none() && tag_says_inaccurate {
            (DetectorVerdict::Inconclusive, 0.65)
        } else {
            (DetectorVerdict::Negative, 0.90)
        };

        let recorded_hex: Vec<String> = recorded_crcs.iter().map(|c| format!("{c:08X}")).collect();
        let ctdb_confidence = header.first_tag("CTDBTRACKCONFIDENCE").map(str::to_string);
        let ar_tag_disc_id = header.first_tag("ACCURATERIPDISCID").map(str::to_string);
        let ar_tag_result = header.first_tag("ACCURATERIPRESULT").map(str::to_string);

        DetectionRecord::new(
            "accuraterip",
            verdict,
            confidence,
            json!({
                "applicable": true,
                "position_variant": position_variant,
                "sector_aligned": sector_aligned,
                "crc_v1": format!("{crc_v1:08X}"),
                "crc_v2": format!("{crc_v2:08X}"),
                "variants": {
                    "middle_v1": format!("{:08X}", self.full_v1),
                    "middle_v2": format!("{:08X}", self.full_v2),
                    "first_v1": format!("{:08X}", self.first_v1),
                    "first_v2": format!("{:08X}", self.first_v2),
                    "last_v1": format!("{:08X}", self.last_v1),
                    "last_v2": format!("{:08X}", self.last_v2),
                    "single_v1": format!("{:08X}", self.only_v1),
                    "single_v2": format!("{:08X}", self.only_v2),
                },
                "disc_id": disc_info.as_ref().map(|d| d.formatted.as_str()),
                "lookup_url": disc_info.as_ref().map(|d| d.lookup_url.as_str()),
                "tag_disc_id": ar_tag_disc_id,
                "tag_result": ar_tag_result,
                "tag_crcs": recorded_hex,
                "tag_crc_matches": tag_crc_matches,
                "ctdb_confidence": ctdb_confidence,
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn brute_ar(samples: &[i32], start: usize, end: usize) -> (u32, u32) {
        let mut v1 = 0u32;
        let mut v2 = 0u32;
        for (idx, pair) in samples.chunks_exact(2).enumerate() {
            if idx < start || idx >= end {
                continue;
            }
            let word = u32::from(pair[0] as u16) | (u32::from(pair[1] as u16) << 16);
            let mult = (idx + 1) as u32;
            v1 = v1.wrapping_add(word.wrapping_mul(mult));
            let prod = u64::from(word) * u64::from(mult);
            v2 = v2.wrapping_add((prod as u32).wrapping_add((prod >> 32) as u32));
        }
        (v1, v2)
    }

    #[test]
    fn computes_exact_v1_and_v2_crcs_for_all_four_positions() {
        let frames = 10_000usize;
        let mut pcm = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let l = ((i * 73) as i32 % 40_000) - 20_000;
            let r = ((i * 197) as i32 % 40_000) - 20_000;
            pcm.push(l);
            pcm.push(r);
        }

        let mut det = AccurateRipDetector::new(44_100, 16, 2);
        // Feed in irregular chunks to verify ring-buffer boundary invariance.
        for chunk in pcm.chunks(778) {
            det.push_stereo_i32(chunk);
        }

        assert_eq!(brute_ar(&pcm, 0, frames), (det.full_v1, det.full_v2));
        assert_eq!(brute_ar(&pcm, 2939, frames), (det.first_v1, det.first_v2));
        assert_eq!(brute_ar(&pcm, 0, frames - 2940), (det.last_v1, det.last_v2));
        assert_eq!(
            brute_ar(&pcm, 2939, frames - 2940),
            (det.only_v1, det.only_v2)
        );
    }

    #[test]
    fn disc_id_and_tag_crc_crosscheck() {
        let toc = CuesheetToc {
            is_cdda: true,
            track_offsets_samples: vec![0, 588 * 75 * 180],
            lead_out_samples: 588 * 75 * 360,
        };
        let disc = compute_disc_id(&toc).expect("valid CD-DA TOC");
        assert_eq!(disc.track_count, 2);
        assert_eq!(disc.disc_id1, 13_500 + 27_000);
        assert_eq!(disc.disc_id2, 1 + 13_500 * 2 + 27_000 * 3);
        assert!(
            disc.lookup_url
                .starts_with("http://www.accuraterip.com/accuraterip/")
        );
        assert!(
            disc.lookup_url
                .ends_with(&format!("dBAR-{}.bin", disc.formatted))
        );

        let frames = 588 * 10; // exact sector multiple
        let pcm: Vec<i32> = (0..frames * 2)
            .map(|i| ((i * 13) % 10_000) as i32 - 5_000)
            .collect();
        let mut det = AccurateRipDetector::new(44_100, 16, 2);
        det.push_stereo_i32(&pcm);
        let good_crc = format!("{:08X}", det.full_v2);

        // Matching tag CRC -> Negative & tag_crc_matches = true
        let hdr_ok = FlacHeaderInfo {
            channels: 2,
            sample_rate: 44_100,
            bits_per_sample: 16,
            tags: vec![
                ("TRACKNUMBER".into(), "2/5".into()),
                (
                    "ACCURATERIPRESULT".into(),
                    format!("AccurateRip: Accurate (confidence 12) [{good_crc}]"),
                ),
            ],
            cuesheet_toc: Some(toc.clone()),
            ..Default::default()
        };
        let rec_ok = det.finalize(&hdr_ok);
        assert_eq!(rec_ok.verdict, DetectorVerdict::Negative);
        assert_eq!(rec_ok.detail["sector_aligned"], true);
        assert_eq!(rec_ok.detail["position_variant"], "middle");
        assert_eq!(rec_ok.detail["tag_crc_matches"], true);
        assert_eq!(rec_ok.detail["crc_v2"], good_crc);

        // Mismatched tag CRC -> Positive!
        let hdr_bad = FlacHeaderInfo {
            channels: 2,
            sample_rate: 44_100,
            bits_per_sample: 16,
            tags: vec![(
                "ACCURATERIPRESULT".into(),
                "AccurateRip: Accurate (confidence 4) [DEADBEEF]".into(),
            )],
            cuesheet_toc: Some(toc),
            ..Default::default()
        };
        let rec_bad = det.finalize(&hdr_bad);
        assert_eq!(rec_bad.verdict, DetectorVerdict::Positive);
        assert_eq!(rec_bad.detail["tag_crc_matches"], false);
    }
}
