// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! `mqa-detector-db`: SQLite storage layer with per-track timestamps, file & code checksums,
//! incremental scan lookups, transactional forward migrations, and safe cascading purging.

pub mod glossary;
pub mod models;
pub mod queries;
pub mod schema;
pub mod stats;
pub mod trends;

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension};

pub struct Database {
    pub(crate) conn: Connection,
    pub schema_outcome: schema::SchemaInitOutcome,
    read_only: bool,
}

impl Database {
    /// Open (or create) the SQLite database at `path` for read/write, ensuring parent dirs exist.
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| {
                format!("failed to create DB directory '{}': {e}", parent.display())
            })?;
        }
        let mut conn = Connection::open(path)
            .map_err(|e| format!("failed to open SQLite DB '{}': {e}", path.display()))?;
        let schema_outcome = schema::init_schema(&mut conn)?;
        Ok(Self {
            conn,
            schema_outcome,
            read_only: false,
        })
    }

    /// Open an existing SQLite database for read/write without creating a brand-new empty DB
    /// if the path does not exist (M29: prevents typo paths on `purge`, `rank`, and `compare`).
    pub fn open_existing(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Err(format!(
                "database '{}' does not exist (check --db path or run `mqa-detector scan` first)",
                path.display()
            ));
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut conn = Connection::open_with_flags(path, flags).map_err(|e| {
            format!(
                "failed to open existing SQLite DB '{}': {e}",
                path.display()
            )
        })?;
        let schema_outcome = schema::init_schema(&mut conn)?;
        Ok(Self {
            conn,
            schema_outcome,
            read_only: false,
        })
    }

    /// Open an existing SQLite database strictly read-only. Never creates a missing file or
    /// runs schema migrations (ideal for `status`, `stats`, `report`, `explain`, and `mcp`).
    ///
    /// SYS-5: Opens with `SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only = ON` so SQLite participates
    /// in WAL MVCC locking and always reads a consistent snapshot even if a concurrent `scan`
    /// starts mid-query. Falls back to `?mode=ro&immutable=1` only on read-only media when no
    /// non-empty `-wal` sidecar exists (refusing to silently drop uncheckpointed WAL data).
    /// Callers that know the database is strictly quiescent/immutable and want zero sidecar files
    /// may call [`Self::open_readonly_immutable`] explicitly.
    pub fn open_readonly(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Err(format!(
                "database '{}' does not exist (run `mqa-detector scan` first)",
                path.display()
            ));
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let normal_attempt = Connection::open_with_flags(path, flags).and_then(|c| {
            c.execute_batch("PRAGMA query_only = ON;")?;
            // Probe sqlite_master immediately so WAL `-shm` creation failures on read-only media
            // surface here and trigger the `?mode=ro&immutable=1` fallback cleanly.
            c.query_row("SELECT 1 FROM sqlite_master LIMIT 1", [], |_| Ok(()))
                .optional()?;
            Ok(c)
        });
        let conn = match normal_attempt {
            Ok(c) => c,
            Err(err) if is_readonly_media_sqlite_err(&err) => {
                let wal_path = append_path_suffix(path, "-wal");
                let has_nonempty_wal = fs::metadata(&wal_path)
                    .map(|m| m.len() > 0)
                    .unwrap_or(false);
                if has_nonempty_wal {
                    return Err(format!(
                        "failed to open SQLite DB '{}' read-only on read-only media: uncheckpointed WAL file '{}' is non-empty ({err})",
                        path.display(),
                        wal_path.display()
                    ));
                }
                Self::open_readonly_immutable_conn(path)
                    .and_then(|c| {
                        c.execute_batch("PRAGMA query_only = ON;")?;
                        c.query_row("SELECT 1 FROM sqlite_master LIMIT 1", [], |_| Ok(()))
                            .optional()?;
                        Ok(c)
                    })
                    .map_err(|imm_err| {
                        format!(
                            "failed to open SQLite DB '{}' read-only ({err}; immutable fallback also failed: {imm_err})",
                            path.display()
                        )
                    })?
            }
            Err(err) => {
                return Err(format!(
                    "failed to open SQLite DB '{}' read-only: {err}",
                    path.display()
                ));
            }
        };
        let schema_outcome = schema::verify_readonly_schema(&conn)?;
        Ok(Self {
            conn,
            schema_outcome,
            read_only: true,
        })
    }

    /// Open an existing SQLite database strictly read-only in immutable mode (`?mode=ro&immutable=1`),
    /// which never creates `-wal` or `-shm` sidecar files.
    pub fn open_readonly_immutable(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Err(format!(
                "database '{}' does not exist (run `mqa-detector scan` first)",
                path.display()
            ));
        }
        let conn = Self::open_readonly_immutable_conn(path).map_err(|e| {
            format!(
                "failed to open SQLite DB '{}' in immutable read-only mode: {e}",
                path.display()
            )
        })?;
        let schema_outcome = schema::verify_readonly_schema(&conn)?;
        Ok(Self {
            conn,
            schema_outcome,
            read_only: true,
        })
    }

    fn open_readonly_immutable_conn(path: &Path) -> rusqlite::Result<Connection> {
        let uri = sqlite_immutable_readonly_uri(path);
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        Connection::open_with_flags(&uri, flags)
    }

    /// Read registered root paths from an existing SQLite DB strictly read-only without
    /// switching journal modes, creating `-wal`/`-shm` sidecars, or running schema migrations.
    /// Returns `Ok(Vec::new())` if the DB does not exist yet or has no `roots` table.
    pub fn list_root_paths_readonly(path: &Path) -> Result<Vec<String>, String> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let wal_path = append_path_suffix(path, "-wal");
        let has_nonempty_wal = fs::metadata(&wal_path)
            .map(|m| m.len() > 0)
            .unwrap_or(false);
        let conn = if !has_nonempty_wal {
            // Immutable read-only mode avoids creating -wal/-shm sidecars inside a music root
            // when checking an existing DB before any read-write open or migration.
            Self::open_readonly_immutable_conn(path)
                .or_else(|_| {
                    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
                    Connection::open_with_flags(path, flags)
                })
                .map_err(|e| format!("failed to inspect SQLite DB '{}': {e}", path.display()))?
        } else {
            let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            Connection::open_with_flags(path, flags)
                .map_err(|e| format!("failed to inspect SQLite DB '{}': {e}", path.display()))?
        };
        let _ = conn.execute_batch("PRAGMA query_only = ON;");
        let has_roots: bool = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='roots' LIMIT 1",
                [],
                |_| Ok(true),
            )
            .optional()
            .map_err(|e| format!("failed to inspect roots table in '{}': {e}", path.display()))?
            .unwrap_or(false);
        if !has_roots {
            return Ok(Vec::new());
        }
        let mut stmt = conn
            .prepare("SELECT path FROM roots")
            .map_err(|e| format!("failed to query roots in '{}': {e}", path.display()))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| format!("failed to read roots in '{}': {e}", path.display()))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| format!("failed to collect roots in '{}': {e}", path.display()))?;
        Ok(rows)
    }

    /// Open an in-memory SQLite database (useful for tests).
    pub fn open_in_memory() -> Result<Self, String> {
        let mut conn = Connection::open_in_memory()
            .map_err(|e| format!("failed to open in-memory DB: {e}"))?;
        let schema_outcome = schema::init_schema(&mut conn)?;
        Ok(Self {
            conn,
            schema_outcome,
            read_only: false,
        })
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Default OS-standard database location outside any music folder:
    /// - Windows: `%LOCALAPPDATA%\mqa_detector\library.db` (falls back to legacy `%APPDATA%` DB if present)
    /// - Unix/macOS: `$XDG_DATA_HOME/mqa_detector/library.db` (when absolute) or `$HOME/.local/share/mqa_detector/library.db`
    pub fn default_db_path() -> PathBuf {
        Self::default_db_path_with_source().0
    }

    /// Return `(path, source_rule)` describing how the default database path was resolved.
    pub fn default_db_path_with_source() -> (PathBuf, &'static str) {
        let local_appdata = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
        let xdg = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
        let home = std::env::var_os("HOME").map(PathBuf::from);
        resolve_default_db_path(
            cfg!(windows),
            local_appdata.as_deref(),
            appdata.as_deref(),
            xdg.as_deref(),
            home.as_deref(),
            std::env::temp_dir().as_path(),
            |p| p.exists(),
        )
    }
}

