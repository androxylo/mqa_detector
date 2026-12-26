# mqa_detector

A **read-only**, standalone Rust scanner for **Free Lossless Audio Codec (FLAC)** music libraries that detects non-pure stereo **Pulse-Code Modulation (PCM)** content and audio quality defects, scores audio quality on a 0–100 (A–F) scale, tracks per-file analysis timestamps and checksums in SQLite, automatically purges stale records whenever detector code changes, compares a primary library against an alternative folder to flag better-quality replacements, and exposes a strictly read-only **Model Context Protocol (MCP)** server over standard input/output (stdio) for AI assistants.

## Hard Safety Rule

**`mqa-detector` NEVER modifies, tags, renames, moves, or deletes any audio file.**
- All analysis data is stored in a single SQLite database outside the music folders (default: `%APPDATA%\mqa_detector\library.db` on Windows, `$XDG_DATA_HOME/mqa_detector/library.db` on Unix/macOS, falling back to `$HOME/.local/share/mqa_detector/library.db`; or `--db <path>`, a global flag). Because write commands (`scan`, `rank`, `compare`, `purge`) use SQLite Write-Ahead Logging (WAL) mode, store the database file on a local writable disk rather than a network share (your music folders themselves may reside anywhere, including read-only or network shares).
- `scan`, `purge`, `rank`, and `compare` refuse to write to a `--db` inside any scanned or registered music folder; `purge`, `rank`, and `compare` refuse to create a new empty database at a nonexistent `--db` path; `purge --all` and `purge --older-than 0` require `--force` (unless `--dry-run` is passed).
- `report --out` resolves symlinks before checking forbidden audio file extensions, registered music roots, and the active SQLite database (plus its `-wal`/`-shm`/`-journal` sidecars), writes atomically via a temporary file + rename, and refuses to overwrite existing files unless `--force` is passed.
- Read-only subcommands (`status`, `stats`, `trends`, `report`, `explain`, and `mcp`) open SQLite with `SQLITE_OPEN_READ_ONLY` (automatically falling back to immutable read-only mode `?mode=ro&immutable=1` on read-only media or non-writable directories) and never create, migrate, or write to the database.

## Defects, metrics and scoring

27 detectors (hard gates, source authenticity, dynamics, mastering, channel/stereo) feed a 0-100 score and an A-F grade. Grade F is forced by any severe hard-gate defect (integrity error, DTS/IEC 61937 bitstream, inverted polarity, silent channel, confirmed lossy origin). Every detector and metric is explained in the [glossary](docs/GLOSSARY.md) (also in `mqa-detector <command> --help` and in the MCP `instructions`).

## Workspace Layout

- `crates/mqa-detector-core` — Streaming multichannel (1–8 channel) Request for Comments 9639 (RFC 9639) Free Lossless Audio Codec (FLAC) decoder, full-file Secure Hash Algorithm 256-bit (SHA-256) and decoded-audio Message-Digest 5 (MD5) checksums, compile-time source checksum (`MQD_CODE_CHECKSUM` via `build.rs` covering source, `Cargo.toml`, and Digital Signal Processing [DSP] dependency lock versions), all 27 audio quality detectors, and the two-tier scoring engine.
- `crates/mqa-detector-db` — SQLite database layer (schema v4, including operating-system `file_created_at`) with transactional forward migrations, foreign-database and downgrade guards (`PRAGMA application_id`), batched `BEGIN IMMEDIATE` writes, `STREAMINFO` MD5 move/retag fast path, scoped/safe stale-record purging (`ON DELETE CASCADE`), paged search, library statistics, date-cohort trend analysis, and the shared plain-English defect/metric glossary (`glossary.rs`).
- `crates/mqa-detector-match` — Pure-Rust Chromaprint acoustic fingerprinting (`rusty-chromaprint`), Unicode/whole-word tag normalization, shift-aligned same-master vs. remaster loudness-envelope comparison, and track/album replacement recommendations with strict Dynamic Range and source-authenticity protection.
- `crates/mqa-detector-mcp` — Strictly read-only standard input/output (stdio) Model Context Protocol (MCP) server (protocol `2025-11-25`, compatible down to `2024-11-05`) exposing server-level plain-English instructions and 6 tools (`status`, `stats`, `search_tracks`, `explain_track`, `list_flagged`, `list_recommendations`) with bounded `limit`/`cursor` pagination.
- `crates/mqa-detector` — `mqa-detector` command-line binary (`scan`, `stats`, `trends`, `purge`, `rank`, `compare`, `report`, `explain`, `status`, `mcp`).

