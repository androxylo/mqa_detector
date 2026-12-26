// Review (stage 3) roundtrip tests for mqa-detector-core serde types, string codecs and
// small encode/decode helpers. Deterministic xorshift generator; no new deps.

use std::collections::BTreeMap;

use mqa_detector_core::detectors::hdcd::scramble_hdcd_bits;
use mqa_detector_core::detectors::mqa::{decode_mqa_orig_rate, parse_sample_rate_tag};
use mqa_detector_core::hash::{bytes_to_hex, fnv1a_128_hex};
use mqa_detector_core::scoring::{Deduction, DimensionScores, ScoreResult, ScoringWeights};
use mqa_detector_core::types::{
    CuesheetToc, DetectionRecord, DetectorVerdict, FileIdentity, FlacHeaderInfo, QualityGrade,
    TrackAnalysis,
};
use serde_json::json;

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
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    fn f64_any_finite(&mut self) -> f64 {
        loop {
            let v = f64::from_bits(self.next());
            if v.is_finite() {
                return v;
            }
        }
    }
    fn string(&mut self) -> String {
        const POOL: &[&str] = &[
            "",
            "a",
            "Z",
            "=",
            "==",
            " ",
            "\t",
            "\n",
            "\r",
            "\u{0}",
            "\u{1}",
            "\u{7f}",
            "\"",
            "\\",
            "/",
            "\u{e9}",
            "\u{00df}",
            "\u{4e2d}\u{6587}",
            "\u{1f3b5}",
            "\u{202e}",
            "\u{feff}",
            "\u{fffd}",
            "\u{10ffff}",
            "MQA",
            "Lavf60.16.100",
            "</script>",
            "%s%n",
        ];
        let n = self.below(12) as usize;
        let mut s = String::new();
        for _ in 0..n {
            s.push_str(POOL[self.below(POOL.len() as u64) as usize]);
        }
        if self.below(16) == 0 {
            s.push_str(&"x\u{e9}".repeat(20_000));
        }
        s
    }
}

const EDGE_F64: &[f64] = &[
    0.0,
    -0.0,
    1.0,
    -1.0,
    f64::MIN_POSITIVE,
    -f64::MIN_POSITIVE,
    5e-324,
    -5e-324,
    2.225_073_858_507_201e-308, // largest subnormal
    f64::MAX,
    f64::MIN,
    f64::EPSILON,
    0.1,
    1.0 / 3.0,
    -144.0,
    -120.0,
    99.999_999_999_999_99,
    9_007_199_254_740_993.0,
    1e300,
    -1e-300,
];

fn bits_eq(a: f64, b: f64) -> bool {
    a.to_bits() == b.to_bits()
}

fn random_detail(rng: &mut Rng, depth: u32) -> serde_json::Value {
    match rng.below(if depth > 2 { 6 } else { 8 }) {
        0 => serde_json::Value::Null,
        1 => json!(rng.below(2) == 0),
        2 => json!(rng.next()), // u64 incl. > i64::MAX
        3 => json!(-(rng.below(i64::MAX as u64) as i64) - 1), // negative i64 incl. MIN
        4 => json!(EDGE_F64[rng.below(EDGE_F64.len() as u64) as usize]),
        5 => json!(rng.string()),
        6 => {
            let n = rng.below(4);
            serde_json::Value::Array((0..n).map(|_| random_detail(rng, depth + 1)).collect())
        }
        _ => {
            let n = rng.below(4);
            let mut m = serde_json::Map::new();
            for _ in 0..n {
                m.insert(rng.string(), random_detail(rng, depth + 1));
            }
            serde_json::Value::Object(m)
        }
    }
}