/// Pure testable resolver avoiding empty/relative `XDG_DATA_HOME` and Roaming `%APPDATA%` bugs.
pub fn resolve_default_db_path(
    is_windows: bool,
    local_appdata: Option<&Path>,
    appdata: Option<&Path>,
    xdg_data_home: Option<&Path>,
    home: Option<&Path>,
    temp_dir: &Path,
    exists: impl Fn(&Path) -> bool,
) -> (PathBuf, &'static str) {
    if is_windows {
        if let Some(lad) = local_appdata.filter(|p| !p.as_os_str().is_empty()) {
            let preferred = lad.join("mqa_detector").join("library.db");
            if !exists(&preferred)
                && let Some(ad) = appdata.filter(|p| !p.as_os_str().is_empty())
            {
                let legacy = ad.join("mqa_detector").join("library.db");
                if exists(&legacy) {
                    return (legacy, "APPDATA (legacy fallback)");
                }
            }
            return (preferred, "LOCALAPPDATA");
        }
        if let Some(ad) = appdata.filter(|p| !p.as_os_str().is_empty()) {
            return (ad.join("mqa_detector").join("library.db"), "APPDATA");
        }
    } else {
        let is_unix_abs = |p: &&Path| {
            let s = p.to_string_lossy();
            !s.is_empty() && s.starts_with('/')
        };
        if let Some(xdg) = xdg_data_home.filter(is_unix_abs) {
            return (xdg.join("mqa_detector").join("library.db"), "XDG_DATA_HOME");
        }
        if let Some(h) = home.filter(is_unix_abs) {
            return (
                h.join(".local")
                    .join("share")
                    .join("mqa_detector")
                    .join("library.db"),
                "HOME/.local/share",
            );
        }
    }
    (
        temp_dir.join("mqa_detector").join("library.db"),
        "temp-fallback (warning: may be cleared on reboot; pass --db)",
    )
}

fn append_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

fn is_readonly_media_sqlite_err(err: &rusqlite::Error) -> bool {
    match err.sqlite_error() {
        Some(se) => {
            matches!(
                se.code,
                ErrorCode::CannotOpen
                    | ErrorCode::ReadOnly
                    | ErrorCode::SystemIoFailure
                    | ErrorCode::PermissionDenied
            ) || (se.extended_code & 0xFF) == 15 // SQLITE_PROTOCOL (WAL lock/shm protocol error)
        }
        None => false,
    }
}

fn percent_encode_sqlite_uri(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '?' => out.push_str("%3F"),
            '#' => out.push_str("%23"),
            ' ' => out.push_str("%20"),
            _ => out.push(ch),
        }
    }
    out
}

pub(crate) fn sqlite_immutable_readonly_uri(path: &Path) -> String {
    let abs = fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        }
    });
    let raw = abs.to_string_lossy();
    let normalized = if cfg!(windows) {
        if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
            format!("//{}", unc.replace('\\', "/"))
        } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
            format!("/{}", rest.replace('\\', "/"))
        } else if raw.starts_with(r"\\") {
            raw.replace('\\', "/")
        } else {
            let slash = raw.replace('\\', "/");
            if slash.starts_with('/') {
                slash
            } else {
                format!("/{slash}")
            }
        }
    } else {
        raw.into_owned()
    };

    let mut encoded = String::with_capacity(normalized.len() + 32);
    encoded.push_str("file:");
    if normalized.starts_with("//") {
        encoded.push_str(&percent_encode_sqlite_uri(&normalized));
    } else {
        encoded.push_str("//");
        if !normalized.starts_with('/') {
            encoded.push('/');
        }
        encoded.push_str(&percent_encode_sqlite_uri(&normalized));
    }
    encoded.push_str("?mode=ro&immutable=1");
    encoded
}

