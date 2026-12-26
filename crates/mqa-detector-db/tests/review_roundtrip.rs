// Review stage 3 (T3-SYS): store -> load roundtrip tests for the mqa-detector-db persistence boundary.
//
// Every test uses a small deterministic xorshift generator (no new dependencies) and stresses
// edge cases: extreme integers, -0.0, subnormals, f64::MAX, unicode / control characters,
// NUL bytes, very long strings, empty collections.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use mqa_detector_core::scoring::{DimensionScores, ScoreResult, ScoringWeights};
use mqa_detector_core::types::{
    DetectionRecord, DetectorVerdict, FileIdentity, FlacHeaderInfo, QualityGrade, TrackAnalysis,
};
use mqa_detector_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION, RANKING_VERSION};
use mqa_detector_db::Database;
use mqa_detector_db::models::{RootRole, TrackSearchFilter};
use mqa_detector_db::queries::{
    BatchWriteItem, ComparisonWriteRecord, RecommendationWriteItem, format_unix_rfc3339,
    normalize_rel_path,
};
use rusqlite::Connection;

// ---------------------------------------------------------------- generators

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
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn finite_f64(&mut self) -> f64 {
        const SPECIAL: [f64; 12] = [
            0.0,
            -0.0,
            f64::MIN_POSITIVE,
            -f64::MIN_POSITIVE,
            5e-324,
            -5e-324,
            f64::MAX,
            f64::MIN,
            1.0,
            0.1,
            1e-300,
            -123.456_789_012_345_67,
        ];
        if self.below(3) == 0 {
            return SPECIAL[self.below(SPECIAL.len())];
        }
        loop {
            let v = f64::from_bits(self.next());
            if v.is_finite() {
                return v;
            }
        }
    }
    fn finite_f32(&mut self) -> f32 {
        const SPECIAL: [f32; 8] = [
            0.0,
            -0.0,
            f32::MIN_POSITIVE,
            1e-45,
            -1e-45,
            f32::MAX,
            f32::MIN,
            -120.0,
        ];
        if self.below(3) == 0 {
            return SPECIAL[self.below(SPECIAL.len())];
        }
        loop {
            let v = f32::from_bits(self.next() as u32);
            if v.is_finite() {
                return v;
            }
        }
    }
    fn string(&mut self, allow_empty: bool) -> String {
        const PIECES: [&str; 18] = [
            "a",
            "Z",
            "0",
            " ",
            "é",
            "日本語",
            "🎵",
            "\u{202E}",
            "e\u{301}",
            "\t",
            "\n",
            "\r",
            "\u{1b}[31m",
            "\u{0}",
            "\"",
            "'",
            "\\",
            "\u{FFFF}",
        ];
        let len = match self.below(10) {
            0 if allow_empty => 0,
            1 => 2000 + self.below(3000),
            _ => 1 + self.below(12),
        };
        let mut s = String::new();
        for _ in 0..len {
            s.push_str(PIECES[self.below(PIECES.len())]);
        }
        if !allow_empty && s.is_empty() {
            s.push('x');
        }
        s
    }
    /// A relative path that is already in `normalize_rel_path` canonical form.
    fn rel_path(&mut self, i: usize) -> String {
        const SEG: [&str; 10] = [
            "Ärtist",
            "Album (2024 Remaster)",
            " lead space",
            "trail space ",
            "日本",
            "a&b=c?d#e%20",
            "🎵",
            "dot.dir",
            "x",
            "quote\"s",
        ];
        let depth = self.below(4);
        let mut parts: Vec<String> = (0..depth)
            .map(|_| SEG[self.below(SEG.len())].to_string())
            .collect();
        parts.push(format!("{i:03} {}.flac", SEG[self.below(SEG.len())]));
        parts.join("/")
    }
    fn json(&mut self, depth: usize) -> serde_json::Value {
        use serde_json::Value;
        match if depth == 0 {
            self.below(5)
        } else {
            self.below(7)
        } {
            0 => Value::Null,
            1 => Value::Bool(self.below(2) == 0),
            2 => {
                let ints = [0i64, -1, i64::MIN, i64::MAX, 42];
                serde_json::json!(ints[self.below(ints.len())])
            }
            3 => serde_json::json!(self.finite_f64()),
            4 => Value::String(self.string(true)),
            5 => Value::Array((0..self.below(4)).map(|_| self.json(depth - 1)).collect()),
            _ => {
                let mut m = serde_json::Map::new();
                for _ in 0..self.below(4) {
                    m.insert(self.string(true), self.json(depth - 1));
                }
                if self.below(4) == 0 {
                    m.insert("u64max".into(), serde_json::json!(u64::MAX));
                }
                Value::Object(m)
            }
        }
    }
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("mqd_review_rt_{label}_{}_{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn gen_identity(rng: &mut Rng, i: usize) -> FileIdentity {
    let sizes = [0u64, 1, u64::MAX, i64::MAX as u64, (i64::MAX as u64) + 1];
    let times = [0i64, -1, i64::MIN, i64::MAX, 1_700_000_000];
    FileIdentity {
        size: if rng.below(2) == 0 {
            sizes[rng.below(sizes.len())]
        } else {
            rng.next()
        },
        mtime: if rng.below(2) == 0 {
            times[rng.below(times.len())]
        } else {
            rng.next() as i64
        },
        mtime_subsec_ns: 0,
        created_at: match rng.below(3) {
            0 => None,
            1 => Some(times[rng.below(times.len())]),
            _ => Some(rng.next() as i64),
        },
        file_sha256: format!("{:016x}{:048x}", rng.next(), i),
        head_hash: format!("{:032x}", rng.next()),
    }
}

