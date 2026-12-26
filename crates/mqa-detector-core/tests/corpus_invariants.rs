// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Opt-in real-audio corpus tests for `mqa-detector-core` (Proposals 1, 4, and 7).
//!
//! Skips cleanly and passes when `MQD_TEST_CORPUS` is unset.

mod common;

use std::fs::{self, File};
use std::io::BufReader;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use flac_codec::decode::FlacSampleReader;
use flac_codec::encode::{FlacSampleWriter, Options};
use mqa_detector_core::detectors::{analyze_flac_file, analyze_flac_file_with_identity};
use mqa_detector_core::flac::{FlacStreamReader, skip_id3v2_prefix};
use mqa_detector_core::hash::compute_file_identity;
use mqa_detector_core::types::{DetectorVerdict, TrackAnalysis};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempFlac(PathBuf);
impl TempFlac {
    fn new(tag: &str) -> Self {
        let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        Self(std::env::temp_dir().join(format!("mqd_corp_{tag}_{}_{id}.flac", std::process::id())))
    }
}
impl Drop for TempFlac {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn plane_count_for(bits: u16) -> usize {
    if bits <= 16 {
        4
    } else {
        12usize.min(usize::from(bits))
    }
}

#[test]
fn corpus_real_flac_invariants() {
    let Some(c) = common::corpus::open("corpus_real_flac_invariants", &["flac", "wav"]) else {
        return;
    };
    c.each("corpus_real_flac_invariants", |p, rel| {
        if p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("wav"))
        {
            assert!(
                analyze_flac_file(p).is_err(),
                "{rel}: WAV file must be rejected by analyze_flac_file"
            );
            return;
        }

        let before = compute_file_identity(p).unwrap();
        let a1 = analyze_flac_file(p).unwrap_or_else(|e| panic!("{rel}: {e}"));
        let a2 = analyze_flac_file(p).unwrap();
        let v1 = serde_json::to_value(&a1).unwrap();
        let v2 = serde_json::to_value(&a2).unwrap();
        assert_eq!(v1, v2, "{rel}: non-deterministic analysis");

        let (id, a3) = analyze_flac_file_with_identity(p).unwrap();
        assert_eq!(
            v1,
            serde_json::to_value(&a3).unwrap(),
            "{rel}: analyze_flac_file != analyze_flac_file_with_identity"
        );
        assert_eq!(id.size, before.size);
        assert_eq!(id.mtime, before.mtime);
        assert_eq!(id.file_sha256, before.file_sha256);
        assert_eq!(id.head_hash, before.head_hash);

        // Hard safety rule: audio file must remain strictly untouched.
        let after = compute_file_identity(p).unwrap();
        assert_eq!(
            after.file_sha256, before.file_sha256,
            "{rel}: file modified!"
        );
        assert_eq!(after.size, before.size);
        assert_eq!(after.mtime, before.mtime);

        // Serde round-trip.
        let rt: TrackAnalysis = serde_json::from_value(v1.clone()).unwrap();
        assert_eq!(serde_json::to_value(&rt).unwrap(), v1, "{rel}: serde drift");

        // Integrity consistency.
        let integ = a1.detection("integrity_error").expect("integrity_error");
        if a1.md5_matches == Some(false) || a1.decode_error.is_some() {
            assert_eq!(integ.verdict, DetectorVerdict::Positive, "{rel}");
        }
        if integ.verdict == DetectorVerdict::Negative {
            if let Some(exp) = a1.header.total_samples {
                assert_eq!(a1.decoded_frames, exp, "{rel}");
            }
        }

        // MQA structural invariants.
        let mqa = a1.detection("mqa_signal").expect("mqa_signal");
        if mqa.verdict == DetectorVerdict::Positive {
            assert_eq!(a1.header.channels, 2, "{rel}");
            assert!(matches!(a1.header.sample_rate, 44_100 | 48_000), "{rel}");
            assert!(
                mqa.detail["sync_hits"].as_u64().unwrap_or(0) >= 2,
                "{rel}: positive MQA with < 2 hits"
            );
            let plane = mqa.detail["bit_plane"].as_u64().unwrap() as usize;
            assert!(plane < plane_count_for(a1.header.bits_per_sample), "{rel}");
            if let Some(orig_sr) = mqa.detail["original_sample_rate_hz"].as_u64() {
                assert!(orig_sr <= 768_000, "{rel}: orig_sr={orig_sr}");
            }
            if c.label(rel).is_none()
                && a1
                    .detection("mqa_tag")
                    .is_none_or(|d| d.verdict != DetectorVerdict::Positive)
            {
                common::corpus::note(&format!(
                    "corpus_real_flac_invariants: untagged MQA signal positive on {rel}"
                ));
            }
        }
        if a1.header.channels != 2 {
            assert_eq!(mqa.verdict, DetectorVerdict::Negative, "{rel}");
        } else if !matches!(a1.header.sample_rate, 44_100 | 48_000) {
            assert_eq!(mqa.detail["scanned"], false, "{rel}");
        }

        match c.label(rel) {
            Some("non-mqa") => assert_ne!(mqa.verdict, DetectorVerdict::Positive, "{rel}"),
            Some("mqa") => assert_eq!(mqa.verdict, DetectorVerdict::Positive, "{rel}"),
            _ => {}
        }
    });
}

