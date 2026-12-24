// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Undecoded MQA detection: authoritative 36-bit sync-word scan on `L XOR R` bit planes
//! (`0xBE0498C88`), post-sync original sample-rate & studio provenance parsing (verified against
//! real 2L 352.8 kHz DXD and 44.1 kHz MQA Studio / standard files), and separate Vorbis tag
//! evidence (`mqa_signal` vs `mqa_tag`).

use serde_json::json;

use crate::types::{DetectionRecord, DetectorVerdict, FlacHeaderInfo};

/// Publicly documented 36-bit MQA synchronization pattern in `L XOR R` bit planes.
pub const MQA_SYNC_WORD: u64 = 0x0000_000B_E049_8C88;
pub const MQA_SYNC_MASK: u64 = (1u64 << 36) - 1;

/// Maximum candidate bit planes scanned (planes 0..=11 cover 16-bit MQA-CD and 24-bit MQA).
const MAX_PLANES: usize = 12;

#[derive(Debug, Clone, Default)]
struct PlaneState {
    shift_reg: u64,
    hits: u32,
    first_hit_sample: Option<u64>,
    capturing_post: usize,
    post_bits: u64,
    captured_post: Option<u64>,
}

/// Streaming single-pass MQA signal detector operating directly on raw stereo `i32` PCM samples.
#[derive(Debug, Clone)]
pub struct MqaSignalDetector {
    bits_per_sample: u16,
    sample_rate: u32,
    plane_count: usize,
    canonical_plane: usize,
    planes: Vec<PlaneState>,
    sample_index: u64,
}

impl MqaSignalDetector {
    pub fn new(sample_rate: u32, bits_per_sample: u16) -> Self {
        let plane_count = if bits_per_sample <= 16 {
            4
        } else {
            MAX_PLANES.min(usize::from(bits_per_sample))
        };
        let canonical_plane =
            usize::from(bits_per_sample.saturating_sub(16)).min(plane_count.saturating_sub(1));

        Self {
            bits_per_sample,
            sample_rate,
            plane_count,
            canonical_plane,
            planes: vec![PlaneState::default(); plane_count],
            sample_index: 0,
        }
    }

    /// Feed raw interleaved stereo `i32` samples (unshifted, original bit depth).
    pub fn push_stereo_i32(&mut self, interleaved: &[i32]) {
        // Undecoded MQA streams are strictly carried in 44.1 or 48 kHz containers.
        if !matches!(self.sample_rate, 44_100 | 48_000) {
            self.sample_index += (interleaved.len() / 2) as u64;
            return;
        }
        for pair in interleaved.chunks_exact(2) {
            let xor = (pair[0] ^ pair[1]) as u32;
            let idx = self.sample_index;
            self.sample_index += 1;

            for p in 0..self.plane_count {
                let bit = u64::from((xor >> p) & 1);
                let st = &mut self.planes[p];

                if st.capturing_post > 0 {
                    st.post_bits = (st.post_bits << 1) | bit;
                    st.capturing_post -= 1;
                    if st.capturing_post == 0 && st.captured_post.is_none() {
                        st.captured_post = Some(st.post_bits);
                    }
                }

                st.shift_reg = (st.shift_reg << 1) | bit;
                if idx >= 35 && (st.shift_reg & MQA_SYNC_MASK) == MQA_SYNC_WORD {
                    st.hits += 1;
                    if st.first_hit_sample.is_none() {
                        st.first_hit_sample = Some(idx - 35);
                        st.capturing_post = 64;
                        st.post_bits = 0;
                    }
                }
            }
        }
    }

