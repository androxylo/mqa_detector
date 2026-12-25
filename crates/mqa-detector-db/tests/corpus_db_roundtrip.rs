// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Opt-in real-audio DB store/load round-trip test (Proposal 9).
//! Skips cleanly and passes when `MQD_TEST_CORPUS` is unset.

#[path = "../../mqa-detector-core/tests/common/corpus.rs"]
mod corpus;

use mqa_detector_core::detectors::analyze_flac_file_with_identity;
use mqa_detector_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION, RANKING_VERSION};
use mqa_detector_db::Database;
use mqa_detector_db::models::RootRole;

fn lenient_eq_f64(a: f64, b: f64) -> bool {
    if a.is_finite() && b.is_finite() {
        a.to_bits() == b.to_bits()
    } else {
        !b.is_finite() || (a.is_nan() && b.is_nan()) || (a.is_infinite() && b == -120.0)
    }
}

#[test]
fn corpus_db_store_load_roundtrip() {
    let Some(c) = corpus::open("corpus_db_store_load_roundtrip", &["flac"]) else {
        return;
    };
    let mut db = Database::open_in_memory().unwrap();
    let root = db
        .upsert_root("/corpus_virtual_root", RootRole::Primary, false)
        .unwrap();

    c.each("corpus_db_store_load_roundtrip", |p, rel| {
        let (identity, analysis) =
            analyze_flac_file_with_identity(p).unwrap_or_else(|e| panic!("{rel}: {e}"));
        let id = db
            .upsert_track_analysis(
                root.id,
                rel,
                &identity,
                &analysis,
                Some(("chromaprint_v2", &[1u8, 2, 3, 4])),
                None,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        let file = db
            .list_all_files()
            .unwrap()
            .into_iter()
            .find(|f| f.id == id)
            .unwrap();
        let view = db.load_full_view(file, RANKING_VERSION).unwrap();

        assert_eq!(view.file.size, identity.size, "{rel}");
        assert_eq!(view.file.mtime, identity.mtime, "{rel}");
        assert_eq!(view.file.file_sha256, identity.file_sha256, "{rel}");
        assert_eq!(view.file.head_hash, identity.head_hash, "{rel}");
        assert_eq!(view.tags, analysis.header.tags, "{rel}: tags order/content");

        assert_eq!(
            view.metrics.len(),
            analysis.metrics.len(),
            "{rel}: metrics len"
        );
        for (k, &orig) in &analysis.metrics {
            let loaded = view.metrics[k];
            assert!(
                lenient_eq_f64(orig, loaded),
                "{rel}: metric '{k}' roundtrip {orig} -> {loaded}"
            );
        }

        assert_eq!(
            view.detections.len(),
            analysis.detections.len(),
            "{rel}: detections len"
        );
        for orig_d in &analysis.detections {
            let loaded_d = view
                .detections
                .iter()
                .find(|d| d.detector == orig_d.detector)
                .unwrap_or_else(|| panic!("{rel}: missing detector {}", orig_d.detector));
            assert_eq!(
                loaded_d.verdict, orig_d.verdict,
                "{rel}: {}",
                orig_d.detector
            );
            assert!(
                (loaded_d.confidence - orig_d.confidence).abs() < 1e-9,
                "{rel}: {} conf",
                orig_d.detector
            );
            assert_eq!(
                loaded_d.detail, orig_d.detail,
                "{rel}: {} detail",
                orig_d.detector
            );
        }

        let fp = view.fingerprint.expect("fingerprint stored");
        assert_eq!(fp.envelope_db.len(), analysis.loudness_envelope_db.len());
        for (i, (&orig_e, &load_e)) in analysis
            .loudness_envelope_db
            .iter()
            .zip(fp.envelope_db.iter())
            .enumerate()
        {
            if orig_e.is_finite() {
                assert!(
                    (orig_e - load_e).abs() < 1e-5,
                    "{rel}: envelope[{i}] {orig_e} != {load_e}"
                );
            }
        }
    });
}