fn gen_analysis(rng: &mut Rng) -> TrackAnalysis {
    let mut tags = Vec::new();
    for _ in 0..rng.below(6) {
        tags.push((rng.string(false), rng.string(true)));
    }
    let mut metrics = BTreeMap::new();
    for _ in 0..rng.below(8) {
        metrics.insert(rng.string(false), rng.finite_f64());
    }
    let mut detections = Vec::new();
    let mut seen = HashSet::new();
    for _ in 0..rng.below(5) {
        let name = rng.string(false);
        if !seen.insert(name.clone()) {
            continue;
        }
        let verdict = [
            DetectorVerdict::Positive,
            DetectorVerdict::Negative,
            DetectorVerdict::Inconclusive,
        ][rng.below(3)];
        let conf = [0.0, -0.0, 1.0, 5e-324, rng.unit()][rng.below(5)];
        detections.push(DetectionRecord::new(name, verdict, conf, rng.json(3)));
    }
    let decode_error = if rng.below(4) == 0 {
        Some(rng.string(false))
    } else {
        None
    };
    TrackAnalysis {
        header: FlacHeaderInfo {
            channels: [1u8, 2, 8, u8::MAX][rng.below(4)],
            channel_mask: [0u32, 3, 0x63F, u32::MAX][rng.below(4)],
            sample_rate: [0u32, 44_100, 768_000, u32::MAX][rng.below(4)],
            bits_per_sample: [4u16, 16, 24, 32, u16::MAX][rng.below(5)],
            total_samples: None,
            streaminfo_md5: if rng.below(2) == 0 {
                None
            } else {
                Some(format!("{:032x}", rng.next()))
            },
            vendor_string: None,
            tags,
            cuesheet_pre_emphasis: false,
            cuesheet_toc: None,
        },
        decoded_frames: [0u64, 1, u64::MAX, i64::MAX as u64][rng.below(4)],
        duration_s: rng.finite_f64(),
        audio_md5: if rng.below(2) == 0 {
            None
        } else {
            Some(format!("{:032x}", rng.next()))
        },
        md5_matches: None,
        decode_error,
        metrics,
        detections,
        loudness_envelope_db: (0..rng.below(20)).map(|_| rng.finite_f32()).collect(),
        chromaprint_pcm_11025: Vec::new(),
    }
}

fn gen_score(rng: &mut Rng) -> ScoreResult {
    ScoreResult {
        score: rng.finite_f64(),
        grade: [
            QualityGrade::A,
            QualityGrade::B,
            QualityGrade::C,
            QualityGrade::D,
            QualityGrade::F,
        ][rng.below(5)],
        hard_gate: if rng.below(2) == 0 {
            None
        } else {
            Some(rng.string(true))
        },
        dims: DimensionScores {
            source_authenticity: rng.finite_f64(),
            dynamics: rng.finite_f64(),
            mastering_defects: rng.finite_f64(),
            channel_authenticity: rng.finite_f64(),
            resolution: rng.finite_f64(),
        },
        deductions: Vec::new(),
        explanation: rng.string(true),
    }
}

fn bits_eq(a: f64, b: f64) -> bool {
    a.to_bits() == b.to_bits()
}

/// Lenient float equality used by the big generated roundtrip: tolerates SQLite REAL `-0.0 -> 0.0`.
fn lenient_eq(a: f64, b: f64) -> bool {
    if bits_eq(a, b) || (a == 0.0 && b == 0.0) {
        return true;
    }
    a.is_finite()
        && b.is_finite()
        && a.is_sign_negative() == b.is_sign_negative()
        && (a.to_bits() as i64 - b.to_bits() as i64).abs() <= 8
}

