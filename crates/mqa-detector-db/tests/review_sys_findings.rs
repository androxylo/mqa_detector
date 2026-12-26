// Review stage 3 (T3-SYS): reproductions of SYS-* findings at the mqa-detector-db layer, plus fix checks
// for prior CR2 items that were judged FIXED.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use mqa_detector_core::scoring::{DimensionScores, ScoreResult};
use mqa_detector_core::types::{
    DetectionRecord, DetectorVerdict, FileIdentity, FlacHeaderInfo, QualityGrade, TrackAnalysis,
};
use mqa_detector_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION, RANKING_VERSION};
use mqa_detector_db::Database;
use mqa_detector_db::models::RootRole;
use mqa_detector_db::queries::RecommendationWriteItem;
use mqa_detector_db::stats::{compute_library_stats, render_stats_text};
use rusqlite::Connection;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "mqd_review_sys_{label}_{}_{id}",
        std::process::id()
    ));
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
        mtime_subsec_ns: 0,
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
        detections: vec![DetectionRecord::new(
            "mqa_signal",
            DetectorVerdict::Negative,
            0.9,
            serde_json::json!({}),
        )],
        loudness_envelope_db: vec![-18.0],
        chromaprint_pcm_11025: Vec::new(),
    }
}

fn score(v: f64, grade: QualityGrade, explanation: &str) -> ScoreResult {
    ScoreResult {
        score: v,
        grade,
        hard_gate: None,
        dims: DimensionScores {
            source_authenticity: 40.0,
            dynamics: 20.0,
            mastering_defects: 10.0,
            channel_authenticity: 5.0,
            resolution: 2.0,
        },
        deductions: Vec::new(),
        explanation: explanation.into(),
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
        db.upsert_track_analysis(
            root.id,
            &format!("NAS/{i}.flac"),
            &identity(i),
            &analysis(12.0),
            None,
            None,
            DETECTOR_VERSION,
            "old-binary",
        )
        .unwrap();
    }
    // 2 local rows were re-analysed by this scan (fresh).
    for i in 8..10u64 {
        db.upsert_track_analysis(
            root.id,
            &format!("local/{i}.flac"),
            &identity(i),
            &analysis(12.0),
            None,
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
        )
        .unwrap();
    }
    let present: HashSet<String> = ["local/8.flac", "local/9.flac"]
        .iter()
        .map(|s| s.to_string())
        .collect();

    // Scanner step 5 (present_rel passed so only rediscovered rows may be purged here).
    db.purge_stale_code_in_root_protected(
        root.id,
        DETECTOR_VERSION,
        CURRENT_CODE_CHECKSUM,
        &[],
        Some(&present),
        false,
    )
    .unwrap();
    // Scanner step 6 (force = false): 8/10 missing must trip the 20% guard.
    let step6 = db.purge_missing_in_root_safe(root.id, &present, &[], false, false);

    let nas_rows = db
        .list_all_files()
        .unwrap()
        .into_iter()
        .filter(|f| f.rel_path.starts_with("NAS/"))
        .count();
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
    db.upsert_track_analysis(
        root.id,
        "a/err.flac",
        &identity(1),
        &analysis(12.0),
        None,
        None,
        DETECTOR_VERSION,
        "old-binary",
    )
    .unwrap();
    db.upsert_track_analysis(
        root.id,
        "a/ok.flac",
        &identity(2),
        &analysis(12.0),
        None,
        None,
        DETECTOR_VERSION,
        "old-binary",
    )
    .unwrap();
    let present: HashSet<String> = ["a/err.flac", "a/ok.flac"]
        .into_iter()
        .map(str::to_string)
        .collect();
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
    let remaining: Vec<String> = db
        .list_all_files()
        .unwrap()
        .into_iter()
        .map(|f| f.rel_path)
        .collect();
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
    let root = db
        .upsert_root(&dir.to_string_lossy(), RootRole::Primary, false)
        .unwrap();
    let mut an = analysis(12.0);
    an.header.streaminfo_md5 = Some("11111111111111111111111111111111".into());
    let id_orig = identity(1);
    let orig_fid = db
        .upsert_track_analysis(
            root.id,
            "a/x.flac",
            &id_orig,
            &an,
            None,
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
        )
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
    assert_eq!(
        res_sha, None,
        "SHA-256 move fast path must not steal an existing file's row"
    );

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
    assert_eq!(
        res_md5, None,
        "MD5 retag fast path must not steal an existing file's row"
    );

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
    let cur = db
        .upsert_track_analysis(
            pri.id,
            "x.flac",
            &identity(1),
            &analysis(10.0),
            None,
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
        )
        .unwrap();
    let cand = db
        .upsert_track_analysis(
            alt.id,
            "y.flac",
            &identity(2),
            &analysis(12.0),
            None,
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
        )
        .unwrap();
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
    let cur2 = db
        .upsert_track_analysis(
            pri.id,
            "x.flac",
            &identity(3),
            &analysis(9.0),
            None,
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
        )
        .unwrap();
    assert_eq!(cur2, cur);
    assert_eq!(db.list_recommendations(RANKING_VERSION).unwrap().len(), 1);
    assert_eq!(db.load_metrics(cur).unwrap()["dr"], 9.0);
}

