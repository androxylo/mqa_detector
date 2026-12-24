# mqa_detector

A **read-only**, standalone Rust scanner for **Free Lossless Audio Codec (FLAC)** music libraries that detects non-pure stereo **Pulse-Code Modulation (PCM)** content and audio quality defects, scores audio quality on a 0–100 (A–F) scale, tracks per-file analysis timestamps and checksums in SQLite, automatically purges stale records whenever detector code changes, compares a primary library against an alternative folder to flag better-quality replacements, and exposes a strictly read-only **Model Context Protocol (MCP)** server over standard input/output (stdio) for AI assistants.

## Hard Safety Rule

**`mqa-detector` NEVER modifies, tags, renames, moves, or deletes any audio file.**
- All analysis data is stored in a single SQLite database outside the music folders (default: `%APPDATA%\mqa_detector\library.db` on Windows, `$XDG_DATA_HOME/mqa_detector/library.db` on Unix/macOS, or `--db <path>`). Because write commands (`scan`, `rank`, `compare`, `purge`) use SQLite Write-Ahead Logging (WAL) mode, store the database file on a local writable disk rather than a network share (your music folders themselves may reside anywhere, including read-only or network shares).
- `scan`, `purge`, `rank`, and `compare` refuse to write to a `--db` inside any scanned or registered music folder; `purge`, `rank`, and `compare` refuse to create a new empty database at a nonexistent `--db` path; `purge --all` and `purge --older-than 0` require `--force` (unless `--dry-run` is passed).
- `report --out` resolves symlinks before checking forbidden audio file extensions, registered music roots, and the active SQLite database (plus its `-wal`/`-shm`/`-journal` sidecars), writes atomically via a temporary file + rename, and refuses to overwrite existing files unless `--force` is passed.
- Read-only subcommands (`status`, `stats`, `trends`, `report`, `explain`, and `mcp`) open SQLite with `SQLITE_OPEN_READ_ONLY` (automatically falling back to immutable read-only mode `?mode=ro&immutable=1` on read-only media or non-writable directories) and never create, migrate, or write to the database.

## Detected Audio Defects (Plain-English Guide)

No audio-engineering domain knowledge is required to read `mqa-detector` reports, CLI help, or MCP output. Every detector emits one of three verdicts: `positive` (defect confirmed), `inconclusive` (borderline or suspected), or `negative` (clean).

### 1. Severe Defects / Hard Gates (Automatic Grade F, Score Capped at 39.9/100)

| Detector ID | Full Name | Plain-English Meaning |
|---|---|---|
| `integrity_error` | **File Integrity Error** | The Free Lossless Audio Codec (FLAC) file is corrupt, truncated, or unreadable, or the decoded audio fails its embedded Message-Digest 5 (MD5) checksum. |
| `dts_bitstream` | **Digital Theater Systems (DTS) Bitstream in Stereo Audio** | Compressed multi-channel Digital Theater Systems surround data disguised inside a normal stereo Pulse-Code Modulation (PCM) track; plays as loud static noise on standard players without a surround decoder. |
| `iec61937_bitstream` | **International Electrotechnical Commission (IEC) 61937 Compressed Bitstream** | Compressed home-theater surround audio (such as Dolby Digital Audio Coding 3 [AC-3] or Enhanced AC-3) wrapped in a Sony/Philips Digital Interface (S/PDIF) packet stream inside a stereo file; plays as loud static noise on standard players. |
| `polarity_inverted` | **Polarity-Inverted Channel (Out of Phase)** | One stereo channel (left or right) is flipped upside-down relative to the other, causing a hollow sound and severe bass cancellation. |
| `silent_channel` | **Silent Stereo Channel** | One stereo channel (left or right) is completely silent or dead while the other plays normally. |
| `lossy_origin` *(hard gate: `confirmed_lossy`)* | **Lossy Compression Origin (Transcoded from Lossy Audio)** | Audio that was previously compressed with a lossy format such as Moving Picture Experts Group Audio Layer III (MP3) or Advanced Audio Coding (AAC) and later re-saved as lossless, leaving a sharp high-frequency cutoff, per-frame Modified Discrete Cosine Transform (MDCT) high-frequency dropouts, offset-aligned MP3 (576-sample) / AAC (1024-sample) quantization sparsity, or Scalefactor Band 21 (above 16 kilohertz) toggling. |

### 2. Source Authenticity Defects (Up to 30 Points)