## Timestamps, Checksums & Stale-Record Purging

Every analyzed track in SQLite records:
- `analyzed_at` (Request for Comments 3339 [RFC 3339] Coordinated Universal Time [UTC] timestamp) and `analyzed_at_epoch` (Unix seconds UTC)
- `file_sha256` (full-file Secure Hash Algorithm 256-bit [SHA-256] hex digest at analysis time)
- `streaminfo_md5` and recomputed RFC 9639 `audio_md5` (Message-Digest 5 integrity verification and retag fast path)
- `head_hash` (Fowler–Noll–Vo 1a [FNV-1a] 128-bit hash of the first 4 kibibytes)
- `code_checksum` (compile-time SHA-256 over `crates/mqa-detector-core/src`, `Cargo.toml`, and locked DSP crate versions; a crates.io build of the same commit yields the same value because the published crate's `Cargo.toml.orig` and `Cargo.lock` are hashed) and `detector_version`

When detector code changes, `code_checksum` changes automatically on rebuild:
- `scan` automatically purges stale-code records **scoped to the root being scanned**, skips unchanged files, re-keys moved or retagged files via `file_sha256` / `streaminfo_md5` without re-decoding audio, and safely purges missing files (skipping unreadable subtrees and guarding against >20% sudden disappearance unless `--force` is given).
- `purge` defaults to `--stale-code` only; `--missing` is opt-in and automatically skips unmounted/inaccessible roots.

## Download

No compiler or Rust toolchain needed — grab the prebuilt binary for your platform from the [latest release](https://github.com/androxylo/mqa_detector/releases/latest):

| Platform | Download | Notes |
|---|---|---|
| **Windows x64** | [mqa-detector-win-x64.zip](https://github.com/androxylo/mqa_detector/releases/latest/download/mqa-detector-win-x64.zip) | Static CRT (`+crt-static`) — unzip and run `mqa-detector.exe`. No VC++ Redistributable required. Unsigned: SmartScreen may ask — click **More info → Run anyway** (clean Win 11 PCs with **Smart App Control** on can build from source via Cargo). |
| **macOS (Apple Silicon + Intel)** | [mqa-detector-macos-universal.tar.gz](https://github.com/androxylo/mqa_detector/releases/latest/download/mqa-detector-macos-universal.tar.gz) | Universal2 (`arm64` + `x86_64`). Unsigned: if Gatekeeper blocks it, run `xattr -d com.apple.quarantine ./mqa-detector`. |
| **Linux x64** | [mqa-detector-linux-x64.tar.gz](https://github.com/androxylo/mqa_detector/releases/latest/download/mqa-detector-linux-x64.tar.gz) | Static `musl` binary — runs on any x86_64 Linux distro. |
| **Prebuilt via Rust / winget / Scoop** | `cargo binstall mqa-detector` | Installs the matching release archive without compiling (`winget install androxylo.MQADetector` / `scoop install mqa-detector` once submitted; templates in `packaging/`). |

Checksums are published in `SHA256SUMS` and every archive carries a GitHub Build Provenance attestation (`gh attestation verify <archive> -R androxylo/mqa_detector`). Each archive includes `THIRD-PARTY-LICENSES.txt`. See [Releasing](docs/RELEASING.md) for release steps.

## Build from source / crates.io

Prerequisites: Rust 1.88+ and a C compiler (SQLite is bundled and compiled from source: Xcode Command Line Tools on macOS, MSVC Build Tools on Windows, gcc/clang on Linux):

```bash
cargo install mqa-detector --locked
mqa-detector --help
```

Use `cargo install mqa-detector --locked --no-default-features --features system-sqlite` to link the system SQLite instead.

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

**Run `scan` first**: every other command reads the SQLite database that `scan` creates (`status`, `report`, `explain`, `mcp` and others never create it; `rank`, `compare` and `purge` refuse to create a new empty one). `scan` also scores tracks, so `rank` is only needed to re-score with custom weights.

Run `mqa-detector --help` or `mqa-detector <command> --help` for full inline command help and the complete plain-English defect and metric glossary.

```bash
# Scan primary library and an alternative folder to vet
mqa-detector scan /path/to/library --role primary
mqa-detector scan /path/to/downloads --role alternative

# Explicitly reassign an existing root's role (protected against accidental flips)
mqa-detector scan /path/to/downloads --role primary --reassign-role

# Pilot scan: 150 random tracks from random directories, accumulating new waves cleanly
mqa-detector scan /path/to/library --role primary --sample 150 --sample-mode dirs --sample-new --seed 202601 --exclude-dir Spectacular

# Scan only a targeted newline-delimited list of FLAC paths inside a root
mqa-detector scan /path/to/library --file-list paths.txt

# Statistical summary of formats, grades, metric distributions, and detector hit rates
mqa-detector stats --top 10

# Analyze quality trends vs file creation/modification date (rank/linear correlations, 95% confidence intervals, cohorts)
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

# Run the read-only Model Context Protocol (MCP) stdio server for AI assistants
mqa-detector mcp [--db /path/to/library.db]
```

## Model Context Protocol (MCP) Server (`mqa-detector mcp`)

Register it with an MCP client after a first `scan` (add `"--db", "/path/to/library.db"` to the args if you use a custom database).

Claude Code:

```sh
claude mcp add mqa-detector -- mqa-detector mcp
```

`mcpServers` clients (Claude Desktop, Cursor, ...):

```json
{ "mcpServers": { "mqa-detector": { "command": "mqa-detector", "args": ["mcp"] } } }
```

VS Code, `.vscode/mcp.json`:

```json
{ "servers": { "mqa-detector": { "type": "stdio", "command": "mqa-detector", "args": ["mcp"] } } }
```

Speaks newline-delimited JSON-RPC 2.0 over standard input/output (negotiates `2025-11-25`, `2025-06-18`, `2025-03-26`, and `2024-11-05`), strictly read-only toward both audio files and SQLite.

> **Privacy / Security note:** MCP tool responses return the absolute library root paths and relative file paths stored in the local SQLite database. `mqa-detector mcp` is designed for trusted local AI clients over standard input/output (stdio) and should not be exposed to untrusted remote callers.

During `initialize`, the server returns plain-English `instructions` expanding all 27 detected audio defects and quality metrics so AI clients and end users do not need audio-engineering domain knowledge. Every tool and parameter description in `tools/list` also spells out defect abbreviations in full words.

| Tool | Description |
|---|---|
| `status` | SQLite database location, schema version, active code checksum, fresh/stale counts, timestamps, and registered library roots |
| `stats` | Format distribution, A–F grades, hard-gate counts, score and audio metric quantiles (Dynamic Range, Loudness, True Peak, clipping, stereo), detector hit rates, and top/bottom tracks |
| `search_tracks` | Filter by `path`, `artist_or_title`, `role`, `grade`, `detector`/`verdict`, `min_score`/`max_score` (`limit`/`cursor`) |
| `explain_track` | Every audio quality metric, all 27 defect detections with evidence, score deductions, timestamps, checksums, tags, and replacement recommendations for one track |
| `list_flagged` | Mirrors `report --only flagged\|mqa\|replace` (`mqa` = Master Quality Authenticated) with bounded pagination (`limit`/`cursor`) |
| `list_recommendations` | Track-level and album-level better-quality replacements (`album_only`, `include_partial_albums`, `detector`, `min_delta`, `limit`/`cursor`) |

## Community

Support forum: [diyAudio — author's support thread (shared with roomfir)](https://www.diyaudio.com/community/threads/roomfir-open-source-crossover-and-convolution-filter-mcp-ai-companion.446986/)

## License

GPL-3.0-or-later (see [LICENSE](LICENSE)).
