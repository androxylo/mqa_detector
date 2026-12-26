// Review stage 3 (T3-SYS): real v2 -> v4 schema migration roundtrip.
//
// SCHEMA_V2_SQL below is copied verbatim from commit 6b63df8 (the released v2 baseline),
// not synthesised from the current schema, so the test exercises the actual upgrade path.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use mqa_detector_core::RANKING_VERSION;
use mqa_detector_core::types::{
    DetectionRecord, DetectorVerdict, FileIdentity, FlacHeaderInfo, TrackAnalysis,
};
use mqa_detector_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION};
use mqa_detector_db::Database;
use mqa_detector_db::models::RootRole;
use mqa_detector_db::schema::{DB_SCHEMA_VERSION, SchemaInitOutcome};
use rusqlite::Connection;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_db(label: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "mqd_review_mig_{label}_{}_{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("library.db")
}

const SCHEMA_V2_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY,
    description TEXT NOT NULL,
    applied_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS roots (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    path TEXT NOT NULL UNIQUE,
    role TEXT NOT NULL CHECK (role IN ('primary', 'alternative')),
    created_at TEXT NOT NULL,
    extra_json TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE IF NOT EXISTS runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    started_at TEXT NOT NULL,
    finished_at TEXT,
    mode TEXT NOT NULL DEFAULT 'full',
    args TEXT NOT NULL,
    detector_version INTEGER NOT NULL,
    code_checksum TEXT NOT NULL,
    files_scanned INTEGER NOT NULL DEFAULT 0,
    files_skipped INTEGER NOT NULL DEFAULT 0,
    stale_purged INTEGER NOT NULL DEFAULT 0,
    errors INTEGER NOT NULL DEFAULT 0,
    extra_json TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE IF NOT EXISTS files (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    root_id INTEGER NOT NULL REFERENCES roots(id) ON DELETE CASCADE,
    rel_path TEXT NOT NULL,
    size INTEGER NOT NULL,
    mtime INTEGER NOT NULL,
    file_sha256 TEXT NOT NULL,
    streaminfo_md5 TEXT,
    audio_md5 TEXT,
    head_hash TEXT NOT NULL,
    channels INTEGER NOT NULL,
    channel_mask INTEGER NOT NULL DEFAULT 0,
    sample_rate INTEGER NOT NULL,
    bits_per_sample INTEGER NOT NULL,
    total_samples INTEGER NOT NULL,
    duration_s REAL NOT NULL,
    analyzed_at TEXT NOT NULL,
    analyzed_at_epoch INTEGER NOT NULL,
    detector_version INTEGER NOT NULL,
    code_checksum TEXT NOT NULL,
    run_id INTEGER REFERENCES runs(id) ON DELETE SET NULL,
    status TEXT NOT NULL,
    error_message TEXT,
    extra_json TEXT NOT NULL DEFAULT '{}',
    UNIQUE(root_id, rel_path)
);

CREATE INDEX IF NOT EXISTS idx_files_root_rel ON files(root_id, rel_path);
CREATE INDEX IF NOT EXISTS idx_files_sha256 ON files(file_sha256);
CREATE INDEX IF NOT EXISTS idx_files_streaminfo_md5 ON files(streaminfo_md5);
CREATE INDEX IF NOT EXISTS idx_files_code_ver ON files(detector_version, code_checksum);
CREATE INDEX IF NOT EXISTS idx_files_analyzed_epoch ON files(analyzed_at_epoch);

CREATE TABLE IF NOT EXISTS tags (
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    key TEXT NOT NULL,
    value TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_tags_file_key ON tags(file_id, key);

CREATE TABLE IF NOT EXISTS metrics (
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    value REAL NOT NULL,
    PRIMARY KEY (file_id, name)
);
CREATE INDEX IF NOT EXISTS idx_metrics_name ON metrics(name);

CREATE TABLE IF NOT EXISTS detections (
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    detector TEXT NOT NULL,
    verdict TEXT NOT NULL,
    confidence REAL NOT NULL,
    detail_json TEXT NOT NULL,
    PRIMARY KEY (file_id, detector)
);
CREATE INDEX IF NOT EXISTS idx_detections_verdict ON detections(detector, verdict);

CREATE TABLE IF NOT EXISTS fingerprints (
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    algo TEXT NOT NULL,
    duration_s REAL NOT NULL,
    data BLOB NOT NULL,
    envelope_json TEXT NOT NULL DEFAULT '[]',
    PRIMARY KEY (file_id, algo)
);

CREATE TABLE IF NOT EXISTS scores (
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    ranking_version INTEGER NOT NULL,
    weights_hash TEXT NOT NULL DEFAULT 'default',
    score REAL NOT NULL,
    grade TEXT NOT NULL,
    hard_gate TEXT,
    dims_json TEXT NOT NULL,
    explanation TEXT NOT NULL,
    computed_at TEXT NOT NULL,
    extra_json TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY (file_id, ranking_version)
);
CREATE INDEX IF NOT EXISTS idx_scores_grade ON scores(ranking_version, grade);

CREATE TABLE IF NOT EXISTS recordings (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    mbid TEXT,
    isrc TEXT,
    norm_artist TEXT NOT NULL,
    norm_title TEXT NOT NULL,
    extra_json TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE IF NOT EXISTS recording_members (
    recording_id INTEGER NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    match_method TEXT NOT NULL,
    match_confidence REAL NOT NULL,
    master_group INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (recording_id, file_id)
);

CREATE TABLE IF NOT EXISTS recommendations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    current_file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    candidate_file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    ranking_version INTEGER NOT NULL,
    delta REAL NOT NULL,
    same_master INTEGER NOT NULL,
    reason TEXT NOT NULL,
    album_level INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    extra_json TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX IF NOT EXISTS idx_rec_current ON recommendations(current_file_id);
"#;

fn table_info(
    conn: &Connection,
    table: &str,
) -> BTreeMap<String, (String, bool, Option<String>, i64)> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .unwrap();
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(1)?,
                (
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)? != 0,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, i64>(5)?,
                ),
            ))
        })
        .unwrap();
    rows.map(|r| r.unwrap()).collect()
}