fn lenient_json_eq(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    use serde_json::Value;
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            if x == y {
                return true;
            }
            match (x.as_f64(), y.as_f64()) {
                (Some(p), Some(q)) => x.is_f64() && y.is_f64() && lenient_eq(p, q),
                _ => false,
            }
        }
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| lenient_json_eq(p, q))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|w| lenient_json_eq(v, w)))
        }
        _ => a == b,
    }
}

fn sorted<T: Ord + Clone>(v: &[T]) -> Vec<T> {
    let mut v = v.to_vec();
    v.sort();
    v
}

// ---------------------------------------------------------------- tests

/// Full analysis -> upsert_track_batch -> list_all_files/load_full_view roundtrip.
#[test]
fn review_track_analysis_batch_store_load_roundtrip_generated() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut db = Database::open_in_memory().unwrap();
    let root = db
        .upsert_root("/music/rt", RootRole::Primary, false)
        .unwrap();

    let mut expected = Vec::new();
    let mut items = Vec::new();
    for i in 0..60 {
        let rel = rng.rel_path(i);
        assert_eq!(
            normalize_rel_path(&rel),
            rel,
            "generator must produce canonical rel paths"
        );
        let identity = gen_identity(&mut rng, i);
        let analysis = gen_analysis(&mut rng);
        let fp: Option<(String, Vec<u8>)> = match rng.below(3) {
            0 => None,
            1 => Some(("chromaprint_v2".into(), Vec::new())),
            _ => Some((
                "chromaprint_v2".into(),
                (0..rng.below(4096)).map(|_| rng.next() as u8).collect(),
            )),
        };
        let score = if rng.below(2) == 0 {
            Some((RANKING_VERSION, rng.string(false), gen_score(&mut rng)))
        } else {
            None
        };
        expected.push((
            rel.clone(),
            identity.clone(),
            analysis.clone(),
            fp.clone(),
            score.clone(),
        ));
        items.push(BatchWriteItem::Analyzed {
            rel_path: rel,
            identity,
            analysis: Box::new(analysis),
            fingerprint: fp,
            score,
        });
    }
    let ids = db
        .upsert_track_batch(
            root.id,
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
            &items,
        )
        .expect("batch write");
    assert_eq!(ids.len(), expected.len());

    let files = db.list_all_files().unwrap();
    let mut failures = Vec::new();
    for (rel, identity, analysis, fp, score) in &expected {
        let rec = files
            .iter()
            .find(|f| &f.rel_path == rel)
            .unwrap_or_else(|| panic!("row for {rel:?}"))
            .clone();
        let mut diff = Vec::new();
        if rec.size != identity.size {
            diff.push(format!("size {} != {}", rec.size, identity.size));
        }
        if rec.mtime != identity.mtime {
            diff.push("mtime".to_string());
        }
        if rec.file_created_at != identity.created_at {
            diff.push("created_at".to_string());
        }
        if rec.file_sha256 != identity.file_sha256 || rec.head_hash != identity.head_hash {
            diff.push("hashes".to_string());
        }
        if rec.streaminfo_md5 != analysis.header.streaminfo_md5
            || rec.audio_md5 != analysis.audio_md5
        {
            diff.push("md5".to_string());
        }
        if rec.channels != analysis.header.channels {
            diff.push("channels".to_string());
        }
        if rec.channel_mask != analysis.header.channel_mask {
            diff.push("channel_mask".to_string());
        }
        if rec.sample_rate != analysis.header.sample_rate {
            diff.push("sample_rate".to_string());
        }
        if rec.bits_per_sample != analysis.header.bits_per_sample {
            diff.push("bits".to_string());
        }
        if rec.total_samples != analysis.decoded_frames {
            diff.push("total_samples".to_string());
        }
        if !lenient_eq(rec.duration_s, analysis.duration_s) {
            diff.push(format!(
                "duration_s {:?} != {:?}",
                rec.duration_s, analysis.duration_s
            ));
        }
        let want_status = if analysis.decode_error.is_some() {
            "error"
        } else {
            "ok"
        };
        if rec.status != want_status || rec.error_message != analysis.decode_error {
            diff.push("status/error".to_string());
        }

        let view = db.load_full_view(rec, RANKING_VERSION).unwrap();
        if sorted(&view.tags) != sorted(&analysis.header.tags) {
            diff.push("tags (as multiset)".to_string());
        }
        for (k, v) in &analysis.metrics {
            match view.metrics.get(k) {
                Some(got) if lenient_eq(*got, *v) => {}
                other => diff.push(format!("metric {k:?}: stored {v:?} loaded {other:?}")),
            }
        }
        if view.metrics.len() != analysis.metrics.len() {
            diff.push("metric count".to_string());
        }
        let mut want_det = analysis.detections.clone();
        want_det.sort_by(|a, b| a.detector.cmp(&b.detector));
        let mut got_det = view.detections.clone();
        got_det.sort_by(|a, b| a.detector.cmp(&b.detector));
        if want_det.len() != got_det.len() {
            diff.push("detection count".to_string());
        } else {
            for (w, g) in want_det.iter().zip(&got_det) {
                if w.detector != g.detector
                    || w.verdict != g.verdict
                    || !lenient_eq(w.confidence, g.confidence)
                {
                    diff.push(format!(
                        "detection {:?} header: {:?}/{:?} vs {:?}/{:?}",
                        w.detector, w.verdict, w.confidence, g.verdict, g.confidence
                    ));
                }
                if !lenient_json_eq(&w.detail, &g.detail) {
                    diff.push(format!("detection {:?} detail_json differs", w.detector));
                }
            }
        }
        match (fp, &view.fingerprint) {
            (None, None) => {}
            (Some((_, data)), Some(got)) => {
                if &got.data != data {
                    diff.push("fingerprint blob".to_string());
                }
                let ok = got.envelope_db.len() == analysis.loudness_envelope_db.len()
                    && got
                        .envelope_db
                        .iter()
                        .zip(&analysis.loudness_envelope_db)
                        .all(|(a, b)| a.to_bits() == b.to_bits());
                if !ok {
                    diff.push(format!(
                        "envelope {:?} -> {:?}",
                        analysis.loudness_envelope_db, got.envelope_db
                    ));
                }
            }
            (a, b) => diff.push(format!(
                "fingerprint presence {} vs {}",
                a.is_some(),
                b.is_some()
            )),
        }
        match (score, &view.score) {
            (None, None) => {}
            (Some((ver, hash, sc)), Some(got)) => {
                if got.ranking_version != *ver || &got.weights_hash != hash {
                    diff.push("score version/hash".to_string());
                }
                if !lenient_eq(got.score, sc.score) {
                    diff.push(format!("score {:?} -> {:?}", sc.score, got.score));
                }
                if got.grade != sc.grade
                    || got.hard_gate != sc.hard_gate
                    || got.explanation != sc.explanation
                {
                    diff.push("score grade/gate/explanation".to_string());
                }
                let d = (&got.dims, &sc.dims);
                if !(lenient_eq(d.0.source_authenticity, d.1.source_authenticity)
                    && lenient_eq(d.0.dynamics, d.1.dynamics)
                    && lenient_eq(d.0.mastering_defects, d.1.mastering_defects)
                    && lenient_eq(d.0.channel_authenticity, d.1.channel_authenticity)
                    && lenient_eq(d.0.resolution, d.1.resolution))
                {
                    diff.push(format!("dims {:?} -> {:?}", sc.dims, got.dims));
                }
            }
            (a, b) => diff.push(format!("score presence {} vs {}", a.is_some(), b.is_some())),
        }
        if !diff.is_empty() {
            failures.push(format!("{rel:?}: {}", diff.join("; ")));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} rows did not roundtrip:\n{}",
        failures.len(),
        expected.len(),
        failures.join("\n")
    );
}

