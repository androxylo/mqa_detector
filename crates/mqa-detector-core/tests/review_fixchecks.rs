// Review (stage 3) fix checks: exercise prior Code Review 2 items marked FIXED (should pass).

use std::collections::BTreeMap;
use std::f64::consts::PI;
use std::io::Cursor;
use std::path::PathBuf;

use flac_codec::encode::{FlacSampleWriter, Options};
use mqa_detector_core::detectors::dynamics::DynamicsAnalyzer;
use mqa_detector_core::detectors::{analyze_flac_file, analyze_flac_file_with_identity};
use mqa_detector_core::hash::compute_file_identity;
use mqa_detector_core::scoring::{ScoringInput, ScoringWeights, score_track};
use mqa_detector_core::types::DetectorVerdict;

struct Rng(u64);
impl Rng {
    fn uni(&mut self) -> f64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        ((x >> 11) as f64) / ((1u64 << 53) as f64) - 0.5
    }
}

fn encode(samples: &[i32], rate: u32, bits: u32, ch: u8) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    let mut w = FlacSampleWriter::new(
        &mut out,
        Options::default(),
        rate,
        bits,
        ch,
        Some(samples.len() as u64),
    )
    .unwrap();
    w.write(samples).unwrap();
    w.finalize().unwrap();
    out.into_inner()
}

struct TempFile(PathBuf);
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
fn temp(name: &str, bytes: &[u8]) -> TempFile {
    let p = std::env::temp_dir().join(format!("review_mqd_fix_{}_{name}.flac", std::process::id()));
    std::fs::write(&p, bytes).unwrap();
    TempFile(p)
}

/// CR2 M1: true peak must be unbiased; a fs/4 sine sampled at +-45 deg has sample peak
/// A/sqrt(2) but true peak A.
#[test]
fn review_fixcheck_m1_true_peak_unbiased_intersample() {
    let fs = 48_000u32;
    let a = 0.5;
    let x: Vec<f64> = (0..fs as usize * 3)
        .map(|i| a * (2.0 * PI * (fs as f64 / 4.0) * i as f64 / fs as f64 + PI / 4.0).sin())
        .collect();
    let mut d = DynamicsAnalyzer::new(fs, 24, true);
    d.push_stereo(&x, &x);
    let mut m = BTreeMap::new();
    let mut dets = Vec::new();
    d.finalize(&mut m, &mut dets);
    let want = 20.0 * a.log10();
    assert!(
        (m["sample_peak_dbfs"] - (want - 3.0103)).abs() < 0.05,
        "{m:?}"
    );
    assert!(
        (m["true_peak_dbtp"] - want).abs() < 0.15,
        "true peak {} vs {want}",
        m["true_peak_dbtp"]
    );
}

/// CR2 Low: an all-silent file must not get fake-24 Negative 1.0.
#[test]
fn review_fixcheck_silent_24bit_fake24_not_confident_negative() {
    let tf = temp("silent24", &encode(&vec![0; 96_000 * 2], 96_000, 24, 2));
    let ta = analyze_flac_file(&tf.0).unwrap();
    let f = ta.detection("fake_24bit").expect("fake_24bit");
    assert!(
        !(f.verdict == DetectorVerdict::Negative && f.confidence >= 0.99),
        "silent file: {:?} {}",
        f.verdict,
        f.confidence
    );
}

/// CR2 Low: bit depths 4-7 must report effective_bits equal to the container depth.
#[test]
fn review_fixcheck_low_bit_depths_effective_bits_aligned() {
    for bits in [4u32, 5, 6, 7] {
        let max = (1i32 << (bits - 1)) - 1;
        let min = -(1i32 << (bits - 1));
        let s: Vec<i32> = (0..8_000)
            .map(|i| {
                if i % 3 == 0 {
                    min
                } else if i % 3 == 1 {
                    max
                } else {
                    1
                }
            })
            .collect();
        let tf = temp(&format!("b{bits}"), &encode(&s, 8_000, bits, 1));
        let ta = analyze_flac_file(&tf.0).unwrap();
        assert_eq!(
            ta.metric("effective_bits"),
            Some(f64::from(bits)),
            "bits={bits}"
        );
    }
}