fn index_names(conn: &Connection) -> Vec<String> {
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='index' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .unwrap();
    stmt.query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

#[test]
fn review_real_v2_db_migrates_and_roundtrips_all_rows() {
    let path = temp_db("v2");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(SCHEMA_V2_SQL).unwrap();
        conn.execute_batch(
            "INSERT INTO meta VALUES ('schema_version', '2');
             INSERT INTO roots (id, path, role, created_at) VALUES (1, '/music/pri', 'primary', '2025-01-01T00:00:00Z');
             INSERT INTO roots (id, path, role, created_at) VALUES (2, '/music/alt', 'alternative', '2025-01-01T00:00:00Z');
             INSERT INTO files (id, root_id, rel_path, size, mtime, file_sha256, streaminfo_md5, audio_md5, head_hash,
                 channels, channel_mask, sample_rate, bits_per_sample, total_samples, duration_s,
                 analyzed_at, analyzed_at_epoch, detector_version, code_checksum, status)
               VALUES (10, 1, 'Ärtist/Album ☃/01 – x.flac', 123, 456, 'aa', 'bb', 'cc', 'dd', 2, 3, 96000, 24, 960000, 10.0,
                 '2025-01-01T00:00:00Z', 1735689600, 1, 'old', 'ok');
             INSERT INTO files (id, root_id, rel_path, size, mtime, file_sha256, head_hash,
                 channels, sample_rate, bits_per_sample, total_samples, duration_s,
                 analyzed_at, analyzed_at_epoch, detector_version, code_checksum, status)
               VALUES (11, 2, 'B/01.flac', 1, 2, 'ee', 'ff', 2, 44100, 16, 441000, 10.0,
                 '2025-01-01T00:00:00Z', 1735689600, 1, 'old', 'ok');
             INSERT INTO tags VALUES (10, 'TITLE', 'Tïtle');
             INSERT INTO metrics VALUES (10, 'dr', 12.5);
             INSERT INTO detections VALUES (10, 'mqa_signal', 'negative', 0.9, '{\"sync_hits\":0}');
             INSERT INTO fingerprints (file_id, algo, duration_s, data, envelope_json) VALUES (10, 'chromaprint_v2', 10.0, X'01020304', '[-18.0,-16.5]');
             INSERT INTO scores (file_id, ranking_version, weights_hash, score, grade, hard_gate, dims_json, explanation, computed_at)
               VALUES (10, 1, 'h', 77.5, 'B', NULL, '{\"source_authenticity\":40.0,\"dynamics\":20.0,\"mastering_defects\":10.0,\"channel_authenticity\":5.0,\"resolution\":2.5}', 'ok', '2025-01-01T00:00:00Z');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO scores (file_id, ranking_version, weights_hash, score, grade, hard_gate, dims_json, explanation, computed_at)
             VALUES (10, ?1, 'h2', 66.0, 'C', 'x', '{}', 'cur', '2025-01-01T00:00:00Z')",
            [RANKING_VERSION],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO recommendations (current_file_id, candidate_file_id, ranking_version, delta, same_master, reason, album_level, created_at, extra_json)
             VALUES (10, 11, ?1, 9.5, -1, 'reason ✓', 0, '2025-01-01T00:00:00Z', '{\"partial_album\":true}')",
            [RANKING_VERSION],
        )
        .unwrap();
    }

    let mut db = Database::open(&path).expect("v2 DB must migrate");
    assert_eq!(
        db.schema_outcome,
        SchemaInitOutcome::MigratedForward {
            from_version: 2,
            to_version: DB_SCHEMA_VERSION
        }
    );

    // Every pre-existing row is still readable through the public API.
    let files = db.list_all_files().unwrap();
    assert_eq!(files.len(), 2);
    let f10 = files.iter().find(|f| f.id == 10).unwrap().clone();
    assert_eq!(f10.rel_path, "Ärtist/Album ☃/01 – x.flac");
    assert_eq!(f10.file_created_at, None);
    assert_eq!(f10.sample_rate, 96_000);
    let view = db.load_full_view(f10, RANKING_VERSION).unwrap();
    assert_eq!(view.tags, vec![("TITLE".to_string(), "Tïtle".to_string())]);
    assert_eq!(view.metrics.get("dr"), Some(&12.5));
    assert_eq!(view.detections.len(), 1);
    let sc = view
        .score
        .expect("current-ranking score survives migration");
    assert_eq!(sc.score, 66.0);
    assert_eq!(sc.hard_gate.as_deref(), Some("x"));
    let fp = view.fingerprint.expect("fingerprint survives");
    assert_eq!(fp.data, vec![1, 2, 3, 4]);
    assert_eq!(fp.envelope_db, vec![-18.0f32, -16.5]);
    let recs = db.list_recommendations(RANKING_VERSION).unwrap();
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].same_master, None);
    assert!(recs[0].partial_album);
    assert_eq!(recs[0].reason, "reason ✓");

    // Writes work on the migrated DB (new column file_created_at round-trips).
    let root = db
        .upsert_root("/music/pri", RootRole::Primary, false)
        .unwrap();
    assert_eq!(root.id, 1);
    let identity = FileIdentity {
        size: 9,
        mtime: 9,
        mtime_subsec_ns: 0,
        created_at: Some(-1),
        file_sha256: "9".repeat(64),
        head_hash: "9".repeat(32),
    };
    let analysis = TrackAnalysis {
        header: FlacHeaderInfo {
            channels: 2,
            sample_rate: 44_100,
            bits_per_sample: 16,
            ..Default::default()
        },
        decoded_frames: 1,
        duration_s: 1.0,
        audio_md5: None,
        md5_matches: None,
        decode_error: None,
        metrics: BTreeMap::new(),
        detections: vec![DetectionRecord::new(
            "x",
            DetectorVerdict::Positive,
            1.0,
            serde_json::json!({}),
        )],
        loudness_envelope_db: vec![],
        chromaprint_pcm_11025: vec![],
    };
    let new_id = db
        .upsert_track_analysis(
            root.id,
            "new.flac",
            &identity,
            &analysis,
            None,
            None,
            DETECTOR_VERSION,
            CURRENT_CODE_CHECKSUM,
        )
        .unwrap();
    let f_new = db
        .list_all_files()
        .unwrap()
        .into_iter()
        .find(|f| f.id == new_id)
        .unwrap();
    assert_eq!(f_new.file_created_at, Some(-1));
    drop(db);

    // Column definitions of the migrated DB equal those of a fresh DB (ignoring column order).
    let fresh_path = temp_db("fresh");
    drop(Database::open(&fresh_path).unwrap());
    let mig = Connection::open(&path).unwrap();
    let fresh = Connection::open(&fresh_path).unwrap();
    for t in [
        "meta",
        "schema_migrations",
        "roots",
        "runs",
        "files",
        "tags",
        "metrics",
        "detections",
        "fingerprints",
        "scores",
        "recordings",
        "recording_members",
        "recommendations",
    ] {
        let a = table_info(&mig, t);
        let b = table_info(&fresh, t);
        assert_eq!(a, b, "table {t} differs after v2->v4 migration");
    }
    assert_eq!(
        index_names(&mig),
        index_names(&fresh),
        "index set differs after migration"
    );
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
    let _ = std::fs::remove_dir_all(fresh_path.parent().unwrap());
}