    /// Finalize signal + tag verdicts.
    ///
    /// **H8 fix:** Requires `sync_hits >= 2` on the same bit plane (at 44.1/48 kHz) for `Positive`
    /// so random 24-bit noise hits (`~4e-4` per track) can never trigger the `-20` penalty.
    /// A single hit reports `Inconclusive`.
    pub fn finalize(
        &self,
        header: &FlacHeaderInfo,
        spectral_mqa_hint: bool,
    ) -> (DetectionRecord, DetectionRecord) {
        let tag_info = inspect_mqa_tags(header);

        let best = self
            .planes
            .iter()
            .enumerate()
            .filter(|(_, s)| s.hits > 0)
            .max_by_key(|(p, s)| (s.hits, usize::from(*p == self.canonical_plane)));

        let is_1x_rate = matches!(self.sample_rate, 44_100 | 48_000);
        let (verdict, confidence, detail) = if let Some((plane, st)) = best {
            let post = st.captured_post;
            let decoded_orig_rate =
                post.and_then(|bits| decode_mqa_orig_rate(bits, self.sample_rate));
            let decoded_studio = post.map(decode_mqa_studio_flag);
            let is_canonical = plane == self.canonical_plane;

            let (verdict, confidence) = if st.hits >= 2 {
                (DetectorVerdict::Positive, 0.99)
            } else {
                // Single hit could be a chance 36-bit match in 24-bit dither/noise -> Inconclusive.
                (
                    DetectorVerdict::Inconclusive,
                    if is_canonical || tag_info.has_mqa_tag {
                        0.65
                    } else {
                        0.45
                    },
                )
            };

            (
                verdict,
                confidence,
                json!({
                    "sync_hits": st.hits,
                    "bit_plane": plane,
                    "canonical_plane": is_canonical,
                    "first_hit_sample": st.first_hit_sample,
                    "bits_per_sample": self.bits_per_sample,
                    "original_sample_rate_hz": decoded_orig_rate.or(tag_info.tag_original_sample_rate),
                    "mqa_studio": decoded_studio.unwrap_or(tag_info.tag_mqa_studio),
                    "post_sync_hex": post.map(|v| format!("{v:016x}")),
                    "untagged_mqa": !tag_info.has_mqa_tag,
                }),
            )
        } else if spectral_mqa_hint && matches!(self.sample_rate, 44_100 | 48_000) {
            (
                DetectorVerdict::Inconclusive,
                0.45,
                json!({
                    "sync_hits": 0,
                    "spectral_folded_hint": true,
                    "note": "No 36-bit MQA sync word found; elevated high-octave noise hint only",
                }),
            )
        } else if !is_1x_rate && tag_info.has_mqa_tag {
            (
                DetectorVerdict::Inconclusive,
                0.40,
                json!({
                    "sync_hits": 0,
                    "scanned": false,
                    "sample_rate": self.sample_rate,
                    "mqa_tag_only": true,
                    "note": "MQA tags present on non-1x sample rate; 36-bit undecoded sync scan applies only to 44.1/48 kHz",
                }),
            )
        } else if !is_1x_rate {
            (
                DetectorVerdict::Negative,
                0.90,
                json!({
                    "sync_hits": 0,
                    "scanned": false,
                    "sample_rate": self.sample_rate,
                    "mqa_tag_only": false,
                    "note": "36-bit undecoded MQA sync scan applies only to 44.1/48 kHz",
                }),
            )
        } else {
            (
                DetectorVerdict::Negative,
                0.99,
                json!({
                    "sync_hits": 0,
                    "scanned": true,
                    "mqa_tag_only": tag_info.has_mqa_tag,
                }),
            )
        };

        let signal_rec = DetectionRecord::new("mqa_signal", verdict, confidence, detail);

        let tag_verdict = if tag_info.has_mqa_tag {
            DetectorVerdict::Positive
        } else {
            DetectorVerdict::Negative
        };
        let tag_rec = DetectionRecord::new(
            "mqa_tag",
            tag_verdict,
            if tag_info.has_mqa_tag { 0.90 } else { 0.95 },
            json!({
                "mqa_encoder": tag_info.mqa_encoder,
                "original_sample_rate_hz": tag_info.tag_original_sample_rate,
                "mqa_studio_tag": tag_info.tag_mqa_studio,
                "matched_fields": tag_info.matched_fields,
                "mqa_tag_only": tag_info.has_mqa_tag && signal_rec.verdict != DetectorVerdict::Positive,
            }),
        );

        (signal_rec, tag_rec)
    }
}

#[derive(Debug, Default)]
struct MqaTagEvidence {
    has_mqa_tag: bool,
    mqa_encoder: Option<String>,
    tag_original_sample_rate: Option<u32>,
    tag_mqa_studio: bool,
    matched_fields: Vec<String>,
}

