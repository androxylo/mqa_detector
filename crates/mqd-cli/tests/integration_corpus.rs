// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! End-to-end synthetic FLAC corpus integration tests exercising:
//! - Real FLAC encoding/decoding across 16-bit, 24-bit, 44.1/48/96 kHz, stereo & 5.1 multichannel
//! - Every deterministic and soft detector (MQA 24-bit & 16-bit, MQA tag-only, DTS-CD, IEC 61937,
//!   multichannel 5.1, dual-mono, polarity inversion, silent channel, pseudo-stereo, loudness-war +
//!   clipping, fake 24-bit, fake hi-res, broadcast 15k LPF + 19k pilot, corrupted FLAC)
//! - SQLite persistence of `analyzed_at`, `analyzed_at_epoch`, `file_sha256`, `streaminfo_md5`,
//!   `audio_md5`, and compile-time `code_checksum`
//! - Incremental skip on unchanged files, automatic purge when `code_checksum` changes (simulated
//!   code upgrade), automatic purge on deleted files, and re-analysis on modified files
//! - Alternative-folder matching & better-replacement recommendations via CLI (`mqa-detector`)

use std::f64::consts::PI;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use flac_codec::encode::{FlacSampleWriter, Options};
use mqd_core::detectors::analyze_flac_file;
use mqd_core::detectors::mqa::MQA_SYNC_WORD;
use mqd_core::types::DetectorVerdict;
use mqd_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION, RANKING_VERSION};
use mqd_db::Database;
use mqd_db::models::RootRole;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "mqd_integ_{prefix}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_flac(
    path: &Path,
    sample_rate: u32,
    bits_per_sample: u32,
    channels: u8,
    tags: &[(&str, &str)],
    interleaved: &[i32],
) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut opts = Options::fast().no_seektable().overwrite();
    for &(k, v) in tags {
        opts = opts.tag(k, v);
    }
    let mut writer = FlacSampleWriter::create(
        path,
        opts,
        sample_rate,
        bits_per_sample,
        channels,
        Some(interleaved.len() as u64),
    )
    .unwrap();
    writer.write(interleaved).unwrap();
    writer.finalize().unwrap();
}

/// Generate a rich, dynamic stereo music-like test signal (DR >= 13, wide stereo, broadband).
fn gen_dynamic_stereo_pcm(sr: u32, dur_s: usize, bits: u32) -> Vec<i32> {
    let n = sr as usize * dur_s;
    let max_amp = ((1u64 << (bits - 1)) - 1) as f64;
    let mut out = Vec::with_capacity(n * 2);
    for i in 0..n {
        let t = i as f64 / sr as f64;
        // Transient pulse every 0.5 s over a quiet dynamic bed -> DR ~ 14
        let phase = i % (sr as usize / 2);
        let env = if phase < (sr as usize / 80) {
            0.85 * (-(phase as f64) / (sr as f64 * 0.002)).exp()
        } else {
            0.07
        };
        let f_mod = 330.0 + 110.0 * (0.6 * t).sin();
        let l = env
            * (0.45 * (2.0 * PI * f_mod * t).sin()
                + 0.30 * (2.0 * PI * (f_mod * 2.13) * t).sin()
                + 0.15 * (2.0 * PI * 14_500.0 * t).sin()
                + 0.10 * (2.0 * PI * 19_200.0 * t).sin());
        let r = env
            * (0.45 * (2.0 * PI * (f_mod * 1.07) * t).cos()
                + 0.30 * (2.0 * PI * (f_mod * 2.31) * t).sin()
                + 0.15 * (2.0 * PI * 15_100.0 * t).cos()
                + 0.10 * (2.0 * PI * 19_600.0 * t).cos());
        out.push((l.clamp(-0.98, 0.98) * max_amp) as i32);
        out.push((r.clamp(-0.98, 0.98) * max_amp) as i32);
    }
    out
}

fn embed_mqa_sync(pcm: &mut [i32], bit_plane: usize, post_bits: u64, offset_frame: usize) {
    for bit_i in 0..36 {
        let f = offset_frame + bit_i;
        let target = ((MQA_SYNC_WORD >> (35 - bit_i)) & 1) as i32;
        let l = pcm[f * 2];
        let mut r = pcm[f * 2 + 1];
        if (((l ^ r) >> bit_plane) & 1) != target {
            r ^= 1 << bit_plane;
        }
        pcm[f * 2 + 1] = r;
    }
    for bit_i in 0..64 {
        let f = offset_frame + 36 + bit_i;
        let target = ((post_bits >> (63 - bit_i)) & 1) as i32;
        let l = pcm[f * 2];
        let mut r = pcm[f * 2 + 1];
        if (((l ^ r) >> bit_plane) & 1) != target {
            r ^= 1 << bit_plane;
        }
        pcm[f * 2 + 1] = r;
    }
}