/// Tag ORDER must survive the roundtrip: Vorbis comments are an ordered list and
/// light/full views should agree on stored order (T3-SYS-2).
#[test]
fn review_tag_order_preserved_by_load_full_view() {
    let mut db = Database::open_in_memory().unwrap();
    let root = db.upsert_root("/m", RootRole::Primary, false).unwrap();
    let mut rng = Rng(11);
    let mut a = gen_analysis(&mut rng);
    a.decode_error = None;
    a.header.tags = vec![
        ("TITLE".into(), "t".into()),
        ("ARTIST".into(), "Second-listed artist key".into()),
        ("ALBUM".into(), "b".into()),
        ("ARTIST".into(), "z".into()),
    ];
    let id = gen_identity(&mut rng, 0);
    let fid = db
        .upsert_track_analysis(
            root.id,
            "x.flac",
            &id,
            &a,
            None,
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
        )
        .unwrap();
    let rec = db
        .list_all_files()
        .unwrap()
        .into_iter()
        .find(|f| f.id == fid)
        .unwrap();
    let full = db.load_full_view(rec.clone(), RANKING_VERSION).unwrap();
    let light = db
        .load_light_views_for_files(vec![rec], RANKING_VERSION)
        .unwrap();
    assert_eq!(
        light[0].tags, a.header.tags,
        "light view (search/list) tag order"
    );
    assert_eq!(
        full.tags, a.header.tags,
        "full view (explain/compare) tag order differs from stored order"
    );
}