/// CR2-M16: an error row does not stay sticky once the file analyses cleanly.
#[test]
fn review_fixcheck_m16_error_row_not_sticky() {
    let mut db = Database::open_in_memory().unwrap();
    let root = db.upsert_root("/p", RootRole::Primary, false).unwrap();
    let id1 = db
        .upsert_failed_file(
            root.id,
            "x.flac",
            &identity(1),
            "boom",
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
        )
        .unwrap();
    let id2 = db
        .upsert_track_analysis(
            root.id,
            "x.flac",
            &identity(1),
            &analysis(10.0),
            None,
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
        )
        .unwrap();
    assert_eq!(id1, id2);
    let f = db.list_all_files().unwrap().into_iter().next().unwrap();
    assert_eq!(f.status, "ok");
    assert_eq!(f.error_message, None);
    assert!(
        db.load_detections(id2)
            .unwrap()
            .iter()
            .all(|d| d.detector != "integrity_error")
    );
}

/// CR2-M17 + SYS-5: `open_readonly_immutable` creates no -wal/-shm sidecars; `open_readonly`
/// never mutates DB bytes or creates `-wal` (it may create `-shm` for WAL MVCC lock safety
/// against concurrent writers).
#[test]
fn review_fixcheck_m17_readonly_open_creates_no_sidecars() {
    let dir = temp_dir("m17");
    let path = dir.join("library.db");
    {
        let mut db = Database::open(&path).unwrap();
        db.upsert_root("/p", RootRole::Primary, false).unwrap();
    }
    assert!(
        !sidecar(&path, "-wal").exists() && !sidecar(&path, "-shm").exists(),
        "precondition: quiescent DB"
    );
    let sha_before = mqa_detector_core::hash::compute_file_identity(&path)
        .unwrap()
        .file_sha256;
    {
        let imm = Database::open_readonly_immutable(&path).unwrap();
        assert!(imm.is_read_only());
        assert_eq!(imm.list_roots().unwrap().len(), 1);
        assert!(
            !sidecar(&path, "-wal").exists(),
            "-wal created by immutable read-only open"
        );
        assert!(
            !sidecar(&path, "-shm").exists(),
            "-shm created by immutable read-only open"
        );
    }
    {
        let db = Database::open_readonly(&path).unwrap();
        assert!(db.is_read_only());
        assert_eq!(db.list_roots().unwrap().len(), 1);
        assert_eq!(
            std::fs::metadata(sidecar(&path, "-wal"))
                .map(|m| m.len())
                .unwrap_or(0),
            0,
            "read-only open must never write frames to -wal"
        );
    }
    let sha_after = mqa_detector_core::hash::compute_file_identity(&path)
        .unwrap()
        .file_sha256;
    assert_eq!(sha_before, sha_after, "read-only open modified DB bytes");
    let _ = std::fs::remove_dir_all(&dir);
}