/// CR2 M3: a truncated FLAC must be reported as partial and its non-integrity verdicts downgraded.
#[test]
fn review_fixcheck_m3_truncated_file_is_partial_and_downgraded() {
    let mut rng = Rng(3);
    let s: Vec<i32> = (0..44_100 * 4 * 2)
        .map(|_| (rng.uni() * 20_000.0) as i32)
        .collect();
    let mut bytes = encode(&s, 44_100, 16, 2);
    bytes.truncate(bytes.len() / 2);
    let tf = temp("trunc", &bytes);
    let ta = analyze_flac_file(&tf.0).unwrap();
    assert!(ta.decoded_frames < 44_100 * 4);
    assert_ne!(ta.md5_matches, Some(true));
    let integ = ta.detection("integrity_error").unwrap();
    assert_eq!(integ.verdict, DetectorVerdict::Positive);
    assert!(ta.decode_error.is_some());
    for d in ta
        .detections
        .iter()
        .filter(|d| d.detector != "integrity_error")
    {
        assert_ne!(
            d.verdict,
            DetectorVerdict::Positive,
            "{} not downgraded",
            d.detector
        );
        assert!(d.confidence <= 0.5, "{} conf {}", d.detector, d.confidence);
    }
}

/// CR2 M25: the fingerprint downmix must not cancel on a polarity-inverted (L = -R) file.
#[test]
fn review_fixcheck_m25_fingerprint_pcm_survives_polarity_inversion() {
    let mut rng = Rng(25);
    let mut s = Vec::new();
    for i in 0..44_100 * 3 {
        let v = (0.3 * (2.0 * PI * 440.0 * i as f64 / 44_100.0).sin() + 0.05 * rng.uni()) * 32767.0;
        s.extend([v as i32, -(v as i32)]);
    }
    let tf = temp("polinv", &encode(&s, 44_100, 16, 2));
    let ta = analyze_flac_file(&tf.0).unwrap();
    let pcm = &ta.chromaprint_pcm_11025;
    assert!(!pcm.is_empty());
    let rms = (pcm.iter().map(|&x| (x as f64).powi(2)).sum::<f64>() / pcm.len() as f64).sqrt();
    assert!(rms > 1000.0, "fingerprint PCM cancelled: rms {rms}");
}

/// CR2 Low (single pass): identity computed during analysis equals a separate SHA-256 pass,
/// including an ID3v2 prefix and trailing junk after the FLAC stream.
#[test]
fn review_fixcheck_single_pass_identity_matches_separate_hash() {
    let s: Vec<i32> = (0..20_000).map(|i| (i * 31 % 4000) - 2000).collect();
    let mut bytes = b"ID3\x03\x00\x00\x00\x00\x00\x20".to_vec();
    bytes.extend(std::iter::repeat_n(0u8, 0x20));
    bytes.extend(encode(&s, 44_100, 16, 2));
    bytes.extend_from_slice(b"TRAILING-JUNK-\x00\xff");
    let tf = temp("identity", &bytes);
    let (id, ta) = analyze_flac_file_with_identity(&tf.0).unwrap();
    assert_eq!(id, compute_file_identity(&tf.0).unwrap());
    assert_eq!(ta.decoded_frames, 10_000);
}

/// CR2-Low: missing or NaN DR must not score better than a real DR8.
#[test]
fn review_fixcheck_nan_or_missing_dr_does_not_outrank_dr8() {
    let w = ScoringWeights::default();
    let mk = |dr: Option<f64>| {
        let mut m = BTreeMap::new();
        if let Some(v) = dr {
            m.insert("dr".to_string(), v);
        }
        m.insert("effective_bits".to_string(), 16.0);
        score_track(
            &ScoringInput {
                channels: 2,
                sample_rate: 44_100,
                bits_per_sample: 16,
                metrics: m,
                detections: vec![],
            },
            &w,
        )
    };
    let dr8 = mk(Some(8.0));
    for (label, s) in [("missing", mk(None)), ("nan", mk(Some(f64::NAN)))] {
        assert!(s.score.is_finite(), "{label}");
        assert!(s.dims.dynamics.is_finite(), "{label}");
        assert!(
            s.score <= dr8.score,
            "{label}: {} > dr8 {}",
            s.score,
            dr8.score
        );
    }
}