| Detector ID | Full Name | Plain-English Meaning |
|---|---|---|
| `mqa_signal` | **Master Quality Authenticated (MQA) Encoded Signal** | Proprietary lossy audio folding embedded inside the lowest bits of a lossless file; alters the original audio and requires licensed decoding hardware or software to unfold. |
| `mqa_tag` | **Master Quality Authenticated (MQA) Metadata Tag** | File metadata labels the track as Master Quality Authenticated (sometimes leftover tags even when no encoded signal is present). |
| `fake_hires` | **Fake High-Resolution Audio** | High sample-rate file (for example 88.2, 96, or 192 kilohertz) that contains no real musical energy above standard Compact Disc (CD) frequency limits (22.05 kilohertz), indicating an upsampled standard-resolution source. |
| `fake_24bit` | **Fake 24-Bit Audio (Zero-Padded 16-Bit)** | Audio stored in a 24-bit container where the lowest 8 bits are always zero, carrying only 16-bit Compact Disc (CD) precision while wasting storage space. |
| `hdcd` | **High Definition Compatible Digital (HDCD) Encoding** | Proprietary 20-bit encoding hidden inside a 16-bit Compact Disc (CD) audio stream; without a compatible decoder, playback can be quieter or clip loud peaks (Peak Extend). |
| `dsd_ultrasonic` | **Direct Stream Digital (DSD) Ultrasonic Quantization Noise** | Elevated ultrasonic noise above 36 to 45 kilohertz typical of transfers from Direct Stream Digital (Super Audio Compact Disc [SACD]) masters or certain Analog-to-Digital Converters (ADCs). Reported for information only (no score penalty). |

### 3. Dynamics & Loudness Defects (Up to 30 Points)

| Detector ID | Full Name | Plain-English Meaning |
|---|---|---|
| `loudness_war` | **Loudness War Compression (Over-Compressed Dynamics)** | Heavy dynamic-range compression and brickwall limiting that crushes the contrast between quiet and loud musical passages, making audio sound flat and fatiguing. |

### 4. Mastering Defects (Up to 20 Points)

| Detector ID | Full Name | Plain-English Meaning |
|---|---|---|
| `clipping` | **Digital Clipping (Flat-Topped Peaks)** | Audio peaks hit the maximum digital ceiling (0 decibels relative to full scale) and get chopped flat across consecutive samples, causing audible harsh distortion. |
| `intersample_overs` | **Inter-Sample Overs (True Peak Overload)** | Peaks exceed 0 decibels True Peak (dBTP) when reconstructed into a continuous analog wave between digital samples, risking distortion inside Digital-to-Analog Converters (DACs). |
| `broadcast_processed` | **Radio / Broadcast Audio Processing** | Audio captured from or processed for Frequency Modulation (FM) radio broadcast (such as a 15-kilohertz low-pass filter, a 19-kilohertz stereo pilot tone, or collapsed high-frequency stereo separation). |
| `pre_emphasis` | **Compact Disc (CD) Pre-Emphasis** | Early Compact Disc treble boost applied during mastering that requires a matching de-emphasis filter during playback; without it, the track sounds unnaturally bright and harsh. |
| `dc_offset` | **Direct Current (DC) Offset** | Constant positive or negative shift in the audio waveform away from zero center, wasting loudness headroom and risking audible clicks or pops at track boundaries. |
| `audio_glitch` | **Digital Dropouts, Stuck Compact Disc Sectors & Glitches** | Mid-track exact-zero digital silence dropouts (2–500 milliseconds), consecutive identical non-silent 588-sample Compact Disc Digital Audio (CD-DA) read sectors, or sharp single-sample impulsive clicks/spikes. |
| `encoder_provenance` | **Encoder Vendor String & Ripping Provenance** *(informational, no penalty)* | Records the Vorbis comment encoder vendor string (reference libFLAC, FFmpeg Lavf, X Lossless Decoder [XLD], dBpoweramp, CUETools), provenance tags, and sibling `.cue` / `.log` extraction logs (Exact Audio Copy [EAC], XLD, CUETools, Whipper, dBpoweramp). |
| `accuraterip` | **AccurateRip & CUETools Database (CTDB) Compact Disc Verification** | Computes offline AccurateRip version 1 and version 2 Cyclic Redundancy Check (CRC) checksums for Compact Disc Digital Audio (44.1 kHz, 16-bit, 2-channel) tracks and derives disc IDs from embedded cue sheets; flags audio that contradicts its own recorded AccurateRip checksum tag. |

### 5. Channel & Stereo Image Defects (Up to 15 Points)

| Detector ID | Full Name | Plain-English Meaning |
|---|---|---|
| `multichannel` | **Multichannel Surround Audio** | File contains more than 2 audio channels (such as 5.1 or 7.1 surround sound) rather than standard 2-channel stereo. |
| `dual_mono` | **Dual Mono (Mono in a Stereo Container)** | Stereo file whose left and right channels carry identical audio with no real stereo separation. |
| `pseudo_stereo` | **Pseudo-Stereo (Electronically Simulated Stereo)** | Artificial stereo synthesized from a mono recording by delaying one channel or applying phase and equalization tricks. |
| `matrix_surround` | **Matrix-Encoded Surround Sound** | Surround channels folded into 2 stereo channels (such as Dolby Pro Logic Left-total / Right-total [Lt/Rt]) using out-of-phase audio cues. |
| `atmos_downmix` | **Dolby Atmos / Spatial Audio Downmix** | File metadata indicates a stereo fold-down from a Dolby Atmos or spatial surround mix rather than a dedicated stereo master. |
| `channel_imbalance` | **Left/Right Channel Imbalance** | Noticeable volume mismatch between the left and right stereo channels. |