fn inspect_mqa_tags(header: &FlacHeaderInfo) -> MqaTagEvidence {
    let mut ev = MqaTagEvidence::default();

    for (k, v) in &header.tags {
        let ku = k.to_ascii_uppercase();
        let vu = v.trim().to_ascii_uppercase();
        match ku.as_str() {
            "MQAENCODER" => {
                if !vu.is_empty() {
                    ev.has_mqa_tag = true;
                    ev.mqa_encoder = Some(v.trim().to_string());
                    ev.matched_fields.push(format!("{ku}={v}"));
                }
            }
            "MQASTUDIO" => {
                if !vu.is_empty() {
                    ev.has_mqa_tag = true;
                    ev.tag_mqa_studio = matches!(vu.as_str(), "1" | "TRUE" | "YES" | "STUDIO");
                    ev.matched_fields.push(format!("{ku}={v}"));
                }
            }
            "ORIGINALSAMPLERATE" => {
                if let Some(rate) = parse_sample_rate_tag(&vu) {
                    ev.tag_original_sample_rate = Some(rate);
                }
            }
            "ENCODER" | "COMMENT" | "DESCRIPTION" => {
                if contains_positive_mqa_token(&vu) {
                    ev.has_mqa_tag = true;
                    if vu.contains("STUDIO") {
                        ev.tag_mqa_studio = true;
                    }
                    ev.matched_fields.push(format!("{ku}={v}"));
                }
            }
            _ => {}
        }
    }
    ev
}

/// Parse sample rate tags such as `"192000"`, `"192000 Hz"`, `"44.1 kHz"`, `"88.2kHz"`.
pub fn parse_sample_rate_tag(upper: &str) -> Option<u32> {
    let s = upper.trim();
    if let Some(khz_part) = s.strip_suffix("KHZ") {
        let val: f64 = khz_part.trim().parse().ok()?;
        let hz = (val * 1000.0).round();
        if hz >= 8_000.0 && hz <= 1_536_000.0 {
            return Some(hz as u32);
        }
        return None;
    }
    let hz_part = s.strip_suffix("HZ").unwrap_or(s).trim();
    let val: u32 = hz_part.parse().ok()?;
    if (8_000..=1_536_000).contains(&val) {
        Some(val)
    } else {
        None
    }
}

/// Match whole-word `"MQA"` while ignoring negated comments like `"NOT MQA"`, `"NON-MQA"`,
/// `"NO MQA"`, `"MQA-free"`, `"decoded MQA"`, and `"unfolded MQA"`.
fn contains_positive_mqa_token(upper: &str) -> bool {
    let tokens: Vec<&str> = upper
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    for (i, &tok) in tokens.iter().enumerate() {
        if tok == "MQA" || tok == "MQAENCODE" || tok == "MQAENCODER" {
            let negated_before = i > 0
                && matches!(
                    tokens[i - 1],
                    "NOT" | "NON" | "NO" | "WITHOUT" | "UN" | "DECODED" | "UNFOLDED"
                );
            let negated_after =
                i + 1 < tokens.len() && matches!(tokens[i + 1], "FREE" | "DECODED" | "UNFOLDED");
            if !negated_before && !negated_after {
                return true;
            }
        }
    }
    false
}

/// Decode original sample rate from the 64-bit post-sync payload (M6, matching `MQA_identifier`
/// and verified against real 44.1 kHz, 88.2 kHz, and 2L 352.8 kHz DXD headers as well as
/// 48 kHz-family headers).
///
/// Post-sync bit indices `2..=5` (`(post_bits >> 58) & 0x0F`):
/// - `b5` (bit 0 of the 4-bit nibble): base-rate family (`0` -> 44.1 kHz, `1` -> 48 kHz)
/// - `b2..=b4` (bits 3..1 of the 4-bit nibble): 3-bit bit-reversed power-of-two multiplier
///   (`0` -> 1×, `1` -> 2×, `2` -> 4×, `3` -> 8×, `4` -> 16×)
pub fn decode_mqa_orig_rate(post_bits: u64, carrier_rate: u32) -> Option<u32> {
    let raw4 = ((post_bits >> 58) & 0x0F) as u8;
    let base = if (raw4 & 1) != 0 {
        48_000u32
    } else {
        44_100u32
    };
    // Reverse the 3 exponent bits b2 (bit 3), b3 (bit 2), b4 (bit 1) -> b4 b3 b2
    let exp = ((raw4 >> 3) & 1) | (((raw4 >> 2) & 1) << 1) | (((raw4 >> 1) & 1) << 2);
    if exp > 4 {
        return None;
    }
    let candidate = base.checked_mul(1u32 << exp)?;
    if candidate >= carrier_rate && candidate <= 768_000 {
        Some(candidate)
    } else {
        None
    }
}