fn is_bidi_control(ch: char) -> bool {
    matches!(ch, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

fn strip_escape_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.peek().copied() {
        Some('[') => {
            chars.next();
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
        Some(']') => {
            chars.next();
            while let Some(c) = chars.next() {
                if c == '\x07' {
                    break;
                }
                if c == '\x1b' && chars.peek() == Some(&'\\') {
                    chars.next();
                    break;
                }
            }
        }
        _ => {}
    }
}

/// Strip ANSI CSI (`\x1b[...<final>`) and OSC (`\x1b]...(\x07|\x1b\\)`) escape sequences plus C0/C1
/// control characters (keeping `\t` and `\n`) and Unicode bidi control characters so untrusted
/// tags/filenames cannot spoof terminal output.
pub fn sanitize_terminal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            strip_escape_sequence(&mut chars);
            continue;
        }
        let code = ch as u32;
        if (code < 0x20 && ch != '\t' && ch != '\n')
            || code == 0x7F
            || (0x80..=0x9F).contains(&code)
            || is_bidi_control(ch)
        {
            continue;
        }
        out.push(ch);
    }
    out
}

/// Single-line terminal sanitizer: strips ANSI CSI/OSC sequences and C0/DEL/C1 controls, escapes
/// `\n`, `\r`, `\t`, and Unicode bidi overrides (`U+202A..=U+202E`, `U+2066..=U+2069`) to visible
/// ASCII sequences so untrusted filenames/explanations cannot forge extra lines or reorder text.
pub fn sanitize_terminal_single_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            strip_escape_sequence(&mut chars);
            continue;
        }
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if is_bidi_control(c) => {
                out.push_str(&format!("\\u{{{:04X}}}", c as u32));
            }
            c => {
                let code = c as u32;
                if code < 0x20 || code == 0x7F || (0x80..=0x9F).contains(&code) {
                    continue;
                }
                out.push(c);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashSet};

    use mqa_detector_core::types::{
        DetectionRecord, DetectorVerdict, FileIdentity, FlacHeaderInfo, TrackAnalysis,
    };
    use mqa_detector_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION};

    use super::*;
    use crate::models::{FileFreshness, RootRole};

    fn dummy_analysis() -> TrackAnalysis {
        let mut metrics = BTreeMap::new();
        metrics.insert("dr".into(), 12.5);
        TrackAnalysis {
            header: FlacHeaderInfo {
                channels: 2,
                channel_mask: 3,
                sample_rate: 44_100,
                bits_per_sample: 16,
                total_samples: Some(44_100 * 60),
                streaminfo_md5: Some("0123456789abcdef0123456789abcdef".into()),
                tags: vec![("TITLE".into(), "Track 1".into())],
                cuesheet_pre_emphasis: false,
                ..Default::default()
            },
            decoded_frames: 44_100 * 60,
            duration_s: 60.0,
            audio_md5: Some("0123456789abcdef0123456789abcdef".into()),
            md5_matches: Some(true),
            decode_error: None,
            metrics,
            detections: vec![DetectionRecord::new(
                "mqa_signal",
                DetectorVerdict::Negative,
                0.99,
                serde_json::json!({"sync_hits": 0}),
            )],
            loudness_envelope_db: vec![-18.0, -16.0],
            chromaprint_pcm_11025: Vec::new(),
        }
    }

    #[test]
    fn rfc3339_utc_formatter_is_exact() {
        assert_eq!(queries::format_unix_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            queries::format_unix_rfc3339(1_700_000_000),
            "2023-11-14T22:13:20Z"
        );
        assert_eq!(
            queries::format_unix_rfc3339(1_796_050_800),
            "2026-11-30T15:00:00Z"
        );
    }

    #[test]
    fn schema_evolution_recreates_v1_migrates_v2_and_guards_foreign_and_downgrade() {
        // 1. Pre-settled v1 DB cleanly drops & recreates to current v3
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO meta VALUES ('schema_version', '1');
             CREATE TABLE legacy_dummy (x INT);",
        )
        .unwrap();
        let outcome = schema::init_schema(&mut conn).unwrap();
        assert_eq!(
            outcome,
            schema::SchemaInitOutcome::RecreatedFromEarlyVersion {
                from_version: 1,
                to_version: schema::DB_SCHEMA_VERSION,
            }
        );

        // 2. Settled v2 DB migrates forward in place to v4 preserving roots/rows, adding FK indexes and file_created_at!
        let mut conn2 = Connection::open_in_memory().unwrap();
        let v2_sql = schema::SCHEMA_LATEST_SQL
            .replace("    file_created_at INTEGER,\n", "")
            .replace(
                "CREATE INDEX IF NOT EXISTS idx_files_created_at ON files(file_created_at);\n",
                "",
            );
        conn2.execute_batch(&v2_sql).unwrap();
        conn2
            .execute_batch(
                "DROP INDEX IF EXISTS idx_rec_candidate;
                 DROP INDEX IF EXISTS idx_rec_members_file;
                 INSERT INTO meta VALUES ('schema_version', '2');
                 INSERT INTO roots (path, role, created_at) VALUES ('/music/keep', 'primary', '2026-01-01T00:00:00Z');",
            )
            .unwrap();
        let mig = schema::init_schema(&mut conn2).unwrap();
        assert_eq!(
            mig,
            schema::SchemaInitOutcome::MigratedForward {
                from_version: 2,
                to_version: 4
            }
        );
        let kept: String = conn2
            .query_row("SELECT path FROM roots LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(kept, "/music/keep");
        let idx_exists: bool = conn2
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name='idx_rec_candidate')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(idx_exists);

        // 3. Foreign DB with meta table but no schema_version is refused safely
        let mut foreign = Connection::open_in_memory().unwrap();
        foreign
            .execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        assert!(schema::init_schema(&mut foreign).is_err());

        // 4. Newer schema version refuses to downgrade/clobber
        conn2
            .execute(
                "UPDATE meta SET value = '99' WHERE key = 'schema_version'",
                [],
            )
            .unwrap();
        let err = schema::init_schema(&mut conn2).unwrap_err();
        assert!(err.contains("newer than this binary supports"));
    }

    #[test]
    fn scoped_stale_purge_role_guard_and_safe_missing_purge() {
        let mut db = Database::open_in_memory().unwrap();
        let root_a = db
            .upsert_root("/music/primary", RootRole::Primary, false)
            .unwrap();
        let root_b = db
            .upsert_root("/music/alt", RootRole::Alternative, false)
            .unwrap();

        // M2: Changing role without reassign_role must fail!
        assert!(
            db.upsert_root("/music/primary", RootRole::Alternative, false)
                .is_err()
        );
        assert!(
            db.upsert_root("/music/primary", RootRole::Alternative, true)
                .is_ok()
        );
        // Restore to Primary
        db.upsert_root("/music/primary", RootRole::Primary, true)
            .unwrap();

        let id = FileIdentity {
            size: 12_345,
            mtime: 1_700_000_000,
            mtime_subsec_ns: 0,
            created_at: Some(1_699_000_000),
            file_sha256: "a".repeat(64),
            head_hash: "b".repeat(32),
        };
        let analysis = dummy_analysis();

        // Insert stale-code records in BOTH roots
        let old_a = db
            .upsert_track_analysis(
                root_a.id,
                "Album/01.flac",
                &id,
                &analysis,
                Some(("chromaprint_v2", &[1, 2, 3, 4])),
                None,
                DETECTOR_VERSION,
                "old_code_checksum_deadbeef",
            )
            .unwrap();
        let _old_b = db
            .upsert_track_analysis(
                root_b.id,
                "Alt/01.flac",
                &id,
                &analysis,
                None,
                None,
                DETECTOR_VERSION,
                "old_code_checksum_deadbeef",
            )
            .unwrap();

        // M1: Scoped purge on root_a must NOT delete root_b!
        let scoped = db
            .purge_stale_code_in_root(root_a.id, DETECTOR_VERSION, CURRENT_CODE_CHECKSUM, false)
            .unwrap();
        assert_eq!(scoped.stale_code_files, 1);
        assert!(db.load_tags(old_a).unwrap().is_empty());
        assert_eq!(db.list_all_files().unwrap().len(), 1);
        assert_eq!(db.list_all_files().unwrap()[0].root_id, root_b.id);

        // Global stale purge removes root_b too
        let global = db
            .purge_stale_code_records(DETECTOR_VERSION, CURRENT_CODE_CHECKSUM, false)
            .unwrap();
        assert_eq!(global.stale_code_files, 1);
        assert!(db.list_all_files().unwrap().is_empty());

        // Re-insert fresh record & verify UpToDate + safe missing purge skipping failed subtrees
        let _fresh_id = db
            .upsert_track_analysis(
                root_a.id,
                "Album/01.flac",
                &id,
                &analysis,
                None,
                None,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        let f2 = db
            .check_file_freshness(
                root_a.id,
                "Album/01.flac",
                id.size,
                id.mtime,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        assert!(matches!(f2, FileFreshness::UpToDate { .. }));

        // H5: If "Album" had a read_dir error, Album/01.flac must NOT be purged!
        let skipped = db
            .purge_missing_in_root_safe(
                root_a.id,
                &HashSet::new(),
                &["Album".to_string()],
                false,
                false,
            )
            .unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(db.list_all_files().unwrap().len(), 1);

        // H2: When 100% of tracked files disappear (empty mountpoint), refuse without `--force`!
        let guard_err =
            db.purge_missing_in_root_safe(root_a.id, &HashSet::new(), &[], false, false);
        assert!(
            guard_err.is_err(),
            "H2 must refuse 100% purge without --force"
        );
        assert_eq!(db.list_all_files().unwrap().len(), 1);

        // With `force = true`, deleting missing file works
        let removed = db
            .purge_missing_in_root_safe(root_a.id, &HashSet::new(), &[], true, false)
            .unwrap();
        assert_eq!(removed, 1);
        assert!(db.list_all_files().unwrap().is_empty());
    }

    #[test]
    fn rekey_overwrite_collision_and_empty_mountpoint_purge_guard() {
        use mqa_detector_core::types::{FileIdentity, FlacHeaderInfo, TrackAnalysis};
        use mqa_detector_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION};
        use std::collections::{BTreeMap, HashSet};

        let mut db = Database::open_in_memory().unwrap();
        let tmp_root =
            std::env::temp_dir().join(format!("mqd_db_h2_empty_mount_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_root);
        std::fs::create_dir_all(&tmp_root).unwrap();

        let root = db
            .upsert_root(&tmp_root.to_string_lossy(), RootRole::Primary, false)
            .unwrap();

        let make_track = |sha: &str, md5: &str| {
            let id = FileIdentity {
                size: 1000,
                mtime: 100,
                mtime_subsec_ns: 0,
                created_at: None,
                file_sha256: sha.to_string(),
                head_hash: sha[..16].to_string(),
            };
            let analysis = TrackAnalysis {
                header: FlacHeaderInfo {
                    channels: 2,
                    channel_mask: 0,
                    sample_rate: 44_100,
                    bits_per_sample: 16,
                    total_samples: Some(44_100),
                    streaminfo_md5: Some(md5.to_string()),
                    tags: vec![],
                    cuesheet_pre_emphasis: false,
                    ..Default::default()
                },
                decoded_frames: 44_100,
                duration_s: 1.0,
                audio_md5: Some(md5.to_string()),
                md5_matches: Some(true),
                decode_error: None,
                metrics: BTreeMap::new(),
                detections: vec![],
                loudness_envelope_db: vec![],
                chromaprint_pcm_11025: vec![],
            };
            (id, analysis)
        };

        let (id_x, an_x) = make_track(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "11111111111111111111111111111111",
        );
        let (id_y, an_y) = make_track(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "22222222222222222222222222222222",
        );
        let ids = db
            .upsert_track_batch(
                root.id,
                None,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
                &[
                    queries::BatchWriteItem::Analyzed {
                        rel_path: "a/x.flac".to_string(),
                        identity: id_x,
                        analysis: Box::new(an_x),
                        fingerprint: None,
                        score: None,
                    },
                    queries::BatchWriteItem::Analyzed {
                        rel_path: "b/y.flac".to_string(),
                        identity: id_y,
                        analysis: Box::new(an_y),
                        fingerprint: None,
                        score: None,
                    },
                ],
            )
            .unwrap();
        let x_row_id = ids[0];

        // H1: Overwrite b/y.flac with retagged content of since-deleted a/x.flac
        let mut present = HashSet::new();
        present.insert("b/y.flac".to_string());
        let id_x_retagged = FileIdentity {
            size: 1020,
            mtime: 200,
            mtime_subsec_ns: 0,
            created_at: None,
            file_sha256: "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc".into(),
            head_hash: "cccccccccccccccc".into(),
        };
        let rekeyed = db
            .try_rekey_moved_or_retagged_file(
                root.id,
                "b/y.flac",
                &id_x_retagged,
                Some("11111111111111111111111111111111"),
                Some(1.0),
                Some(&[("TITLE".into(), "Moved".into())]),
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
                &present,
                None,
            )
            .unwrap();
        assert_eq!(rekeyed, Some(x_row_id));
        let all = db.list_all_files().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].rel_path, "b/y.flac");
        assert_eq!(
            all[0].streaminfo_md5.as_deref(),
            Some("11111111111111111111111111111111")
        );

        // H2: `purge_missing_on_disk` against an existing EMPTY directory must refuse without `--force`
        let err = db.purge_missing_on_disk(false, false);
        assert!(
            err.is_err(),
            "H2 must refuse empty mountpoint without --force"
        );
        assert_eq!(db.list_all_files().unwrap().len(), 1);

        // With `force = true`, it deletes cleanly
        let (removed, _) = db.purge_missing_on_disk(true, false).unwrap();
        assert_eq!(removed, 1);
        assert!(db.list_all_files().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn step2_m15_m16_m17_m29_upsert_preserves_id_retries_errors_and_immutable_readonly() {
        use crate::queries::{ComparisonWriteRecord, RecommendationWriteItem};

        let mut db = Database::open_in_memory().unwrap();
        let root_p = db
            .upsert_root("/music/pri", RootRole::Primary, false)
            .unwrap();
        let root_a = db
            .upsert_root("/music/alt", RootRole::Alternative, false)
            .unwrap();

        let id1 = FileIdentity {
            size: 5000,
            mtime: 1_700_000_000,
            mtime_subsec_ns: 0,
            created_at: Some(1_699_000_000),
            file_sha256: "1".repeat(64),
            head_hash: "1".repeat(32),
        };
        let id2 = FileIdentity {
            size: 6000,
            mtime: 1_700_000_000,
            mtime_subsec_ns: 0,
            created_at: Some(1_699_000_000),
            file_sha256: "2".repeat(64),
            head_hash: "2".repeat(32),
        };
        let mut analysis1 = dummy_analysis();
        let analysis2 = dummy_analysis();

        let pri_id = db
            .upsert_track_analysis(
                root_p.id,
                "Album/01.flac",
                &id1,
                &analysis1,
                Some(("chromaprint_v2", &[1, 2, 3])),
                None,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        let alt_id = db
            .upsert_track_analysis(
                root_a.id,
                "Album/01.flac",
                &id2,
                &analysis2,
                Some(("chromaprint_v2", &[1, 2, 3])),
                None,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();

        db.replace_comparisons_atomic(
            mqa_detector_core::RANKING_VERSION,
            &[ComparisonWriteRecord {
                mbid: None,
                isrc: None,
                norm_artist: "artist".into(),
                norm_title: "track 1".into(),
                primary_file_id: pri_id,
                candidate_file_id: alt_id,
                match_method: "fingerprint".into(),
                match_confidence: 0.96,
                master_group: 0,
            }],
            &[RecommendationWriteItem {
                current_file_id: pri_id,
                candidate_file_id: alt_id,
                delta: 15.0,
                same_master: Some(true),
                reason: "cleaner source".into(),
                album_level: false,
                partial_album: false,
            }],
        )
        .unwrap();
        assert_eq!(
            db.list_recommendations(mqa_detector_core::RANKING_VERSION)
                .unwrap()
                .len(),
            1
        );

        // M15: Rescanning a changed file must preserve `files.id`, `recording_members`, and `recommendations`!
        let id1_changed = FileIdentity {
            size: 5100,
            mtime: 1_700_000_500,
            mtime_subsec_ns: 0,
            created_at: Some(1_699_000_000),
            file_sha256: "3".repeat(64),
            head_hash: "3".repeat(32),
        };
        analysis1.header.tags = vec![("TITLE".into(), "Track 1 Updated".into())];
        analysis1.metrics.insert("dr".into(), 14.0);
        let pri_id_after = db
            .upsert_track_analysis(
                root_p.id,
                "Album/01.flac",
                &id1_changed,
                &analysis1,
                Some(("chromaprint_v2", &[4, 5, 6])),
                None,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        assert_eq!(
            pri_id_after, pri_id,
            "M15: upsert must keep existing file_id"
        );
        assert_eq!(
            db.list_recommendations(mqa_detector_core::RANKING_VERSION)
                .unwrap()
                .len(),
            1,
            "M15: recommendations must not be cascade-deleted on rescan"
        );
        let rec_members_count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM recording_members WHERE file_id = ?1",
                rusqlite::params![pri_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            rec_members_count, 1,
            "M15: recording_members must survive rescan"
        );
        assert_eq!(
            db.load_tags(pri_id).unwrap(),
            vec![("TITLE".into(), "Track 1 Updated".into())]
        );
        assert_eq!(
            db.load_metrics(pri_id).unwrap().get("dr").copied(),
            Some(14.0)
        );

        // M16: `status = 'error'` row must NOT return `UpToDate` even with matching size/mtime/checksum
        let err_id = db
            .upsert_failed_file(
                root_p.id,
                "Album/01.flac",
                &id1_changed,
                "transient SMB read error",
                None,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        assert_eq!(
            err_id, pri_id,
            "M15: failed rescan must also preserve file_id"
        );
        let freshness = db
            .check_file_freshness(
                root_p.id,
                "Album/01.flac",
                id1_changed.size,
                id1_changed.mtime,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        assert!(
            matches!(freshness, FileFreshness::StaleOrMissing),
            "M16: status='error' row must return StaleOrMissing so next scan retries it (got {freshness:?})"
        );
        let fresh_paths = db
            .load_fresh_rel_paths(root_p.id, DETECTOR_VERSION, CURRENT_CODE_CHECKSUM)
            .unwrap();
        assert!(
            !fresh_paths.contains("Album/01.flac"),
            "M16: load_fresh_rel_paths must exclude status='error' rows"
        );

        // M17 & M29: On-disk immutable read-only mode creates no `-wal`/`-shm`, and `open_existing` refuses missing paths
        let tmp_dir =
            std::env::temp_dir().join(format!("mqd_db_step2_m17 #1_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();
        let disk_db_path = tmp_dir.join("test library.db");
        let missing_db_path = tmp_dir.join("does_not_exist.db");

        assert!(
            Database::open_existing(&missing_db_path).is_err(),
            "M29: open_existing must fail on nonexistent DB"
        );
        assert!(
            !missing_db_path.exists(),
            "M29: open_existing must NOT create a DB file at a typo path"
        );

        {
            let mut disk_db = Database::open(&disk_db_path).unwrap();
            let r = disk_db
                .upsert_root("/music/ro", RootRole::Primary, false)
                .unwrap();
            disk_db
                .upsert_track_analysis(
                    r.id,
                    "track.flac",
                    &id1,
                    &analysis1,
                    None,
                    None,
                    DETECTOR_VERSION,
                    CURRENT_CODE_CHECKSUM,
                )
                .unwrap();
        }

        // Remove any lingering sidecars (clean close checkpoints WAL)
        let wal_path = tmp_dir.join("test library.db-wal");
        let shm_path = tmp_dir.join("test library.db-shm");
        assert!(!wal_path.exists() && !shm_path.exists());

        let uri = sqlite_immutable_readonly_uri(&disk_db_path);
        assert!(uri.starts_with("file://"), "unexpected URI: {uri}");
        assert!(uri.contains("%231"), "URI must percent-encode '#': {uri}");
        assert!(uri.contains("%20"), "URI must percent-encode space: {uri}");
        assert!(
            uri.ends_with("?mode=ro&immutable=1"),
            "unexpected URI: {uri}"
        );

        let imm_db = Database::open_readonly_immutable(&disk_db_path).unwrap();
        assert!(imm_db.is_read_only());
        assert_eq!(imm_db.list_all_files().unwrap().len(), 1);
        assert!(
            !wal_path.exists() && !shm_path.exists(),
            "M17: immutable read-only open must never create -wal or -shm files"
        );
        drop(imm_db);

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn step6_m19_sql_search_flagged_report_stats_trends_and_purge_dedup() {
        use mqa_detector_core::RANKING_VERSION;
        use mqa_detector_core::scoring::{DimensionScores, ScoreResult};
        use mqa_detector_core::types::QualityGrade;

        use crate::models::TrackSearchFilter;
        use crate::stats::compute_library_stats;
        use crate::trends::{DateAxis, TimeBucket, compute_date_trends};

        let mut db = Database::open_in_memory().unwrap();
        let root_p = db
            .upsert_root("/music/pri", RootRole::Primary, false)
            .unwrap();
        let root_a = db
            .upsert_root("/music/alt", RootRole::Alternative, false)
            .unwrap();

        let make_id = |ch: char, created_at: Option<i64>| FileIdentity {
            size: 4096,
            mtime: 1_700_000_000 + created_at.unwrap_or(0) % 1000,
            mtime_subsec_ns: 0,
            created_at,
            file_sha256: ch.to_string().repeat(64),
            head_hash: ch.to_string().repeat(32),
        };
        let make_analysis =
            |artist: &str, title: &str, dr: f64, det: &str, verdict: DetectorVerdict| {
                let mut metrics = BTreeMap::new();
                metrics.insert("dr".into(), dr);
                metrics.insert("lufs_i".into(), -14.0);
                TrackAnalysis {
                    header: FlacHeaderInfo {
                        channels: 2,
                        channel_mask: 3,
                        sample_rate: 44_100,
                        bits_per_sample: 16,
                        total_samples: Some(44_100 * 60),
                        streaminfo_md5: Some("0123456789abcdef0123456789abcdef".into()),
                        tags: vec![
                            ("ARTIST".into(), artist.into()),
                            ("TITLE".into(), title.into()),
                        ],
                        cuesheet_pre_emphasis: false,
                        ..Default::default()
                    },
                    decoded_frames: 44_100 * 60,
                    duration_s: 60.0,
                    audio_md5: Some("0123456789abcdef0123456789abcdef".into()),
                    md5_matches: Some(true),
                    decode_error: None,
                    metrics,
                    detections: vec![DetectionRecord::new(
                        det,
                        verdict,
                        0.95,
                        serde_json::json!({}),
                    )],
                    loudness_envelope_db: vec![-16.0],
                    chromaprint_pcm_11025: Vec::new(),
                }
            };
        let make_score = |score: f64, grade: QualityGrade| ScoreResult {
            score,
            grade,
            hard_gate: None,
            dims: DimensionScores {
                source_authenticity: 30.0,
                dynamics: 20.0,
                mastering_defects: 20.0,
                channel_authenticity: 15.0,
                resolution: 5.0,
            },
            deductions: Vec::new(),
            explanation: format!("score {score}"),
        };

        // 1. Primary MQA flagged track (score 65, Grade D)
        let id1 = db
            .upsert_track_analysis(
                root_p.id,
                "Album1/01_mqa.flac",
                &make_id('1', Some(1_700_000_000)),
                &make_analysis(
                    "Alpha Band",
                    "Blue Sky",
                    6.0,
                    "mqa_signal",
                    DetectorVerdict::Positive,
                ),
                Some(("chromaprint_v2", &[1, 2, 3, 4])),
                None,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        db.upsert_score(
            id1,
            RANKING_VERSION,
            "default",
            &make_score(65.0, QualityGrade::D),
        )
        .unwrap();

        // 2. Primary clean track (score 95, Grade A, created_at=0 -> skipped in created trend!)
        let id2 = db
            .upsert_track_analysis(
                root_p.id,
                "Album1/02_clean.flac",
                &make_id('2', Some(0)),
                &make_analysis(
                    "Beta Band",
                    "Green Field",
                    14.0,
                    "mqa_signal",
                    DetectorVerdict::Negative,
                ),
                Some(("chromaprint_v2", &[5, 6, 7, 8])),
                None,
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
            )
            .unwrap();
        db.upsert_score(
            id2,
            RANKING_VERSION,
            "default",
            &make_score(95.0, QualityGrade::A),
        )
        .unwrap();

        // 3. Alternative clean low-score track (score 68, Grade D, no positive detector, stale checksum)
        let id3 = db
            .upsert_track_analysis(
                root_a.id,
                "Alt/03_low.flac",
                &make_id('3', Some(1_710_000_000)),
                &make_analysis(
                    "Gamma Band",
                    "Red Moon",
                    10.0,
                    "mqa_signal",
                    DetectorVerdict::Negative,
                ),
                Some(("chromaprint_v2", &[9, 10, 11, 12])),
                None,
                DETECTOR_VERSION,
                "stale_checksum_val",
            )
            .unwrap();
        db.upsert_score(
            id3,
            RANKING_VERSION,
            "default",
            &make_score(68.0, QualityGrade::D),
        )
        .unwrap();

        // search_tracks_paged: SQL filters + light hydration (fingerprint is None!)
        let (p_mqa, tot_mqa) = db
            .search_tracks_paged(
                &TrackSearchFilter {
                    role: Some(RootRole::Primary),
                    detector: Some("mqa_signal".into()),
                    verdict: Some("positive".into()),
                    ..Default::default()
                },
                RANKING_VERSION,
                10,
                0,
            )
            .unwrap();
        assert_eq!(tot_mqa, 1);
        assert_eq!(p_mqa[0].file.rel_path, "Album1/01_mqa.flac");
        assert!(
            p_mqa[0].fingerprint.is_none(),
            "M19: light view must skip fingerprint blobs"
        );

        let (p_tag, tot_tag) = db
            .search_tracks_paged(
                &TrackSearchFilter {
                    query: Some("green field".into()),
                    grade: Some("a".into()),
                    min_score: Some(90.0),
                    max_score: Some(100.0),
                    ..Default::default()
                },
                RANKING_VERSION,
                10,
                0,
            )
            .unwrap();
        assert_eq!(tot_tag, 1);
        assert_eq!(p_tag[0].file.id, id2);
        assert!(p_tag[0].fingerprint.is_none());

        // list_flagged_paged: flagged = 2 (id1 positive + id3 score < 70), mqa = 1 (id1)
        let (flg_p1, flg_tot) = db
            .list_flagged_paged("flagged", None, RANKING_VERSION, 1, 0)
            .unwrap();
        assert_eq!(flg_tot, 2);
        assert_eq!(flg_p1.len(), 1);
        assert!(flg_p1[0].fingerprint.is_none());
        let (mqa_page, mqa_tot) = db
            .list_flagged_paged("mqa", Some(RootRole::Primary), RANKING_VERSION, 10, 0)
            .unwrap();
        assert_eq!(mqa_tot, 1);
        assert_eq!(mqa_page[0].file.id, id1);

        // load_report_entries
        let rep_all = db.load_report_entries("all", RANKING_VERSION).unwrap();
        assert_eq!(rep_all.len(), 3);
        let rep_mqa = db.load_report_entries("mqa", RANKING_VERSION).unwrap();
        assert_eq!(rep_mqa.len(), 1);
        assert_eq!(rep_mqa[0].flags, vec!["mqa_signal".to_string()]);
        assert_eq!(rep_mqa[0].dr, Some(6.0));
        assert_eq!(rep_mqa[0].lufs_i, Some(-14.0));

        // compute_library_stats bulk queries + interpolated median (n=2 primary DRs: 6.0 and 14.0 -> 10.0)
        let st_pri = compute_library_stats(&db, Some(RootRole::Primary), 5).unwrap();
        assert_eq!(st_pri.total_files, 2);
        assert_eq!(st_pri.scored_files, 2);
        assert_eq!(st_pri.metric_stats["dr"].median, 10.0);
        assert_eq!(st_pri.detector_hits.len(), 1);
        assert_eq!(st_pri.detector_hits[0].positive, 1);
        assert_eq!(st_pri.detector_hits[0].negative, 1);

        // compute_date_trends bulk queries (created_at=0 skipped!)
        let tr = compute_date_trends(&db, None, DateAxis::Created, TimeBucket::Month).unwrap();
        assert_eq!(tr.total_scored_with_date, 2);
        assert_eq!(tr.skipped_missing_date, 1);

        // purge_combined dry-run deduplication: id3 matches BOTH stale_code and older_than(0)
        db.conn
            .execute(
                "UPDATE files SET analyzed_at_epoch = analyzed_at_epoch - 10",
                [],
            )
            .unwrap();
        let dry = db
            .purge_combined(
                true,
                false,
                Some(0),
                DETECTOR_VERSION,
                CURRENT_CODE_CHECKSUM,
                false,
                true,
            )
            .unwrap();
        assert_eq!(dry.stale_code_files, 1);
        assert_eq!(dry.expired_files, 3);
        assert_eq!(
            dry.total_files_removed, 3,
            "dry-run must deduplicate overlapping IDs"
        );
        assert_eq!(
            db.list_all_files().unwrap().len(),
            3,
            "dry-run must not delete anything"
        );
    }

    #[test]
    fn review_sys5_readonly_reader_vs_concurrent_writer() {
        use crate::queries::BatchWriteItem;

        let dir = std::env::temp_dir().join(format!("mqd_db_sys5_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("library.db");

        let make_item = |rel_path: String, i: u64| BatchWriteItem::Analyzed {
            rel_path,
            identity: FileIdentity {
                size: 1000 + i,
                mtime: 100 + i as i64,
                mtime_subsec_ns: 0,
                created_at: None,
                file_sha256: format!("{i:064x}"),
                head_hash: format!("{i:032x}"),
            },
            analysis: Box::new(dummy_analysis()),
            fingerprint: None,
            score: None,
        };

        let root_id;
        {
            let mut db = Database::open(&path).unwrap();
            root_id = db.upsert_root("/p", RootRole::Primary, false).unwrap().id;
            for chunk_start in (0..3000u64).step_by(500) {
                let items: Vec<BatchWriteItem> = (chunk_start..chunk_start + 500)
                    .map(|i| make_item(format!("old/{i:05}.flac"), i))
                    .collect();
                db.upsert_track_batch(
                    root_id,
                    None,
                    DETECTOR_VERSION,
                    CURRENT_CODE_CHECKSUM,
                    &items,
                )
                .unwrap();
            }
        }
        assert!(!append_path_suffix(&path, "-wal").exists());

        let reader = Database::open_readonly(&path).unwrap();
        let mut stmt = reader
            .conn
            .prepare("SELECT rel_path FROM files ORDER BY id")
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        let mut seen: Vec<String> = Vec::new();
        for _ in 0..1500 {
            seen.push(rows.next().unwrap().unwrap().get(0).unwrap());
        }

        {
            // A scan starts mid-query: purge + re-insert everything, then checkpoint on close.
            let mut db = Database::open(&path).unwrap();
            db.purge_all_files(false).unwrap();
            for chunk_start in (0..3000u64).step_by(500) {
                let items: Vec<BatchWriteItem> = (chunk_start..chunk_start + 500)
                    .map(|i| make_item(format!("new/{i:05}/{}.flac", "x".repeat(40)), 10_000 + i))
                    .collect();
                db.upsert_track_batch(
                    root_id,
                    None,
                    DETECTOR_VERSION,
                    CURRENT_CODE_CHECKSUM,
                    &items,
                )
                .unwrap();
            }
        }

        let mut error = None;
        loop {
            match rows.next() {
                Ok(Some(r)) => match r.get::<_, String>(0) {
                    Ok(s) => seen.push(s),
                    Err(e) => {
                        error = Some(e.to_string());
                        break;
                    }
                },
                Ok(None) => break,
                Err(e) => {
                    error = Some(e.to_string());
                    break;
                }
            }
        }
        drop(rows);
        drop(stmt);
        drop(reader);

        let old = seen.iter().filter(|s| s.starts_with("old/")).count();
        let new = seen.len() - old;
        let _ = fs::remove_dir_all(&dir);
        assert!(
            error.is_none() && old == 3000 && new == 0,
            "reader error {error:?}; rows seen: {old} old + {new} new"
        );
    }

    #[test]
    fn resolve_default_db_path_handles_edge_cases() {
        let tmp = Path::new("/tmp/mqd-test");
        // Empty or relative XDG_DATA_HOME must be ignored on Unix.
        let (p_empty, src_empty) = resolve_default_db_path(
            false,
            None,
            None,
            Some(Path::new("")),
            Some(Path::new("/home/alice")),
            tmp,
            |_| false,
        );
        assert_eq!(
            p_empty,
            PathBuf::from("/home/alice/.local/share/mqa_detector/library.db")
        );
        assert_eq!(src_empty, "HOME/.local/share");

        let (p_rel, src_rel) = resolve_default_db_path(
            false,
            None,
            None,
            Some(Path::new("relative/xdg")),
            Some(Path::new("/home/alice")),
            tmp,
            |_| false,
        );
        assert_eq!(
            p_rel,
            PathBuf::from("/home/alice/.local/share/mqa_detector/library.db")
        );
        assert_eq!(src_rel, "HOME/.local/share");

        // Missing HOME/XDG warns via temp-fallback source tag.
        let (p_tmp, src_tmp) =
            resolve_default_db_path(false, None, None, None, None, tmp, |_| false);
        assert_eq!(p_tmp, tmp.join("mqa_detector").join("library.db"));
        assert!(src_tmp.starts_with("temp-fallback"));

        // Windows prefers LOCALAPPDATA, falling back to legacy APPDATA only when it exists.
        let lad = Path::new(r"C:\Users\u\AppData\Local");
        let ad = Path::new(r"C:\Users\u\AppData\Roaming");
        let (p_new, src_new) =
            resolve_default_db_path(true, Some(lad), Some(ad), None, None, tmp, |_| false);
        assert_eq!(p_new, lad.join("mqa_detector").join("library.db"));
        assert_eq!(src_new, "LOCALAPPDATA");

        let (p_leg, src_leg) =
            resolve_default_db_path(true, Some(lad), Some(ad), None, None, tmp, |p| {
                p == ad.join("mqa_detector").join("library.db")
            });
        assert_eq!(p_leg, ad.join("mqa_detector").join("library.db"));
        assert_eq!(src_leg, "APPDATA (legacy fallback)");
    }
}
