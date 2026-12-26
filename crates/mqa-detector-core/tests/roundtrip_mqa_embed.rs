// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Comprehensive MQA signal embedding matrix, FLAC round-trip, and metamorphic tests
//! (Proposals 2 & 3 from roundtrip-mqa_detector.md).

mod common;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use flac_codec::encode::{FlacSampleWriter, Options};
use mqa_detector_core::detectors::analyze_flac_file;
use mqa_detector_core::detectors::mqa::{MQA_SYNC_WORD, MqaSignalDetector, decode_mqa_orig_rate};
use mqa_detector_core::flac::FlacStreamReader;
use mqa_detector_core::types::{DetectorVerdict, FlacHeaderInfo};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempFlac(PathBuf);
impl TempFlac {
    fn new(tag: &str) -> Self {
        let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        Self(std::env::temp_dir().join(format!("mqd_mqa_{tag}_{}_{id}.flac", std::process::id())))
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

/// Build an MQA_identifier-compatible 64-bit post-sync word.
fn encode_mqa_post_bits(rate_exp: u8, is_48k_family: bool, studio: bool) -> u64 {
    let mut w = 0u64;
    let b2 = u64::from(rate_exp & 1);
    let b3 = u64::from((rate_exp >> 1) & 1);
    let b4 = u64::from((rate_exp >> 2) & 1);
    let b5 = u64::from(is_48k_family);
    w |= b2 << (63 - 2);
    w |= b3 << (63 - 3);
    w |= b4 << (63 - 4);
    w |= b5 << (63 - 5);
    let prov: u64 = if studio { 0b01011 } else { 0b00101 };
    w |= (prov & 0x1F) << (63 - 32);
    w
}

fn embed_mqa_at(
    interleaved: &mut [i32],
    frame_offset: usize,
    plane: usize,
    post_word: Option<u64>,
) {
    let total_frames = interleaved.len() / 2;
    let bit_mask = 1i32 << plane;
    for i in 0..36usize {
        let f = frame_offset + i;
        if f >= total_frames {
            break;
        }
        let target = ((MQA_SYNC_WORD >> (35 - i)) & 1) as i32;
        let l = interleaved[f * 2];
        let r = interleaved[f * 2 + 1];
        if (((l ^ r) >> plane) & 1) != target {
            interleaved[f * 2 + 1] = r ^ bit_mask;
        }
    }
    if let Some(post) = post_word {
        for i in 0..64usize {
            let f = frame_offset + 36 + i;
            if f >= total_frames {
                break;
            }
            let target = ((post >> (63 - i)) & 1) as i32;
            let l = interleaved[f * 2];
            let r = interleaved[f * 2 + 1];
            if (((l ^ r) >> plane) & 1) != target {
                interleaved[f * 2 + 1] = r ^ bit_mask;
            }
        }
    }
}

fn gen_stereo_noise(seed: u64, frames: usize, bits: u32) -> Vec<i32> {
    let mut rng = Rng(seed | 1);
    let half = (1i64 << (bits - 1)) - 1;
    let mut out = Vec::with_capacity(frames * 2);
    for _ in 0..frames * 2 {
        let r = (rng.next() % (half as u64).max(1)) as i64 - (half / 2);
        out.push(r as i32);
    }
    out
}

fn plane_count_for(bits: u16) -> usize {
    if bits <= 16 {
        4
    } else {
        12usize.min(usize::from(bits))
    }
}

fn write_temp_flac(
    path: &std::path::Path,
    samples: &[i32],
    sr: u32,
    bits: u32,
    ch: u8,
) -> Result<(), String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let opts = Options::fast().no_seektable().overwrite();
        let mut w = FlacSampleWriter::create(path, opts, sr, bits, ch, Some(samples.len() as u64))
            .map_err(|e| format!("{e:?}"))?;
        w.write(samples).map_err(|e| format!("{e:?}"))?;
        w.finalize().map_err(|e| format!("{e:?}"))?;
        Ok(())
    }))
    .unwrap_or_else(|_| Err("flac-codec encoder panicked".to_string()))
}

