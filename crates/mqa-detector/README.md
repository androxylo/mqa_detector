# mqa-detector

[![crates.io](https://img.shields.io/crates/v/mqa-detector.svg)](https://crates.io/crates/mqa-detector)

Read-only scanner that audits a FLAC music library: finds MQA-encoded and fake or damaged files, scores every track 0-100 (A-F), and finds better copies in a second folder. It tells you what is wrong with your library without touching a single audio file. Command line plus a read-only MCP server for AI assistants.

## Features

- Never modifies, tags, renames, moves or deletes audio. Results go to one SQLite database kept outside your music folders; write commands refuse a database inside a scanned folder.
- Streaming FLAC decoder (1-8 channels) with verification of the decoded audio against the embedded MD5.
- Detects MQA (signal and tag) and DTS / IEC 61937 surround bitstreams hidden in stereo files.
- Lossy-origin (MP3/AAC transcodes), fake hi-res and fake 24-bit detection.
- AccurateRip checksums, HDCD, clipping, inter-sample overs, dropouts and glitches, polarity and channel problems, loudness-war compression: 27 detectors in total.
- 0-100 score with A-F grades; custom weights via `rank --weights weights.json`.
- Chromaprint fingerprint matching (`compare`) recommends better copies of a track or album from an "alternative" folder.
- Each record stores a checksum of the detector code; after an upgrade, stale analyses are purged and redone automatically.
- Read-only MCP server (6 tools).

## Download (prebuilt, no compiler required)

| Platform | Download | Notes |
|---|---|---|
| **Windows x64** | [mqa-detector-win-x64.zip](https://github.com/androxylo/mqa_detector/releases/latest/download/mqa-detector-win-x64.zip) | Static CRT; unzip and run `mqa-detector.exe`. Unsigned (SmartScreen: **More info → Run anyway**). |
| **macOS (Apple Silicon + Intel)** | [mqa-detector-macos-universal.tar.gz](https://github.com/androxylo/mqa_detector/releases/latest/download/mqa-detector-macos-universal.tar.gz) | Universal2 (`arm64` + `x86_64`). Unsigned (`xattr -d com.apple.quarantine ./mqa-detector`). |
| **Linux x64** | [mqa-detector-linux-x64.tar.gz](https://github.com/androxylo/mqa_detector/releases/latest/download/mqa-detector-linux-x64.tar.gz) | Static `musl` binary. |
| **`cargo-binstall`** | `cargo binstall mqa-detector` | Fetches the prebuilt release archive. |

## Build from source (crates.io)

Prerequisites: Rust 1.88+ and a C compiler, because SQLite is bundled and built from source (Xcode Command Line Tools on macOS, MSVC Build Tools on Windows, gcc or clang on Linux).

```sh
cargo install mqa-detector --locked
# to link the system SQLite instead:
cargo install mqa-detector --locked --no-default-features --features system-sqlite
```

## First run

Run `scan` first: the other commands read the database it creates.

```sh
mqa-detector scan /path/to/music          # analyse, store and score (use --role alternative for a folder of candidate replacements)
mqa-detector status                       # database, code checksum, fresh/stale counts
mqa-detector rank                         # optional: re-score (e.g. with --weights weights.json)
mqa-detector report --only flagged --format html --out report.html
mqa-detector explain "01_track.flac"      # every metric and detection for one track
```

Other commands: `stats`, `trends`, `compare`, `purge`, `mcp`. Use `--db <path>` (any command) to choose the database. Default location: `%APPDATA%\mqa_detector\library.db` on Windows; on macOS/Linux `$XDG_DATA_HOME/mqa_detector/library.db`, falling back to `$HOME/.local/share/mqa_detector/library.db`.

## AI agent fast track

Run a `scan` first, then register the server:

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

Add `"--db", "/path/to/library.db"` to `args` for a custom database. Tools (all read-only, paginated with `limit`/`cursor`): `status`, `stats`, `search_tracks`, `explain_track`, `list_flagged`, `list_recommendations`. Tool responses contain your library paths, so use it with trusted local clients only. Without MCP, scripts and agents can use `mqa-detector report --format json` (or `--json` on `status`, `stats`, `explain`).

## Related tools

Independent of the other tools below (no shared crates): [audiophile-player](https://crates.io/crates/audiophile-player) is an audio player; [roomfir](https://crates.io/crates/roomfir) creates its room-correction filters; mqa-detector audits the FLAC library it plays.

## Further reading (optional)

- [Full README](https://github.com/androxylo/mqa_detector#readme)
- [Defect and metric glossary](https://github.com/androxylo/mqa_detector/blob/main/docs/GLOSSARY.md)
- Forum: [diyAudio — author's support thread (shared with roomfir)](https://www.diyaudio.com/community/threads/roomfir-open-source-crossover-and-convolution-filter-mcp-ai-companion.446986/)

## License

GPL-3.0-or-later. See [LICENSE](https://github.com/androxylo/mqa_detector/blob/main/LICENSE).