/// Decode MQA Studio provenance flag from post-sync indices `28..=32` (5-bit field `> 8`),
/// empirically verified on real MQA Studio (`0x00020804c0280093` -> 9, `0x70061004a028d000` -> 9)
/// vs standard MQA (`0x0002080140280093` -> 2) (M15).
pub fn decode_mqa_studio_flag(post_bits: u64) -> bool {
    let prov = (post_bits >> 31) & 0x1F;
    prov > 8
}

#[cfg(test)]
mod tests {
    use super::*;

    fn embed_mqa_sync(samples: &mut [i32], bit_plane: usize, post_bits: u64, offset_frames: usize) {
        for bit_i in 0..36 {
            let frame = offset_frames + bit_i;
            let target_bit = ((MQA_SYNC_WORD >> (35 - bit_i)) & 1) as i32;
            let l = samples[frame * 2];
            let mut r = samples[frame * 2 + 1];
            let cur = ((l ^ r) >> bit_plane) & 1;
            if cur != target_bit {
                r ^= 1 << bit_plane;
            }
            samples[frame * 2 + 1] = r;
        }
        for bit_i in 0..64 {
            let frame = offset_frames + 36 + bit_i;
            let target_bit = ((post_bits >> (63 - bit_i)) & 1) as i32;
            let l = samples[frame * 2];
            let mut r = samples[frame * 2 + 1];
            let cur = ((l ^ r) >> bit_plane) & 1;
            if cur != target_bit {
                r ^= 1 << bit_plane;
            }
            samples[frame * 2 + 1] = r;
        }
    }

    #[test]
    fn decodes_real_world_mqa_headers_accurately() {
        // Real 44.1 kHz standard MQA captured from library
        assert_eq!(
            decode_mqa_orig_rate(0x0002_0801_4028_0093, 44_100),
            Some(44_100)
        );
        assert!(!decode_mqa_studio_flag(0x0002_0801_4028_0093));

        // Real 44.1 kHz MQA Studio captured from library
        assert_eq!(
            decode_mqa_orig_rate(0x0002_0804_c028_0093, 44_100),
            Some(44_100)
        );
        assert_eq!(
            decode_mqa_orig_rate(0x4002_0804_a028_1000, 44_100),
            Some(44_100)
        );
        assert!(decode_mqa_studio_flag(0x0002_0804_c028_0093));

        // Real 88.2 kHz MQA Studio captured from library
        assert_eq!(
            decode_mqa_orig_rate(0x6002_0804_a028_d000, 44_100),
            Some(88_200)
        );

        // Real 2L 352.8 kHz DXD MQA Studio captured from library (b5=0 -> 44.1k family)
        assert_eq!(
            decode_mqa_orig_rate(0x7006_1004_a028_d000, 44_100),
            Some(352_800)
        );
        assert!(decode_mqa_studio_flag(0x7006_1004_a028_d000));

        // M6: 48 kHz-family headers (b5=1 in post-sync bits 2..=5)
        assert_eq!(
            decode_mqa_orig_rate(0x0402_0804_c028_0093, 48_000),
            Some(48_000)
        );
        assert_eq!(
            decode_mqa_orig_rate(0x6402_0804_a028_d000, 48_000),
            Some(96_000)
        );
        assert_eq!(
            decode_mqa_orig_rate(0x5402_0804_a028_d000, 48_000),
            Some(192_000)
        );
        assert_eq!(
            decode_mqa_orig_rate(0x7406_1004_a028_d000, 48_000),
            Some(384_000)
        );
    }