## Audio Quality Metrics & Scoring Guide

Tracks are scored from **0 to 100** across five dimensions (**Source Authenticity** 30, **Dynamics** 30, **Mastering Defects** 20, **Channel Authenticity** 15, **Resolution Bonus** 5 — granted only to authentic lossless audio) and assigned a letter grade:
- **Grade A**: 85.0 – 100.0 (excellent, clean audio)
- **Grade B**: 70.0 – 84.9 (good, minor issues or moderate compression)
- **Grade C**: 55.0 – 69.9 (noticeable defects or heavy compression)
- **Grade D**: 40.0 – 54.9 (poor audio quality)
- **Grade F**: below 40.0, or any severe hard-gate defect (score capped at 39.9)

| Metric Key | Full Name | Plain-English Meaning |
|---|---|---|
| `dr` | **Dynamic Range (DR)** | Contrast in decibels (dB) between quiet and loud passages (higher is more natural; 12+ is very dynamic, below 7 is heavily compressed). |
| `lufs_i` | **Integrated Loudness (Loudness Units relative to Full Scale [LUFS])** | Perceived average loudness across the entire track using the European Broadcasting Union Recommendation 128 (EBU R128) standard. |
| `lra` | **Loudness Range (LRA)** | Spread in Loudness Units (LU) between the softest and loudest sections of a track. |
| `plr` | **Peak-to-Loudness Ratio (PLR)** | Headroom in decibels (dB) between the track's True Peak and its average integrated loudness. |
| `true_peak_dbtp` | **True Peak (decibels True Peak [dBTP])** | Highest reconstructed analog peak level measured with International Telecommunication Union Radiocommunication Sector BS.1770-4 (ITU-R BS.1770-4) oversampling; values above 0.0 can distort in playback hardware. |
| `sample_peak_dbfs` | **Sample Peak (decibels relative to Full Scale [dBFS])** | Loudest individual digital sample in the file (0.0 is the absolute digital maximum). |
| `crest_factor_db` | **Crest Factor (decibels [dB])** | Ratio between peak level and average Root Mean Square (RMS) loudness; higher values mean punchier, less squashed transients. |
| `clipped_pct` | **Clipped Samples Percentage** | Percentage of digital samples flat-topped at maximum volume (0.0% is ideal). |
| `limiter_pct_01db` | **Brickwall Limiter Activity Percentage** | Percentage of samples pinned within 0.1 decibels of the maximum digital ceiling by a loudness limiter. |
| `corr_mean` | **Mean Left/Right Stereo Phase Correlation** | Average phase agreement between left and right channels from `-1.0` (inverted polarity) through `0.0` (wide/independent stereo) to `+1.0` (identical mono). |
| `side_mid_db` | **Side-to-Mid Stereo Width Ratio (decibels [dB])** | Balance between stereo difference (Side) and center (Mid) energy; very negative values mean narrow/mono sound, positive values suggest out-of-phase or matrix surround audio. |
| `lr_balance_db` | **Left/Right Channel Balance (decibels [dB])** | Average volume difference between the left and right channels (`0.0` is centered). |
| `effective_bandwidth_hz` | **Effective Audio Bandwidth (hertz [Hz])** | Highest frequency containing real musical energy (`22,050` hertz is full Compact Disc bandwidth). |
| `effective_bits` | **Effective Bit Depth (bits)** | Actual active bit resolution carried by the audio samples (detects 16-bit audio padded inside a 24-bit file). |
| `mdct_hf_dead85_pct` | **Modified Discrete Cosine Transform (MDCT) High-Frequency Dropout Percentage** | Percentage of short audio frames missing high-frequency energy above 18 kilohertz, a signature of lossy Advanced Audio Coding (AAC) or MP3 transcodes. |
| `frame_grid_sparsity` | **Lossy Frame-Grid Quantization Sparsity** | Fraction of near-zero 12–20.5 kilohertz Modified Discrete Cosine Transform (MDCT) bins aligned to MP3 (576-sample) or AAC (1024-sample) frame grids. |
| `sfb21_toggle_pct` | **Scalefactor Band 21 (Above 16 Kilohertz) Frame Toggling Percentage** | Percentage of consecutive codec-aligned frames where high-frequency energy above 16 kilohertz jumps sharply on and off. |
| `glitch_zero_dropouts` | **Mid-Track Exact-Zero Digital Dropout Count** | Number of sudden mid-track runs of exact silence lasting 2–500 milliseconds surrounded by active audio. |
| `glitch_stuck_sectors` | **Stuck Compact Disc Read Sector Repeat Count** | Number of repeated identical non-silent 588-sample Compact Disc Digital Audio (CD-DA) read sectors. |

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

## Installing from crates.io

Rust 1.88+ is the only prerequisite (SQLite is bundled by default):

```bash
cargo install mqa-detector --locked
mqa-detector --help
```

Use `cargo install mqa-detector --locked --no-default-features --features system-sqlite` to link the system SQLite instead.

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

## License

GPL-3.0-or-later (see [LICENSE](LICENSE)).
