# mqa_detector

A **read-only**, standalone Rust scanner for **Free Lossless Audio Codec (FLAC)** music libraries that detects non-pure stereo **Pulse-Code Modulation (PCM)** content and audio quality defects, scores audio quality on a 0–100 (A–F) scale, tracks per-file analysis timestamps and checksums in SQLite, automatically purges stale records whenever detector code changes, compares a primary library against an alternative folder to flag better-quality replacements, and exposes a strictly read-only **Model Context Protocol (MCP)** server over standard input/output (stdio) for AI assistants.

## Hard Safety Rule

**`mqa-detector` NEVER modifies, tags, renames, moves, or deletes any audio file.**
- All analysis data is stored in a single SQLite database outside the music folders (default: `%LOCALAPPDATA%\mqa_detector\library.db` on Windows, falling back to an existing legacy `%APPDATA%\mqa_detector\library.db` if present; `$XDG_DATA_HOME/mqa_detector/library.db` when absolute on Unix/macOS, else `$HOME/.local/share/mqa_detector/library.db`; or `--db <path>`, a global flag). Run `mqa-detector doctor` to see the exact resolved path. Because write commands (`scan`, `rank`, `compare`, `purge`) use SQLite Write-Ahead Logging (WAL) mode, store the database file on a local writable disk rather than a network share (your music folders themselves may reside anywhere, including read-only or network shares).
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

## Install

`mqa-detector` is one self-contained executable (SQLite built in, no config files).