fn random_header(rng: &mut Rng) -> FlacHeaderInfo {
    let ntags = rng.below(6);
    FlacHeaderInfo {
        channels: rng.below(256) as u8,
        channel_mask: rng.next() as u32,
        sample_rate: rng.next() as u32,
        bits_per_sample: rng.next() as u16,
        total_samples: if rng.below(3) == 0 {
            None
        } else {
            Some(rng.next())
        },
        streaminfo_md5: if rng.below(2) == 0 {
            None
        } else {
            Some(rng.string())
        },
        vendor_string: if rng.below(2) == 0 {
            None
        } else {
            Some(rng.string())
        },
        tags: (0..ntags).map(|_| (rng.string(), rng.string())).collect(),
        cuesheet_pre_emphasis: rng.below(2) == 0,
        cuesheet_toc: if rng.below(2) == 0 {
            None
        } else {
            Some(CuesheetToc {
                is_cdda: rng.below(2) == 0,
                track_offsets_samples: (0..rng.below(100)).map(|_| rng.next()).collect(),
                lead_out_samples: rng.next(),
            })
        },
    }
}

#[test]
fn review_verdict_and_grade_string_and_serde_roundtrip() {
    for v in [
        DetectorVerdict::Positive,
        DetectorVerdict::Negative,
        DetectorVerdict::Inconclusive,
    ] {
        assert_eq!(DetectorVerdict::from_str_lossy(v.as_str()), v);
        assert_eq!(
            DetectorVerdict::from_str_lossy(&v.to_string().to_uppercase()),
            v
        );
        let s = serde_json::to_string(&v).unwrap();
        assert_eq!(
            s,
            format!("\"{}\"", v.as_str()),
            "serde name must equal as_str"
        );
        assert_eq!(serde_json::from_str::<DetectorVerdict>(&s).unwrap(), v);
    }
    for g in [
        QualityGrade::A,
        QualityGrade::B,
        QualityGrade::C,
        QualityGrade::D,
        QualityGrade::F,
    ] {
        assert_eq!(QualityGrade::from_str_lossy(g.as_str()), g);
        assert_eq!(
            QualityGrade::from_str_lossy(&format!(" {} ", g.as_str().to_lowercase())),
            g
        );
        let s = serde_json::to_string(&g).unwrap();
        assert_eq!(serde_json::from_str::<QualityGrade>(&s).unwrap(), g);
        assert_eq!(s, format!("\"{}\"", g.as_str()));
    }
}

#[test]
fn review_detection_record_json_roundtrip_generated() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for i in 0..2000 {
        let conf = EDGE_F64
            .get(i)
            .copied()
            .unwrap_or_else(|| rng.f64_any_finite());
        let rec = DetectionRecord::new(
            rng.string(),
            [
                DetectorVerdict::Positive,
                DetectorVerdict::Negative,
                DetectorVerdict::Inconclusive,
            ][rng.below(3) as usize],
            conf,
            random_detail(&mut rng, 0),
        );
        let s = serde_json::to_string(&rec).unwrap();
        let back: DetectionRecord = serde_json::from_str(&s).unwrap();
        assert!(
            bits_eq(back.confidence, rec.confidence),
            "conf {} -> {}",
            rec.confidence,
            back.confidence
        );
        assert_eq!(back, rec, "iteration {i}: {s:.300}");
        // decode -> encode must be byte-identical
        assert_eq!(serde_json::to_string(&back).unwrap(), s);
    }
}

#[test]
fn review_header_identity_cuesheet_json_roundtrip_generated() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    for i in 0..1000 {
        let h = random_header(&mut rng);
        let s = serde_json::to_string(&h).unwrap();
        let back: FlacHeaderInfo = serde_json::from_str(&s).unwrap();
        assert_eq!(back, h, "header iteration {i}");
        assert_eq!(serde_json::to_string(&back).unwrap(), s);

        let id = FileIdentity {
            size: if i == 0 { u64::MAX } else { rng.next() },
            mtime: if i == 0 { i64::MIN } else { rng.next() as i64 },
            mtime_subsec_ns: if i == 0 {
                0
            } else {
                (rng.next() % 1_000_000_000) as u32
            },
            created_at: match i % 3 {
                0 => None,
                1 => Some(i64::MAX),
                _ => Some(rng.next() as i64),
            },
            file_sha256: rng.string(),
            head_hash: rng.string(),
        };
        let s = serde_json::to_string(&id).unwrap();
        assert_eq!(serde_json::from_str::<FileIdentity>(&s).unwrap(), id);
    }
    // Legacy rows without the #[serde(default)] fields must still load.
    let legacy = r#"{"channels":2,"channel_mask":3,"sample_rate":44100,"bits_per_sample":16,
        "total_samples":null,"streaminfo_md5":null,"tags":[],"cuesheet_pre_emphasis":false}"#;
    let h: FlacHeaderInfo = serde_json::from_str(legacy).unwrap();
    assert_eq!(h.vendor_string, None);
    assert_eq!(h.cuesheet_toc, None);
}