    #[test]
    fn requires_two_hits_for_positive_and_single_hit_is_inconclusive() {
        let mut pcm = vec![0i32; 4000 * 2];
        // M6: Genuine 48 kHz-family 384 kHz MQA Studio header (b5=1, exp=3 -> 48k * 8 = 384k)
        let post_bits: u64 = 0x7406_1004_a028_d000;
        embed_mqa_sync(&mut pcm, 8, post_bits, 100);

        // Only 1 hit -> Inconclusive (H8)
        let mut det1 = MqaSignalDetector::new(48_000, 24);
        det1.push_stereo_i32(&pcm);
        let (sig1, _) = det1.finalize(&FlacHeaderInfo::default(), false);
        assert_eq!(sig1.verdict, DetectorVerdict::Inconclusive);

        // 2 hits -> Positive
        embed_mqa_sync(&mut pcm, 8, post_bits, 1500);
        let mut det2 = MqaSignalDetector::new(48_000, 24);
        det2.push_stereo_i32(&pcm);
        let (sig2, tag2) = det2.finalize(&FlacHeaderInfo::default(), false);
        assert_eq!(sig2.verdict, DetectorVerdict::Positive);
        assert_eq!(sig2.detail["bit_plane"], 8);
        assert_eq!(sig2.detail["sync_hits"], 2);
        assert_eq!(sig2.detail["original_sample_rate_hz"], 384_000);
        assert_eq!(sig2.detail["mqa_studio"], true);
        assert_eq!(tag2.verdict, DetectorVerdict::Negative);
    }

    #[test]
    fn negated_mqa_comments_do_not_trigger_tag_flag_and_khz_parses() {
        assert!(!contains_positive_mqa_token("NOT MQA CLEAN PCM"));
        assert!(!contains_positive_mqa_token("NON-MQA TRANSFER"));
        assert!(!contains_positive_mqa_token("MQA-FREE MASTER"));
        assert!(!contains_positive_mqa_token("DECODED MQA 24/96"));
        assert!(!contains_positive_mqa_token("MQA DECODED PCM"));
        assert!(!contains_positive_mqa_token("UNFOLDED MQA STREAM"));
        assert!(!contains_positive_mqa_token("MQA UNFOLDED TO 96KHZ"));
        assert!(contains_positive_mqa_token("ENCODED WITH MQA STUDIO"));
        assert!(contains_positive_mqa_token("MQA 24/48"));
        assert!(contains_positive_mqa_token("MQAENCODE"));
        assert_eq!(parse_sample_rate_tag("44.1 KHZ"), Some(44_100));
        assert_eq!(parse_sample_rate_tag("192000 HZ"), Some(192_000));
    }

    #[test]
    fn non_1x_rate_marks_scanned_false_and_tagged_as_inconclusive() {
        let pcm = vec![0i32; 2000 * 2];

        let det_plain = MqaSignalDetector::new(96_000, 24);
        let mut d1 = det_plain.clone();
        d1.push_stereo_i32(&pcm);
        let (sig1, tag1) = d1.finalize(&FlacHeaderInfo::default(), false);
        assert_eq!(sig1.verdict, DetectorVerdict::Negative);
        assert_eq!(sig1.detail["scanned"], false);
        assert!(sig1.confidence < 0.99);
        assert_eq!(tag1.verdict, DetectorVerdict::Negative);

        let mut hdr = FlacHeaderInfo::default();
        hdr.tags.push(("ENCODER".into(), "MQAEncode v1.1".into()));
        let mut d2 = det_plain;
        d2.push_stereo_i32(&pcm);
        let (sig2, tag2) = d2.finalize(&hdr, false);
        assert_eq!(sig2.verdict, DetectorVerdict::Inconclusive);
        assert_eq!(sig2.detail["scanned"], false);
        assert_eq!(sig2.detail["mqa_tag_only"], true);
        assert_eq!(tag2.verdict, DetectorVerdict::Positive);
        assert_eq!(tag2.detail["mqa_tag_only"], true);
    }
}