#[test]
fn mqa_embed_matrix_detector() {
    let frames = 5_000usize;
    let mut case_idx = 0u64;

    for &bits in &[16u16, 20, 24] {
        let pcount = plane_count_for(bits);
        let canonical = usize::from(bits.saturating_sub(16)).min(pcount - 1);
        for &sr in &[44_100u32, 48_000] {
            let is_48k = sr == 48_000;
            for plane in 0..pcount {
                // Sweep rate_exp 0..=4 and studio {false, true} deterministically across offsets.
                for rate_exp in 0u8..=4 {
                    for studio in [false, true] {
                        case_idx += 1;
                        let post = encode_mqa_post_bits(rate_exp, is_48k, studio);
                        let off1 = match case_idx % 3 {
                            0 => 100,
                            1 => 4090, // straddles default 4096 block boundary
                            _ => 1_234,
                        };
                        let off2 = off1 + 250;

                        let mut pcm =
                            gen_stereo_noise(0xA11A_0000 ^ case_idx, frames, u32::from(bits));
                        embed_mqa_at(&mut pcm, off1, plane, Some(post));
                        embed_mqa_at(&mut pcm, off2, plane, Some(post));

                        let mut det = MqaSignalDetector::new(sr, bits);
                        // Feed in 4096-frame blocks to test block-straddling shift register.
                        for chunk in pcm.chunks(4096 * 2) {
                            det.push_stereo_i32(chunk);
                        }
                        let hdr = FlacHeaderInfo {
                            channels: 2,
                            sample_rate: sr,
                            bits_per_sample: bits,
                            ..Default::default()
                        };
                        let (sig, _) = det.finalize(&hdr, false);
                        assert_eq!(
                            sig.verdict,
                            DetectorVerdict::Positive,
                            "bits={bits} sr={sr} plane={plane} exp={rate_exp} studio={studio}"
                        );
                        assert_eq!(sig.detail["sync_hits"], 2);
                        assert_eq!(sig.detail["bit_plane"], plane);
                        assert_eq!(sig.detail["first_hit_sample"], off1);
                        assert_eq!(sig.detail["mqa_studio"], studio);
                        assert_eq!(sig.detail["post_sync_hex"], format!("{post:016x}"));

                        let base = if is_48k { 48_000u32 } else { 44_100u32 };
                        let expected_orig = base
                            .checked_shl(u32::from(rate_exp))
                            .filter(|&r| r >= sr && r <= 768_000);
                        assert_eq!(
                            decode_mqa_orig_rate(post, sr),
                            expected_orig,
                            "decode_mqa_orig_rate mismatch"
                        );
                        match expected_orig {
                            Some(r) => assert_eq!(sig.detail["original_sample_rate_hz"], r),
                            None => assert!(sig.detail["original_sample_rate_hz"].is_null()),
                        }
                    }
                }

                // Single hit => Inconclusive (confidence 0.65 canonical, 0.45 non-canonical).
                let mut pcm1 =
                    gen_stereo_noise(0xB22B_0000 ^ (plane as u64), frames, u32::from(bits));
                let post = encode_mqa_post_bits(2, is_48k, true);
                embed_mqa_at(&mut pcm1, 200, plane, Some(post));
                let mut det1 = MqaSignalDetector::new(sr, bits);
                det1.push_stereo_i32(&pcm1);
                let hdr = FlacHeaderInfo {
                    channels: 2,
                    sample_rate: sr,
                    bits_per_sample: bits,
                    ..Default::default()
                };
                let (sig1, _) = det1.finalize(&hdr, false);
                assert_eq!(sig1.verdict, DetectorVerdict::Inconclusive);
                let expected_conf = if plane == canonical { 0.65 } else { 0.45 };
                assert!(
                    (sig1.confidence - expected_conf).abs() < 1e-6,
                    "single-hit conf {} != {expected_conf} (bits={bits} plane={plane})",
                    sig1.confidence
                );
            }
        }
    }

    // Incomplete post-sync word near end of stream (`len - 60`): post_sync_hex must be null.
    let mut pcm_short = gen_stereo_noise(0xC33C, 400, 24);
    let post = encode_mqa_post_bits(2, true, true);
    embed_mqa_at(&mut pcm_short, 400 - 60, 8, Some(post));
    let mut det_short = MqaSignalDetector::new(48_000, 24);
    det_short.push_stereo_i32(&pcm_short);
    let hdr = FlacHeaderInfo {
        channels: 2,
        sample_rate: 48_000,
        bits_per_sample: 24,
        ..Default::default()
    };
    let (sig_short, _) = det_short.finalize(&hdr, false);
    assert_eq!(sig_short.verdict, DetectorVerdict::Inconclusive);
    assert!(
        sig_short.detail["post_sync_hex"].is_null(),
        "incomplete post-sync must yield null post_sync_hex, got {:?}",
        sig_short.detail["post_sync_hex"]
    );
}

