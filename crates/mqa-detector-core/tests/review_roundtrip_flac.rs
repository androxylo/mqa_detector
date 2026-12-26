// Review (stage 3) roundtrip tests for the FLAC boundary: flac-codec encoder -> mqa-detector-core
// FlacStreamReader decode (samples, STREAMINFO, MD5 packing, Vorbis comments, CUESHEET TOC),
// ID3v2 prefix skipping, and analyze_flac_file -> TrackAnalysis JSON.

use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::PathBuf;

use flac_codec::encode::{FlacSampleWriter, Options};
use flac_codec::metadata::Cuesheet;
use mqa_detector_core::detectors::analyze_flac_file;
use mqa_detector_core::flac::{FlacStreamReader, skip_id3v2_prefix, skip_id3v2_prefix_streaming};
use mqa_detector_core::types::TrackAnalysis;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

fn encode(samples: &[i32], rate: u32, bits: u32, ch: u8, opts: Options) -> Result<Vec<u8>, String> {
    // flac-codec 1.3.3's encoder itself panics on some extreme inputs (third-party, not under
    // review); treat that as an encoder reject rather than a decoder failure.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut out = Cursor::new(Vec::new());
        let mut w =
            FlacSampleWriter::new(&mut out, opts, rate, bits, ch, Some(samples.len() as u64))
                .map_err(|e| format!("{e:?}"))?;
        w.write(samples).map_err(|e| format!("{e:?}"))?;
        w.finalize().map_err(|e| format!("{e:?}"))?;
        Ok(out.into_inner())
    }))
    .unwrap_or_else(|_| Err("flac-codec encoder panicked".to_string()))
}

fn decode_all(bytes: Vec<u8>) -> (FlacStreamReader<Cursor<Vec<u8>>>, Vec<i32>) {
    let mut r = FlacStreamReader::from_seekable_reader(Cursor::new(bytes)).expect("open");
    let mut out = Vec::new();
    while let Some(f) = r.next_frame().expect("decode") {
        out.extend_from_slice(f);
    }
    (r, out)
}

fn gen_samples(rng: &mut Rng, pattern: u32, frames: usize, ch: usize, bits: u32) -> Vec<i32> {
    let max = ((1i64 << (bits - 1)) - 1) as i32;
    let min = (-(1i64 << (bits - 1))) as i32;
    let span = (max as i64) - (min as i64) + 1;
    (0..frames * ch)
        .map(|i| match pattern {
            0 => (min as i64 + (rng.next() % span as u64) as i64) as i32, // uniform full range
            1 => {
                if (i / ch).is_multiple_of(2) {
                    max
                } else {
                    min
                }
            } // full-scale square, Nyquist
            2 => min, // constant negative full scale
            3 => max, // constant positive full scale
            4 => 0,   // digital silence
            5 => {
                if i == 0 {
                    min
                } else {
                    0
                }
            } // single impulse
            6 => {
                // channel-dependent extremes incl. -1 / +1 / sign-extension boundaries
                let vals = [
                    min,
                    max,
                    -1,
                    1,
                    0,
                    min + 1,
                    max - 1,
                    -(1 << (bits.min(31) - 1).max(1) >> 1),
                ];
                vals[(i + i / ch) % vals.len()].clamp(min, max)
            }
            _ => {
                // L/R anti-correlated (stress mid/side decorrelation)
                let base = (min as i64 + (rng.next() % span as u64) as i64) as i32;
                if i % 2 == 0 {
                    base
                } else {
                    base.saturating_neg().clamp(min, max)
                }
            }
        })
        .collect()
}