/// SYS-6: init_schema leaves foreign SQLite DBs untouched (journal_mode and sidecars) on refusal.
#[test]
fn review_sys6_foreign_db_left_untouched_on_refusal() {
    let mut problems = Vec::new();
    for (label, setup) in [
        (
            "foreign_app_id",
            "PRAGMA application_id = 305419896; CREATE TABLE other_app (x INTEGER); INSERT INTO other_app VALUES (1);",
        ),
        (
            "no_meta_table",
            "CREATE TABLE other_app (x INTEGER); INSERT INTO other_app VALUES (1);",
        ),
    ] {
        let dir = temp_dir(label);
        let path = dir.join("data.sqlite");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(setup).unwrap();
            let mode: String = c
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap();
            assert_eq!(mode, "delete");
        }
        let err_open = Database::open(&path)
            .err()
            .expect("open must refuse foreign DB");
        assert!(err_open.contains("refusing"), "{label} open: {err_open}");
        let err_exist = Database::open_existing(&path)
            .err()
            .expect("open_existing must refuse foreign DB");
        assert!(
            err_exist.contains("refusing"),
            "{label} open_existing: {err_exist}"
        );
        if sidecar(&path, "-wal").exists() || sidecar(&path, "-shm").exists() {
            problems.push(format!(
                "{label}: refused foreign DB created -wal/-shm sidecar"
            ));
        }
        let c = Connection::open(&path).unwrap();
        let mode: String = c
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        drop(c);
        if mode != "delete" {
            problems.push(format!(
                "{label}: refused foreign DB was permanently switched to journal_mode={mode}"
            ));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// SYS-7: `stats` text output strips ANSI escapes and escapes newlines/CR/bidi overrides.
#[test]
fn review_sys7_stats_text_strips_terminal_escapes() {
    let mut db = Database::open_in_memory().unwrap();
    let root = db.upsert_root("/music", RootRole::Primary, false).unwrap();
    let evil = "Evil/\u{1b}]52;c;ZXZpbA==\u{7}\u{1b}[2J\n\r\u{202E}x.flac";
    let fid = db
        .upsert_track_analysis(
            root.id,
            evil,
            &identity(1),
            &analysis(3.0),
            None,
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
        )
        .unwrap();
    db.upsert_score(
        fid,
        RANKING_VERSION,
        "w",
        &score(
            12.0,
            QualityGrade::F,
            "bad \u{1b}[31mred\nforged\u{202E}line",
        ),
    )
    .unwrap();
    let st = compute_library_stats(&db, None, 10).unwrap();
    let text = render_stats_text(&st);
    assert!(
        text.contains("x.flac"),
        "worst-tracks section should list the file:\n{text}"
    );
    assert!(
        text.contains("\\n\\r\\u{202E}x.flac"),
        "missing escaped markers:\n{text}"
    );
    assert!(
        text.contains("bad red\\nforged\\u{202E}line"),
        "explanation not sanitized as single line:\n{text}"
    );
    let bad: Vec<char> = text
        .chars()
        .filter(|c| {
            let code = *c as u32;
            (code < 0x20 && *c != '\n' && *c != '\t')
                || code == 0x7F
                || (0x80..=0x9F).contains(&code)
                || matches!(*c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
        })
        .collect();
    assert!(
        bad.is_empty(),
        "stats text contains raw control/bidi characters {bad:?}"
    );
}

/// SYS-9: `find_file_by_query_no_fs` matches verbatim Windows prefixes via string comparison and
/// refuses UNC-like strings without touching the filesystem.
#[test]
fn review_sys9_find_file_no_fs_and_unc_guard() {
    let mut db = Database::open_in_memory().unwrap();
    let root = db
        .upsert_root(r"\\?\C:\Music\Primary", RootRole::Primary, false)
        .unwrap();
    db.upsert_track_analysis(
        root.id,
        "Artist/Album/01.flac",
        &identity(1),
        &analysis(12.0),
        None,
        None,
        DETECTOR_VERSION,
        CURRENT_CODE_CHECKSUM,
    )
    .unwrap();

    let found = db
        .find_file_by_query_no_fs(r"C:\Music\Primary\Artist\Album\01.flac")
        .unwrap();
    assert!(found.is_some(), "expected verbatim prefix strip match");
    assert_eq!(found.unwrap().rel_path, "Artist/Album/01.flac");

    let unc = db
        .find_file_by_query_no_fs(r"\\nonexistent-host.invalid\share\01.flac")
        .unwrap();
    assert!(unc.is_none(), "UNC query must not match unrelated track");
    let unc_fs = db
        .find_file_by_query(r"\\nonexistent-host.invalid\share\01.flac")
        .unwrap();
    assert!(unc_fs.is_none(), "UNC query with fs enabled must not match");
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
        db.upsert_track_analysis(
            root.id,
            &format!("{i}.flac"),
            &identity(i),
            &analysis(10.0),
            None,
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
        )
        .unwrap();
    }
    let empty = HashSet::new();
    let err = db
        .purge_missing_in_root_safe(root.id, &empty, &[], false, false)
        .unwrap_err();
    assert!(err.contains("refusing to purge"), "{err}");
    assert_eq!(db.list_all_files().unwrap().len(), 10);
    // Root itself unreadable ("" prefix) => skip entirely even with force.
    assert_eq!(
        db.purge_missing_in_root_safe(root.id, &empty, &[String::new()], true, false)
            .unwrap(),
        0
    );
    // One genuinely missing file (10%) is purged without force.
    let present: HashSet<String> = (1..10).map(|i| format!("{i}.flac")).collect();
    assert_eq!(
        db.purge_missing_in_root_safe(root.id, &present, &[], false, false)
            .unwrap(),
        1
    );
    assert_eq!(db.list_all_files().unwrap().len(), 9);
}

/// CR2-Low: purge --dry-run does not double count files matching several criteria.
#[test]
fn review_fixcheck_purge_dry_run_no_double_count() {
    let mut db = Database::open_in_memory().unwrap();
    let root = db.upsert_root("/p", RootRole::Primary, false).unwrap();
    for i in 0..3u64 {
        db.upsert_track_analysis(
            root.id,
            &format!("{i}.flac"),
            &identity(i),
            &analysis(10.0),
            None,
            None,
            DETECTOR_VERSION,
            "old",
        )
        .unwrap();
    }
    // stale-code AND expired (older_than = -1 s => everything is "older")
    let rep = db
        .purge_combined(
            true,
            false,
            Some(-1),
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
            false,
            true,
        )
        .unwrap();
    assert!(rep.dry_run);
    assert_eq!(rep.total_files_removed, 3, "{rep:?}");
    assert_eq!(
        db.list_all_files().unwrap().len(),
        3,
        "dry run must not delete"
    );
}

#[cfg(unix)]
#[test]
fn unix_lookup_prefers_case_sensitive_and_preserves_literal_backslash() {
    let mut db = Database::open_in_memory().unwrap();
    let root = db.upsert_root("/music", RootRole::Primary, false).unwrap();
    db.upsert_track_analysis(
        root.id,
        "Album/Track.flac",
        &identity(1),
        &analysis(10.0),
        None,
        None,
        DETECTOR_VERSION,
        CURRENT_CODE_CHECKSUM,
    )
    .unwrap();
    db.upsert_track_analysis(
        root.id,
        "album/track.flac",
        &identity(2),
        &analysis(11.0),
        None,
        None,
        DETECTOR_VERSION,
        CURRENT_CODE_CHECKSUM,
    )
    .unwrap();
    db.upsert_track_analysis(
        root.id,
        "A/b\\c.flac",
        &identity(3),
        &analysis(12.0),
        None,
        None,
        DETECTOR_VERSION,
        CURRENT_CODE_CHECKSUM,
    )
    .unwrap();

    // Case-only-different files are unambiguously distinguished by exact case on Unix.
    let m1 = db
        .find_file_by_query("/music/Album/Track.flac")
        .unwrap()
        .unwrap();
    assert_eq!(m1.rel_path, "Album/Track.flac");
    let m2 = db
        .find_file_by_query("/music/album/track.flac")
        .unwrap()
        .unwrap();
    assert_eq!(m2.rel_path, "album/track.flac");

    // Literal backslash in Unix filename is preserved (not turned into '/').
    let m3 = db
        .find_file_by_query("/music/A/b\\c.flac")
        .unwrap()
        .unwrap();
    assert_eq!(m3.rel_path, "A/b\\c.flac");
}

#[cfg(windows)]
#[test]
fn windows_lookup_resolves_junction_pointing_to_registered_root() {
    let base = std::env::temp_dir().join(format!("mqd_win_junction_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let real_root = base.join("real_music");
    let link_root = base.join("music_junction");
    std::fs::create_dir_all(real_root.join("Album")).unwrap();
    let track = real_root.join("Album").join("song.flac");
    std::fs::write(&track, b"dummy").unwrap();

    // Create an NTFS directory junction via `cmd /c mklink /J` (no admin elevation required).
    let status = std::process::Command::new("cmd")
        .args([
            "/c",
            "mklink",
            "/J",
            link_root.to_str().unwrap(),
            real_root.to_str().unwrap(),
        ])
        .output();
    let Ok(out) = status else {
        let _ = std::fs::remove_dir_all(&base);
        return;
    };
    if !out.status.success() {
        let _ = std::fs::remove_dir_all(&base);
        return;
    }

    let canon_root = std::fs::canonicalize(&real_root).unwrap();
    let mut db = Database::open_in_memory().unwrap();
    let root = db
        .upsert_root(canon_root.to_str().unwrap(), RootRole::Primary, false)
        .unwrap();
    db.upsert_track_analysis(
        root.id,
        "Album/song.flac",
        &identity(1),
        &analysis(10.0),
        None,
        None,
        DETECTOR_VERSION,
        CURRENT_CODE_CHECKSUM,
    )
    .unwrap();

    let via_junction = link_root.join("Album").join("song.flac");
    let found = db
        .find_file_by_query(via_junction.to_str().unwrap())
        .expect("junction lookup should not error")
        .expect("junction path must resolve to registered root file");
    assert_eq!(found.rel_path, "Album/song.flac");

    let _ = std::process::Command::new("cmd")
        .args(["/c", "rmdir", link_root.to_str().unwrap()])
        .output();
    let _ = std::fs::remove_dir_all(&base);
}