#[test]
fn mqa_embed_flac_roundtrip() {
    // 12-case subset through flac-codec encode -> analyze_flac_file across frame boundaries.
    let cases: [(u16, u32, usize, u8, bool); 12] = [
        (16, 44_100, 0, 1, false),
        (16, 44_100, 0, 3, true),
        (16, 48_000, 0, 2, true),
        (16, 48_000, 2, 1, false),
        (20, 44_100, 4, 2, true),
        (20, 48_000, 4, 3, false),
        (20, 48_000, 0, 1, true),
        (24, 44_100, 8, 3, true),
        (24, 44_100, 8, 2, false),
        (24, 48_000, 8, 2, true),
        (24, 48_000, 8, 4, true),
        (24, 48_000, 3, 1, false),
    ];

    for (idx, &(bits, sr, plane, rate_exp, studio)) in cases.iter().enumerate() {
        let frames = 8_192usize;
        let mut pcm = gen_stereo_noise(0xF1AC_0000 ^ (idx as u64), frames, u32::from(bits));
        let post = encode_mqa_post_bits(rate_exp, sr == 48_000, studio);
        embed_mqa_at(&mut pcm, 4088, plane, Some(post)); // straddles 4096 FLAC frame boundary
        embed_mqa_at(&mut pcm, 5200, plane, Some(post));

        let tmp = TempFlac::new(&format!("rt_{idx}"));
        write_temp_flac(&tmp.0, &pcm, sr, u32::from(bits), 2).expect("write MQA FLAC");

        let analysis = analyze_flac_file(&tmp.0).expect("analyze MQA FLAC");
        let sig = analysis.detection("mqa_signal").expect("mqa_signal");
        assert_eq!(sig.verdict, DetectorVerdict::Positive, "case {idx}");
        assert_eq!(sig.detail["bit_plane"], plane, "case {idx}");
        assert_eq!(sig.detail["sync_hits"], 2, "case {idx}");
        assert_eq!(sig.detail["first_hit_sample"], 4088, "case {idx}");
        assert_eq!(sig.detail["mqa_studio"], studio, "case {idx}");
        assert_eq!(sig.detail["post_sync_hex"], format!("{post:016x}"));
    }
}

