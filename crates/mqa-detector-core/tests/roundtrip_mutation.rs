// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Fuzz-lite FLAC mutation & soundness tests (Proposal 5) plus pipe-encoded
//! (`total_samples == 0`) trailing ID3v1 / APEv2 / padding tests (P3 #3).

mod common;

use std::fs;
use std::io::Cursor;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use flac_codec::encode::{FlacSampleWriter, Options};
use mqa_detector_core::detectors::{analyze_flac_file, analyze_flac_file_with_identity};
use mqa_detector_core::flac::read_flac_header_only;
use mqa_detector_core::types::DetectorVerdict;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempFlac(PathBuf);
impl TempFlac {
    fn new(tag: &str) -> Self {
        let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        Self(std::env::temp_dir().join(format!("mqd_mut_{tag}_{}_{id}.flac", std::process::id())))
    }
}
impl Drop for TempFlac {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

fn encode_flac(samples: &[i32], sr: u32, bits: u32, ch: u8, total: Option<u64>) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    let opts = Options::fast().no_seektable();
    let mut w = FlacSampleWriter::new(&mut out, opts, sr, bits, ch, total).unwrap();
    w.write(samples).unwrap();
    w.finalize().unwrap();
    out.into_inner()
}

fn gen_variant(seed: u64, sr: u32, bits: u32, ch: u8, frames: usize) -> Vec<u8> {
    let mut rng = Rng(seed);
    let max = ((1i64 << (bits - 1)) - 1) as i64;
    let mut samples = Vec::with_capacity(frames * usize::from(ch));
    for _ in 0..frames * usize::from(ch) {
        let v = ((rng.next() % (max as u64)) as i64) - (max / 2);
        samples.push(v as i32);
    }
    encode_flac(&samples, sr, bits, ch, Some(samples.len() as u64))
}

