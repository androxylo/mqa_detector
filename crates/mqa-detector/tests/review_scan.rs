// Review stage 3 (T3-SYS): end-to-end scan tests for --file-list, stale-code purge guard, and
// on-disk path <-> rel_path roundtrips (SYS-2, SYS-3, SYS-4, T3-SYS-5).

use std::collections::BTreeMap;
use std::f64::consts::PI;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use flac_codec::encode::{FlacSampleWriter, Options};
use mqa_detector_core::DETECTOR_VERSION;
use mqa_detector_core::types::{FileIdentity, FlacHeaderInfo, TrackAnalysis};
use mqa_detector_db::Database;
use mqa_detector_db::models::RootRole;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);
impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "mqd_review_scan_{prefix}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        // Canonicalise off Windows (macOS /var -> /private/var) while avoiding \\?\ prefixes on Windows.
        #[cfg(not(windows))]
        let p = fs::canonicalize(&p).unwrap();
        Self(p)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_flac(path: &Path, seed: f64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let sr = 44_100u32;
    let n = sr as usize * 3;
    let mut pcm = Vec::with_capacity(n * 2);
    for i in 0..n {
        let t = i as f64 / sr as f64;
        let env = if i % (sr as usize / 2) < 600 {
            0.8
        } else {
            0.08
        };
        let l = env
            * (0.5 * (2.0 * PI * (330.0 + seed) * t).sin() + 0.2 * (2.0 * PI * 9_000.0 * t).sin());
        let r = env
            * (0.5 * (2.0 * PI * (331.0 + seed) * t).cos() + 0.2 * (2.0 * PI * 11_000.0 * t).sin());
        pcm.push((l * 30_000.0) as i32);
        pcm.push((r * 30_000.0) as i32);
    }
    let opts = Options::fast()
        .no_seektable()
        .overwrite()
        .tag("TITLE", "t")
        .tag("ARTIST", "a");
    let mut w = FlacSampleWriter::create(path, opts, sr, 16, 2, Some(pcm.len() as u64)).unwrap();
    w.write(&pcm).unwrap();
    w.finalize().unwrap();
}

fn run(db: &Path, args: &[&str]) -> Output {
    let out = Command::new(env!("CARGO_BIN_EXE_mqa-detector"))
        .arg("--db")
        .arg(db)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn rel_paths(db: &Path) -> Vec<String> {
    let db = Database::open_readonly(db).unwrap();
    let mut v: Vec<String> = db
        .list_all_files()
        .unwrap()
        .into_iter()
        .map(|f| f.rel_path)
        .collect();
    v.sort();
    v
}

/// SYS-4: --file-list entries outside the scan root must not be stored under that root
/// (every stored rel_path must resolve to an existing file inside the root).
#[test]
fn review_sys4_file_list_rejects_paths_outside_root() {
    let dir = TempDir::new("sys4");
    let root = dir.0.join("primary");
    write_flac(&root.join("In/01.flac"), 0.0);
    let outside = dir.0.join("alt/A/01.flac");
    write_flac(&outside, 7.0);
    let list = dir.0.join("list.txt");
    fs::write(
        &list,
        format!("{}\n../alt/A/01.flac\nIn/01.flac\n", outside.display()),
    )
    .unwrap();
    let db = dir.0.join("lib.db");
    run(
        &db,
        &[
            "scan",
            root.to_str().unwrap(),
            "--role",
            "primary",
            "--file-list",
            list.to_str().unwrap(),
        ],
    );
    let canon_root = fs::canonicalize(&root).unwrap();
    let rels = rel_paths(&db);
    let bad: Vec<&String> = rels
        .iter()
        .filter(|r| {
            let p = root.join(r.replace('/', std::path::MAIN_SEPARATOR_STR));
            !(p.is_file()
                && fs::canonicalize(&p)
                    .map(|c| c.starts_with(&canon_root))
                    .unwrap_or(false))
        })
        .collect();
    assert!(
        bad.is_empty(),
        "rows whose rel_path does not resolve inside the root: {bad:?} (all rows: {rels:?})"
    );
    assert_eq!(rels, vec!["In/01.flac".to_string()]);
}

/// SYS-3: a --file-list scan must not treat unlisted-but-present files as absent and steal their
/// row through the move/retag fast path.
#[test]
fn review_sys3_file_list_copy_does_not_steal_present_row() {
    let dir = TempDir::new("sys3");
    let root = dir.0.join("music");
    write_flac(&root.join("a/x.flac"), 0.0);
    write_flac(&root.join("other/z.flac"), 3.0);
    let db = dir.0.join("lib.db");
    run(&db, &["scan", root.to_str().unwrap(), "--role", "primary"]);
    assert_eq!(
        rel_paths(&db),
        vec!["a/x.flac".to_string(), "other/z.flac".to_string()]
    );
    // Copy (not move) into a compilation folder, then scan only the new file.
    fs::create_dir_all(root.join("b")).unwrap();
    fs::copy(root.join("a/x.flac"), root.join("b/y.flac")).unwrap();
    let list = dir.0.join("new.txt");
    fs::write(&list, "b/y.flac\n").unwrap();
    run(
        &db,
        &[
            "scan",
            root.to_str().unwrap(),
            "--role",
            "primary",
            "--file-list",
            list.to_str().unwrap(),
        ],
    );
    let rels = rel_paths(&db);
    assert!(root.join("a/x.flac").is_file());
    assert!(
        rels.contains(&"a/x.flac".to_string()) && rels.contains(&"b/y.flac".to_string()),
        "present file a/x.flac lost its row to the copy: {rels:?}"
    );
}

/// SYS-3 companion: when a file is genuinely moved (old path removed), --file-list still rekeys
/// the existing DB row in place and preserves `files.id`.
#[test]
fn review_sys3_file_list_real_move_still_rekeys() {
    let dir = TempDir::new("sys3_move");
    let root = dir.0.join("music");
    write_flac(&root.join("a/x.flac"), 0.0);
    let db_path = dir.0.join("lib.db");
    run(
        &db_path,
        &["scan", root.to_str().unwrap(), "--role", "primary"],
    );
    let old_id = {
        let db = Database::open_readonly(&db_path).unwrap();
        let files = db.list_all_files().unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].rel_path, "a/x.flac");
        files[0].id
    };

    fs::create_dir_all(root.join("b")).unwrap();
    fs::rename(root.join("a/x.flac"), root.join("b/y.flac")).unwrap();
    assert!(!root.join("a/x.flac").exists());
    let list = dir.0.join("moved.txt");
    fs::write(&list, "b/y.flac\n").unwrap();
    run(
        &db_path,
        &[
            "scan",
            root.to_str().unwrap(),
            "--role",
            "primary",
            "--file-list",
            list.to_str().unwrap(),
        ],
    );

    let db = Database::open_readonly(&db_path).unwrap();
    let files = db.list_all_files().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].rel_path, "b/y.flac");
    assert_eq!(
        files[0].id, old_id,
        "real move in --file-list mode should preserve files.id"
    );
}