#[test]
fn mqa_metamorphic_transforms() {
    let sr = 48_000u32;
    let bits = 24u16;
    let plane = 8usize;
    let frames = 6_000usize;
    let post = encode_mqa_post_bits(2, true, true);

    let mut base = gen_stereo_noise(0x7A7A_1234, frames, u32::from(bits));
    for off in [300usize, 1100, 1900, 2700, 3500, 4300] {
        embed_mqa_at(&mut base, off, plane, Some(post));
    }

    let run_det =
        |pcm: &[i32], s_rate: u32, bps: u16| -> mqa_detector_core::types::DetectionRecord {
            let mut d = MqaSignalDetector::new(s_rate, bps);
            d.push_stereo_i32(pcm);
            let hdr = FlacHeaderInfo {
                channels: 2,
                sample_rate: s_rate,
                bits_per_sample: bps,
                ..Default::default()
            };
            d.finalize(&hdr, false).0
        };

    let base_rec = run_det(&base, sr, bits);
    assert_eq!(base_rec.verdict, DetectorVerdict::Positive);

    // 1. Swap L/R -> identical detail (XOR is symmetric).
    let mut swapped = base.clone();
    for pair in swapped.as_chunks_mut::<2>().0 {
        pair.swap(0, 1);
    }
    assert_eq!(run_det(&swapped, sr, bits).detail, base_rec.detail);

    // 2. XOR the same random mask into both L and R -> identical (L ^ R preserved).
    let mut rng = Rng(0xDEAD_BEEF);
    let mut xored = base.clone();
    for pair in xored.as_chunks_mut::<2>().0 {
        let m = (rng.next() & 0x00FF_FFFF) as i32;
        pair[0] ^= m;
        pair[1] ^= m;
    }
    assert_eq!(run_det(&xored, sr, bits).detail, base_rec.detail);

    // 3. XOR R's plane p with xorshift bits -> sync destroyed.
    let mut corrupted = base.clone();
    for pair in corrupted.as_chunks_mut::<2>().0 {
        if (rng.next() & 1) == 1 {
            pair[1] ^= 1i32 << plane;
        }
    }
    let corr_rec = run_det(&corrupted, sr, bits);
    assert!(
        corr_rec.verdict != DetectorVerdict::Positive || corr_rec.detail["bit_plane"] != plane,
        "corrupting plane {plane} should destroy sync"
    );

    // 4. Add uniform noise of amplitude >= 2^(p+1) to R -> not Positive.
    let mut noisy = base.clone();
    let amp = 1i32 << (plane + 2);
    for pair in noisy.as_chunks_mut::<2>().0 {
        let n = ((rng.next() % (2 * amp as u64)) as i32) - amp;
        pair[1] = pair[1].saturating_add(n);
    }
    assert_ne!(run_det(&noisy, sr, bits).verdict, DetectorVerdict::Positive);

    // 5. Add +-1 LSB TPDF dither to 24-bit plane-8 embed -> still Positive (carries rarely reach bit 8).
    let mut dithered = base.clone();
    for s in &mut dithered {
        let d = ((rng.next() & 1) as i32) - ((rng.next() & 1) as i32); // {-1, 0, +1}
        *s = s.saturating_add(d);
    }
    assert_eq!(
        run_det(&dithered, sr, bits).verdict,
        DetectorVerdict::Positive,
        "+-1 LSB TPDF dither on 24-bit plane-8 should preserve detection"
    );

    // 6. Pad 16 -> 24 (<< 8): plane 0 moves to plane 8.
    let mut pcm16 = gen_stereo_noise(0x1616_2424, frames, 16);
    let post16 = encode_mqa_post_bits(1, false, false);
    embed_mqa_at(&mut pcm16, 400, 0, Some(post16));
    embed_mqa_at(&mut pcm16, 1800, 0, Some(post16));
    let padded24: Vec<i32> = pcm16.iter().map(|&s| s << 8).collect();
    let pad_rec = run_det(&padded24, 44_100, 24);
    assert_eq!(pad_rec.verdict, DetectorVerdict::Positive);
    assert_eq!(pad_rec.detail["bit_plane"], 8);

    // 7. Truncate 24 -> 16 (>> 8), plane 8 -> Positive at plane 0 (MQA-CD folding).
    let trunc16: Vec<i32> = base.iter().map(|&s| s >> 8).collect();
    let tr_rec = run_det(&trunc16, sr, 16);
    assert_eq!(tr_rec.verdict, DetectorVerdict::Positive);
    assert_eq!(tr_rec.detail["bit_plane"], 0);

    // 8. Promote 2 -> 6 channels -> Negative with channels == 6 (via FLAC round-trip).
    let mut pcm6 = Vec::with_capacity(frames * 6);
    for pair in base.as_chunks::<2>().0 {
        pcm6.extend_from_slice(&[pair[0], pair[1], 0, 0, 0, 0]);
    }
    let tmp6 = TempFlac::new("meta_6ch");
    write_temp_flac(&tmp6.0, &pcm6, sr, 24, 6).unwrap();
    let a6 = analyze_flac_file(&tmp6.0).unwrap();
    let s6 = a6.detection("mqa_signal").unwrap();
    assert_eq!(s6.verdict, DetectorVerdict::Negative);
    assert_eq!(s6.detail["channels"], 6);

    // 9. Same PCM tagged as 96 kHz -> Negative, scanned == false.
    let rec96 = run_det(&base, 96_000, bits);
    assert_eq!(rec96.verdict, DetectorVerdict::Negative);
    assert_eq!(rec96.detail["scanned"], false);

    // 10. Random even-length chunk splits -> identical record.
    let mut det_chunked = MqaSignalDetector::new(sr, bits);
    let mut pos = 0usize;
    while pos < base.len() {
        let pairs = (1 + (rng.next() % 512)) as usize;
        let take = (pairs * 2).min(base.len() - pos);
        det_chunked.push_stereo_i32(&base[pos..pos + take]);
        pos += take;
    }
    let hdr = FlacHeaderInfo {
        channels: 2,
        sample_rate: sr,
        bits_per_sample: bits,
        ..Default::default()
    };
    let chunk_rec = det_chunked.finalize(&hdr, false).0;
    assert_eq!(chunk_rec, base_rec);
}

