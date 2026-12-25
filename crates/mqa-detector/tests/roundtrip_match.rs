// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Matching invariance tests across lossless re-encode, retag, rename, and -1 dB dithered level
//! shift (Proposal 10 from roundtrip-mqa_detector.md).

#[path = "../../mqa-detector-core/tests/common/corpus.rs"]
mod corpus;

use std::f64::consts::PI;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use flac_codec::encode::{FlacSampleWriter, Options};
use mqa_detector_core::detectors::analyze_flac_file;
use mqa_detector_core::flac::FlacStreamReader;
use mqa_detector_match::compare::CompareOptions;
use mqa_detector_match::fingerprint::{
    chromaprint_similarity, compute_chromaprint_bytes, decode_chromaprint_bytes,
};
use mqa_detector_match::normalize::{normalize_artist_text, normalize_tag_text};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("mqd_match_rt_{tag}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn gen_musical_pcm(sr: u32, dur_s: usize) -> Vec<i32> {
    let n = sr as usize * dur_s;
    let mut out = Vec::with_capacity(n * 2);
    // Rich multi-harmonic time-varying melody so Chromaprint extracts strong sub-band transitions.
    let notes = [
        261.63, 329.63, 392.00, 523.25, 440.00, 349.23, 293.66, 493.88,
    ];
    for i in 0..n {
        let t = i as f64 / sr as f64;
        let step = (t * 2.0) as usize;
        let f0 = notes[step % notes.len()];
        let f1 = notes[(step + 3) % notes.len()] * 1.5;
        let env = 0.55 + 0.35 * (2.0 * PI * 1.25 * t).sin().abs();
        let l = env
            * (0.45 * (2.0 * PI * f0 * t).sin()
                + 0.30 * (2.0 * PI * f1 * t).sin()
                + 0.15 * (2.0 * PI * (f0 * 3.0) * t).sin());
        let r = env
            * (0.45 * (2.0 * PI * (f0 * 1.003) * t).cos()
                + 0.30 * (2.0 * PI * f1 * t).sin()
                + 0.15 * (2.0 * PI * (f0 * 2.0) * t).cos());
        out.push((l.clamp(-0.95, 0.95) * 30_000.0) as i32);
        out.push((r.clamp(-0.95, 0.95) * 30_000.0) as i32);
    }
    out
}

fn write_flac(path: &Path, sr: u32, bits: u32, ch: u8, opts: Options, pcm: &[i32]) {
    let mut w = FlacSampleWriter::create(path, opts, sr, bits, ch, Some(pcm.len() as u64)).unwrap();
    w.write(pcm).unwrap();
    w.finalize().unwrap();
}