fn random_analysis(rng: &mut Rng, metric_values: &[f64]) -> TrackAnalysis {
    let mut metrics = BTreeMap::new();
    for (i, &v) in metric_values.iter().enumerate() {
        metrics.insert(format!("m{i}_{}", rng.string()), v);
    }
    TrackAnalysis {
        header: random_header(rng),
        decoded_frames: rng.next(),
        duration_s: rng.f64_any_finite(),
        audio_md5: Some(rng.string()),
        md5_matches: [None, Some(true), Some(false)][rng.below(3) as usize],
        decode_error: if rng.below(2) == 0 {
            None
        } else {
            Some(rng.string())
        },
        metrics,
        detections: (0..rng.below(5))
            .map(|_| {
                DetectionRecord::new(
                    rng.string(),
                    DetectorVerdict::Positive,
                    0.5,
                    random_detail(rng, 0),
                )
            })
            .collect(),
        loudness_envelope_db: (0..rng.below(50))
            .map(|_| {
                loop {
                    let v = f32::from_bits(rng.next() as u32);
                    if v.is_finite() {
                        break v;
                    }
                }
            })
            .chain([f32::MIN_POSITIVE, -0.0, f32::MAX, f32::MIN, 1.0e-45, -120.0])
            .collect(),
        chromaprint_pcm_11025: vec![i16::MIN, 0, i16::MAX],
    }
}

fn assert_analysis_eq(a: &TrackAnalysis, b: &TrackAnalysis) {
    assert_eq!(a.header, b.header);
    assert_eq!(a.decoded_frames, b.decoded_frames);
    assert!(
        bits_eq(a.duration_s, b.duration_s),
        "{} vs {}",
        a.duration_s,
        b.duration_s
    );
    assert_eq!(a.audio_md5, b.audio_md5);
    assert_eq!(a.md5_matches, b.md5_matches);
    assert_eq!(a.decode_error, b.decode_error);
    assert_eq!(a.metrics.len(), b.metrics.len());
    for ((ka, va), (kb, vb)) in a.metrics.iter().zip(b.metrics.iter()) {
        assert_eq!(ka, kb);
        assert!(bits_eq(*va, *vb), "metric {ka}: {va:e} -> {vb:e}");
    }
    assert_eq!(a.detections, b.detections);
    assert_eq!(a.loudness_envelope_db.len(), b.loudness_envelope_db.len());
    for (x, y) in a.loudness_envelope_db.iter().zip(&b.loudness_envelope_db) {
        assert_eq!(x.to_bits(), y.to_bits(), "envelope {x:e} -> {y:e}");
    }
}

#[test]
fn review_track_analysis_json_roundtrip_finite_generated() {
    let mut rng = Rng(0x0123_4567_89AB_CDEF);
    for i in 0..300 {
        let vals: Vec<f64> = (0..rng.below(30))
            .map(|_| rng.f64_any_finite())
            .chain(EDGE_F64.iter().copied())
            .collect();
        let ta = random_analysis(&mut rng, &vals);
        let s = serde_json::to_string(&ta).unwrap();
        let back: TrackAnalysis =
            serde_json::from_str(&s).unwrap_or_else(|e| panic!("it {i}: {e}"));
        assert_analysis_eq(&ta, &back);
        assert!(
            back.chromaprint_pcm_11025.is_empty(),
            "chromaprint pcm is #[serde(skip)]"
        );
        assert_eq!(serde_json::to_string(&back).unwrap(), s);
    }
}