| Platform / channel | Command / link | Status |
|---|---|---|
| **Windows one-liner (per-user, no admin)** | `irm https://github.com/androxylo/mqa_detector/releases/latest/download/install.ps1 \| iex` | Available |
| **macOS / Linux one-liner (per-user, no sudo)** | `curl -fsSL https://github.com/androxylo/mqa_detector/releases/latest/download/install.sh \| sh` | Available |
| **Homebrew tap (macOS / Linux)** | `brew install androxylo/tap/mqa-detector` | Available |
| **Scoop (Windows x64 / ARM64)** | `scoop bucket add androxylo https://github.com/androxylo/scoop-bucket`; `scoop install androxylo/mqa-detector` | Available |
| **Windows x64 / ARM64 zip** | [mqa-detector-win-x64.zip](https://github.com/androxylo/mqa_detector/releases/latest/download/mqa-detector-win-x64.zip) · [mqa-detector-win-arm64.zip](https://github.com/androxylo/mqa_detector/releases/latest/download/mqa-detector-win-arm64.zip) | Available |
| **macOS (Apple Silicon + Intel)** | [mqa-detector-macos-universal.tar.gz](https://github.com/androxylo/mqa_detector/releases/latest/download/mqa-detector-macos-universal.tar.gz) | Available |
| **Linux x64 / arm64 (static musl)** | [mqa-detector-linux-x64.tar.gz](https://github.com/androxylo/mqa_detector/releases/latest/download/mqa-detector-linux-x64.tar.gz) · [mqa-detector-linux-arm64.tar.gz](https://github.com/androxylo/mqa_detector/releases/latest/download/mqa-detector-linux-arm64.tar.gz) · `.deb` / `.rpm` on Releases | Available |
| **Docker (GHCR multi-arch)** | `docker pull ghcr.io/androxylo/mqa-detector:latest` | Available |
| **cargo-binstall** | `cargo binstall mqa-detector` | Available |
| **Build from source** | `cargo install mqa-detector --locked` (Rust 1.88+ and a C compiler) | Available |
| **winget** | `winget install --id androxylo.MQADetector -e` | Coming soon |

> **What the one-liners run.** `install.ps1` and `install.sh` are attached to each GitHub Release by CI, listed in `SHA256SUMS`, and covered by GitHub build-provenance attestations. They verify the archive's SHA-256 before extracting, install per-user without admin/sudo, and are safe to re-run for updates. Because `SHA256SUMS` comes from the same release, it proves integrity; for authenticity, verify with `gh attestation verify install.ps1 -R androxylo/mqa_detector` (or `install.sh`) before running.

### Other installers

```bash
# cargo-binstall (prebuilt from GitHub Releases)
cargo binstall mqa-detector

# mise
mise use -g github:androxylo/mqa_detector
mise use -g cargo:mqa-detector

# ubi
ubi --project androxylo/mqa_detector --exe mqa-detector --in ~/.local/bin

# eget
eget androxylo/mqa_detector --asset unknown-linux-musl.tar.gz --to ~/.local/bin
eget androxylo/mqa_detector --asset macos-universal.tar.gz --to ~/.local/bin

# Nix flakes
nix run github:androxylo/mqa_detector -- --version
nix profile install github:androxylo/mqa_detector
```

### Docker (GHCR, `linux/amd64` + `linux/arm64`)

```bash
# 1) Scan: mount music read-only, keep the SQLite database in a named volume (/data/mqa_detector/library.db)
docker run --rm -v /path/to/music:/music:ro -v mqa-data:/data ghcr.io/androxylo/mqa-detector scan /music

# 2) Query
docker run --rm -v mqa-data:/data:ro ghcr.io/androxylo/mqa-detector stats

# 3) MCP over stdio: -i is required (keep stdin open); do NOT pass -t (a TTY corrupts JSON-RPC)
docker run -i --rm -v mqa-data:/data:ro ghcr.io/androxylo/mqa-detector mcp
```

The container runs as UID `65532` (with `/data` owned by `65532:65532`). If using a host bind mount instead of a named volume, make sure the host folder is writable by UID `65532` for `scan`; read-only commands (`stats`, `mcp`) work with `:ro`.

### Windows & macOS warnings (unsigned)

Release binaries are **not code-signed** (see [SECURITY.md](SECURITY.md)).
- **Windows SmartScreen:** verify `SHA256SUMS`, then click **More info → Run anyway**.
- **Windows 11 Smart App Control (SAC):** when set to **On**, unsigned executables are blocked with no per-app bypass (including executables compiled from source). Turn SAC off in Windows Security → App & browser control → Smart App Control to run unsigned software.
- **macOS Gatekeeper:** browser downloads carry quarantine; after verifying `SHA256SUMS`, run `xattr -d com.apple.quarantine ./mqa-detector`.

### Verifying downloads

Download `SHA256SUMS` from the same release:
- Windows: `(Get-FileHash .\mqa-detector-vX.Y.Z-win-x64.zip -Algorithm SHA256).Hash.ToLower()`
- macOS: `grep ' mqa-detector-vX.Y.Z-macos-universal.tar.gz$' SHA256SUMS | shasum -a 256 -c`
- Linux: `sha256sum -c --ignore-missing SHA256SUMS`
- Provenance: `gh attestation verify <archive> -R androxylo/mqa_detector`

Embedded third-party notices: `mqa-detector licenses`. See [CHANGELOG.md](CHANGELOG.md), [SECURITY.md](SECURITY.md), and [Releasing](docs/RELEASING.md).

### Uninstall

Delete the executable, the database folder (shown by `mqa-detector doctor`), and any MCP client entry.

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

mcp-name: io.github.androxylo/mqa-detector

Always use the **full absolute path** to both the executable and `--db` (GUI clients such as Claude Desktop do not inherit your shell `PATH`). Run `mqa-detector mcp config --client claude-desktop` to print the exact snippet, or `mqa-detector mcp install --client claude-desktop` to register automatically (atomic write + `.bak`).

| Install method | Binary path |
|---|---|
| Windows `install.ps1` | `%LOCALAPPDATA%\Programs\mqa-detector\mqa-detector.exe` |
| Homebrew (Apple Silicon / Intel / Linux) | `/opt/homebrew/bin/mqa-detector` · `/usr/local/bin/mqa-detector` · `/home/linuxbrew/.linuxbrew/bin/mqa-detector` |
| `.deb` / `.rpm` / AUR | `/usr/bin/mqa-detector` |
| `install.sh` | `~/.local/bin/mqa-detector` |
| `cargo` / `binstall` | `~/.cargo/bin/mqa-detector` |

Claude Code:

```sh
claude mcp add --scope user mqa-detector -- "/opt/homebrew/bin/mqa-detector" mcp --db "$HOME/.local/share/mqa_detector/library.db"
```

Claude Desktop / Cursor (`~/.cursor/mcp.json`):

```json
{ "mcpServers": { "mqa-detector": { "command": "/opt/homebrew/bin/mqa-detector", "args": ["mcp", "--db", "/Users/you/.local/share/mqa_detector/library.db"] } } }
```

VS Code (`.vscode/mcp.json`):

```json
{ "servers": { "mqa-detector": { "type": "stdio", "command": "/opt/homebrew/bin/mqa-detector", "args": ["mcp", "--db", "/Users/you/.local/share/mqa_detector/library.db"] } } }
```

Docker MCP client entry (no `-t` flag):

```json
{ "mcpServers": { "mqa-detector": { "command": "/usr/local/bin/docker", "args": ["run", "-i", "--rm", "-v", "mqa-data:/data:ro", "ghcr.io/androxylo/mqa-detector:latest", "mcp"] } } }
```

`mcpServers` clients (Claude Desktop, Cursor, ...):

```json
{ "mcpServers": { "mqa-detector": { "command": "C:\\Tools\\mqa-detector.exe", "args": ["mcp", "--db", "C:\\Users\\you\\AppData\\Local\\mqa_detector\\library.db"] } } }
```

VS Code, `.vscode/mcp.json`:

```json
{ "servers": { "mqa-detector": { "type": "stdio", "command": "C:\\Tools\\mqa-detector.exe", "args": ["mcp", "--db", "C:\\Users\\you\\AppData\\Local\\mqa_detector\\library.db"] } } }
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

## Code signing policy

Free code signing provided by [SignPath.io](https://signpath.io/), certificate by [SignPath Foundation](https://signpath.org/) (onboarding in progress; releases before onboarding completes remain unsigned).

| Role | Maintainer |
|---|---|
| Author / Committer | `androxylo` |
| Reviewer | `androxylo` |
| Approver | `androxylo` |

- **Build & approval:** Release binaries are built exclusively by GitHub Actions on GitHub-hosted runners from public git tags; each signing request is manually approved by the approver.
- **Privacy:** `mqa-detector` is strictly read-only and offline; it sends no telemetry or network requests. See [SECURITY.md](SECURITY.md#code-signing-policy).

## Trademarks

MQA, AccurateRip, HDCD, DTS, Dolby, Apple, macOS, Microsoft, and Windows are trademarks or registered trademarks of their respective owners. They are used here only to describe format detection or platform compatibility. This project is independent and is not affiliated with, sponsored by, or endorsed by any of these owners.

## License

GPL-3.0-or-later (see [LICENSE](LICENSE)).