#[test]
fn review_flac_encode_decode_roundtrip_bits_channels_patterns() {
    let mut rng = Rng(0x5EED_F1AC);
    let mut tested = 0usize;
    let mut encoder_rejects = Vec::new();
    for &bits in &[4u32, 5, 8, 12, 16, 17, 20, 24, 28, 32] {
        for &ch in &[1u8, 2, 3, 6, 8] {
            for pattern in 0..8u32 {
                let frames = [1usize, 15, 192, 4095, 4096, 4097, 9001][rng.below(7) as usize];
                let rate = [8_000u32, 44_100, 48_000, 96_000, 192_000, 384_000, 705_600]
                    [rng.below(7) as usize];
                let samples = gen_samples(&mut rng, pattern, frames, usize::from(ch), bits);
                let bytes = match encode(&samples, rate, bits, ch, Options::default()) {
                    Ok(b) => b,
                    Err(e) => {
                        encoder_rejects.push(format!("bits={bits} ch={ch} p={pattern}: {e}"));
                        continue;
                    }
                };
                let (r, out) = decode_all(bytes);
                let ctx =
                    format!("bits={bits} ch={ch} pattern={pattern} frames={frames} rate={rate}");
                assert_eq!(out.len(), samples.len(), "{ctx}");
                assert!(
                    out == samples,
                    "{ctx}: first diff at {:?}",
                    out.iter().zip(&samples).position(|(a, b)| a != b)
                );
                let h = r.header();
                assert_eq!(h.channels, ch, "{ctx}");
                assert_eq!(h.sample_rate, rate, "{ctx}");
                assert_eq!(u32::from(h.bits_per_sample), bits, "{ctx}");
                assert_eq!(h.total_samples, Some(frames as u64), "{ctx}");
                assert_eq!(r.decoded_frames(), frames as u64, "{ctx}");
                // The reader's RFC 9639 MD5 (sign-extended LE packing) must match the encoder's.
                assert_eq!(
                    r.computed_md5(),
                    h.streaminfo_md5.as_deref(),
                    "{ctx}: MD5 packing mismatch"
                );
                tested += 1;
            }
        }
    }
    eprintln!("encoded+verified {tested} configs; encoder rejects: {encoder_rejects:#?}");
    assert!(
        tested >= 300,
        "only {tested} configs encoded; rejects: {encoder_rejects:?}"
    );
}

#[test]
fn review_flac_vorbis_comment_roundtrip() {
    let samples = vec![0i32, 1, -1, 2];
    let tags: Vec<(&str, String)> = vec![
        ("TITLE", "Plain".into()),
        ("artist", "lower-case key".into()),
        ("COMMENT", "value=with=equals".into()),
        ("EMPTY", String::new()),
        (
            "UNICODE",
            "\u{4e2d}\u{6587} \u{1f3b5} \u{e9}\u{202e}".into(),
        ),
        ("MULTILINE", "line1\nline2\r\n\ttab".into()),
        ("SPACES", "  leading and trailing  ".into()),
        ("LONG", "x".repeat(70_000)),
        ("TITLE", "second TITLE value".into()),
    ];
    let mut opts = Options::default();
    for (k, v) in &tags {
        opts = opts.tag(k, v.clone());
    }
    let bytes = encode(&samples, 44_100, 16, 2, opts).expect("encode");
    let (r, out) = decode_all(bytes);
    assert_eq!(out, samples);
    let got = &r.header().tags;
    let want: Vec<(String, String)> = tags
        .iter()
        .map(|(k, v)| (k.to_ascii_uppercase(), v.clone()))
        .collect();
    assert_eq!(got, &want);
    assert_eq!(
        r.header().tag_values("title").collect::<Vec<_>>(),
        vec!["Plain", "second TITLE value"]
    );
}

#[test]
fn review_flac_cuesheet_toc_roundtrip_without_pregaps() {
    // 3 tracks, no INDEX 00, so the TOC offsets must equal the INDEX 01 positions exactly.
    let total_frames: u64 = 588 * 75 * 6; // 6 s
    let cue = "FILE \"x.wav\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    INDEX 01 00:02:00\n  TRACK 03 AUDIO\n    PREEMPHASIS\n    INDEX 01 00:04:37\n";
    let cs = Cuesheet::parse(total_frames, cue).expect("parse cue");
    let samples = vec![0i32; (total_frames * 2) as usize];
    let bytes = encode(&samples, 44_100, 16, 2, Options::default().cuesheet(cs)).expect("encode");
    let (r, _) = decode_all(bytes);
    let toc = r.header().cuesheet_toc.clone().expect("toc");
    assert!(toc.is_cdda);
    assert_eq!(
        toc.track_offsets_samples,
        vec![0, 2 * 75 * 588, (4 * 75 + 37) * 588]
    );
    assert_eq!(toc.lead_out_samples, total_frames);
    assert!(
        !r.header().cuesheet_pre_emphasis,
        "track 1 has no pre-emphasis"
    );
}