#[test]
fn corpus_mqa_embed_on_real_carrier() {
    let Some(c) = common::corpus::open("corpus_mqa_embed_on_real_carrier", &["flac"]) else {
        return;
    };
    c.each("corpus_mqa_embed_on_real_carrier", |p, rel| {
        let orig = analyze_flac_file(p).unwrap_or_else(|e| panic!("{rel}: {e}"));
        if orig.header.channels != 2 || !matches!(orig.header.sample_rate, 44_100 | 48_000) {
            return;
        }
        if orig
            .detection("mqa_signal")
            .is_some_and(|d| d.verdict == DetectorVerdict::Positive)
        {
            return;
        }
        let sr = orig.header.sample_rate;
        let bits = orig.header.bits_per_sample;
        let max_frames = (sr as usize) * 20;
        let mut reader = FlacStreamReader::open(p).unwrap();
        let mut pcm = Vec::new();
        while let Some(frame) = reader.next_frame().unwrap() {
            pcm.extend_from_slice(frame);
            if pcm.len() >= max_frames * 2 {
                pcm.truncate(max_frames * 2);
                break;
            }
        }
        if pcm.len() < 4096 * 2 {
            return;
        }
        let plane = usize::from(bits.saturating_sub(16)).min(plane_count_for(bits) - 1);
        let post = encode_mqa_post_bits(2, sr == 48_000, true);
        embed_mqa_at(&mut pcm, 500, plane, Some(post));
        embed_mqa_at(&mut pcm, 3_000, plane, Some(post));

        let tmp = TempFlac::new("real_carrier");
        if write_temp_flac(&tmp.0, &pcm, sr, u32::from(bits), 2).is_err() {
            return; // third-party flac-codec encoder reject
        }
        let analyzed = analyze_flac_file(&tmp.0).unwrap();
        let sig = analyzed.detection("mqa_signal").unwrap();
        assert_eq!(sig.verdict, DetectorVerdict::Positive, "{rel}");
        assert_eq!(sig.detail["bit_plane"], plane, "{rel}");
        assert_eq!(sig.detail["mqa_studio"], true, "{rel}");
    });
}
