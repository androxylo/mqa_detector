// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Pure-Rust Chromaprint audio fingerprinting (`rusty-chromaprint`) and
//! shift-tolerant subfingerprint similarity matching.

use mqa_detector_core::detectors::CHROMAPRINT_SAMPLE_RATE;
use rusty_chromaprint::{Configuration, Fingerprinter};

pub const CHROMAPRINT_ALGO: &str = "chromaprint_v2";

/// Approximate Chromaprint v2 (`preset_test2`) subfingerprint frame rate in Hz
/// (`11025 Hz / 1365-sample hop ≈ 8.0769 frames/sec`).
pub const CHROMAPRINT_FRAME_RATE_HZ: f64 = (CHROMAPRINT_SAMPLE_RATE as f64) / 1365.0;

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
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// Shift-tolerant normalized bit similarity in `0.0..=1.0` between two Chromaprint sequences,
/// returning `(best_similarity, best_shift_frames)`.
///
/// Positive `shift_frames` means `a` has more leading silence than `b` (`a[shift + i]` aligns with `b[i]`).
/// Accounts for small leading-silence differences between CD pressings / remasters (up to ±24 frames, ~3 s).
pub fn chromaprint_similarity_with_shift(a: &[u32], b: &[u32]) -> (f64, isize) {
    if a.len() < 8 || b.len() < 8 {
        return (0.0, 0);
    }
    let max_shift: isize = 24;
    let mut best_sim = 0.0f64;
    let mut best_shift = 0isize;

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
        if sim > best_sim {
            best_sim = sim;
            best_shift = shift;
        }
    }
    (best_sim, best_shift)
}

/// Shift-tolerant normalized bit similarity in `0.0..=1.0` between two Chromaprint sequences.
pub fn chromaprint_similarity(a: &[u32], b: &[u32]) -> f64 {
    chromaprint_similarity_with_shift(a, b).0
}

/// Pearson correlation between two 1-second loudness envelopes (gain-invariant) at a specific
/// integer-second offset `shift_secs` (`a[shift_secs + i]` aligned with `b[i]` when `shift_secs >= 0`).
pub fn envelope_correlation_at_shift(a: &[f32], b: &[f32], shift_secs: isize) -> Option<f64> {
    let (start_a, start_b) = if shift_secs >= 0 {
        (shift_secs as usize, 0usize)
    } else {
        (0usize, (-shift_secs) as usize)
    };
    if start_a >= a.len() || start_b >= b.len() {
        return None;
    }
    let n = (a.len() - start_a).min(b.len() - start_b);
    if n < 5 {
        return None;
    }
    let mut mean_a = 0.0f64;
    let mut mean_b = 0.0f64;
    for i in 0..n {
        mean_a += f64::from(a[start_a + i]);
        mean_b += f64::from(b[start_b + i]);
    }
    mean_a /= n as f64;
    mean_b /= n as f64;

    let mut num = 0.0f64;
    let mut da = 0.0f64;
    let mut db = 0.0f64;
    for i in 0..n {
        let x = f64::from(a[start_a + i]) - mean_a;
        let y = f64::from(b[start_b + i]) - mean_b;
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

/// M12: Shift-aligned Pearson correlation between two 1-second loudness envelopes,
/// checking `shift_secs - 1..=shift_secs + 1` to absorb sub-second rounding from the
/// Chromaprint alignment shift.
pub fn envelope_correlation_aligned(a: &[f32], b: &[f32], shift_secs: isize) -> Option<f64> {
    let mut best: Option<f64> = None;
    for s in (shift_secs - 1)..=(shift_secs + 1) {
        if let Some(c) = envelope_correlation_at_shift(a, b, s)
            && best.is_none_or(|b| c > b)
        {
            best = Some(c);
        }
    }
    best
}

/// Pearson correlation between two unshifted 1-second loudness envelopes (gain-invariant).
pub fn envelope_correlation(a: &[f32], b: &[f32]) -> Option<f64> {
    envelope_correlation_at_shift(a, b, 0)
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
        let (sim, shift) = chromaprint_similarity_with_shift(&fp_a, &fp_b);
        assert!(sim >= 0.90, "expected >= 0.90 similarity, got {sim}");
        assert!(shift.abs() <= 1, "expected ~0 shift, got {shift}");
    }

    #[test]
    fn aligned_envelope_correlation_recovers_2s_leading_silence_offset() {
        let base: Vec<f32> = (0..20)
            .map(|i| -20.0 + 10.0 * ((i as f32) * 0.6).sin() + if i % 3 == 0 { 4.0 } else { -2.0 })
            .collect();
        let mut shifted = vec![-60.0f32, -60.0f32];
        shifted.extend_from_slice(&base);

        let unaligned = envelope_correlation(&shifted, &base).unwrap();
        let aligned = envelope_correlation_aligned(&shifted, &base, 2).unwrap();
        assert!(
            aligned > 0.99 && aligned > unaligned + 0.3,
            "aligned={aligned} should greatly exceed unaligned={unaligned}"
        );
    }
}
