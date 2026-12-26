// Review stage 3 (T3-SYS): production-path comparison tests (DB -> run_comparison -> DB) and the
// Chromaprint BLOB codec roundtrip.

use std::collections::BTreeMap;

use mqa_detector_core::scoring::{DimensionScores, ScoreResult};
use mqa_detector_core::types::{FileIdentity, FlacHeaderInfo, QualityGrade, TrackAnalysis};
use mqa_detector_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION, RANKING_VERSION};
use mqa_detector_db::Database;
use mqa_detector_db::models::RootRole;
use mqa_detector_match::compare::{CompareOptions, run_comparison};
use mqa_detector_match::fingerprint::{
    CHROMAPRINT_ALGO, compute_chromaprint_bytes, decode_chromaprint_bytes,
};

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

fn encode_words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn flip_low_bits(base: &[u32], n: u32) -> Vec<u32> {
    let mask = if n == 0 { 0 } else { (1u32 << n) - 1 };
    base.iter().map(|w| w ^ mask).collect()
}

struct Track<'a> {
    rel: &'a str,
    score: f64,
    dr: f64,
    fp: Vec<u32>,
}

fn add_track(db: &mut Database, root_id: i64, n: u64, t: &Track<'_>) -> i64 {
    let identity = FileIdentity {
        size: 1000 + n,
        mtime: 1,
        mtime_subsec_ns: 0,
        created_at: None,
        file_sha256: format!("{n:064x}"),
        head_hash: format!("{n:032x}"),
    };
    let analysis = TrackAnalysis {
        header: FlacHeaderInfo {
            channels: 2,
            channel_mask: 3,
            sample_rate: 44_100,
            bits_per_sample: 16,
            ..Default::default()
        },
        decoded_frames: 44_100 * 200,
        duration_s: 200.0,
        audio_md5: None,
        md5_matches: None,
        decode_error: None,
        metrics: BTreeMap::from([("dr".to_string(), t.dr)]),
        detections: Vec::new(),
        loudness_envelope_db: Vec::new(),
        chromaprint_pcm_11025: Vec::new(),
    };
    let bytes = encode_words(&t.fp);
    let id = db
        .upsert_track_analysis(
            root_id,
            t.rel,
            &identity,
            &analysis,
            Some((CHROMAPRINT_ALGO, &bytes)),
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
        )
        .unwrap();
    let sc = ScoreResult {
        score: t.score,
        grade: if t.score >= 85.0 {
            QualityGrade::A
        } else if t.score >= 70.0 {
            QualityGrade::B
        } else {
            QualityGrade::C
        },
        hard_gate: None,
        dims: DimensionScores {
            source_authenticity: 30.0,
            dynamics: 25.0,
            mastering_defects: 15.0,
            channel_authenticity: 8.0,
            resolution: 5.0,
        },
        deductions: Vec::new(),
        explanation: String::new(),
    };
    db.upsert_score(id, RANKING_VERSION, "w", &sc).unwrap();
    id
}

/// Builds primary + two alternatives on the real DB and returns (candidate id recommended, ids).
fn run_case(pri: Track<'_>, alt_a: Track<'_>, alt_b: Track<'_>) -> (Vec<i64>, i64, i64) {
    let mut db = Database::open_in_memory().unwrap();
    let p = db.upsert_root("/p", RootRole::Primary, false).unwrap();
    let a = db.upsert_root("/a", RootRole::Alternative, false).unwrap();
    add_track(&mut db, p.id, 1, &pri);
    let id_a = add_track(&mut db, a.id, 2, &alt_a);
    let id_b = add_track(&mut db, a.id, 3, &alt_b);
    run_comparison(&mut db, None, None, &CompareOptions::default()).unwrap();
    let recs: Vec<i64> = db
        .list_recommendations(RANKING_VERSION)
        .unwrap()
        .into_iter()
        .filter(|r| !r.album_level)
        .map(|r| r.candidate_file_id)
        .collect();
    (recs, id_a, id_b)
}

fn base_fp() -> Vec<u32> {
    (0..32u32)
        .map(|i| 0x1357_9BDFu32.wrapping_mul(i + 3))
        .collect()
}

/// SYS-1 (M21 scenario on the production path): Alt A has the higher fingerprint similarity
/// (0.969) and higher score but fails the DR guard; Alt B (sim 0.9375, DR 12) passes.
/// rank_candidates orders [B, A]; the per-album assignment must not re-sort by similarity.
#[test]
fn review_sys1_production_path_guard_passing_candidate_is_recommended() {
    let base = base_fp();
    let (recs, id_a, id_b) = run_case(
        Track {
            rel: "Artist/Album/01.flac",
            score: 65.0,
            dr: 12.0,
            fp: base.clone(),
        },
        Track {
            rel: "Artist/Album/01.flac",
            score: 92.0,
            dr: 6.0,
            fp: flip_low_bits(&base, 1),
        },
        Track {
            rel: "Artist/Album (Remaster)/01.flac",
            score: 85.0,
            dr: 12.0,
            fp: flip_low_bits(&base, 2),
        },
    );
    assert!(
        !recs.contains(&id_a),
        "DR-failing candidate must never be recommended"
    );
    assert_eq!(
        recs,
        vec![id_b],
        "expected the guard-passing alternative B to be recommended; got {recs:?}"
    );
}