fn id3_tag(body_len: usize, footer: bool) -> Vec<u8> {
    let mut t = b"ID3".to_vec();
    t.push(if footer { 4 } else { 3 });
    t.push(0);
    t.push(if footer { 0x10 } else { 0 });
    for sh in [21, 14, 7, 0] {
        t.push(((body_len >> sh) & 0x7F) as u8);
    }
    t.extend(std::iter::repeat_n(0xA5u8, body_len));
    if footer {
        t.extend_from_slice(b"3DI\x04\x00\x10\x00\x00\x00\x00");
    }
    t
}

#[test]
fn review_id3v2_prefix_strip_roundtrip_seek_and_streaming() {
    let samples: Vec<i32> = (0..3000).map(|i| ((i * 7919) % 60_000) - 30_000).collect();
    let flac = encode(&samples, 48_000, 16, 2, Options::default()).unwrap();
    let mut rng = Rng(77);
    for case in 0..40 {
        let n_tags = (case % 4) + 1;
        let mut prefix = Vec::new();
        for _ in 0..n_tags {
            let len = [0usize, 1, 127, 128, 16_383, 16_384, 70_000][rng.below(7) as usize];
            prefix.extend(id3_tag(len, rng.below(2) == 0));
        }
        let mut file = prefix.clone();
        file.extend_from_slice(&flac);

        // Seek-based skip lands exactly on fLaC.
        let mut c = Cursor::new(file.clone());
        let skipped = skip_id3v2_prefix(&mut c).unwrap();
        assert_eq!(skipped, prefix.len() as u64, "case {case}");
        assert_eq!(c.position(), prefix.len() as u64);

        // Streaming skip yields exactly the FLAC bytes.
        let mut rest = Vec::new();
        skip_id3v2_prefix_streaming(Cursor::new(file.clone()))
            .unwrap()
            .read_to_end(&mut rest)
            .unwrap();
        assert_eq!(
            rest, flac,
            "case {case}: streaming skip must yield the original FLAC bytes"
        );

        let (_, out) = decode_all(file);
        assert_eq!(out, samples);
    }
}

#[test]
fn review_id3v2_prefix_reader_replays_non_id3_bytes_exactly() {
    let mut rng = Rng(1234);
    let mut inputs: Vec<Vec<u8>> = vec![
        vec![],
        b"f".to_vec(),
        b"fLaC".to_vec(),
        b"ID3".to_vec(),
        b"ID3\x04\x00\x00\x00\x00\x00".to_vec(), // 9 bytes: truncated header
        b"ID3\xff\x00\x00\x00\x00\x00\x00rest".to_vec(), // bad version
        b"ID3\x04\x00\x00\x80\x00\x00\x00rest".to_vec(), // non-syncsafe size
    ];
    for _ in 0..200 {
        let len = rng.below(40) as usize;
        let mut v: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        if v.len() >= 10 && rng.below(2) == 0 {
            v[..3].copy_from_slice(b"ID3");
            v[6] |= 0x80; // force invalid syncsafe -> not an ID3 tag
        }
        inputs.push(v);
    }
    for v in inputs {
        let mut out = Vec::new();
        skip_id3v2_prefix_streaming(Cursor::new(v.clone()))
            .unwrap()
            .read_to_end(&mut out)
            .unwrap();
        assert_eq!(out, v, "streaming probe must replay non-ID3 bytes");
        let mut c = Cursor::new(v.clone());
        c.seek(SeekFrom::Start(0)).unwrap();
        assert_eq!(skip_id3v2_prefix(&mut c).unwrap(), 0);
        assert_eq!(c.position(), 0, "seek probe must rewind");
    }
}

