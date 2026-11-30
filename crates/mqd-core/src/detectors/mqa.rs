// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Undecoded MQA detection: authoritative 36-bit sync-word scan on `L XOR R` bit planes
//! (`0xBE0498C88`), post-sync original sample-rate & studio provenance parsing, and separate
//! Vorbis-comment tag inspection (`mqa_signal` vs `mqa_tag`).

use serde_json::json;

use crate::types::{DetectionRecord, DetectorVerdict, FlacHeaderInfo};

/// Publicly documented 36-bit MQA synchronization pattern in `L XOR R` bit planes.
pub const MQA_SYNC_WORD: u64 = 0x0000_000B_E049_8C88;
pub const MQA_SYNC_MASK: u64 = (1u64 << 36) - 1;

/// Maximum number of candidate bit planes scanned (planes 0..=11 cover 16-bit MQA-CD and 24-bit MQA).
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
        // MQA places its hidden stream in bit planes 0..=3 for 16-bit (canonical: 0)
        // and 0..=11 for 24-bit (canonical: 8, i.e., bit 8 of a 24-bit signed word).
        let plane_count = if bits_per_sample <= 16 {
            4
        } else {
            MAX_PLANES.min(usize::from(bits_per_sample))
        };
        let canonical_plane = usize::from(bits_per_sample.saturating_sub(16)).min(plane_count.saturating_sub(1));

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
    pub fn finalize(
        &self,
        header: &FlacHeaderInfo,
        spectral_mqa_hint: bool,
    ) -> (DetectionRecord, DetectionRecord) {
        let tag_info = inspect_mqa_tags(header);

        // Pick the best matching plane (highest hit count; tie-break by canonical plane).
        let best = self
            .planes
            .iter()
            .enumerate()
            .filter(|(_, s)| s.hits > 0)
            .max_by_key(|(p, s)| (s.hits, usize::from(*p == self.canonical_plane)));

        let (verdict, confidence, detail) = if let Some((plane, st)) = best {
            let post = st.captured_post;
            let decoded_orig_rate = post.and_then(|bits| decode_mqa_orig_rate(bits, self.sample_rate));
            let decoded_studio = post.map(decode_mqa_studio_flag);
            let is_canonical = plane == self.canonical_plane;

            let confirmed = st.hits >= 2 || is_canonical || tag_info.has_mqa_tag;
            let verdict = if confirmed {
                DetectorVerdict::Positive
            } else {
                DetectorVerdict::Inconclusive
            };
            let confidence = if st.hits >= 2 {
                0.99
            } else if is_canonical || tag_info.has_mqa_tag {
                0.95
            } else {
                0.60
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
        } else {
            (
                DetectorVerdict::Negative,
                0.99,
                json!({
                    "sync_hits": 0,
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
                "mqa_tag_only": tag_info.has_mqa_tag && signal_rec.verdict == DetectorVerdict::Negative,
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
                ev.has_mqa_tag = true;
                ev.mqa_encoder = Some(v.trim().to_string());
                ev.matched_fields.push(format!("{ku}={v}"));
            }
            "MQASTUDIO" => {
                ev.has_mqa_tag = true;
                ev.tag_mqa_studio = matches!(vu.as_str(), "1" | "TRUE" | "YES" | "STUDIO");
                ev.matched_fields.push(format!("{ku}={v}"));
            }
            "ORIGINALSAMPLERATE" => {
                if let Ok(rate) = vu.trim_end_matches("HZ").trim().parse::<u32>() {
                    ev.tag_original_sample_rate = Some(rate);
                }
            }
            "ENCODER" | "COMMENT" | "DESCRIPTION" => {
                if contains_mqa_token(&vu) {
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

fn contains_mqa_token(upper: &str) -> bool {
    upper
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok == "MQA" || tok.starts_with("MQA"))
}

/// Best-effort decode of original sample rate from the post-sync 64-bit payload.
///
/// The bit layout after `0xBE0498C88` encodes a 5-bit rate code in bits 56..61 of the
/// 64-bit post-sync window (bit 3..8 after sync): bit 0 selects the 44.1/48 kHz base
/// family and the upper bits select the power-of-two multiplier (1x..=16x).
/// Raw `post_sync_hex` is always stored alongside so future calibration can refine decoding.
pub fn decode_mqa_orig_rate(post_bits: u64, carrier_rate: u32) -> Option<u32> {
    // Bits immediately after the 36-bit sync word occupy MSB positions 63..0 of `post_bits`.
    // Extract 5-bit rate field starting at bit offset 3 after sync (bits 60..=56).
    let code = ((post_bits >> 56) & 0x1F) as u32;
    let base = if (code & 1) == 0 { 44_100u32 } else { 48_000u32 };
    let mult_code = (code >> 1) & 0x0F;
    let mult = match mult_code {
        0 => 1,
        1 => 2,
        2 => 4,
        3 => 8,
        4 => 16,
        _ => return None,
    };
    let candidate = base.checked_mul(mult)?;
    // Sanity check: decoded original rate must be at least the carrier rate.
    if candidate >= carrier_rate && candidate <= 768_000 {
        Some(candidate)
    } else {
        None
    }
}

/// Best-effort decode of the MQA Studio provenance flag from the post-sync header bits.
pub fn decode_mqa_studio_flag(post_bits: u64) -> bool {
    // Bit offset 29..32 after sync carries provenance/auth level (>0 for authenticated studio).
    let prov = (post_bits >> 32) & 0x0F;
    prov >= 0x09
}

#[cfg(test)]
mod tests {
    use super::*;

    fn embed_mqa_sync_24bit(samples: &mut [i32], bit_plane: usize, post_bits: u64, offset_frames: usize) {
        // Embed 36-bit sync + 64-bit payload into `L ^ R` at `bit_plane` by modifying LSB of R.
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
    fn detects_24bit_and_16bit_mqa_sync_words() {
        // 24-bit @ 48 kHz with MQA sync on plane 8 and original rate 192 kHz (base 48k, 4x => code 0b00101)
        let mut pcm = vec![0i32; 4000 * 2];
        for (i, s) in pcm.iter_mut().enumerate() {
            *s = ((i as i32).wrapping_mul(131_071) >> 8) & 0x00FF_FFFF;
        }
        let post_bits: u64 = (0b00101u64 << 56) | (0xAu64 << 32);
        embed_mqa_sync_24bit(&mut pcm, 8, post_bits, 100);
        embed_mqa_sync_24bit(&mut pcm, 8, post_bits, 1500);

        let mut det = MqaSignalDetector::new(48_000, 24);
        det.push_stereo_i32(&pcm);
        let (sig, tag) = det.finalize(&FlacHeaderInfo::default(), false);
        assert_eq!(sig.verdict, DetectorVerdict::Positive);
        assert_eq!(sig.detail["bit_plane"], 8);
        assert_eq!(sig.detail["sync_hits"], 2);
        assert_eq!(sig.detail["original_sample_rate_hz"], 192_000);
        assert_eq!(sig.detail["mqa_studio"], true);
        assert_eq!(tag.verdict, DetectorVerdict::Negative);

        // 16-bit MQA-CD on plane 0
        let mut pcm16 = vec![0i32; 4000 * 2];
        let post16: u64 = 0b00010u64 << 56; // 44.1k * 2 = 88.2k
        embed_mqa_sync_24bit(&mut pcm16, 0, post16, 50);
        embed_mqa_sync_24bit(&mut pcm16, 0, post16, 2000);

        let mut det16 = MqaSignalDetector::new(44_100, 16);
        det16.push_stereo_i32(&pcm16);
        let (sig16, _) = det16.finalize(&FlacHeaderInfo::default(), false);
        assert_eq!(sig16.verdict, DetectorVerdict::Positive);
        assert_eq!(sig16.detail["bit_plane"], 0);
        assert_eq!(sig16.detail["original_sample_rate_hz"], 88_200);
    }

    #[test]
    fn clean_pcm_is_negative_and_tag_only_is_distinguished() {
        let pcm: Vec<i32> = (0..8000)
            .map(|i| (((i as f64) * 0.03).sin() * 20_000.0) as i32)
            .collect();
        let mut det = MqaSignalDetector::new(44_100, 16);
        det.push_stereo_i32(&pcm);

        let mut hdr = FlacHeaderInfo::default();
        hdr.tags.push(("MQAENCODER".to_string(), "MQAEncode v1.1".to_string()));
        let (sig, tag) = det.finalize(&hdr, false);
        assert_eq!(sig.verdict, DetectorVerdict::Negative);
        assert_eq!(tag.verdict, DetectorVerdict::Positive);
        assert_eq!(tag.detail["mqa_tag_only"], true);
    }
}
