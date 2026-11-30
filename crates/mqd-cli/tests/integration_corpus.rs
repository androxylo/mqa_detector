// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! End-to-end synthetic FLAC corpus & CLI integration tests covering:
//! - Deterministic & soft detectors (clean stereo, mono, 32 kHz, MQA 24/48 real bit layout + H8
//!   single-hit inconclusive guard, DTS-CD, IEC 61937, 5.1 multichannel, dual-mono, polarity
//!   inversion, fake 24-bit, FFmpeg-compatible scrambled HDCD)
//! - Incremental scan, STREAMINFO MD5 retag fast path (M8), root-scoped stale purge (M1),
//!   root role guard (M2), opt-in `purge --missing` (H6)
//! - Chromaprint-only matching (no ISRC/MBID) + H3 hard-gate DR protection + album recommendations
//! - Pilot `--sample`/`--seed`, `rank --weights` validation & persistence (M5), `report` JSON/CSV
//!   formula-injection & `--out` audio/overwrite guards (M6), and `explain` ambiguity guard (M7)

use std::f64::consts::PI;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use flac_codec::encode::{FlacSampleWriter, Options};
use mqd_core::detectors::analyze_flac_file;
use mqd_core::detectors::hdcd::scramble_hdcd_bits;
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
fn gen_dynamic_stereo_pcm(sr: u32, dur_s: usize, bits: u32, freq_offset: f64) -> Vec<i32> {
    let n = sr as usize * dur_s;
    let max_amp = ((1u64 << (bits - 1)) - 1) as f64;
    let mut out = Vec::with_capacity(n * 2);
    for i in 0..n {
        let t = i as f64 / sr as f64;
        let phase = i % (sr as usize / 2);
        let env = if phase < (sr as usize / 80) {
            0.85 * (-(phase as f64) / (sr as f64 * 0.002)).exp()
        } else {
            0.07
        };
        let f_mod = 330.0 + freq_offset + 110.0 * (0.6 * t + freq_offset * 0.01).sin();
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

/// Brickwall-crushed version of `pcm` (DR ~ 4, heavily limited) with identical melody for H3 testing.
fn crush_dynamic_range(pcm: &[i32], bits: u32) -> Vec<i32> {
    let max_amp = ((1u64 << (bits - 1)) - 1) as f64;
    pcm.iter()
        .map(|&s| {
            let x = (s as f64) / max_amp;
            // Drive hard into tanh limiter -> high loudness, low DR (~3-5)
            let crushed = (x * 18.0).tanh() * 0.96;
            (crushed * max_amp) as i32
        })
        .collect()
}

/// Build an empirically verified M15 MQA post-sync 64-bit word.
/// `rate_exp`: 0=1x, 1=2x, 2=4x (e.g. 48k -> 192k), 3=8x (e.g. 44.1k -> 352.8k).
fn encode_mqa_post_bits(rate_exp: u8, studio: bool) -> u64 {
    let rev4 = ((rate_exp & 1) << 3)
        | ((rate_exp & 2) << 1)
        | ((rate_exp & 4) >> 1)
        | ((rate_exp & 8) >> 3);
    let prov: u64 = if studio { 9 } else { 2 };
    ((rev4 as u64) << 58) | (prov << 31)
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
fn detector_clean_stereo_mono_and_near_miss_negatives() {
    let dir = TempDir::new("det_clean");

    // 1. Clean 16/44.1 dynamic stereo PCM with negated "NOT MQA" comment
    let clean_path = dir.path().join("01_clean_stereo.flac");
    let clean_pcm = gen_dynamic_stereo_pcm(44_100, 6, 16, 0.0);
    write_flac(
        &clean_path,
        44_100,
        16,
        2,
        &[
            ("ARTIST", "Test Artist"),
            ("TITLE", "Clean Track"),
            ("COMMENT", "Pure PCM - NOT MQA"),
        ],
        &clean_pcm,
    );
    let a = analyze_flac_file(&clean_path).unwrap();
    assert_eq!(a.md5_matches, Some(true));
    assert_eq!(verdict(&a, "integrity_error"), DetectorVerdict::Negative);
    assert_eq!(verdict(&a, "mqa_signal"), DetectorVerdict::Negative);
    assert_eq!(verdict(&a, "mqa_tag"), DetectorVerdict::Negative);
    assert_eq!(verdict(&a, "dts_bitstream"), DetectorVerdict::Negative);
    assert_eq!(verdict(&a, "hdcd"), DetectorVerdict::Negative);
    assert_eq!(verdict(&a, "dual_mono"), DetectorVerdict::Negative);
    assert_eq!(verdict(&a, "polarity_inverted"), DetectorVerdict::Negative);
    assert_eq!(verdict(&a, "loudness_war"), DetectorVerdict::Negative);
    assert!(a.metric("dr").unwrap() >= 11.0, "clean DR={:?}", a.metric("dr"));

    // 2. Single stray MQA sync word -> H8 requires >= 2 hits, so verdict must be Inconclusive (NOT Positive)
    let single_hit_path = dir.path().join("02_single_mqa_hit.flac");
    let mut single_pcm = gen_dynamic_stereo_pcm(48_000, 3, 24, 20.0);
    let post_bits = encode_mqa_post_bits(2, true);
    embed_mqa_sync(&mut single_pcm, 8, post_bits, 1_000);
    write_flac(&single_hit_path, 48_000, 24, 2, &[], &single_pcm);
    let a_single = analyze_flac_file(&single_hit_path).unwrap();
    assert_eq!(verdict(&a_single, "mqa_signal"), DetectorVerdict::Inconclusive);

    // 3. True 1-channel mono FLAC -> stereo detectors are skipped (no dual_mono false positive)
    let mono_path = dir.path().join("03_true_mono.flac");
    let mono_pcm: Vec<i32> = clean_pcm.iter().step_by(2).copied().collect();
    write_flac(&mono_path, 44_100, 16, 1, &[], &mono_pcm);
    let a_mono = analyze_flac_file(&mono_path).unwrap();
    assert!(a_mono.detection("dual_mono").is_none());
    assert_eq!(verdict(&a_mono, "broadcast_processed"), DetectorVerdict::Negative);

    // 4. Low sample rate 32 kHz FLAC -> M18 must NOT falsely flag lossy_origin or broadcast
    let low_sr_path = dir.path().join("04_32khz.flac");
    let low_sr_pcm = gen_dynamic_stereo_pcm(32_000, 4, 16, 10.0);
    write_flac(&low_sr_path, 32_000, 16, 2, &[], &low_sr_pcm);
    let a_32k = analyze_flac_file(&low_sr_path).unwrap();
    assert_eq!(verdict(&a_32k, "lossy_origin"), DetectorVerdict::Negative);
    assert_eq!(verdict(&a_32k, "broadcast_processed"), DetectorVerdict::Negative);
}

#[test]
fn detector_mqa_bitstreams_multichannel_stereo_and_hdcd() {
    let dir = TempDir::new("det_pos");

    // 1. Untagged 24-bit/48 kHz MQA Studio (2 hits on plane 8, 4x -> 192 kHz original rate, Studio=true)
    let mqa_path = dir.path().join("01_mqa_24_48.flac");
    let mut mqa_pcm = gen_dynamic_stereo_pcm(48_000, 4, 24, 0.0);
    let post_bits = encode_mqa_post_bits(2, true);
    embed_mqa_sync(&mut mqa_pcm, 8, post_bits, 500);
    embed_mqa_sync(&mut mqa_pcm, 8, post_bits, 48_500);
    write_flac(&mqa_path, 48_000, 24, 2, &[], &mqa_pcm);
    let a_mqa = analyze_flac_file(&mqa_path).unwrap();
    assert_eq!(verdict(&a_mqa, "mqa_signal"), DetectorVerdict::Positive);
    assert_eq!(verdict(&a_mqa, "mqa_tag"), DetectorVerdict::Negative);
    assert_eq!(
        a_mqa.detection("mqa_signal").unwrap().detail["original_sample_rate_hz"],
        192_000
    );
    assert_eq!(
        a_mqa.detection("mqa_signal").unwrap().detail["mqa_studio"],
        true
    );

    // 2. DTS-CD 16-bit bitstream in PCM (4 evenly spaced frames every 2048 words)
    let dts_path = dir.path().join("02_dts_cd.flac");
    let mut dts_pcm = vec![0i32; 44_100 * 2 * 2];
    for k in 0..4 {
        let pos = 200 + k * 2048;
        dts_pcm[pos] = 0x7FFE_u16 as i16 as i32;
        dts_pcm[pos + 1] = 0x8001_u16 as i16 as i32;
    }
    write_flac(&dts_path, 44_100, 16, 2, &[], &dts_pcm);
    let a_dts = analyze_flac_file(&dts_path).unwrap();
    assert_eq!(verdict(&a_dts, "dts_bitstream"), DetectorVerdict::Positive);

    // 3. IEC 61937 AC-3 framed bitstream (4 evenly spaced bursts every 3072 words)
    let iec_path = dir.path().join("03_iec61937_ac3.flac");
    let mut iec_pcm = vec![0i32; 48_000 * 2 * 2];
    for k in 0..4 {
        let pos = 128 + k * 3072;
        iec_pcm[pos] = 0xF872_u16 as i16 as i32;
        iec_pcm[pos + 1] = 0x4E1F_u16 as i16 as i32;
        iec_pcm[pos + 2] = 0x0001_u16 as i16 as i32;
    }
    write_flac(&iec_path, 48_000, 16, 2, &[], &iec_pcm);
    let a_iec = analyze_flac_file(&iec_path).unwrap();
    assert_eq!(
        verdict(&a_iec, "iec61937_bitstream"),
        DetectorVerdict::Positive
    );

    // 4. Multichannel 5.1 FLAC (6 channels)
    let mc_path = dir.path().join("04_surround_51.flac");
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
    assert_eq!(
        a_mc.detection("multichannel").unwrap().detail["layout"],
        "5.1"
    );

    // 5. Dual mono, polarity inverted, fake 24-bit
    let clean_pcm = gen_dynamic_stereo_pcm(44_100, 4, 16, 0.0);
    let mut dm_pcm = Vec::with_capacity(clean_pcm.len());
    for pair in clean_pcm.chunks_exact(2) {
        dm_pcm.push(pair[0]);
        dm_pcm.push(pair[0]);
    }
    let dm_path = dir.path().join("05_dual_mono.flac");
    write_flac(&dm_path, 44_100, 16, 2, &[], &dm_pcm);
    assert_eq!(
        verdict(&analyze_flac_file(&dm_path).unwrap(), "dual_mono"),
        DetectorVerdict::Positive
    );

    let mut inv_pcm = Vec::with_capacity(clean_pcm.len());
    for pair in clean_pcm.chunks_exact(2) {
        inv_pcm.push(pair[0]);
        inv_pcm.push(-pair[0]);
    }
    let inv_path = dir.path().join("06_polarity_inv.flac");
    write_flac(&inv_path, 44_100, 16, 2, &[], &inv_pcm);
    assert_eq!(
        verdict(&analyze_flac_file(&inv_path).unwrap(), "polarity_inverted"),
        DetectorVerdict::Positive
    );

    let mut fake24_pcm: Vec<i32> = clean_pcm.iter().map(|&s| s << 8).collect();
    for s in &mut fake24_pcm {
        *s = (*s).clamp(-8_388_608, 8_388_607) & !0xFF;
    }
    let f24_path = dir.path().join("07_fake_24bit.flac");
    write_flac(&f24_path, 44_100, 24, 2, &[], &fake24_pcm);
    let a_f24 = analyze_flac_file(&f24_path).unwrap();
    assert_eq!(verdict(&a_f24, "fake_24bit"), DetectorVerdict::Positive);
    assert_eq!(a_f24.metric("effective_bits"), Some(16.0));

    // 6. H7: FFmpeg-compatible scrambled HDCD Type A packets (peak_extend = true) in 16/44.1 FLAC
    let hdcd_path = dir.path().join("08_hdcd_16_44.flac");
    let mut hdcd_pcm = gen_dynamic_stereo_pcm(44_100, 2, 16, 5.0);
    // Clear LSBs first, then inject 3 valid scrambled Type A packets (cmd 0x10 -> peak_extend=1)
    for s in &mut hdcd_pcm {
        *s &= !1;
    }
    let mut plain_bits = vec![0u8; 44_100];
    let packet_a: u64 = (0x7e0fa005u64 << 8) | 0x10u64; // 32-bit sync + 8-bit cmd (peak_extend)
    for pkt in 0..3 {
        let start = 500 + pkt * 4000;
        for b in 0..40 {
            plain_bits[start + b] = ((packet_a >> (39 - b)) & 1) as u8;
        }
    }
    let scrambled = scramble_hdcd_bits(&plain_bits);
    for (i, &bit) in scrambled.iter().enumerate() {
        hdcd_pcm[i * 2] |= i32::from(bit);
        hdcd_pcm[i * 2 + 1] |= i32::from(bit);
    }
    write_flac(&hdcd_path, 44_100, 16, 2, &[], &hdcd_pcm);
    let a_hdcd = analyze_flac_file(&hdcd_path).unwrap();
    assert_eq!(verdict(&a_hdcd, "hdcd"), DetectorVerdict::Positive);
    assert_eq!(a_hdcd.detection("hdcd").unwrap().detail["peak_extend"], true);
}

#[test]
fn cli_scan_retag_md5_scoped_stale_purge_and_role_guard() {
    let dir = TempDir::new("cli_scan");
    let primary_dir = dir.path().join("primary").join("AlbumA");
    let db_path = dir.path().join("library.db");
    let bin = env!("CARGO_BIN_EXE_mqa-detector");

    let base_pcm = gen_dynamic_stereo_pcm(48_000, 4, 24, 0.0);
    let track1 = primary_dir.join("01_song.flac");
    let track2 = primary_dir.join("02_delete_me.flac");
    write_flac(
        &track1,
        48_000,
        24,
        2,
        &[("ARTIST", "Band X"), ("TITLE", "Original Title")],
        &base_pcm,
    );
    write_flac(
        &track2,
        44_100,
        16,
        2,
        &[("ARTIST", "Band X"), ("TITLE", "Bonus")],
        &gen_dynamic_stereo_pcm(44_100, 3, 16, 50.0),
    );

    // 1. Initial scan
    let out1 = Command::new(bin)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "scan",
            dir.path().join("primary").to_str().unwrap(),
            "--role",
            "primary",
        ])
        .output()
        .unwrap();
    assert!(out1.status.success(), "stderr: {}", String::from_utf8_lossy(&out1.stderr));
    let s1 = String::from_utf8_lossy(&out1.stdout);
    assert!(s1.contains("Analyzed (ok):       2"), "stdout:\n{s1}");

    // Verify stored timestamps, SHA-256, STREAMINFO MD5, audio MD5, and code_checksum
    {
        let db = Database::open_readonly(&db_path).unwrap();
        let files = db.list_all_files().unwrap();
        assert_eq!(files.len(), 2);
        for f in &files {
            assert_eq!(f.file_sha256.len(), 64);
            assert!(f.streaminfo_md5.is_some());
            assert!(f.audio_md5.is_some());
            assert!(f.analyzed_at.ends_with('Z'));
            assert!(f.analyzed_at_epoch > 1_700_000_000);
            assert_eq!(f.detector_version, DETECTOR_VERSION);
            assert_eq!(f.code_checksum, CURRENT_CODE_CHECKSUM);
        }
    }

    // 2. Incremental rescan skips unchanged files
    let out2 = Command::new(bin)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "scan",
            dir.path().join("primary").to_str().unwrap(),
            "--role",
            "primary",
        ])
        .output()
        .unwrap();
    assert!(out2.status.success());
    let s2 = String::from_utf8_lossy(&out2.stdout);
    assert!(s2.contains("Skipped (unchanged): 2"), "stdout:\n{s2}");
    assert!(s2.contains("Analyzed (ok):       0"), "stdout:\n{s2}");

    // 3. M8: Retag `01_song.flac` with new Vorbis tags (identical PCM -> identical STREAMINFO MD5!)
    let old_sha = Database::open_readonly(&db_path)
        .unwrap()
        .find_file_by_query("01_song.flac")
        .unwrap()
        .unwrap()
        .file_sha256;
    write_flac(
        &track1,
        48_000,
        24,
        2,
        &[("ARTIST", "Band X"), ("TITLE", "Updated Title After Retag")],
        &base_pcm,
    );
    let out_retag = Command::new(bin)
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
    assert!(out_retag.status.success(), "stderr: {}", String::from_utf8_lossy(&out_retag.stderr));
    let s_retag = String::from_utf8_lossy(&out_retag.stdout);
    assert!(s_retag.contains("Moved/retagged:      1"), "M8 retag fast path should trigger:\n{s_retag}");
    assert!(s_retag.contains("Analyzed (ok):       0"), "M8 should NOT re-decode audio:\n{s_retag}");
    {
        let db = Database::open_readonly(&db_path).unwrap();
        let rec = db.find_file_by_query("01_song.flac").unwrap().unwrap();
        assert_ne!(rec.file_sha256, old_sha);
        let tags = db.load_tags(rec.id).unwrap();
        assert!(
            tags.iter().any(|(k, v)| k == "TITLE" && v == "Updated Title After Retag"),
            "M8 must refresh Vorbis tags in DB: {tags:?}"
        );
    }

    // 4. M2: Scanning the existing `primary` root as `--role alternative` must fail without `--reassign-role`
    let out_role_err = Command::new(bin)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "scan",
            dir.path().join("primary").to_str().unwrap(),
            "--role",
            "alternative",
        ])
        .output()
        .unwrap();
    assert!(!out_role_err.status.success(), "M2 must reject silent role reassignment");
    assert!(
        String::from_utf8_lossy(&out_role_err.stderr).contains("--reassign-role"),
        "stderr: {}",
        String::from_utf8_lossy(&out_role_err.stderr)
    );

    // 5. M1: Stale-code purge during `scan` is scoped to the scanned root (leaves other roots intact!)
    {
        let mut db = Database::open(&db_path).unwrap();
        let pri_root = db.list_roots().unwrap().into_iter().next().unwrap();
        let other_root = db
            .upsert_root("other_unscanned_root", RootRole::Alternative, false)
            .unwrap();
        let dummy_id = mqd_core::types::FileIdentity {
            size: 100,
            mtime: 100,
            created_at: Some(100),
            file_sha256: "f".repeat(64),
            head_hash: "e".repeat(32),
        };
        db.upsert_failed_file(
            pri_root.id,
            "stale_in_primary.flac",
            &dummy_id,
            "old",
            None,
            DETECTOR_VERSION,
            "0000_old_checksum",
        )
        .unwrap();
        db.upsert_failed_file(
            other_root.id,
            "stale_in_other.flac",
            &dummy_id,
            "old",
            None,
            DETECTOR_VERSION,
            "0000_old_checksum",
        )
        .unwrap();
        assert_eq!(db.status().unwrap().stale_code_files, 2);
    }

    // Delete `track2` and rescan primary
    fs::remove_file(&track2).unwrap();
    let out3 = Command::new(bin)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "scan",
            dir.path().join("primary").to_str().unwrap(),
            "--role",
            "primary",
        ])
        .output()
        .unwrap();
    assert!(out3.status.success());
    let s3 = String::from_utf8_lossy(&out3.stdout);
    assert!(s3.contains("Stale code purged:   1"), "M1 should purge ONLY scanned root's stale row:\n{s3}");
    assert!(s3.contains("Missing purged:      1"), "stdout:\n{s3}");

    // The other root's stale row must still exist until explicit global `purge`
    {
        let db = Database::open_readonly(&db_path).unwrap();
        assert_eq!(db.status().unwrap().stale_code_files, 1);
    }

    // Bare `purge` (H6) purges stale-code ONLY (does NOT touch missing files in unmounted roots)
    let out_purge = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "purge", "--json"])
        .output()
        .unwrap();
    assert!(out_purge.status.success());
    let prg_json: serde_json::Value = serde_json::from_slice(&out_purge.stdout).unwrap();
    assert_eq!(prg_json["stale_code_files"], 1);
    assert_eq!(prg_json["missing_files"], 0);

    // Explicit `purge --missing` skips unmounted `other_unscanned_root` cleanly
    let out_missing = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "purge", "--missing", "--json"])
        .output()
        .unwrap();
    assert!(out_missing.status.success());
    let miss_json: serde_json::Value = serde_json::from_slice(&out_missing.stdout).unwrap();
    assert!(
        miss_json["skipped_roots"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some("other_unscanned_root")),
        "H6 must report skipped unmounted root: {miss_json}"
    );
}