struct TempFile(PathBuf);
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn write_temp(name: &str, bytes: &[u8]) -> TempFile {
    let p = std::env::temp_dir().join(format!("review_mqd_{}_{}.flac", std::process::id(), name));
    std::fs::write(&p, bytes).unwrap();
    TempFile(p)
}

/// End-to-end: encode edge-case PCM, analyze, and check that every metric is finite (the report
/// JSON boundary turns non-finite values into `null`) and that TrackAnalysis survives JSON.
#[test]
fn review_analysis_report_json_roundtrip_on_edge_case_files() {
    let mut rng = Rng(0xA11CE);
    let cases: Vec<(&str, u32, u32, u8, Vec<i32>)> = vec![
        (
            "one_frame_16",
            44_100,
            16,
            2,
            vec![i16::MIN as i32, i16::MAX as i32],
        ),
        ("silence_24_96", 96_000, 24, 2, vec![0; 96_000 * 2]),
        (
            "square_fullscale_16",
            44_100,
            16,
            2,
            gen_samples(&mut rng, 1, 44_100, 2, 16),
        ),
        (
            "neg_fullscale_dc_24",
            48_000,
            24,
            2,
            gen_samples(&mut rng, 2, 48_000, 2, 24),
        ),
        (
            "impulse_16",
            44_100,
            16,
            2,
            gen_samples(&mut rng, 5, 44_100 * 2, 2, 16),
        ),
        (
            "noise_8bit_mono",
            22_050,
            8,
            1,
            gen_samples(&mut rng, 0, 22_050, 1, 8),
        ),
        (
            "noise_32bit",
            48_000,
            32,
            2,
            gen_samples(&mut rng, 0, 24_000, 2, 32),
        ),
        (
            "antiphase_6ch",
            48_000,
            24,
            6,
            gen_samples(&mut rng, 7, 48_000, 6, 24),
        ),
        (
            "extremes_4bit",
            8_000,
            4,
            1,
            gen_samples(&mut rng, 6, 8_000, 1, 4),
        ),
    ];
    let mut problems = Vec::new();
    for (name, rate, bits, ch, samples) in cases {
        let bytes = encode(&samples, rate, bits, ch, Options::default()).expect(name);
        let tf = write_temp(name, &bytes);
        let ta = analyze_flac_file(&tf.0).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(ta.decode_error, None, "{name}");
        assert_eq!(ta.md5_matches, Some(true), "{name}");
        assert_eq!(
            ta.decoded_frames,
            (samples.len() / usize::from(ch)) as u64,
            "{name}"
        );
        for (k, v) in &ta.metrics {
            if !v.is_finite() {
                problems.push(format!("{name}: metric {k} = {v}"));
            }
        }
        for d in &ta.detections {
            if !d.confidence.is_finite() {
                problems.push(format!(
                    "{name}: detection {} confidence {}",
                    d.detector, d.confidence
                ));
            }
        }
        let s = serde_json::to_string(&ta).unwrap();
        match serde_json::from_str::<TrackAnalysis>(&s) {
            Ok(back) => {
                assert_eq!(back.header, ta.header, "{name}");
                assert_eq!(back.detections.len(), ta.detections.len(), "{name}");
                for (a, b) in back.detections.iter().zip(&ta.detections) {
                    assert_eq!((&a.detector, a.verdict), (&b.detector, b.verdict), "{name}");
                }
                for (k, v) in &ta.metrics {
                    let w = back.metrics[k];
                    assert!((v - w).abs() <= v.abs() * 1e-15, "{name}: {k} {v} -> {w}");
                }
                assert_eq!(back.loudness_envelope_db, ta.loudness_envelope_db, "{name}");
            }
            Err(e) => problems.push(format!("{name}: JSON roundtrip failed: {e}")),
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}