/// Non-finite metrics: serde_json writes NaN/inf as `null`, which then cannot be read back into
/// `f64`, so one bad metric makes the whole TrackAnalysis/ScoreResult JSON unreadable.
#[test]
fn review_track_analysis_json_roundtrip_non_finite_metric() {
    let mut rng = Rng(7);
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let ta = random_analysis(&mut rng, &[1.0, bad]);
        let s = serde_json::to_string(&ta).expect("serialize");
        let back = serde_json::from_str::<TrackAnalysis>(&s);
        assert!(
            back.is_ok(),
            "TrackAnalysis with metric {bad} serialized to JSON that cannot be read back: {:?}",
            back.err()
        );
    }
}

#[test]
fn review_scoring_weights_and_score_result_json_roundtrip() {
    let mut rng = Rng(0xABCDEF);
    let d = ScoringWeights::default();
    let s = serde_json::to_string(&d).unwrap();
    let back: ScoringWeights = serde_json::from_str(&s).unwrap();
    assert_eq!(serde_json::to_string(&back).unwrap(), s);
    assert_eq!(back.weights_hash(), d.weights_hash());
    for _ in 0..500 {
        let mut v: serde_json::Value = serde_json::to_value(&d).unwrap();
        for (_, x) in v.as_object_mut().unwrap().iter_mut() {
            if rng.below(2) == 0 {
                *x = json!(rng.f64_any_finite().abs());
            }
        }
        let w: ScoringWeights = serde_json::from_value(v.clone()).unwrap();
        let s1 = serde_json::to_string(&w).unwrap();
        let w2: ScoringWeights = serde_json::from_str(&s1).unwrap();
        assert_eq!(serde_json::to_string(&w2).unwrap(), s1);
        assert_eq!(
            w.weights_hash(),
            w2.weights_hash(),
            "hash must survive a JSON roundtrip"
        );
    }
    for _ in 0..500 {
        let sr = ScoreResult {
            score: rng.f64_any_finite(),
            grade: QualityGrade::from_str_lossy(["A", "B", "C", "D", "F"][rng.below(5) as usize]),
            hard_gate: if rng.below(2) == 0 {
                None
            } else {
                Some(rng.string())
            },
            dims: DimensionScores {
                source_authenticity: rng.f64_any_finite(),
                dynamics: EDGE_F64[rng.below(EDGE_F64.len() as u64) as usize],
                mastering_defects: -0.0,
                channel_authenticity: 5e-324,
                resolution: f64::MAX,
            },
            deductions: (0..rng.below(5))
                .map(|_| Deduction {
                    label: rng.string(),
                    points: rng.f64_any_finite(),
                })
                .collect(),
            explanation: rng.string(),
        };
        let s = serde_json::to_string(&sr).unwrap();
        let back: ScoreResult = serde_json::from_str(&s).unwrap();
        assert_eq!(serde_json::to_string(&back).unwrap(), s);
        assert!(bits_eq(back.score, sr.score));
        assert!(bits_eq(back.dims.mastering_defects, -0.0));
    }
}