#[test]
fn mutation_never_panics_integrity_sound() {
    let max_muts: usize = std::env::var("MQD_TEST_MUTATIONS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(180);

    let variants = [
        ("16_44k_st", gen_variant(0x1111, 44_100, 16, 2, 16_384)),
        ("24_48k_st", gen_variant(0x2222, 48_000, 24, 2, 8_192)),
        ("16_48k_6ch", gen_variant(0x3333, 48_000, 16, 6, 4_096)),
    ];

    let mut rng = Rng(0x5EED_407A);

    for (vname, orig_bytes) in &variants {
        let orig_tmp = TempFlac::new(&format!("orig_{vname}"));
        fs::write(&orig_tmp.0, orig_bytes).unwrap();
        let orig_analysis = analyze_flac_file(&orig_tmp.0).unwrap();
        let orig_md5 = orig_analysis.audio_md5.clone().expect("orig audio_md5");
        let orig_total = orig_analysis.header.total_samples.expect("total_samples");

        let check_mut = |label: &str, bytes: &[u8], is_truncation: bool| {
            let tmp = TempFlac::new("case");
            fs::write(&tmp.0, bytes).unwrap();

            let r_hdr = catch_unwind(AssertUnwindSafe(|| read_flac_header_only(&tmp.0)));
            assert!(
                r_hdr.is_ok(),
                "{vname}/{label}: read_flac_header_only panicked"
            );

            let r_a = catch_unwind(AssertUnwindSafe(|| analyze_flac_file(&tmp.0)));
            let a_res =
                r_a.unwrap_or_else(|_| panic!("{vname}/{label}: analyze_flac_file panicked"));

            let r_id = catch_unwind(AssertUnwindSafe(|| analyze_flac_file_with_identity(&tmp.0)));
            assert!(
                r_id.is_ok(),
                "{vname}/{label}: analyze_flac_file_with_identity panicked"
            );

            if let Ok(a) = a_res {
                let integ = a.detection("integrity_error").expect("integrity_error");
                if integ.verdict == DetectorVerdict::Negative {
                    assert_eq!(
                        a.audio_md5.as_deref(),
                        Some(orig_md5.as_str()),
                        "{vname}/{label}: integrity_error==Negative but audio_md5 changed!"
                    );
                }
                if is_truncation && a.decoded_frames < orig_total {
                    assert_eq!(
                        integ.verdict,
                        DetectorVerdict::Positive,
                        "{vname}/{label}: truncated file not flagged integrity_error==Positive"
                    );
                    for det in &a.detections {
                        if det.detector != "integrity_error" {
                            assert!(
                                det.confidence <= 0.5 + 1e-9,
                                "{vname}/{label}: detector {} confidence {} > 0.5 after truncation",
                                det.detector,
                                det.confidence
                            );
                        }
                    }
                }
            }
        };

        // 1. Metadata region truncations (sampled across 0..256) + random truncations.
        let meta_steps = (max_muts / 4).clamp(16, 64);
        for i in 0..meta_steps {
            let cut = (i * 4).min(orig_bytes.len().saturating_sub(1));
            check_mut(&format!("trunc_meta_{cut}"), &orig_bytes[..cut], true);
        }
        let rand_truncs = (max_muts / 6).clamp(8, 32);
        for i in 0..rand_truncs {
            let cut = 256 + ((rng.next() as usize) % (orig_bytes.len().saturating_sub(257).max(1)));
            check_mut(&format!("trunc_rand_{i}_{cut}"), &orig_bytes[..cut], true);
        }

        // 2. Single-byte XOR flips.
        let flips = (max_muts / 3).clamp(16, 64);
        for i in 0..flips {
            let mut m = orig_bytes.clone();
            let pos = (rng.next() as usize) % m.len();
            let mask = 1u8 + ((rng.next() % 255) as u8);
            m[pos] ^= mask;
            check_mut(&format!("flip_{i}_at_{pos}"), &m, false);
        }

        // 3. Zeroed 512-byte windows.
        for i in 0..8usize {
            let mut m = orig_bytes.clone();
            let span = 512.min(m.len());
            let start = (rng.next() as usize) % (m.len() - span + 1);
            for b in &mut m[start..start + span] {
                *b = 0;
            }
            check_mut(&format!("zero512_{i}_at_{start}"), &m, false);
        }

        // 4. Splice-duplicate a 2 KiB region.
        for i in 0..4usize {
            let mut m = orig_bytes.clone();
            let span = 2048.min(m.len());
            let start = (rng.next() as usize) % (m.len() - span + 1);
            let chunk = m[start..start + span].to_vec();
            let ins = (rng.next() as usize) % (m.len() + 1);
            m.splice(ins..ins, chunk);
            check_mut(&format!("dup2k_{i}"), &m, false);
        }

        // 5. Bogus ID3v2 prefixes (syncsafe size beyond EOF, and footer flag set).
        let mut bogus1 = vec![b'I', b'D', b'3', 4, 0, 0, 0x7F, 0x7F, 0x7F, 0x7F];
        bogus1.extend_from_slice(orig_bytes);
        check_mut("bogus_id3_huge", &bogus1, false);

        let mut bogus2 = vec![b'I', b'D', b'3', 4, 0, 0x10, 0, 0, 0, 16];
        bogus2.extend_from_slice(&[0u8; 8]); // truncated before footer
        check_mut("bogus_id3_footer_trunc", &bogus2, false);
    }
}

#[test]
fn corpus_truncated_prefix_flagged() {
    let Some(c) = common::corpus::open("corpus_truncated_prefix_flagged", &["flac"]) else {
        return;
    };
    c.each("corpus_truncated_prefix_flagged", |p, rel| {
        let meta = fs::metadata(p).unwrap();
        let cap = (meta.len().min(8 << 20) as f64 * 0.6) as usize;
        if cap < 512 {
            return;
        }
        let full = fs::read(p).unwrap();
        let prefix = &full[..cap.min(full.len())];
        let tmp = TempFlac::new("corpus_trunc");
        fs::write(&tmp.0, prefix).unwrap();

        let a = analyze_flac_file(&tmp.0).unwrap_or_else(|e| panic!("{rel}: {e}"));
        let integ = a.detection("integrity_error").unwrap();
        assert_eq!(
            integ.verdict,
            DetectorVerdict::Positive,
            "{rel}: truncated 60% prefix must be flagged integrity_error==Positive"
        );
        let expected = a.header.total_samples.unwrap_or(u64::MAX);
        assert!(
            a.decode_error.is_some() || a.decoded_frames < expected,
            "{rel}: expected decode_error or decoded_frames < total"
        );
    });
}

#[test]
fn pipe_encoded_total_samples_zero_trailing_id3v1_and_padding() {
    // Build a valid FLAC stream, then zero out STREAMINFO total_samples (bytes 21..26) and MD5
    // (bytes 26..42) to simulate a pipe-encoded stream (`ffmpeg ... -f flac -`).
    let mut rng = Rng(0x919E_0001);
    let frames = 8_192usize;
    let samples: Vec<i32> = (0..frames * 2)
        .map(|_| ((rng.next() % 30_000) as i32) - 15_000)
        .collect();
    let mut pipe_flac = encode_flac(&samples, 44_100, 16, 2, Some(samples.len() as u64));
    assert_eq!(&pipe_flac[0..4], b"fLaC");
    // STREAMINFO body starts at byte 8:
    // bytes 8..18: blocksize/framesize; bytes 18..26: 20b sr | 3b ch-1 | 5b bps-1 | 36b total_samples
    // total_samples occupies low 4 bits of byte 21 and all of bytes 22..26.
    pipe_flac[21] &= 0xF0;
    for b in &mut pipe_flac[22..26] {
        *b = 0;
    }
    // Zero STREAMINFO MD5 (bytes 26..42) as pipe encoders do.
    for b in &mut pipe_flac[26..42] {
        *b = 0;
    }

    // 1. Clean pipe-encoded FLAC (no trailer): length_unverifiable=true, Inconclusive (not Positive).
    let tmp_clean = TempFlac::new("pipe_clean");
    fs::write(&tmp_clean.0, &pipe_flac).unwrap();
    let a_clean = analyze_flac_file(&tmp_clean.0).unwrap();
    assert!(a_clean.header.total_samples.is_none());
    let integ_clean = a_clean.detection("integrity_error").unwrap();
    assert_eq!(integ_clean.verdict, DetectorVerdict::Inconclusive);
    assert_eq!(integ_clean.detail["length_unverifiable"], true);
    assert!(a_clean.decode_error.is_none());

    // 2. Pipe-encoded FLAC + appended 128-byte ID3v1 tag + 16 zero padding bytes:
    //    Must NOT be graded Positive (corrupt / F); must clear decode_error and stay Inconclusive.
    let mut with_id3v1 = pipe_flac.clone();
    let mut id3v1 = [0u8; 128];
    id3v1[0..3].copy_from_slice(b"TAG");
    id3v1[3..8].copy_from_slice(b"Title");
    with_id3v1.extend_from_slice(&id3v1);
    with_id3v1.extend_from_slice(&[0u8; 16]);
    let tmp_id3 = TempFlac::new("pipe_id3v1");
    fs::write(&tmp_id3.0, &with_id3v1).unwrap();
    let a_id3 = analyze_flac_file(&tmp_id3.0).unwrap();
    let integ_id3 = a_id3.detection("integrity_error").unwrap();
    assert_eq!(
        integ_id3.verdict,
        DetectorVerdict::Inconclusive,
        "trailing ID3v1 + zero padding on total_samples==0 must not grade corrupt: {:?}",
        integ_id3.detail
    );
    assert_eq!(integ_id3.detail["length_unverifiable"], true);
    assert_eq!(integ_id3.detail["trailing_benign_bytes"], 144);
    assert_eq!(a_id3.audio_md5, a_clean.audio_md5);

    // 3. Pipe-encoded FLAC + genuinely corrupt random trailing garbage (non-tag, non-zero):
    //    MUST still fail integrity as Positive!
    let mut with_garbage = pipe_flac.clone();
    with_garbage.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE, 0xBA, 0xBE]);
    let tmp_bad = TempFlac::new("pipe_garbage");
    fs::write(&tmp_bad.0, &with_garbage).unwrap();
    let a_bad = analyze_flac_file(&tmp_bad.0).unwrap();
    assert_eq!(
        a_bad.detection("integrity_error").unwrap().verdict,
        DetectorVerdict::Positive
    );
}