/// SYS-2 end-to-end: after a binary upgrade changes the code checksum, a full scan that sees an
/// empty `NAS/` directory must NOT delete stale-checksum `NAS/*` rows in the stale-code purge step;
/// instead they must reach `purge_missing_in_root_safe` and trip the H2 >20% guard.
#[test]
fn review_sys2_post_scan_stale_purge_respects_missing_guard() {
    let dir = TempDir::new("sys2");
    let root = dir.0.join("music");
    for i in 0..3 {
        write_flac(&root.join(format!("local/{i}.flac")), i as f64);
    }
    fs::create_dir_all(root.join("NAS")).unwrap();
    let db_path = dir.0.join("lib.db");
    let canon_root = fs::canonicalize(&root)
        .unwrap()
        .to_string_lossy()
        .to_string();
    {
        let mut db = Database::open(&db_path).unwrap();
        let root_rec = db
            .upsert_root(&canon_root, RootRole::Primary, false)
            .unwrap();
        let analysis = TrackAnalysis {
            header: FlacHeaderInfo {
                channels: 2,
                channel_mask: 3,
                sample_rate: 44_100,
                bits_per_sample: 16,
                ..Default::default()
            },
            decoded_frames: 44_100,
            duration_s: 1.0,
            audio_md5: None,
            md5_matches: None,
            decode_error: None,
            metrics: BTreeMap::from([("dr".to_string(), 12.0)]),
            detections: Vec::new(),
            loudness_envelope_db: Vec::new(),
            chromaprint_pcm_11025: Vec::new(),
        };
        for i in 0..8u64 {
            let identity = FileIdentity {
                size: 1000 + i,
                mtime: 100 + i as i64,
                mtime_subsec_ns: 0,
                created_at: None,
                file_sha256: format!("{i:064x}"),
                head_hash: format!("{i:032x}"),
            };
            db.upsert_track_analysis(
                root_rec.id,
                &format!("NAS/{i}.flac"),
                &identity,
                &analysis,
                None,
                None,
                DETECTOR_VERSION,
                "old-binary",
            )
            .unwrap();
        }
    }

    let out = Command::new(env!("CARGO_BIN_EXE_mqa-detector"))
        .arg("--db")
        .arg(&db_path)
        .args(["scan", root.to_str().unwrap(), "--role", "primary"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "scan should refuse to purge 8/11 missing stale rows; stdout={}\nstderr={stderr}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        stderr.contains("refusing to purge"),
        "expected H2 missing-purge guard message in stderr, got: {stderr}"
    );
    let nas_rows = rel_paths(&db_path)
        .into_iter()
        .filter(|r| r.starts_with("NAS/"))
        .count();
    assert_eq!(nas_rows, 8, "all 8 NAS stale rows must survive");
}

/// T3-SYS-5: on Unix a backslash is an ordinary filename character, but normalize_rel_path turns it
/// into '/', so the stored rel_path no longer names the file. `purge --missing` then deletes the
/// row of a file that is present on disk (and explain/report/MCP show a non-existent path).
#[cfg(unix)]
#[test]
fn review_backslash_filename_rel_path_roundtrip_unix() {
    let dir = TempDir::new("bslash");
    let root = dir.0.join("music");
    for i in 0..5 {
        write_flac(&root.join(format!("ok/{i}.flac")), i as f64);
    }
    let odd = root.join("AC\\DC - Back.flac");
    write_flac(&odd, 9.0);
    assert!(odd.is_file());
    let db = dir.0.join("lib.db");
    run(&db, &["scan", root.to_str().unwrap(), "--role", "primary"]);
    let rels = rel_paths(&db);
    assert_eq!(rels.len(), 6, "{rels:?}");
    let unresolvable: Vec<&String> = rels.iter().filter(|r| !root.join(r).is_file()).collect();
    // Also exercise the user-visible consequence before asserting.
    run(&db, &["purge", "--missing"]);
    let after = rel_paths(&db);
    assert!(
        unresolvable.is_empty() && after.len() == 6,
        "stored rel_paths that do not resolve to the scanned file: {unresolvable:?}; rows after `purge --missing`: {after:?}"
    );
}

fn write_flac_with_tags(path: &Path, seed: f64, tags: &[(&str, &str)]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let sr = 44_100u32;
    let n = sr as usize * 3;
    let mut pcm = Vec::with_capacity(n * 2);
    for i in 0..n {
        let t = i as f64 / sr as f64;
        let env = if i % (sr as usize / 2) < 600 {
            0.8
        } else {
            0.08
        };
        let l = env
            * (0.5 * (2.0 * PI * (330.0 + seed) * t).sin() + 0.2 * (2.0 * PI * 9_000.0 * t).sin());
        let r = env
            * (0.5 * (2.0 * PI * (331.0 + seed) * t).cos() + 0.2 * (2.0 * PI * 11_000.0 * t).sin());
        pcm.push((l * 30_000.0) as i32);
        pcm.push((r * 30_000.0) as i32);
    }
    let mut opts = Options::fast().no_seektable().overwrite();
    for &(k, v) in tags {
        opts = opts.tag(k, v);
    }
    let mut w = FlacSampleWriter::create(path, opts, sr, 16, 2, Some(pcm.len() as u64)).unwrap();
    w.write(&pcm).unwrap();
    w.finalize().unwrap();
}

/// P2 #1: Retagging a file with identical PCM/MD5 that changes detector-relevant tags
/// (e.g. removing `MQAENCODER` / `ENCODER=LAME3.100`) must refresh detections & score instead of
/// keeping stale verdicts on the retag fast path; benign tag edits (e.g. `GENRE`) still use the
/// fast path.
#[test]
fn retag_changing_detector_relevant_tags_refreshes_verdict_and_score() {
    let dir = TempDir::new("retag_verdict");
    let root = dir.0.join("music");
    let track = root.join("Album").join("01_track.flac");
    let db_path = dir.0.join("lib.db");

    // 1. Initial scan with MQAENCODER + LAME encoder tag -> mqa_tag Positive & lossy_origin Positive.
    write_flac_with_tags(
        &track,
        5.0,
        &[
            ("ARTIST", "Artist"),
            ("MQAENCODER", "MQAEncode v1.1"),
            ("ENCODER", "LAME3.100"),
        ],
    );
    run(
        &db_path,
        &["scan", root.to_str().unwrap(), "--role", "primary"],
    );

    let (score_bad, mqa_tag_v1, prov_lossy_v1) = {
        let db = Database::open_readonly(&db_path).unwrap();
        let f = db.list_all_files().unwrap().into_iter().next().unwrap();
        let view = db
            .load_full_view(f, mqa_detector_core::RANKING_VERSION)
            .unwrap();
        let mqa = view
            .detections
            .iter()
            .find(|d| d.detector == "mqa_tag")
            .unwrap()
            .verdict;
        let prov = view
            .detections
            .iter()
            .find(|d| d.detector == "encoder_provenance")
            .unwrap();
        let prov_lossy = prov.detail["lossy_encoder_tag"].as_bool().unwrap_or(false);
        (view.score.unwrap().score, mqa, prov_lossy)
    };
    assert_eq!(
        mqa_tag_v1,
        mqa_detector_core::types::DetectorVerdict::Positive
    );
    assert!(
        prov_lossy_v1,
        "expected LAME3.100 to set lossy_encoder_tag=true"
    );

    // 2. Retag in-place with identical PCM (same STREAMINFO MD5), removing the bad tags!
    write_flac_with_tags(&track, 5.0, &[("ARTIST", "Artist"), ("GENRE", "Jazz")]);
    let out_retag = run(
        &db_path,
        &["scan", root.to_str().unwrap(), "--role", "primary"],
    );
    let stdout_retag = String::from_utf8_lossy(&out_retag.stdout);
    assert!(
        stdout_retag.contains("Analyzed (ok):       1"),
        "detector-relevant retag must fall back to full analysis, stdout={stdout_retag}"
    );

    let (score_clean, mqa_tag_v2, prov_lossy_v2) = {
        let db = Database::open_readonly(&db_path).unwrap();
        let f = db.list_all_files().unwrap().into_iter().next().unwrap();
        let view = db
            .load_full_view(f, mqa_detector_core::RANKING_VERSION)
            .unwrap();
        let mqa = view
            .detections
            .iter()
            .find(|d| d.detector == "mqa_tag")
            .unwrap()
            .verdict;
        let prov = view
            .detections
            .iter()
            .find(|d| d.detector == "encoder_provenance")
            .unwrap();
        let prov_lossy = prov.detail["lossy_encoder_tag"].as_bool().unwrap_or(false);
        (view.score.unwrap().score, mqa, prov_lossy)
    };
    assert_eq!(
        mqa_tag_v2,
        mqa_detector_core::types::DetectorVerdict::Negative
    );
    assert!(
        !prov_lossy_v2,
        "removing ENCODER=LAME3.100 must clear lossy_encoder_tag"
    );
    assert!(
        score_clean > score_bad + 2.0,
        "clearing MQA+LAME tags must improve score: before={score_bad}, after={score_clean}"
    );

    // 3. Benign retag (GENRE only, identical PCM & MD5) still takes the fast path!
    write_flac_with_tags(&track, 5.0, &[("ARTIST", "Artist"), ("GENRE", "Blues")]);
    let out_benign = run(
        &db_path,
        &["scan", root.to_str().unwrap(), "--role", "primary"],
    );
    let stdout_benign = String::from_utf8_lossy(&out_benign.stdout);
    assert!(
        stdout_benign.contains("Moved/retagged:      1"),
        "benign GENRE-only retag should still hit fast path, stdout={stdout_benign}"
    );
}

/// P3 #6: Write commands (`purge`, `rank`, `compare`) must refuse an existing DB located inside a
/// registered music root BEFORE opening it read-write (no WAL/SHM sidecars created, and no
/// in-place schema migration applied).
#[test]
fn write_commands_refuse_db_inside_root_before_wal_or_migration() {
    let dir = TempDir::new("db_in_root_preflight");
    let music_root = dir.0.join("music");
    fs::create_dir_all(&music_root).unwrap();
    write_flac(&music_root.join("track.flac"), 1.0);

    // First create a legitimate DB outside the root, scan `music_root`, then move the DB file
    // (checkpointed, without WAL) inside `music_root` to simulate a user misplacing their DB.
    let outside_db = dir.0.join("outside.db");
    run(
        &outside_db,
        &["scan", music_root.to_str().unwrap(), "--role", "primary"],
    );

    let inside_db = music_root.join("misplaced.db");
    fs::copy(&outside_db, &inside_db).unwrap();
    let wal = music_root.join("misplaced.db-wal");
    let shm = music_root.join("misplaced.db-shm");
    assert!(!wal.exists() && !shm.exists());
    let before_bytes = fs::read(&inside_db).unwrap();

    for args in [vec!["purge", "--stale-code"], vec!["rank"], vec!["compare"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_mqa-detector"))
            .arg("--db")
            .arg(&inside_db)
            .args(&args)
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "command {args:?} must refuse DB inside music root"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("refusing to write to database"),
            "command {args:?}: unexpected stderr={stderr}"
        );
        assert!(
            !wal.exists() && !shm.exists(),
            "command {args:?} created WAL/SHM sidecars inside music root before refusing!"
        );
        assert_eq!(
            fs::read(&inside_db).unwrap(),
            before_bytes,
            "command {args:?} modified misplaced DB bytes inside music root!"
        );
    }
}