#[test]
fn match_reencode_retag_rename_still_matches() {
    let dir = TempDir::new("synth");
    let sr = 44_100u32;
    let pcm_a = gen_musical_pcm(sr, 12);

    // Variant A: default fast encode with NFC title + "The Artist".
    let p_a = dir.0.join("01_Original.flac");
    write_flac(
        &p_a,
        sr,
        16,
        2,
        Options::fast()
            .no_seektable()
            .overwrite()
            .tag("TITLE", "Café Groove")
            .tag("ARTIST", "The Velvet Ensemble"),
        &pcm_a,
    );

    // Variant B: Options::best(), NFD diacritic + uppercase title + "Velvet Ensemble", renamed.
    let p_b = dir.0.join("renamed_best.flac");
    write_flac(
        &p_b,
        sr,
        16,
        2,
        Options::best()
            .no_seektable()
            .overwrite()
            .tag("TITLE", "CAFE\u{0301} GROOVE")
            .tag("ARTIST", "Velvet Ensemble"),
        &pcm_a,
    );

    // Variant C: -1 dB gain with +-1 LSB TPDF dither.
    let gain = 10.0_f64.powf(-1.0 / 20.0);
    let mut rng = 0x5EED_D174u64;
    let mut next_bit = || -> i32 {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        ((rng >> 63) & 1) as i32
    };
    let pcm_c: Vec<i32> = pcm_a
        .iter()
        .map(|&s| {
            let dither = next_bit() - next_bit();
            ((f64::from(s) * gain).round() as i32 + dither).clamp(-32768, 32767)
        })
        .collect();
    let p_c = dir.0.join("minus_1db.flac");
    write_flac(
        &p_c,
        sr,
        16,
        2,
        Options::fast().no_seektable().overwrite(),
        &pcm_c,
    );

    let a = analyze_flac_file(&p_a).unwrap();
    let b = analyze_flac_file(&p_b).unwrap();
    let c = analyze_flac_file(&p_c).unwrap();

    let fp_a = compute_chromaprint_bytes(&a.chromaprint_pcm_11025).expect("fp A");
    let fp_b = compute_chromaprint_bytes(&b.chromaprint_pcm_11025).expect("fp B");
    let fp_c = compute_chromaprint_bytes(&c.chromaprint_pcm_11025).expect("fp C");

    assert_eq!(
        fp_a, fp_b,
        "lossless reencode/retag/rename must keep exact Chromaprint"
    );
    let w_a = decode_chromaprint_bytes(&fp_a);
    let w_b = decode_chromaprint_bytes(&fp_b);
    let w_c = decode_chromaprint_bytes(&fp_c);

    let sim_ab = chromaprint_similarity(&w_a, &w_b);
    assert!(
        (sim_ab - 1.0).abs() < 1e-9,
        "exact reencode similarity = {sim_ab}, expected 1.0"
    );

    let min_sim = CompareOptions::default().min_fp_similarity;
    let sim_ac = chromaprint_similarity(&w_a, &w_c);
    assert!(
        sim_ac >= min_sim,
        "-1 dB dithered copy similarity {sim_ac:.4} < min_fp_similarity {min_sim}"
    );

    // Tag normalization parity for NFC/NFD case + leading "The ".
    let title_a = a
        .header
        .tags
        .iter()
        .find(|(k, _)| k == "TITLE")
        .unwrap()
        .1
        .as_str();
    let title_b = b
        .header
        .tags
        .iter()
        .find(|(k, _)| k == "TITLE")
        .unwrap()
        .1
        .as_str();
    assert_eq!(normalize_tag_text(title_a), normalize_tag_text(title_b));

    let art_a = a
        .header
        .tags
        .iter()
        .find(|(k, _)| k == "ARTIST")
        .unwrap()
        .1
        .as_str();
    let art_b = b
        .header
        .tags
        .iter()
        .find(|(k, _)| k == "ARTIST")
        .unwrap()
        .1
        .as_str();
    assert_eq!(normalize_artist_text(art_a), normalize_artist_text(art_b));
}

#[test]
fn corpus_match_reencode_retag_rename() {
    let Some(c) = corpus::open("corpus_match_reencode_retag_rename", &["flac"]) else {
        return;
    };
    let dir = TempDir::new("corpus");
    c.each("corpus_match_reencode_retag_rename", |p, rel| {
        let mut reader = FlacStreamReader::open(p).unwrap();
        let hdr = reader.header().clone();
        let sr = hdr.sample_rate;
        let bits = u32::from(hdr.bits_per_sample);
        let ch = hdr.channels;
        let max_samples = (sr as usize) * 30 * usize::from(ch);
        let mut pcm = Vec::new();
        while let Some(frame) = reader.next_frame().unwrap() {
            pcm.extend_from_slice(frame);
            if pcm.len() >= max_samples {
                pcm.truncate(max_samples);
                break;
            }
        }
        if pcm.len() < (sr as usize) * 8 * usize::from(ch) {
            return;
        }
        let p_a = dir.0.join("a.flac");
        let p_b = dir.0.join("b_retagged.flac");
        let enc_ok = |out_p: &Path, opts: Options| -> bool {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                write_flac(out_p, sr, bits, ch, opts, &pcm);
            }))
            .is_ok()
        };
        if !enc_ok(&p_a, Options::fast().no_seektable().overwrite())
            || !enc_ok(
                &p_b,
                Options::best()
                    .no_seektable()
                    .overwrite()
                    .tag("TITLE", "Retagged"),
            )
        {
            return;
        }
        let a = analyze_flac_file(&p_a).unwrap();
        let b = analyze_flac_file(&p_b).unwrap();
        let Some(fp_a) = compute_chromaprint_bytes(&a.chromaprint_pcm_11025) else {
            return;
        };
        let fp_b = compute_chromaprint_bytes(&b.chromaprint_pcm_11025).unwrap();
        assert_eq!(fp_a, fp_b, "{rel}: reencode/retag changed Chromaprint");
    });
}