#[test]
fn corpus_decoder_differential() {
    let Some(c) = common::corpus::open("corpus_decoder_differential", &["flac"]) else {
        return;
    };
    let max_secs: u64 = std::env::var("MQD_TEST_MAX_SECONDS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);

    c.each("corpus_decoder_differential", |p, rel| {
        let mut f_ref = File::open(p).unwrap();
        let skipped = skip_id3v2_prefix(&mut f_ref).unwrap();
        if skipped > 0 {
            // Re-open with ID3v2 prefix stripped via stream position.
        }
        let Ok(mut ref_reader) = FlacSampleReader::new(BufReader::new(f_ref)) else {
            return;
        };
        let mut our_reader = FlacStreamReader::open(p).unwrap();
        let ch = usize::from(our_reader.header().channels);
        let sr = u64::from(our_reader.header().sample_rate);
        let max_samples = if max_secs > 0 {
            Some((max_secs * sr) as usize * ch)
        } else {
            None
        };

        let mut compared = 0usize;
        let mut ref_buf = Vec::new();
        let mut ref_skipped = false;
        while let Some(ours) = our_reader.next_frame().unwrap() {
            let take = match max_samples {
                Some(lim) => ours.len().min(lim.saturating_sub(compared)),
                None => ours.len(),
            };
            if take == 0 {
                break;
            }
            ref_buf.clear();
            ref_buf.resize(take, 0i32);
            let mut filled = 0usize;
            while filled < take {
                match ref_reader.read(&mut ref_buf[filled..take]) {
                    Ok(0) => panic!("{rel}: reference decoder EOF early at sample {compared}"),
                    Ok(n) => filled += n,
                    Err(e) => {
                        // Third-party `flac-codec` can reject valid non-subset/partition-order
                        // frames. Only tolerate a reference-decoder error when our own decoder
                        // cleanly verifies the file's STREAMINFO MD5.
                        let verified = analyze_flac_file(p).ok().is_some_and(|a| {
                            matches!(
                                (a.header.streaminfo_md5.as_deref(), a.audio_md5.as_deref()),
                                (Some(s), Some(d)) if s.eq_ignore_ascii_case(d)
                            )
                        });
                        if verified {
                            common::corpus::note(&format!(
                                "corpus_decoder_differential: {rel}: flac-codec rejected MD5-verified FLAC ({e:?}); skipping ref comparison"
                            ));
                            ref_skipped = true;
                            break;
                        }
                        panic!("{rel}: reference decoder error on unverified FLAC: {e:?}");
                    }
                }
            }
            if ref_skipped {
                break;
            }
            assert_eq!(
                &ours[..take],
                &ref_buf[..take],
                "{rel}: sample mismatch starting around sample {compared}"
            );
            compared += take;
            if max_samples.is_some_and(|lim| compared >= lim) {
                break;
            }
        }
    });
}

#[test]
fn corpus_lossless_reencode_preserves_analysis() {
    let Some(c) = common::corpus::open("corpus_lossless_reencode_preserves_analysis", &["flac"])
    else {
        return;
    };
    // Detectors that read tags, vendor string, or sibling files (excluded from PCM-only parity).
    let excluded = [
        "encoder_provenance",
        "mqa_tag",
        "lossy_origin",
        "accuraterip",
        "matrix_surround",
        "atmos_downmix",
        "dsd_ultrasonic",
    ];

    c.each("corpus_lossless_reencode_preserves_analysis", |p, rel| {
        let mut reader = FlacStreamReader::open(p).unwrap();
        let hdr = reader.header().clone();
        let ch = hdr.channels;
        let sr = hdr.sample_rate;
        let bits = u32::from(hdr.bits_per_sample);
        let max_samples = (sr as usize) * 60 * usize::from(ch);
        let mut pcm = Vec::new();
        while let Some(frame) = reader.next_frame().unwrap() {
            pcm.extend_from_slice(frame);
            if pcm.len() >= max_samples {
                pcm.truncate(max_samples);
                break;
            }
        }
        if pcm.is_empty() {
            return;
        }

        let tmp_a = TempFlac::new("reenc_a");
        let tmp_b = TempFlac::new("reenc_b");

        let enc_ok = |path: &std::path::Path, opts: Options| -> bool {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut w =
                    FlacSampleWriter::create(path, opts, sr, bits, ch, Some(pcm.len() as u64))
                        .ok()?;
                w.write(&pcm).ok()?;
                w.finalize().ok()?;
                Some(())
            }))
            .ok()
            .flatten()
            .is_some()
        };

        let opts_a = Options::default().no_seektable().overwrite();
        let mut opts_b = Options::best()
            .block_size(1152)
            .unwrap()
            .mid_side(false)
            .no_seektable()
            .overwrite();
        for (k, v) in &hdr.tags {
            opts_b = opts_b.tag(k, v);
        }

        if !enc_ok(&tmp_a.0, opts_a) || !enc_ok(&tmp_b.0, opts_b) {
            return;
        }

        let a = analyze_flac_file(&tmp_a.0).unwrap();
        let b = analyze_flac_file(&tmp_b.0).unwrap();
        assert_eq!(a.audio_md5, b.audio_md5, "{rel}: audio_md5 mismatch");
        assert_eq!(a.metrics.len(), b.metrics.len(), "{rel}: metrics count");
        for (k, &va) in &a.metrics {
            let vb = b.metrics[k];
            assert!(
                (va.is_nan() && vb.is_nan()) || va.to_bits() == vb.to_bits(),
                "{rel}: metric '{k}' diverged: {va} vs {vb}"
            );
        }
        let ma = a.detection("mqa_signal").unwrap();
        let mb = b.detection("mqa_signal").unwrap();
        for field in [
            "sync_hits",
            "bit_plane",
            "first_hit_sample",
            "post_sync_hex",
        ] {
            assert_eq!(ma.detail[field], mb.detail[field], "{rel}: mqa {field}");
        }
        for da in &a.detections {
            if excluded.contains(&da.detector.as_str()) {
                continue;
            }
            let db = b.detection(&da.detector).unwrap();
            assert_eq!(
                da.verdict, db.verdict,
                "{rel}: signal detector '{}' verdict diverged",
                da.detector
            );
        }
    });
}