/// Failed-file rows: error message (arbitrary unicode/control text) roundtrips via status/error_message
/// and the synthetic integrity_error detection detail_json.
#[test]
fn review_failed_file_error_message_roundtrip() {
    let mut rng = Rng(0xDEAD_BEEF);
    let mut db = Database::open_in_memory().unwrap();
    let root = db.upsert_root("/m", RootRole::Primary, false).unwrap();
    for i in 0..40 {
        let msg = rng.string(true);
        let id = gen_identity(&mut rng, i);
        let fid = db
            .upsert_failed_file(
                root.id,
                &format!("f{i}.flac"),
                &id,
                &msg,
                None,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        let rec = db
            .list_all_files()
            .unwrap()
            .into_iter()
            .find(|f| f.id == fid)
            .unwrap();
        assert_eq!(rec.status, "error");
        assert_eq!(rec.error_message.as_deref(), Some(msg.as_str()));
        let dets = db.load_detections(fid).unwrap();
        assert_eq!(dets.len(), 1);
        assert_eq!(dets[0].detail["decode_error"].as_str(), Some(msg.as_str()));
    }
}

/// upsert_score (the `rank` path) -> load_score.
#[test]
fn review_upsert_score_load_score_roundtrip_generated() {
    let mut rng = Rng(0x1234_5678);
    let mut db = Database::open_in_memory().unwrap();
    let root = db.upsert_root("/m", RootRole::Primary, false).unwrap();
    let id = gen_identity(&mut rng, 0);
    let mut a = gen_analysis(&mut rng);
    a.decode_error = None;
    let fid = db
        .upsert_track_analysis(
            root.id,
            "x.flac",
            &id,
            &a,
            None,
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
        )
        .unwrap();
    for _ in 0..200 {
        let sc = gen_score(&mut rng);
        let hash = rng.string(false);
        db.upsert_score(fid, RANKING_VERSION, &hash, &sc).unwrap();
        let got = db.load_score(fid, RANKING_VERSION).unwrap().unwrap();
        // SQLite REAL normalizes -0.0 to 0.0; JSON dims must roundtrip bit-exact.
        assert!(
            bits_eq(got.score, sc.score) || (got.score == 0.0 && sc.score == 0.0),
            "score {:?} -> {:?}",
            sc.score,
            got.score
        );
        assert_eq!(got.weights_hash, hash);
        assert_eq!(got.grade, sc.grade);
        assert_eq!(got.hard_gate, sc.hard_gate);
        assert_eq!(got.explanation, sc.explanation);
        for (w, g) in [
            (sc.dims.source_authenticity, got.dims.source_authenticity),
            (sc.dims.dynamics, got.dims.dynamics),
            (sc.dims.mastering_defects, got.dims.mastering_defects),
            (sc.dims.channel_authenticity, got.dims.channel_authenticity),
            (sc.dims.resolution, got.dims.resolution),
        ] {
            assert!(
                bits_eq(w, g),
                "dims value {w:?} (bits {:#x}) -> {g:?} (bits {:#x})",
                w.to_bits(),
                g.to_bits()
            );
        }
    }
}

/// save_active_weights -> load_active_weights must return identical weights and the same hash.
#[test]
fn review_active_weights_save_load_roundtrip_hash_stable() {
    let mut rng = Rng(0xABCD_EF01);
    let db = Database::open_in_memory().unwrap();
    let mut mismatches = Vec::new();
    for case in 0..300 {
        let mut v = serde_json::to_value(ScoringWeights::default()).unwrap();
        for (_, x) in v.as_object_mut().unwrap().iter_mut() {
            let val = match rng.below(4) {
                0 => rng.unit() * 40.0,
                1 => (rng.unit() * 1000.0).round() / 10.0,
                2 => [0.0, 5e-324, 1e-300, 1e300, 0.1, 0.3, 2.0 / 3.0][rng.below(7)],
                _ => loop {
                    let f = f64::from_bits(rng.next() >> 1);
                    if f.is_finite() && f < 1e300 {
                        break f;
                    }
                },
            };
            *x = serde_json::json!(val);
        }
        v["dynamics_max"] = serde_json::json!(25.0 + rng.unit());
        let w: ScoringWeights = serde_json::from_value(v.clone()).unwrap();
        assert!(w.validate().is_ok());
        let saved_hash = db.save_active_weights(&w).unwrap();
        let (loaded, loaded_hash) = db.load_active_weights();
        let lv = serde_json::to_value(&loaded).unwrap();
        if lv != v || loaded_hash != saved_hash {
            let diffs: Vec<String> = v
                .as_object()
                .unwrap()
                .iter()
                .filter(|(k, x)| lv[k.as_str()] != **x)
                .map(|(k, x)| format!("{k}: {x} -> {}", lv[k.as_str()]))
                .collect();
            mismatches.push(format!(
                "case {case}: hash {saved_hash} -> {loaded_hash}; {}",
                diffs.join(", ")
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} weight sets did not roundtrip:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

#[test]
fn review_active_weights_short_decimal_roundtrip() {
    let mut rng = Rng(0x4242);
    let db = Database::open_in_memory().unwrap();
    for _ in 0..300 {
        let mut v = serde_json::to_value(ScoringWeights::default()).unwrap();
        for (_, x) in v.as_object_mut().unwrap().iter_mut() {
            let txt = format!("{:.3}", rng.unit() * 50.0);
            *x = serde_json::from_str(&txt).unwrap();
        }
        v["dynamics_max"] = serde_json::json!(25.5);
        let w: ScoringWeights = serde_json::from_value(v.clone()).unwrap();
        let h = db.save_active_weights(&w).unwrap();
        let (l, lh) = db.load_active_weights();
        assert_eq!(serde_json::to_value(&l).unwrap(), v);
        assert_eq!(lh, h);
    }
}

/// replace_comparisons_atomic -> list_recommendations roundtrip.
#[test]
fn review_recommendations_roundtrip_generated() {
    let mut rng = Rng(0x5555_AAAA);
    let mut db = Database::open_in_memory().unwrap();
    let pri = db
        .upsert_root("/music/pri ☃", RootRole::Primary, false)
        .unwrap();
    let alt = db
        .upsert_root("/music/alt", RootRole::Alternative, false)
        .unwrap();
    let mut a = gen_analysis(&mut rng);
    a.decode_error = None;
    let mut file_ids = Vec::new();
    for i in 0..6 {
        let root = if i % 2 == 0 { pri.id } else { alt.id };
        let rel = rng.rel_path(i);
        let id = gen_identity(&mut rng, i);
        let fid = db
            .upsert_track_analysis(
                root,
                &rel,
                &id,
                &a,
                None,
                None,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        file_ids.push((fid, root, rel));
    }
    let mut recs = Vec::new();
    for k in 0..30 {
        let cur = &file_ids[2 * rng.below(3)];
        let cand = &file_ids[2 * rng.below(3) + 1];
        recs.push(RecommendationWriteItem {
            current_file_id: cur.0,
            candidate_file_id: cand.0,
            delta: rng.finite_f64(),
            same_master: [Some(true), Some(false), None][rng.below(3)],
            reason: format!("#{k:02} {}", rng.string(true)),
            album_level: rng.below(2) == 0,
            partial_album: rng.below(2) == 0,
        });
    }
    let recordings = vec![ComparisonWriteRecord {
        mbid: Some(rng.string(true)),
        isrc: None,
        norm_artist: rng.string(true),
        norm_title: rng.string(true),
        primary_file_id: file_ids[0].0,
        candidate_file_id: file_ids[1].0,
        match_method: "chromaprint".into(),
        match_confidence: 0.97,
        master_group: i32::MIN,
    }];
    db.replace_comparisons_atomic(RANKING_VERSION, &recordings, &recs)
        .unwrap();
    let got = db.list_recommendations(RANKING_VERSION).unwrap();
    assert_eq!(got.len(), recs.len());
    for w in &recs {
        let g = got
            .iter()
            .find(|g| g.reason == w.reason)
            .unwrap_or_else(|| panic!("reason {:?} not found", w.reason));
        assert_eq!(
            (g.current_file_id, g.candidate_file_id),
            (w.current_file_id, w.candidate_file_id)
        );
        assert!(
            lenient_eq(g.delta, w.delta) && (g.delta == w.delta),
            "delta {:?} -> {:?}",
            w.delta,
            g.delta
        );
        assert_eq!(g.same_master, w.same_master);
        assert_eq!(g.album_level, w.album_level);
        assert_eq!(g.partial_album, w.partial_album);
        let (cur_root, cur_rel) = file_ids
            .iter()
            .find(|f| f.0 == w.current_file_id)
            .map(|f| (f.1, f.2.clone()))
            .unwrap();
        let root_path = if cur_root == pri.id {
            &pri.path
        } else {
            &alt.path
        };
        assert_eq!(
            Path::new(&g.current_path),
            Path::new(root_path).join(&cur_rel)
        );
    }
}

/// format_unix_rfc3339 vs an independent parser (days_from_civil).
#[test]
fn review_rfc3339_format_parse_roundtrip_generated() {
    fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
        let y = if m <= 2 { y - 1 } else { y };
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let mp = (m + 9) % 12;
        let doy = (153 * mp + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }
    fn parse(s: &str) -> i64 {
        assert_eq!(s.len(), 20, "{s}");
        let n = |a: usize, b: usize| s[a..b].parse::<i64>().unwrap();
        assert_eq!(&s[4..5], "-");
        assert_eq!(&s[10..11], "T");
        assert!(s.ends_with('Z'));
        let (h, mi, se) = (n(11, 13), n(14, 16), n(17, 19));
        assert!(h < 24 && mi < 60 && se < 60, "{s}");
        days_from_civil(n(0, 4), n(5, 7), n(8, 10)) * 86_400 + h * 3600 + mi * 60 + se
    }
    let mut rng = Rng(0x0F0F_0F0F);
    const LO: i64 = -62_135_596_800; // 0001-01-01T00:00:00Z
    const HI: i64 = 253_402_300_799; // 9999-12-31T23:59:59Z
    let mut samples: Vec<i64> = vec![
        LO,
        HI,
        0,
        -1,
        1,
        951_782_400,
        951_868_799,
        4_107_542_400,
        1_709_164_800,
    ];
    for _ in 0..20_000 {
        samples.push(LO + (rng.next() % ((HI - LO) as u64)) as i64);
    }
    for &t in &samples {
        let s = format_unix_rfc3339(t);
        assert_eq!(parse(&s), t, "roundtrip failed for {t}: {s}");
    }
    samples.sort();
    let strs: Vec<String> = samples.iter().map(|&t| format_unix_rfc3339(t)).collect();
    assert!(
        strs.windows(2).all(|w| w[0] <= w[1]),
        "lexicographic order != chronological order"
    );
}

/// Path -> SQLite immutable URI -> open: DB files whose path contains URI metacharacters, unicode
/// and spaces must open read-only and read back the same rows.
#[test]
fn review_readonly_uri_unusual_paths_roundtrip() {
    let names = [
        "plain",
        "with space",
        #[cfg(not(windows))]
        "q?mode=rw",
        "hash#frag",
        "pct%41%2F%25",
        "amp&immutable=0",
        "uni ☃ 日本 é",
        "semi;colon,comma",
        #[cfg(not(windows))]
        "tab\tchar",
        "plus+sign",
    ];
    for name in names {
        let dir = temp_dir("uri").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{name}.db"));
        {
            let mut db = Database::open(&path).unwrap_or_else(|e| panic!("open rw {name:?}: {e}"));
            db.upsert_root(&format!("/root/{name}"), RootRole::Primary, false)
                .unwrap();
        }
        let ro = Database::open_readonly(&path)
            .unwrap_or_else(|e| panic!("open_readonly {name:?}: {e}"));
        let roots = ro.list_roots().unwrap();
        assert_eq!(roots.len(), 1, "{name:?}");
        assert_eq!(roots[0].path, format!("/root/{name}"));
        drop(ro);
        let imm = Database::open_readonly_immutable(&path)
            .unwrap_or_else(|e| panic!("immutable {name:?}: {e}"));
        assert_eq!(imm.list_roots().unwrap().len(), 1);
        drop(imm);
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }
}

/// T3-SYS-3 DB boundary defense-in-depth: a directly constructed DetectionRecord with NaN
/// confidence or a TrackAnalysis with NaN duration_s must not poison the transactional batch.
#[test]
fn review_nan_confidence_does_not_poison_batch() {
    let mut rng = Rng(99);
    let mut db = Database::open_in_memory().unwrap();
    let root = db.upsert_root("/m", RootRole::Primary, false).unwrap();
    let mut good = gen_analysis(&mut rng);
    good.decode_error = None;
    good.detections.clear();
    let mut bad = good.clone();
    bad.duration_s = f64::NAN;
    bad.detections = vec![DetectionRecord {
        detector: "nan_det".into(),
        verdict: DetectorVerdict::Inconclusive,
        confidence: f64::NAN,
        detail: serde_json::json!({}),
    }];
    let items = vec![
        BatchWriteItem::Analyzed {
            rel_path: "good.flac".into(),
            identity: gen_identity(&mut rng, 1),
            analysis: Box::new(good),
            fingerprint: Some(("chromaprint_v2".into(), vec![1, 2, 3, 4])),
            score: None,
        },
        BatchWriteItem::Analyzed {
            rel_path: "bad.flac".into(),
            identity: gen_identity(&mut rng, 2),
            analysis: Box::new(bad),
            fingerprint: Some(("chromaprint_v2".into(), vec![5, 6, 7, 8])),
            score: None,
        },
    ];
    let res = db.upsert_track_batch(
        root.id,
        None,
        DETECTOR_VERSION,
        CURRENT_CODE_CHECKSUM,
        &items,
    );
    let stored: Vec<String> = db
        .list_all_files()
        .unwrap()
        .into_iter()
        .map(|f| f.rel_path)
        .collect();
    assert!(
        res.is_ok()
            && stored.contains(&"good.flac".to_string())
            && stored.contains(&"bad.flac".to_string()),
        "batch result {res:?}; stored rows {stored:?}"
    );
    let bad_file = db
        .list_all_files()
        .unwrap()
        .into_iter()
        .find(|f| f.rel_path == "bad.flac")
        .unwrap();
    assert_eq!(bad_file.duration_s, 0.0);
    let dets = db.load_detections(bad_file.id).unwrap();
    assert_eq!(dets[0].confidence, 0.0);
}

/// T3-SYS-4: a non-finite value in loudness_envelope_db must not erase the whole envelope on
/// store/load, including legacy DB rows containing JSON `null`.
#[test]
fn review_envelope_with_nonfinite_value_roundtrip() {
    let mut rng = Rng(5);
    let dir = temp_dir("env_nan");
    let path = dir.join("library.db");
    let fid;
    {
        let mut db = Database::open(&path).unwrap();
        let root = db.upsert_root("/m", RootRole::Primary, false).unwrap();
        let mut a = gen_analysis(&mut rng);
        a.decode_error = None;
        a.loudness_envelope_db = vec![-20.0, f32::NEG_INFINITY, -18.0];
        let id = gen_identity(&mut rng, 0);
        fid = db
            .upsert_track_analysis(
                root.id,
                "x.flac",
                &id,
                &a,
                Some(("chromaprint_v2", &[1, 2, 3, 4])),
                None,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        let fp = db.load_fingerprint(fid, "chromaprint_v2").unwrap().unwrap();
        assert_eq!(
            fp.envelope_db,
            vec![-20.0f32, -120.0, -18.0],
            "envelope after store/load roundtrip: {:?}",
            fp.envelope_db
        );
    }

    // Legacy row containing literal JSON null must also degrade element-wise rather than returning [].
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE fingerprints SET envelope_json = '[-20.0, null, -18.0]' WHERE file_id = ?1",
            [fid],
        )
        .unwrap();
    }
    let db = Database::open_readonly(&path).unwrap();
    let fp = db.load_fingerprint(fid, "chromaprint_v2").unwrap().unwrap();
    assert_eq!(fp.envelope_db, vec![-20.0f32, -120.0, -18.0]);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Search -> MCP pages: walking search_tracks_paged with every limit visits every row exactly once.
#[test]
fn review_search_tracks_paged_walk_is_a_partition() {
    let mut rng = Rng(0x7777);
    let mut db = Database::open_in_memory().unwrap();
    let pri = db.upsert_root("/p", RootRole::Primary, false).unwrap();
    let alt = db.upsert_root("/a", RootRole::Alternative, false).unwrap();
    let mut a = gen_analysis(&mut rng);
    a.decode_error = None;
    let mut all = HashSet::new();
    for i in 0..37 {
        let root = if rng.below(2) == 0 { pri.id } else { alt.id };
        let rel = format!("{}/{}.flac", ["A", "a", "B"][rng.below(3)], i % 9);
        let id = gen_identity(&mut rng, i);
        if let Ok(fid) = db.upsert_track_analysis(
            root,
            &rel,
            &id,
            &a,
            None,
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
        ) {
            all.insert(fid);
        }
    }
    for limit in [1usize, 2, 3, 7, 36, 37, 200] {
        let mut seen = Vec::new();
        let mut offset = 0;
        loop {
            let (page, total) = db
                .search_tracks_paged(
                    &TrackSearchFilter::default(),
                    RANKING_VERSION,
                    limit,
                    offset,
                )
                .unwrap();
            assert_eq!(total, all.len());
            if page.is_empty() {
                break;
            }
            offset += page.len();
            seen.extend(page.into_iter().map(|v| v.file.id));
        }
        let uniq: HashSet<i64> = seen.iter().copied().collect();
        assert_eq!(
            uniq.len(),
            seen.len(),
            "limit {limit}: duplicates across pages"
        );
        assert_eq!(uniq, all, "limit {limit}: pages do not cover all rows");
    }
}