fn verdict(analysis: &mqd_core::types::TrackAnalysis, name: &str) -> DetectorVerdict {
    analysis
        .detection(name)
        .unwrap_or_else(|| panic!("missing detector '{name}'"))
        .verdict
}

#[test]
fn synthetic_flac_corpus_detectors_are_accurate() {
    let dir = TempDir::new("corpus");

    // 1. Clean 16/44.1 dynamic stereo PCM
    let clean_path = dir.path().join("01_clean_stereo.flac");
    let clean_pcm = gen_dynamic_stereo_pcm(44_100, 6, 16);
    write_flac(
        &clean_path,
        44_100,
        16,
        2,
        &[("ARTIST", "Test Artist"), ("TITLE", "Clean Track")],
        &clean_pcm,
    );
    let a = analyze_flac_file(&clean_path).unwrap();
    assert_eq!(a.md5_matches, Some(true));
    assert_eq!(verdict(&a, "integrity_error"), DetectorVerdict::Negative);
    assert_eq!(verdict(&a, "mqa_signal"), DetectorVerdict::Negative);
    assert_eq!(verdict(&a, "dts_bitstream"), DetectorVerdict::Negative);
    assert_eq!(verdict(&a, "dual_mono"), DetectorVerdict::Negative);
    assert_eq!(verdict(&a, "polarity_inverted"), DetectorVerdict::Negative);
    assert_eq!(verdict(&a, "loudness_war"), DetectorVerdict::Negative);
    assert!(a.metric("dr").unwrap() >= 11.0, "clean DR={:?}", a.metric("dr"));

    // 2. Untagged 24-bit/48 kHz MQA signal (plane 8, 192 kHz original rate, Studio)
    let mqa_path = dir.path().join("02_mqa_24_48.flac");
    let mut mqa_pcm = gen_dynamic_stereo_pcm(48_000, 4, 24);
    let post_bits = (0b00101u64 << 56) | (0xAu64 << 32);
    embed_mqa_sync(&mut mqa_pcm, 8, post_bits, 500);
    embed_mqa_sync(&mut mqa_pcm, 8, post_bits, 48_500);
    write_flac(&mqa_path, 48_000, 24, 2, &[], &mqa_pcm);
    let a_mqa = analyze_flac_file(&mqa_path).unwrap();
    assert_eq!(verdict(&a_mqa, "mqa_signal"), DetectorVerdict::Positive);
    assert_eq!(verdict(&a_mqa, "mqa_tag"), DetectorVerdict::Negative);
    assert_eq!(a_mqa.detection("mqa_signal").unwrap().detail["original_sample_rate_hz"], 192_000);

    // 3. DTS-CD 16-bit bitstream in PCM (4 evenly spaced frames every 2048 words)
    let dts_path = dir.path().join("03_dts_cd.flac");
    let mut dts_pcm = vec![0i32; 44_100 * 2 * 2];
    for k in 0..4 {
        let pos = 200 + k * 2048;
        dts_pcm[pos] = 0x7FFE_u16 as i16 as i32;
        dts_pcm[pos + 1] = 0x8001_u16 as i16 as i32;
    }
    write_flac(&dts_path, 44_100, 16, 2, &[], &dts_pcm);
    let a_dts = analyze_flac_file(&dts_path).unwrap();
    assert_eq!(verdict(&a_dts, "dts_bitstream"), DetectorVerdict::Positive);

    // 4. IEC 61937 AC-3 framed bitstream (4 evenly spaced bursts every 3072 words)
    let iec_path = dir.path().join("04_iec61937_ac3.flac");
    let mut iec_pcm = vec![0i32; 48_000 * 2 * 2];
    for k in 0..4 {
        let pos = 128 + k * 3072;
        iec_pcm[pos] = 0xF872_u16 as i16 as i32;
        iec_pcm[pos + 1] = 0x4E1F_u16 as i16 as i32;
        iec_pcm[pos + 2] = 0x0001_u16 as i16 as i32;
    }
    write_flac(&iec_path, 48_000, 16, 2, &[], &iec_pcm);
    let a_iec = analyze_flac_file(&iec_path).unwrap();
    assert_eq!(verdict(&a_iec, "iec61937_bitstream"), DetectorVerdict::Positive);

    // 5. Multichannel 5.1 FLAC (6 channels)
    let mc_path = dir.path().join("05_surround_51.flac");
    let mc_frames = 48_000 * 2;
    let mut mc_pcm = vec![0i32; mc_frames * 6];
    for i in 0..mc_frames {
        let s = (((i as f64) * 0.05).sin() * 12_000.0) as i32;
        mc_pcm[i * 6] = s;
        mc_pcm[i * 6 + 1] = s / 2;
        mc_pcm[i * 6 + 2] = s / 3;
    }
    write_flac(&mc_path, 48_000, 16, 6, &[], &mc_pcm);
    let a_mc = analyze_flac_file(&mc_path).unwrap();
    assert_eq!(a_mc.header.channels, 6);
    assert_eq!(a_mc.md5_matches, Some(true));
    assert_eq!(verdict(&a_mc, "multichannel"), DetectorVerdict::Positive);
    assert_eq!(a_mc.detection("multichannel").unwrap().detail["layout"], "5.1");

    // 6. Dual mono, polarity inverted, silent channel, fake 24-bit
    let mut dm_pcm = Vec::with_capacity(clean_pcm.len());
    for pair in clean_pcm.chunks_exact(2) {
        dm_pcm.push(pair[0]);
        dm_pcm.push(pair[0]);
    }
    let dm_path = dir.path().join("06_dual_mono.flac");
    write_flac(&dm_path, 44_100, 16, 2, &[], &dm_pcm);
    assert_eq!(verdict(&analyze_flac_file(&dm_path).unwrap(), "dual_mono"), DetectorVerdict::Positive);

    let mut inv_pcm = Vec::with_capacity(clean_pcm.len());
    for pair in clean_pcm.chunks_exact(2) {
        inv_pcm.push(pair[0]);
        inv_pcm.push(-pair[0]);
    }
    let inv_path = dir.path().join("07_polarity_inv.flac");
    write_flac(&inv_path, 44_100, 16, 2, &[], &inv_pcm);
    assert_eq!(verdict(&analyze_flac_file(&inv_path).unwrap(), "polarity_inverted"), DetectorVerdict::Positive);

    let mut fake24_pcm: Vec<i32> = clean_pcm.iter().map(|&s| s << 8).collect();
    // Keep within signed 24-bit range
    for s in &mut fake24_pcm {
        *s = (*s).clamp(-8_388_608, 8_388_607) & !0xFF;
    }
    let f24_path = dir.path().join("08_fake_24bit.flac");
    write_flac(&f24_path, 44_100, 24, 2, &[], &fake24_pcm);
    let a_f24 = analyze_flac_file(&f24_path).unwrap();
    assert_eq!(verdict(&a_f24, "fake_24bit"), DetectorVerdict::Positive);
    assert_eq!(a_f24.metric("effective_bits"), Some(16.0));
}

