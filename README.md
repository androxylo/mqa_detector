# mqa_detector

A **read-only**, standalone Rust scanner for FLAC music libraries that detects non-pure stereo PCM content, scores audio quality, tracks per-file analysis timestamps and checksums in SQLite, automatically purges stale records whenever detector code changes, and compares a primary library against an alternative folder to flag better-quality replacements.

## Hard Safety Rule

**`mqa-detector` NEVER modifies, tags, renames, moves, or deletes any audio file.** All analysis data is stored in a single SQLite database outside the music folders (default: `%APPDATA%\mqa_detector\library.db` on Windows, `$XDG_DATA_HOME/mqa_detector/library.db` on Unix/macOS, or `--db <path>`).

## Workspace Layout

- `crates/mqd-core` — Streaming multichannel (1–8 ch) RFC 9639 FLAC decoder, file SHA-256 & audio MD5 checksums, compile-time source checksum (`MQD_CODE_CHECKSUM` via `build.rs`), all audio quality detectors, and two-tier scoring engine.
- `crates/mqd-db` — SQLite schema, migrations, incremental freshness checks, move re-keying, and automatic/manual stale-record purging (`ON DELETE CASCADE`).
- `crates/mqd-match` — Pure-Rust Chromaprint fingerprinting (`rusty-chromaprint`), metadata normalization, same-master vs. remaster envelope comparison, and track/album replacement recommendations.
- `crates/mqd-cli` — `mqa-detector` binary (`scan`, `purge`, `rank`, `compare`, `report`, `explain`, `status`).

## Timestamps, Checksums & Stale-Record Purging

Every analyzed track in SQLite records:
- `analyzed_at` (RFC 3339 UTC timestamp) and `analyzed_at_epoch` (Unix seconds UTC)
- `file_sha256` (full-file SHA-256 hex digest at analysis time)
- `streaminfo_md5` and recomputed RFC 9639 `audio_md5` (integrity verification)
- `head_hash` (FNV-1a 128-bit hash of the first 4 KiB)
- `code_checksum` (compile-time SHA-256 over `crates/mqd-core/src` and `Cargo.toml`) and `detector_version`

When detector code changes, `code_checksum` changes automatically on rebuild. Running `scan` (or `purge`) automatically purges stale records whose `code_checksum` or `detector_version` no longer matches, as well as records for files deleted from disk or whose content checksum changed.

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

# Pilot scan: 100 random tracks with a reproducible seed
mqa-detector scan /path/to/library --role primary --sample 100 --seed 20261130

# Statistical summary of formats, grades, metric distributions, and detector hit rates
mqa-detector stats --top 10

# Inspect database status, active code checksum, and stale counts
mqa-detector status

# Recompute scores with custom weights without re-decoding audio
mqa-detector rank [--weights weights.json]

# Match recordings and flag better-quality replacements
mqa-detector compare --margin 8

# Generate reports (table | csv | json | html; all | flagged | mqa | replace)
mqa-detector report --format html --only flagged --out report.html
mqa-detector report --format table --only replace

# Inspect all metrics, detections, timestamps, and checksums for a track
mqa-detector explain "01_track.flac"

# Explicitly purge stale code records, deleted files, or expired analyses
mqa-detector purge --dry-run
mqa-detector purge --stale-code --missing --older-than 90d
```

## License

GPL-3.0-or-later (see [LICENSE](LICENSE)).