/// Proposal 13: v3 -> v4 schema migration fixture (v2 plus v2->v3 index changes, before
/// `files.file_created_at` was added in v4) produces identical schema & indexes to a fresh DB.
#[test]
fn migration_v3_fixture_equals_fresh() {
    let path = temp_db("v3");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(SCHEMA_V2_SQL).unwrap();
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_rec_candidate ON recommendations(candidate_file_id);
             CREATE INDEX IF NOT EXISTS idx_rec_members_file ON recording_members(file_id);
             DROP INDEX IF EXISTS idx_files_root_rel;
             PRAGMA application_id = 0x4D514431;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('schema_version', '3')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO roots (path, role, created_at) VALUES ('/music', 'primary', '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO files (root_id, rel_path, size, mtime, file_sha256, head_hash, channels, sample_rate, bits_per_sample, total_samples, duration_s, analyzed_at, analyzed_at_epoch, detector_version, code_checksum, status)
             VALUES (1, 'Album/v3_track.flac', 4096, 1700000000, 'abcd1234', '1234', 2, 44100, 16, 44100, 1.0, '2026-01-01T00:00:00Z', 1700000000, 1, 'old', 'ok')",
            [],
        )
        .unwrap();
    }

    let db = Database::open(&path).unwrap();
    assert_eq!(
        db.schema_outcome,
        SchemaInitOutcome::MigratedForward {
            from_version: 3,
            to_version: DB_SCHEMA_VERSION,
        }
    );
    let files = db.list_all_files().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].rel_path, "Album/v3_track.flac");
    assert_eq!(files[0].file_created_at, None);
    drop(db);

    let fresh_path = temp_db("v3_fresh");
    drop(Database::open(&fresh_path).unwrap());
    let mig = Connection::open(&path).unwrap();
    let fresh = Connection::open(&fresh_path).unwrap();
    for t in [
        "meta",
        "schema_migrations",
        "roots",
        "runs",
        "files",
        "tags",
        "metrics",
        "detections",
        "fingerprints",
        "scores",
        "recordings",
        "recording_members",
        "recommendations",
    ] {
        assert_eq!(
            table_info(&mig, t),
            table_info(&fresh, t),
            "table {t} differs after v3->v4 migration"
        );
    }
    assert_eq!(index_names(&mig), index_names(&fresh));
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
    let _ = std::fs::remove_dir_all(fresh_path.parent().unwrap());
}