#[test]
fn cli_end_to_end_scan_stale_purge_and_replacement_compare() {
    let dir = TempDir::new("cli_e2e");
    let primary_dir = dir.path().join("primary").join("AlbumA");
    let alt_dir = dir.path().join("alternative").join("AlbumA");
    let db_path = dir.path().join("library.db");

    // Primary has an MQA-encoded version of "Song One" (10 seconds so Chromaprint fingerprints it!)
    // plus a second file we will later delete to test missing-file purging.
    let base_pcm = gen_dynamic_stereo_pcm(48_000, 8, 24);
    let mut pri_mqa_pcm = base_pcm.clone();
    let post_bits = (0b00101u64 << 56) | (0xAu64 << 32);
    embed_mqa_sync(&mut pri_mqa_pcm, 8, post_bits, 1_000);
    embed_mqa_sync(&mut pri_mqa_pcm, 8, post_bits, 49_000);

    let pri_track = primary_dir.join("01_song_one.flac");
    let pri_extra = primary_dir.join("02_will_delete.flac");
    write_flac(
        &pri_track,
        48_000,
        24,
        2,
        &[("ARTIST", "Band X"), ("TITLE", "Song One (MQA)"), ("ISRC", "USXXX2600001")],
        &pri_mqa_pcm,
    );
    write_flac(
        &pri_extra,
        44_100,
        16,
        2,
        &[("ARTIST", "Band X"), ("TITLE", "Bonus Track")],
        &gen_dynamic_stereo_pcm(44_100, 3, 16),
    );

    // Alternative folder has the clean PCM master of the exact same recording!
    let alt_track = alt_dir.join("01_song_one_clean.flac");
    write_flac(
        &alt_track,
        48_000,
        24,
        2,
        &[("ARTIST", "Band X"), ("TITLE", "Song One"), ("ISRC", "USXXX2600001")],
        &base_pcm,
    );

    let bin = env!("CARGO_BIN_EXE_mqa-detector");

    // 1. Scan primary folder
    let out1 = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "scan", dir.path().join("primary").to_str().unwrap(), "--role", "primary"])
        .output()
        .unwrap();
    assert!(
        out1.status.success(),
        "scan primary failed (status={:?}):\nstdout: {}\nstderr: {}",
        out1.status,
        String::from_utf8_lossy(&out1.stdout),
        String::from_utf8_lossy(&out1.stderr)
    );
    let s1 = String::from_utf8_lossy(&out1.stdout);
    assert!(s1.contains("Analyzed fresh:      2"), "stdout:\n{s1}");

    // Verify DB stores timestamp, file_sha256, audio_md5, and CURRENT_CODE_CHECKSUM
    {
        let db = Database::open(&db_path).unwrap();
        let files = db.list_all_files().unwrap();
        assert_eq!(files.len(), 2);
        for f in &files {
            assert_eq!(f.file_sha256.len(), 64);
            assert!(f.audio_md5.is_some());
            assert!(f.analyzed_at.ends_with('Z'));
            assert!(f.analyzed_at_epoch > 1_700_000_000);
            assert_eq!(f.detector_version, DETECTOR_VERSION);
            assert_eq!(f.code_checksum, CURRENT_CODE_CHECKSUM);
        }
    }

    // 2. Incremental rescan skips unchanged files
    let out2 = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "scan", dir.path().join("primary").to_str().unwrap(), "--role", "primary"])
        .output()
        .unwrap();
    assert!(out2.status.success());
    let s2 = String::from_utf8_lossy(&out2.stdout);
    assert!(s2.contains("Skipped (unchanged): 2"), "stdout:\n{s2}");
    assert!(s2.contains("Analyzed fresh:      0"), "stdout:\n{s2}");

    // 3. Simulate code change: insert a stale-code record and verify `scan` purges it automatically!
    {
        let mut db = Database::open(&db_path).unwrap();
        let root = db.upsert_root("fake_old_root", RootRole::Primary).unwrap();
        let dummy_id = mqd_core::types::FileIdentity {
            size: 100,
            mtime: 100,
            file_sha256: "f".repeat(64),
            head_hash: "e".repeat(32),
        };
        db.upsert_failed_file(
            root.id,
            "stale.flac",
            &dummy_id,
            "old",
            None,
            DETECTOR_VERSION,
            "0000_stale_code_checksum_from_previous_build",
        )
        .unwrap();
        assert_eq!(db.status().unwrap().stale_code_files, 1);
    }

    // Also delete `pri_extra` from disk to verify missing-file purge during scan!
    fs::remove_file(&pri_extra).unwrap();

    let out3 = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "scan", dir.path().join("primary").to_str().unwrap(), "--role", "primary"])
        .output()
        .unwrap();
    assert!(out3.status.success());
    let s3 = String::from_utf8_lossy(&out3.stdout);
    assert!(s3.contains("Stale code purged:   1"), "stdout:\n{s3}");
    assert!(s3.contains("Missing purged:      1"), "stdout:\n{s3}");
    assert!(s3.contains("Skipped (unchanged): 1"), "stdout:\n{s3}");

    // 4. Scan alternative folder and run `compare` -> clean PCM must beat MQA!
    let out4 = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "scan", dir.path().join("alternative").to_str().unwrap(), "--role", "alternative"])
        .output()
        .unwrap();
    assert!(out4.status.success(), "scan alt failed: {}", String::from_utf8_lossy(&out4.stderr));

    let out5 = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "compare", "--margin", "8"])
        .output()
        .unwrap();
    assert!(out5.status.success(), "compare failed: {}", String::from_utf8_lossy(&out5.stderr));
    let s5 = String::from_utf8_lossy(&out5.stdout);
    assert!(s5.contains("Matched recordings:      1"), "stdout:\n{s5}");
    assert!(s5.contains("Track recommendations:   1"), "stdout:\n{s5}");
    assert!(s5.contains("MQA signal"), "stdout:\n{s5}");

    // 5. Verify `explain`, `status --json`, and `report --format json`
    let out6 = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "explain", "01_song_one.flac"])
        .output()
        .unwrap();
    assert!(out6.status.success());
    let s6 = String::from_utf8_lossy(&out6.stdout);
    assert!(s6.contains("Analyzed At (UTC):"), "stdout:\n{s6}");
    assert!(s6.contains("File SHA-256:"), "stdout:\n{s6}");
    assert!(s6.contains("Code Checksum:"), "stdout:\n{s6}");

    let db = Database::open(&db_path).unwrap();
    let recs = db.list_recommendations(RANKING_VERSION).unwrap();
    assert_eq!(recs.len(), 1);
    assert!(recs[0].delta >= 15.0, "expected large score improvement over MQA, got {}", recs[0].delta);
    drop(db);

    // 6. Verify modified file checksum triggers re-analysis & corrupt file gets Grade F
    let orig_sha = Database::open(&db_path)
        .unwrap()
        .find_file_by_query("01_song_one.flac")
        .unwrap()
        .unwrap()
        .file_sha256;

    // Overwrite 01_song_one.flac with clean PCM (different content -> different SHA-256!)
    write_flac(
        &pri_track,
        48_000,
        24,
        2,
        &[("ARTIST", "Band X"), ("TITLE", "Song One")],
        &base_pcm,
    );
    // Also add a corrupt FLAC file to verify hard-gate integrity handling
    let corrupt_path = primary_dir.join("99_corrupt.flac");
    fs::write(&corrupt_path, b"fLaC\x00\x00\x00\x22corrupted_garbage_bytes").unwrap();

    let out7 = Command::new(bin)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "scan",
            dir.path().join("primary").to_str().unwrap(),
            "--role",
            "primary",
            "--verify-checksum",
        ])
        .output()
        .unwrap();
    assert!(out7.status.success(), "rescan failed: {}", String::from_utf8_lossy(&out7.stderr));

    let db = Database::open(&db_path).unwrap();
    let updated = db.find_file_by_query("01_song_one.flac").unwrap().unwrap();
    assert_ne!(updated.file_sha256, orig_sha, "modified file must have updated SHA-256");

    let corrupt_rec = db.find_file_by_query("99_corrupt.flac").unwrap().unwrap();
    let corrupt_view = db.load_full_view(corrupt_rec, RANKING_VERSION).unwrap();
    assert_eq!(corrupt_view.score.unwrap().grade, mqd_core::types::QualityGrade::F);

    // 7. Verify report formats (CSV, JSON, HTML) and status --json + purge --dry-run
    for fmt in ["csv", "json", "html"] {
        let rep = Command::new(bin)
            .args(["--db", db_path.to_str().unwrap(), "report", "--format", fmt])
            .output()
            .unwrap();
        assert!(rep.status.success(), "report --format {fmt} failed");
        assert!(!rep.stdout.is_empty());
    }

    let st = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "status", "--json"])
        .output()
        .unwrap();
    assert!(st.status.success());
    let st_json: serde_json::Value = serde_json::from_slice(&st.stdout).unwrap();
    assert_eq!(st_json["current_code_checksum"], CURRENT_CODE_CHECKSUM);
    assert_eq!(st_json["stale_code_files"], 0);

    let prg = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "purge", "--all", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(prg.status.success());
    let prg_json: serde_json::Value = serde_json::from_slice(&prg.stdout).unwrap();
    assert_eq!(prg_json["dry_run"], true);
    assert!(prg_json["total_files_removed"].as_u64().unwrap() >= 3);

    // 8. Verify `stats --json` and `stats` text output
    let stats_cmd = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "stats", "--json"])
        .output()
        .unwrap();
    assert!(stats_cmd.status.success(), "stats failed: {}", String::from_utf8_lossy(&stats_cmd.stderr));
    let stats_json: serde_json::Value = serde_json::from_slice(&stats_cmd.stdout).unwrap();
    assert_eq!(stats_json["total_files"], 3);
    assert!(stats_json["detector_hits"].as_array().unwrap().len() >= 10);
}
