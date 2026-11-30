// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Pure-Rust Chromaprint audio fingerprinting (`rusty-chromaprint`) and
//! shift-tolerant subfingerprint similarity matching.

use mqd_core::detectors::CHROMAPRINT_SAMPLE_RATE;
use rusty_chromaprint::{Configuration, Fingerprinter};

pub const CHROMAPRINT_ALGO: &str = "chromaprint_v2";

/// Compute raw Chromaprint v2 subfingerprints from 11,025 Hz mono `i16` PCM (up to 120 s)
/// and serialize as compact little-endian bytes for SQLite `BLOB` storage.
pub fn compute_chromaprint_bytes(pcm_11025_mono: &[i16]) -> Option<Vec<u8>> {
    if pcm_11025_mono.len() < (CHROMAPRINT_SAMPLE_RATE as usize) * 2 {
        return None;
    }
    let cfg = Configuration::preset_test2();
    let mut fp = Fingerprinter::new(&cfg);
    fp.start(CHROMAPRINT_SAMPLE_RATE, 1).ok()?;
    fp.consume(pcm_11025_mono);
    fp.finish();
    let raw = fp.fingerprint();
    if raw.is_empty() {
        return None;
    }
    let mut bytes = Vec::with_capacity(raw.len() * 4);
    for &word in raw {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    Some(bytes)
}

/// Deserialize stored little-endian `BLOB` bytes back into `Vec<u32>` subfingerprints.
pub fn decode_chromaprint_bytes(bytes: &[u8]) -> Vec<u32> {
    bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// Shift-tolerant normalized bit similarity in `0.0..=1.0` between two Chromaprint sequences.
///
/// Accounts for small leading-silence differences between CD pressings / remasters (up to ±24 frames).
pub fn chromaprint_similarity(a: &[u32], b: &[u32]) -> f64 {
    if a.len() < 8 || b.len() < 8 {
        return 0.0;
    }
    let max_shift: isize = 24;
    let mut best = 0.0f64;

    for shift in -max_shift..=max_shift {
        let (start_a, start_b) = if shift >= 0 {
            (shift as usize, 0usize)
        } else {
            (0usize, (-shift) as usize)
        };
        if start_a >= a.len() || start_b >= b.len() {
            continue;
        }
        let overlap = (a.len() - start_a).min(b.len() - start_b);
        if overlap < 8 {
            continue;
        }
        let mut diff_bits: u64 = 0;
        for i in 0..overlap {
            diff_bits += u64::from((a[start_a + i] ^ b[start_b + i]).count_ones());
        }
        let total_bits = (overlap as u64) * 32;
        let sim = 1.0 - (diff_bits as f64) / (total_bits as f64);
        if sim > best {
            best = sim;
        }
    }
    best
}

/// Pearson correlation between two 1-second loudness envelopes (gain-invariant),
/// used to distinguish same-master transfers from remasters.
pub fn envelope_correlation(a: &[f32], b: &[f32]) -> Option<f64> {
    let n = a.len().min(b.len());
    if n < 5 {
        return None;
    }
    let mut mean_a = 0.0f64;
    let mut mean_b = 0.0f64;
    for i in 0..n {
        mean_a += f64::from(a[i]);
        mean_b += f64::from(b[i]);
    }
    mean_a /= n as f64;
    mean_b /= n as f64;

    let mut num = 0.0f64;
    let mut da = 0.0f64;
    let mut db = 0.0f64;
    for i in 0..n {
        let x = f64::from(a[i]) - mean_a;
        let y = f64::from(b[i]) - mean_b;
        num += x * y;
        da += x * x;
        db += y * y;
    }
    let denom = (da * db).sqrt();
    if denom < 1e-9 {
        return None;
    }
    Some((num / denom).clamp(-1.0, 1.0))
}

#[cfg(test)]
mod tests {
    use std::f64::consts::PI;

    use super::*;

    #[test]
    fn identical_and_level_shifted_audio_match_with_high_similarity() {
        let sr = CHROMAPRINT_SAMPLE_RATE as usize;
        let n = sr * 15;
        let pcm_a: Vec<i16> = (0..n)
            .map(|i| {
                let t = i as f64 / sr as f64;
                let freq = 220.0 + 180.0 * (0.7 * t).sin();
                let v = 0.4 * (2.0 * PI * freq * t).sin()
                    + 0.25 * (2.0 * PI * (freq * 1.5) * t).sin()
                    + 0.15 * (2.0 * PI * 880.0 * t).cos();
                (v * 26000.0) as i16
            })
            .collect();
        // Second version: -3 dB quieter (different mastering level)
        let pcm_b: Vec<i16> = pcm_a.iter().map(|&s| ((s as f64) * 0.7) as i16).collect();

        let bytes_a = compute_chromaprint_bytes(&pcm_a).unwrap();
        let bytes_b = compute_chromaprint_bytes(&pcm_b).unwrap();
        let fp_a = decode_chromaprint_bytes(&bytes_a);
        let fp_b = decode_chromaprint_bytes(&bytes_b);
        let sim = chromaprint_similarity(&fp_a, &fp_b);
        assert!(sim >= 0.90, "expected >= 0.90 similarity, got {sim}");
    }
}