#[test]
fn review_bytes_to_hex_roundtrip_and_fnv_vector() {
    let mut rng = Rng(99);
    for len in [0usize, 1, 2, 15, 16, 31, 32, 33, 4096] {
        let bytes: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        let hex = bytes_to_hex(&bytes);
        assert_eq!(hex.len(), len * 2);
        assert!(
            hex.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        let back: Vec<u8> = (0..len)
            .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
            .collect();
        assert_eq!(back, bytes);
    }
    assert_eq!(bytes_to_hex(&[0x00, 0xff, 0x0a]), "00ff0a");
    // FNV-1a 128 of the empty string is the offset basis.
    assert_eq!(fnv1a_128_hex(b""), "6c62272e07bb014262b821756295c58d");
    assert_eq!(fnv1a_128_hex(b"a"), "d228cb696f1a8caf78912b704e4a8964");
}

#[test]
fn review_mqa_orig_rate_encode_decode_roundtrip() {
    // Encoder per the documented layout: nibble = (post_bits >> 58) & 0xF,
    // bit0 = family (1 -> 48k), bits 3..1 = bit-reversed exponent (b2=bit3 is exp LSB).
    fn encode(family48: bool, exp: u32, other_bits: u64) -> u64 {
        let e0 = (exp & 1) as u64;
        let e1 = ((exp >> 1) & 1) as u64;
        let e2 = ((exp >> 2) & 1) as u64;
        let nib = (e0 << 3) | (e1 << 2) | (e2 << 1) | (family48 as u64);
        (other_bits & !(0xF << 58)) | (nib << 58)
    }
    let mut rng = Rng(4242);
    for _ in 0..200 {
        let other = rng.next();
        for family48 in [false, true] {
            let base = if family48 { 48_000 } else { 44_100 };
            for exp in 0..=4u32 {
                let rate = base << exp;
                for carrier in [44_100u32, 48_000, 88_200, 96_000, 176_400, 192_000] {
                    let got = decode_mqa_orig_rate(encode(family48, exp, other), carrier);
                    let want = (rate >= carrier && rate <= 768_000).then_some(rate);
                    assert_eq!(got, want, "family48={family48} exp={exp} carrier={carrier}");
                }
            }
            for exp in 5..=7u32 {
                assert_eq!(
                    decode_mqa_orig_rate(encode(family48, exp, other), 44_100),
                    None
                );
            }
        }
    }
}

#[test]
fn review_sample_rate_tag_render_parse_roundtrip() {
    let rates = [
        8_000u32, 11_025, 16_000, 22_050, 32_000, 44_100, 48_000, 88_200, 96_000, 176_400, 192_000,
        352_800, 384_000, 705_600, 768_000, 1_411_200, 1_536_000,
    ];
    for &hz in &rates {
        let khz = hz as f64 / 1000.0;
        for s in [
            format!("{hz}"),
            format!("{hz} Hz"),
            format!("{hz}Hz"),
            format!("{khz} kHz"),
            format!("{khz}kHz"),
            format!("  {khz} KHZ  "),
        ] {
            assert_eq!(
                parse_sample_rate_tag(&s.to_ascii_uppercase()),
                Some(hz),
                "tag {s:?}"
            );
        }
    }
    for bad in [
        "",
        "HZ",
        "KHZ",
        "7999",
        "1536001",
        "NAN KHZ",
        "INF KHZ",
        "-44.1 KHZ",
        "44,1 KHZ",
    ] {
        assert_eq!(parse_sample_rate_tag(bad), None, "{bad:?}");
    }
}

#[test]
fn review_hdcd_scramble_descramble_roundtrip() {
    let mut rng = Rng(31337);
    for len in [0usize, 1, 5, 6, 23, 24, 64, 1000] {
        let want: Vec<u8> = (0..len).map(|_| (rng.next() & 1) as u8).collect();
        let raw = scramble_hdcd_bits(&want);
        assert_eq!(raw.len(), len);
        assert!(raw.iter().all(|&b| b <= 1));
        // FFmpeg-style descrambler: wbits = window ^ (window >> 5) ^ (window >> 23), with the
        // newest bit at window bit 0.
        let mut window: u64 = 0;
        for (i, &r) in raw.iter().enumerate() {
            window = (window << 1) | u64::from(r);
            let wbits = window ^ (window >> 5) ^ (window >> 23);
            assert_eq!((wbits & 1) as u8, want[i], "bit {i} of {len}");
        }
    }
}

/// serde_json (without the `float_roundtrip` feature) parses some 17-significant-digit floats
/// 1 ULP off. Quantify on realistic metric magnitudes (LUFS, DR, dB, ratios) that detectors
/// compute at full precision and that are persisted as JSON detail / weights.
#[test]
fn review_json_f64_roundtrip_is_bit_exact_for_typical_metric_values() {
    let mut rng = Rng(0xFEED_BEEF);
    let mut mismatches = 0usize;
    let mut example = None;
    let n = 100_000;
    for _ in 0..n {
        let u = (rng.next() >> 11) as f64 / (1u64 << 53) as f64; // [0,1)
        let v = (u - 0.5) * 300.0; // [-150, 150)
        let s = serde_json::to_string(&v).unwrap();
        let back: f64 = serde_json::from_str(&s).unwrap();
        if back.to_bits() != v.to_bits() {
            mismatches += 1;
            example.get_or_insert((v, s, back));
        }
    }
    assert_eq!(
        mismatches, 0,
        "{mismatches}/{n} values changed after a JSON roundtrip, e.g. {example:?}"
    );
}
