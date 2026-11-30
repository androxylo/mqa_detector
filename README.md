# mqa_detector

A **read-only**, standalone Rust scanner for FLAC music libraries that detects non-pure stereo PCM content, scores audio quality, tracks per-file analysis timestamps and checksums in SQLite, automatically purges stale records whenever detector code changes, compares a primary library against an alternative folder to flag better-quality replacements, and exposes a strictly read-only **MCP (Model Context Protocol)** server over stdio for AI assistants.

## Hard Safety Rule

**`mqa-detector` NEVER modifies, tags, renames, moves, or deletes any audio file.**
- All analysis data is stored in a single SQLite database outside the music folders (default: `%APPDATA%\mqa_detector\library.db` on Windows, `$XDG_DATA_HOME/mqa_detector/library.db` on Unix/macOS, or `--db <path>`).
- `scan` refuses to store `--db` inside a scanned music folder; `report --out` refuses audio file extensions, paths inside any registered root, and overwriting existing files unless `--force` is passed.
- Read-only subcommands (`status`, `stats`, `report`, `explain`, and `mcp`) open SQLite with `SQLITE_OPEN_READ_ONLY` and never create, migrate, or write to the database.

## Workspace Layout

- `crates/mqd-core` — Streaming multichannel (1–8 ch) RFC 9639 FLAC decoder, file SHA-256 & audio MD5 checksums, compile-time source checksum (`MQD_CODE_CHECKSUM` via `build.rs` covering source, `Cargo.toml`, and DSP dependency lock versions), all audio quality detectors (MQA 16/24-bit signal & Studio/original-rate decoding, FFmpeg-compatible descrambled HDCD, DTS/IEC 61937 bitstreams, ITU-R BS.1770-4 true peak & EBU R128 LUFS/LRA/PLR/DR, spectral lossy/fake-hi-res/broadcast, stereo image), and two-tier scoring engine.
- `crates/mqd-db` — SQLite schema (v4, including OS `file_created_at`) with transactional forward migrations, foreign-DB & downgrade guards (`PRAGMA application_id`), batched `BEGIN IMMEDIATE` writes, STREAMINFO MD5 move/retag fast path, scoped/safe stale-record purging (`ON DELETE CASCADE`), paged search, library statistics, and date-cohort trend analysis.
- `crates/mqd-match` — Pure-Rust Chromaprint fingerprinting (`rusty-chromaprint`), Unicode/whole-word tag normalization, shift-aligned same-master vs. remaster envelope comparison, and track/album replacement recommendations with strict DR and authenticity protection.
- `crates/mqd-mcp` — Read-only stdio MCP server (`protocolVersion: "2024-11-05"`) with 6 tools (`status`, `stats`, `search_tracks`, `explain_track`, `list_flagged`, `list_recommendations`) and bounded `limit`/`cursor` pagination.
- `crates/mqd-cli` — `mqa-detector` binary (`scan`, `stats`, `trends`, `purge`, `rank`, `compare`, `report`, `explain`, `status`, `mcp`).

## Timestamps, Checksums & Stale-Record Purging

Every analyzed track in SQLite records:
- `analyzed_at` (RFC 3339 UTC timestamp) and `analyzed_at_epoch` (Unix seconds UTC)
- `file_sha256` (full-file SHA-256 hex digest at analysis time)
- `streaminfo_md5` and recomputed RFC 9639 `audio_md5` (integrity verification & retag fast path)
- `head_hash` (FNV-1a 128-bit hash of the first 4 KiB)
- `code_checksum` (compile-time SHA-256 over `crates/mqd-core/src`, `Cargo.toml`, and locked DSP crate versions) and `detector_version`

When detector code changes, `code_checksum` changes automatically on rebuild:
- `scan` automatically purges stale-code records **scoped to the root being scanned**, skips unchanged files, re-keys moved or retagged files via `file_sha256` / `streaminfo_md5` without re-decoding audio, and safely purges missing files (skipping unreadable subtrees and guarding against >20% sudden disappearance unless `--force` is given).
- `purge` defaults to `--stale-code` only; `--missing` is opt-in and automatically skips unmounted/inaccessible roots.

## Building

### Standard (macOS / Linux / Windows MSVC with Windows SDK / MinGW with gcc)

```bash
cargo build --release
cargo test --workspace
```

### Windows GNU toolchain without `gcc.exe` (links built-in `winsqlite3.dll`)

```powershell
.\scripts\build-win-gnu.ps1 -Test
.\scripts\build-win-gnu.ps1 -Release
```

## Usage

```bash
# Scan primary library and an alternative folder to vet
mqa-detector scan /path/to/library --role primary
mqa-detector scan /path/to/downloads --role alternative

# Explicitly reassign an existing root's role (protected against accidental flips)
mqa-detector scan /path/to/downloads --role primary --reassign-role

# Pilot scan: 150 random tracks from random directories, accumulating new waves cleanly
mqa-detector scan /path/to/library --role primary --sample 150 --sample-mode dirs --sample-new --seed 202601 --exclude-dir Spectacular

# Statistical summary of formats, grades, metric distributions, and detector hit rates
mqa-detector stats --top 10

# Analyze quality trends vs file creation/modification date (Spearman, bootstrap 95% CI, cohorts)
mqa-detector trends --by created --bucket quarter

# Inspect database status, active code checksum, and stale counts (read-only)
mqa-detector status

# Recompute scores with validated custom weights (persisted for future scan/compare)
mqa-detector rank [--weights weights.json]

# Match recordings and flag better-quality track & album replacements
mqa-detector compare --margin 8

# Generate reports (table | csv | json | html; all | flagged | mqa | replace)
mqa-detector report --format html --only flagged --out report.html [--force]
mqa-detector report --format table --only replace

# Inspect all metrics, detections, timestamps, and checksums for a track (read-only)
mqa-detector explain "01_track.flac"

# Explicitly purge stale code records, deleted files, or expired analyses
mqa-detector purge --dry-run
mqa-detector purge --stale-code --missing --older-than 90d

# Run the read-only MCP stdio server for AI assistants
mqa-detector mcp [--db /path/to/library.db]
```

## MCP Server Tools (`mqa-detector mcp`)

Speaks newline-delimited JSON-RPC 2.0 over stdio (`protocolVersion: "2024-11-05"`), strictly read-only toward both audio files and SQLite:

| Tool | Description |
|---|---|
| `status` | DB location, schema version, active code checksum, fresh/stale counts, timestamps, and registered roots |
| `stats` | Format distribution, grades, hard-gate counts, score & metric quantiles, detector hit rates, top/bottom tracks |
| `search_tracks` | Filter by `path`, `artist_or_title`, `role`, `grade`, `detector`/`verdict`, `min_score`/`max_score` (`limit`/`cursor`) |
| `explain_track` | Every metric, detection, deduction, timestamp, checksum, tag, and recommendation for one track |
| `list_flagged` | Mirrors `report --only flagged\|mqa\|replace` with bounded pagination (`limit`/`cursor`) |
| `list_recommendations` | Track-level and album-level replacements (`album_only`, `include_partial_albums`, `detector`, `min_delta`, `limit`/`cursor`) |

## License

GPL-3.0-or-later (see [LICENSE](LICENSE)).