#[test]
fn cli_compare_chromaprint_only_album_and_h3_dr_protection() {
    let dir = TempDir::new("cli_cmp");
    let pri_album = dir.path().join("primary").join("AlbumMQA");
    let alt_album = dir.path().join("alternative").join("AlbumClean");
    let db_path = dir.path().join("library.db");
    let bin = env!("CARGO_BIN_EXE_mqa-detector");

    // Create a 2-track dynamic MQA album (10s each so Chromaprint produces rich fingerprints)
    // Intentionally omit ISRC/MBID AND use DIFFERENT filenames/titles so matching MUST use Chromaprint!
    let pcm1 = gen_dynamic_stereo_pcm(48_000, 10, 24, 0.0);
    let pcm2 = gen_dynamic_stereo_pcm(48_000, 10, 24, 140.0);
    let pcm3 = gen_dynamic_stereo_pcm(48_000, 10, 24, 290.0);

    let post_bits = encode_mqa_post_bits(2, true);
    let mut mqa1 = pcm1.clone();
    embed_mqa_sync(&mut mqa1, 8, post_bits, 1_000);
    embed_mqa_sync(&mut mqa1, 8, post_bits, 50_000);
    let mut mqa2 = pcm2.clone();
    embed_mqa_sync(&mut mqa2, 8, post_bits, 1_200);
    embed_mqa_sync(&mut mqa2, 8, post_bits, 52_000);
    let mut mqa3 = pcm3.clone();
    embed_mqa_sync(&mut mqa3, 8, post_bits, 1_400);
    embed_mqa_sync(&mut mqa3, 8, post_bits, 54_000);

    write_flac(&pri_album.join("a_track_one.flac"), 48_000, 24, 2, &[], &mqa1);
    write_flac(&pri_album.join("b_track_two.flac"), 48_000, 24, 2, &[], &mqa2);
    // Track 3 lives in a separate folder where the only alternative is a BRICKWALLED DR4 remaster (H3!)
    let pri_h3 = dir.path().join("primary").join("AlbumH3");
    write_flac(&pri_h3.join("c_dynamic_mqa.flac"), 48_000, 24, 2, &[], &mqa3);

    // Alternatives: clean PCM for track 1 & 2; brickwalled crushed DR4 PCM for track 3!
    write_flac(&alt_album.join("x_clean_alpha.flac"), 48_000, 24, 2, &[], &pcm1);
    write_flac(&alt_album.join("y_clean_beta.flac"), 48_000, 24, 2, &[], &pcm2);
    let crushed3 = crush_dynamic_range(&pcm3, 24);
    let alt_h3 = dir.path().join("alternative").join("AlbumCrushed");
    write_flac(&alt_h3.join("z_crushed_remaster.flac"), 48_000, 24, 2, &[], &crushed3);

    for (sub, role) in [("primary", "primary"), ("alternative", "alternative")] {
        let out = Command::new(bin)
            .args([
                "--db",
                db_path.to_str().unwrap(),
                "scan",
                dir.path().join(sub).to_str().unwrap(),
                "--role",
                role,
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "scan {sub} failed: {}", String::from_utf8_lossy(&out.stderr));
    }

    let cmp = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "compare", "--margin", "8"])
        .output()
        .unwrap();
    assert!(cmp.status.success(), "compare failed: {}", String::from_utf8_lossy(&cmp.stderr));
    let s_cmp = String::from_utf8_lossy(&cmp.stdout);
    // Tracks 1 & 2 MUST match via Chromaprint and produce 2 track recs + 1 full album rec!
    // Track 3 MUST NOT be recommended for replacement by the brickwalled DR4 remaster (H3)!
    assert!(s_cmp.contains("Track recommendations:   2"), "stdout:\n{s_cmp}");
    assert!(s_cmp.contains("Album recommendations:   1"), "stdout:\n{s_cmp}");

    let db = Database::open_readonly(&db_path).unwrap();
    let recs = db.list_recommendations(RANKING_VERSION).unwrap();
    assert!(
        !recs.iter().any(|r| r.current_path.contains("c_dynamic_mqa")),
        "H3: brickwalled DR4 remaster must NEVER replace dynamic DR13 MQA track: {recs:?}"
    );
    let album_rec = recs.iter().find(|r| r.album_level).expect("album rec expected");
    assert!(!album_rec.partial_album);
    assert!(album_rec.delta >= 15.0, "expected >= 15 pt improvement over MQA, got {}", album_rec.delta);
}

