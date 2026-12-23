// Review stage 3 (T3-SYS): reproductions of SYS-* findings at the mqd-db layer, plus fix checks
// for prior CR2 items that were judged FIXED.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use mqd_core::types::{
    DetectionRecord, DetectorVerdict, FileIdentity, FlacHeaderInfo, TrackAnalysis,
};
use mqd_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION, RANKING_VERSION};
use mqd_db::Database;
use mqd_db::models::RootRole;
use mqd_db::queries::RecommendationWriteItem;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mqd_review_sys_{label}_{}_{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

fn identity(i: u64) -> FileIdentity {
    FileIdentity {
        size: 1000 + i,
        mtime: 100 + i as i64,
        created_at: None,
        file_sha256: format!("{i:064x}"),
        head_hash: format!("{i:032x}"),
    }
}

fn analysis(dr: f64) -> TrackAnalysis {
    TrackAnalysis {
        header: FlacHeaderInfo {
            channels: 2,
            channel_mask: 3,
            sample_rate: 44_100,
            bits_per_sample: 16,
            tags: vec![("TITLE".into(), "t".into())],
            ..Default::default()
        },
        decoded_frames: 441_000,
        duration_s: 10.0,
        audio_md5: None,
        md5_matches: None,
        decode_error: None,
        metrics: BTreeMap::from([("dr".to_string(), dr)]),
        detections: vec![DetectionRecord::new("mqa_signal", DetectorVerdict::Negative, 0.9, serde_json::json!({}))],
        loudness_envelope_db: vec![-18.0],
        chromaprint_pcm_11025: Vec::new(),
    }
}

// ------------------------------------------------------------------ SYS repros

/// SYS-2: the post-scan stale-code purge (scanner step 5) must NOT delete rows that were not
/// rediscovered (unmounted NAS subfolder = empty dir), leaving them for step 6's >20% guard.
#[test]
fn review_sys2_stale_code_purge_bypasses_missing_guard() {
    let mut db = Database::open_in_memory().unwrap();
    let root = db.upsert_root("/music", RootRole::Primary, false).unwrap();
    // 8 rows under NAS/ analysed by an older binary (stale code checksum), never re-discovered.
    for i in 0..8u64 {
        db.upsert_track_analysis(root.id, &format!("NAS/{i}.flac"), &identity(i), &analysis(12.0), None, None, DETECTOR_VERSION, "old-binary")
            .unwrap();
    }
    // 2 local rows were re-analysed by this scan (fresh).
    for i in 8..10u64 {
        db.upsert_track_analysis(root.id, &format!("local/{i}.flac"), &identity(i), &analysis(12.0), None, None, DETECTOR_VERSION, CURRENT_CODE_CHECKSUM)
            .unwrap();
    }
    let present: HashSet<String> = ["local/8.flac", "local/9.flac"].iter().map(|s| s.to_string()).collect();

    // Scanner step 5 (present_rel passed so only rediscovered rows may be purged here).
    db.purge_stale_code_in_root_protected(root.id, DETECTOR_VERSION, CURRENT_CODE_CHECKSUM, &[], Some(&present), false).unwrap();
    // Scanner step 6 (force = false): 8/10 missing must trip the 20% guard.
    let step6 = db.purge_missing_in_root_safe(root.id, &present, &[], false, false);

    let nas_rows = db.list_all_files().unwrap().into_iter().filter(|f| f.rel_path.starts_with("NAS/")).count();
    assert_eq!(
        nas_rows, 8,
        "rows of not-rediscovered files were deleted by the stale-code purge (step6 = {step6:?}); \
         the H2 guard never got to see them"
    );
}

/// SYS-2 companion: a stale file that errored during this run (added to `protected_prefixes`)
/// survives `purge_stale_code_in_root_protected` even though it is in `present_rel`.
#[test]
fn review_sys2_stale_purge_skips_errored_file_protected_prefix() {
    let mut db = Database::open_in_memory().unwrap();
    let root = db.upsert_root("/music", RootRole::Primary, false).unwrap();
    db.upsert_track_analysis(root.id, "a/err.flac", &identity(1), &analysis(12.0), None, None, DETECTOR_VERSION, "old-binary")
        .unwrap();
    db.upsert_track_analysis(root.id, "a/ok.flac", &identity(2), &analysis(12.0), None, None, DETECTOR_VERSION, "old-binary")
        .unwrap();
    let present: HashSet<String> = ["a/err.flac", "a/ok.flac"].into_iter().map(str::to_string).collect();
    let protected = vec!["a/err.flac".to_string()];

    let rep = db
        .purge_stale_code_in_root_protected(
            root.id,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
            &protected,
            Some(&present),
            false,
        )
        .unwrap();
    assert_eq!(rep.stale_code_files, 1);
    let remaining: Vec<String> = db.list_all_files().unwrap().into_iter().map(|f| f.rel_path).collect();
    assert_eq!(remaining, vec!["a/err.flac".to_string()]);
}

/// SYS-3 DB-layer test: when `partial_scan_root` is provided (`--file-list`), rekey checks on-disk
/// existence for both SHA-256 moves and MD5 retags, still allows in-place retags, and rekeys when
/// the old path is genuinely gone.
#[test]
fn review_sys3_partial_scan_rekey_checks_disk_existence() {
    let dir = temp_dir("sys3_db");
    std::fs::create_dir_all(dir.join("a")).unwrap();
    std::fs::write(dir.join("a/x.flac"), b"dummy").unwrap();

    let mut db = Database::open_in_memory().unwrap();
    let root = db.upsert_root(&dir.to_string_lossy(), RootRole::Primary, false).unwrap();
    let mut an = analysis(12.0);
    an.header.streaminfo_md5 = Some("11111111111111111111111111111111".into());
    let id_orig = identity(1);
    let orig_fid = db
        .upsert_track_analysis(root.id, "a/x.flac", &id_orig, &an, None, None, DETECTOR_VERSION, CURRENT_CODE_CHECKSUM)
        .unwrap();

    let partial_present: HashSet<String> = ["b/y.flac".to_string()].into_iter().collect();

    // 1. SHA-256 copy while a/x.flac still exists on disk -> must NOT steal row.
    let res_sha = db
        .try_rekey_moved_or_retagged_file(
            root.id,
            "b/y.flac",
            &id_orig,
            None,
            None,
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
            &partial_present,
            Some(&dir),
        )
        .unwrap();
    assert_eq!(res_sha, None, "SHA-256 move fast path must not steal an existing file's row");

    // 2. MD5 retagged copy while a/x.flac still exists on disk -> must NOT steal row.
    let id_retag = identity(2);
    let res_md5 = db
        .try_rekey_moved_or_retagged_file(
            root.id,
            "b/y.flac",
            &id_retag,
            Some("11111111111111111111111111111111"),
            Some(10.0),
            Some(&[("TITLE".into(), "Copy".into())]),
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
            &partial_present,
            Some(&dir),
        )
        .unwrap();
    assert_eq!(res_md5, None, "MD5 retag fast path must not steal an existing file's row");

    // 3. In-place retag (old_rel == new_rel) while file exists -> MUST succeed.
    let inplace_present: HashSet<String> = ["a/x.flac".to_string()].into_iter().collect();
    let res_inplace = db
        .try_rekey_moved_or_retagged_file(
            root.id,
            "a/x.flac",
            &id_retag,
            Some("11111111111111111111111111111111"),
            Some(10.0),
            Some(&[("TITLE".into(), "Retagged".into())]),
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
            &inplace_present,
            Some(&dir),
        )
        .unwrap();
    assert_eq!(res_inplace, Some(orig_fid));

    // 4. Remove old path from disk -> move rekey MUST succeed.
    std::fs::remove_file(dir.join("a/x.flac")).unwrap();
    let res_moved = db
        .try_rekey_moved_or_retagged_file(
            root.id,
            "b/y.flac",
            &id_retag,
            None,
            None,
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
            &partial_present,
            Some(&dir),
        )
        .unwrap();
    assert_eq!(res_moved, Some(orig_fid));
    assert_eq!(db.list_all_files().unwrap()[0].rel_path, "b/y.flac");

    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------------------------ fix checks

/// CR2-M15: rescanning a changed file upserts in place: same files.id, recommendations survive.
#[test]
fn review_fixcheck_m15_rescan_preserves_id_and_recommendations() {
    let mut db = Database::open_in_memory().unwrap();
    let pri = db.upsert_root("/p", RootRole::Primary, false).unwrap();
    let alt = db.upsert_root("/a", RootRole::Alternative, false).unwrap();
    let cur = db.upsert_track_analysis(pri.id, "x.flac", &identity(1), &analysis(10.0), None, None, DETECTOR_VERSION, CURRENT_CODE_CHECKSUM).unwrap();
    let cand = db.upsert_track_analysis(alt.id, "y.flac", &identity(2), &analysis(12.0), None, None, DETECTOR_VERSION, CURRENT_CODE_CHECKSUM).unwrap();
    db.replace_comparisons_atomic(
        RANKING_VERSION,
        &[],
        &[RecommendationWriteItem {
            current_file_id: cur,
            candidate_file_id: cand,
            delta: 10.0,
            same_master: Some(true),
            reason: "r".into(),
            album_level: false,
            partial_album: false,
        }],
    )
    .unwrap();
    let cur2 = db.upsert_track_analysis(pri.id, "x.flac", &identity(3), &analysis(9.0), None, None, DETECTOR_VERSION, CURRENT_CODE_CHECKSUM).unwrap();
    assert_eq!(cur2, cur);
    assert_eq!(db.list_recommendations(RANKING_VERSION).unwrap().len(), 1);
    assert_eq!(db.load_metrics(cur).unwrap()["dr"], 9.0);
}

/// CR2-M16: an error row does not stay sticky once the file analyses cleanly.
#[test]
fn review_fixcheck_m16_error_row_not_sticky() {
    let mut db = Database::open_in_memory().unwrap();
    let root = db.upsert_root("/p", RootRole::Primary, false).unwrap();
    let id1 = db.upsert_failed_file(root.id, "x.flac", &identity(1), "boom", None, DETECTOR_VERSION, CURRENT_CODE_CHECKSUM).unwrap();
    let id2 = db.upsert_track_analysis(root.id, "x.flac", &identity(1), &analysis(10.0), None, None, DETECTOR_VERSION, CURRENT_CODE_CHECKSUM).unwrap();
    assert_eq!(id1, id2);
    let f = db.list_all_files().unwrap().into_iter().next().unwrap();
    assert_eq!(f.status, "ok");
    assert_eq!(f.error_message, None);
    assert!(db.load_detections(id2).unwrap().iter().all(|d| d.detector != "integrity_error"));
}

/// CR2-M17: read-only opens of a quiescent DB never create -wal/-shm sidecars.
#[test]
fn review_fixcheck_m17_readonly_open_creates_no_sidecars() {
    let dir = temp_dir("m17");
    let path = dir.join("library.db");
    {
        let mut db = Database::open(&path).unwrap();
        db.upsert_root("/p", RootRole::Primary, false).unwrap();
    }
    assert!(!sidecar(&path, "-wal").exists() && !sidecar(&path, "-shm").exists(), "precondition: quiescent DB");
    {
        let db = Database::open_readonly(&path).unwrap();
        assert!(db.is_read_only());
        assert_eq!(db.list_roots().unwrap().len(), 1);
        assert!(!sidecar(&path, "-wal").exists(), "-wal created by read-only open");
        assert!(!sidecar(&path, "-shm").exists(), "-shm created by read-only open");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// CR2-M29: open_existing on a typo path fails and does not create a new empty DB.
#[test]
fn review_fixcheck_m29_open_existing_typo_path_not_created() {
    let dir = temp_dir("m29");
    let path = dir.join("libary.db");
    assert!(Database::open_existing(&path).is_err());
    assert!(Database::open_readonly(&path).is_err());
    assert!(!path.exists(), "typo DB path was created");
    let _ = std::fs::remove_dir_all(&dir);
}

/// CR2-H2: missing-file purge refuses to delete >20% of a root (empty mountpoint) without --force.
#[test]
fn review_fixcheck_h2_missing_purge_guard() {
    let mut db = Database::open_in_memory().unwrap();
    let root = db.upsert_root("/p", RootRole::Primary, false).unwrap();
    for i in 0..10u64 {
        db.upsert_track_analysis(root.id, &format!("{i}.flac"), &identity(i), &analysis(10.0), None, None, DETECTOR_VERSION, CURRENT_CODE_CHECKSUM)
            .unwrap();
    }
    let empty = HashSet::new();
    let err = db.purge_missing_in_root_safe(root.id, &empty, &[], false, false).unwrap_err();
    assert!(err.contains("refusing to purge"), "{err}");
    assert_eq!(db.list_all_files().unwrap().len(), 10);
    // Root itself unreadable ("" prefix) => skip entirely even with force.
    assert_eq!(db.purge_missing_in_root_safe(root.id, &empty, &[String::new()], true, false).unwrap(), 0);
    // One genuinely missing file (10%) is purged without force.
    let present: HashSet<String> = (1..10).map(|i| format!("{i}.flac")).collect();
    assert_eq!(db.purge_missing_in_root_safe(root.id, &present, &[], false, false).unwrap(), 1);
    assert_eq!(db.list_all_files().unwrap().len(), 9);
}

/// CR2-Low: purge --dry-run does not double count files matching several criteria.
#[test]
fn review_fixcheck_purge_dry_run_no_double_count() {
    let mut db = Database::open_in_memory().unwrap();
    let root = db.upsert_root("/p", RootRole::Primary, false).unwrap();
    for i in 0..3u64 {
        db.upsert_track_analysis(root.id, &format!("{i}.flac"), &identity(i), &analysis(10.0), None, None, DETECTOR_VERSION, "old")
            .unwrap();
    }
    // stale-code AND expired (older_than = -1 s => everything is "older")
    let rep = db.purge_combined(true, false, Some(-1), DETECTOR_VERSION, CURRENT_CODE_CHECKSUM, false, true).unwrap();
    assert!(rep.dry_run);
    assert_eq!(rep.total_files_removed, 3, "{rep:?}");
    assert_eq!(db.list_all_files().unwrap().len(), 3, "dry run must not delete");
}