/// SYS-1 second scenario: both candidates pass all guards and are inside the 0.03 similarity band;
/// the higher-quality one (B, score 92) must win over the higher-similarity one (A, score 80).
#[test]
fn review_sys1_production_path_better_candidate_wins_within_band() {
    let base = base_fp();
    let (recs, _id_a, id_b) = run_case(
        Track {
            rel: "Artist/Album/01.flac",
            score: 65.0,
            dr: 12.0,
            fp: base.clone(),
        },
        Track {
            rel: "Artist/Album/01.flac",
            score: 80.0,
            dr: 12.0,
            fp: flip_low_bits(&base, 1),
        },
        Track {
            rel: "Artist/Album (Remaster)/01.flac",
            score: 92.0,
            dr: 12.0,
            fp: flip_low_bits(&base, 2),
        },
    );
    assert_eq!(
        recs,
        vec![id_b],
        "expected best-quality candidate B; got {recs:?}"
    );
}

/// Control for the SYS-1 repros: with B given the higher similarity, B is recommended, proving B
/// itself passes every guard and the only difference is the similarity-first assignment sort.
#[test]
fn review_sys1_control_b_recommended_when_it_also_has_higher_similarity() {
    let base = base_fp();
    let (recs, _id_a, id_b) = run_case(
        Track {
            rel: "Artist/Album/01.flac",
            score: 65.0,
            dr: 12.0,
            fp: base.clone(),
        },
        Track {
            rel: "Artist/Album/01.flac",
            score: 92.0,
            dr: 6.0,
            fp: flip_low_bits(&base, 2),
        },
        Track {
            rel: "Artist/Album (Remaster)/01.flac",
            score: 85.0,
            dr: 12.0,
            fp: flip_low_bits(&base, 1),
        },
    );
    assert_eq!(recs, vec![id_b]);
}

/// Fix check (CR2-Low "missing DR scores 22.5; NaN dr_cand passes"): a candidate whose DR is
/// non-finite is never stored (metrics filter) and must not be recommended over a DR-12 primary.
#[test]
fn review_fixcheck_nan_dr_candidate_not_recommended() {
    let base = base_fp();
    let (recs, id_a, _id_b) = run_case(
        Track {
            rel: "Artist/Album/01.flac",
            score: 60.0,
            dr: 12.0,
            fp: base.clone(),
        },
        Track {
            rel: "Artist/Album/01.flac",
            score: 95.0,
            dr: f64::NAN,
            fp: flip_low_bits(&base, 1),
        },
        Track {
            rel: "Other/Thing/01.flac",
            score: 10.0,
            dr: 12.0,
            fp: vec![0xFFFF_FFFF; 32],
        },
    );
    assert!(
        !recs.contains(&id_a),
        "NaN-DR candidate recommended: {recs:?}"
    );
}

/// Chromaprint BLOB codec: words -> LE bytes -> decode == words, and decode -> encode is byte-equal.
#[test]
fn review_chromaprint_blob_codec_roundtrip_generated() {
    let mut rng = Rng(0xC0FF_EE11);
    for case in 0..500 {
        let len = match case % 5 {
            0 => 0,
            1 => 1,
            _ => (rng.next() % 2000) as usize,
        };
        let words: Vec<u32> = (0..len)
            .map(|_| match rng.next() % 4 {
                0 => [0u32, u32::MAX, 0x8000_0000, 1][(rng.next() % 4) as usize],
                _ => rng.next() as u32,
            })
            .collect();
        let bytes = encode_words(&words);
        let decoded = decode_chromaprint_bytes(&bytes);
        assert_eq!(decoded, words);
        assert_eq!(encode_words(&decoded), bytes);
    }
}

/// compute_chromaprint_bytes output decodes to whole words and re-encodes byte-identically.
#[test]
fn review_compute_chromaprint_bytes_decode_reencode() {
    let mut rng = Rng(77);
    let pcm: Vec<i16> = (0..11_025 * 6)
        .map(|i| {
            let t = i as f64 / 11_025.0;
            let tone =
                (2.0 * std::f64::consts::PI * (220.0 + 50.0 * (t * 0.7).sin()) * t).sin() * 9000.0;
            (tone + ((rng.next() % 2001) as f64 - 1000.0)) as i16
        })
        .collect();
    let bytes = compute_chromaprint_bytes(&pcm).expect("fingerprint for 6 s of audio");
    assert_eq!(bytes.len() % 4, 0);
    let words = decode_chromaprint_bytes(&bytes);
    assert_eq!(words.len() * 4, bytes.len());
    assert_eq!(encode_words(&words), bytes);
    // Below the 2-second minimum there is no fingerprint.
    assert!(compute_chromaprint_bytes(&pcm[..11_025]).is_none());
}