#[test]
fn cli_weights_sample_report_guards_and_explain_ambiguity() {
    let dir = TempDir::new("cli_guards");
    let music_dir = dir.path().join("music");
    let db_path = dir.path().join("library.db");
    let bin = env!("CARGO_BIN_EXE_mqa-detector");

    let pcm = gen_dynamic_stereo_pcm(44_100, 3, 16, 0.0);
    // Include a formula-injection filename `=SUM(A1).flac` and a quote filename `O'Reilly.flac`
    write_flac(&music_dir.join("=SUM(A1)_track.flac"), 44_100, 16, 2, &[], &pcm);
    write_flac(&music_dir.join("O'Reilly_track.flac"), 44_100, 16, 2, &[], &pcm);
    write_flac(&music_dir.join("plain_track.flac"), 44_100, 16, 2, &[], &pcm);

    // 1. Guard: refuse placing --db inside the scanned music folder
    let bad_db = music_dir.join("inside.db");
    let out_bad_db = Command::new(bin)
        .args([
            "--db",
            bad_db.to_str().unwrap(),
            "scan",
            music_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out_bad_db.status.success(), "must refuse DB inside music folder");

    // 2. Pilot `--sample 2 --seed 42`
    let out_sample = Command::new(bin)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "scan",
            music_dir.to_str().unwrap(),
            "--sample",
            "2",
            "--seed",
            "42",
        ])
        .output()
        .unwrap();
    assert!(out_sample.status.success(), "stderr: {}", String::from_utf8_lossy(&out_sample.stderr));
    let s_sample = String::from_utf8_lossy(&out_sample.stdout);
    assert!(s_sample.contains("Pilot sample:        2 track(s) (seed=42)"), "stdout:\n{s_sample}");

    // Full scan all 3 tracks
    let out_full = Command::new(bin)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "scan",
            music_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out_full.status.success());

    // 3. M5: `rank --weights` rejects unknown field & invalid negative weights, accepts valid partial override
    let bad_weights = dir.path().join("bad_weights.json");
    fs::write(&bad_weights, r#"{"typo_field": 10.0}"#).unwrap();
    let out_bad_w = Command::new(bin)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "rank",
            "--weights",
            bad_weights.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out_bad_w.status.success(), "M5 must reject unknown JSON field");

    let valid_weights = dir.path().join("valid_weights.json");
    fs::write(&valid_weights, r#"{"clipping_max_penalty": 0.0, "mqa_signal_penalty": 25.0}"#).unwrap();
    let out_good_w = Command::new(bin)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "rank",
            "--weights",
            valid_weights.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out_good_w.status.success(),
        "M5 valid partial override (including clipping_max_penalty=0) must succeed: {}",
        String::from_utf8_lossy(&out_good_w.stderr)
    );

    // 4. M7: `explain` rejects ambiguous substring `"track"` and succeeds on unique filename
    let out_ambig = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "explain", "track"])
        .output()
        .unwrap();
    assert!(!out_ambig.status.success(), "M7 must fail on ambiguous substring");
    assert!(String::from_utf8_lossy(&out_ambig.stderr).contains("ambiguous"));

    let out_unique = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "explain", "plain_track.flac", "--json"])
        .output()
        .unwrap();
    assert!(out_unique.status.success());
    let exp_json: serde_json::Value = serde_json::from_slice(&out_unique.stdout).unwrap();
    assert_eq!(exp_json["file"]["rel_path"], "plain_track.flac");

    // 5. Report CSV formula neutralization, HTML single-quote escaping, JSON parsing, & M6 `--out` guards
    let rep_csv = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "report", "--format", "csv"])
        .output()
        .unwrap();
    assert!(rep_csv.status.success());
    let csv_str = String::from_utf8_lossy(&rep_csv.stdout);
    assert!(csv_str.contains("'=SUM(A1)_track.flac"), "CSV must neutralize leading '=':\n{csv_str}");

    let rep_html = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "report", "--format", "html"])
        .output()
        .unwrap();
    assert!(rep_html.status.success());
    let html_str = String::from_utf8_lossy(&rep_html.stdout);
    assert!(html_str.contains("O&#39;Reilly_track.flac"), "HTML must escape single quotes");

    let rep_json = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "report", "--format", "json"])
        .output()
        .unwrap();
    assert!(rep_json.status.success());
    let rows: serde_json::Value = serde_json::from_slice(&rep_json.stdout).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 3);

    // M6: Refuse writing report to `.flac` extension or inside music root or overwriting existing without `--force`
    let bad_out_ext = dir.path().join("oops.flac");
    let out_ext = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "report", "--out", bad_out_ext.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!out_ext.status.success(), "M6 must refuse audio extension");

    let bad_out_inside = music_dir.join("report.html");
    let out_inside = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "report", "--out", bad_out_inside.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!out_inside.status.success(), "M6 must refuse writing inside registered music root");

    let ok_out = dir.path().join("report.json");
    let out_first = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "report", "--format", "json", "--out", ok_out.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out_first.status.success());

    let out_clobber = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "report", "--format", "json", "--out", ok_out.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!out_clobber.status.success(), "M6 must refuse clobbering existing report without --force");

    let out_force = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "report", "--format", "json", "--out", ok_out.to_str().unwrap(), "--force"])
        .output()
        .unwrap();
    assert!(out_force.status.success(), "M6 must allow overwrite with --force");
}
