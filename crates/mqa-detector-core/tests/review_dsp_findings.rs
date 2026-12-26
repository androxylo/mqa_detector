// Review (stage 3) reproduction tests for DSP-* findings reachable through the public API.
// Each test asserts the CORRECT behaviour, so it fails while the finding is present.

use std::collections::BTreeMap;
use std::f64::consts::PI;

use mqa_detector_core::detectors::dynamics::DynamicsAnalyzer;
use mqa_detector_core::detectors::glitches::GlitchDetector;
use mqa_detector_core::detectors::provenance::inspect_encoder_provenance;
use mqa_detector_core::detectors::spectral::SpectralAnalyzer;
use mqa_detector_core::types::{DetectionRecord, DetectorVerdict, FlacHeaderInfo};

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
    /// Uniform in [-0.5, 0.5).
    fn uni(&mut self) -> f64 {
        ((self.next() >> 11) as f64) / ((1u64 << 53) as f64) - 0.5
    }
}

fn find<'a>(d: &'a [DetectionRecord], name: &str) -> &'a DetectionRecord {
    d.iter()
        .find(|x| x.detector == name)
        .unwrap_or_else(|| panic!("no {name} detection"))
}

fn run_dynamics_16bit_sine(freq: f64) -> (BTreeMap<String, f64>, Vec<DetectionRecord>) {
    let fs = 44_100u32;
    let n = fs as usize * 30;
    let amp = 10f64.powf(-0.3 / 20.0) * 32767.0;
    let mut rng = Rng(0xD17E);
    let q: Vec<f64> = (0..n)
        .map(|i| {
            let tpdf = rng.uni() + rng.uni(); // +-1 LSB TPDF dither
            let v = (amp * (2.0 * PI * freq * i as f64 / fs as f64).sin() + tpdf).round();
            v.clamp(-32768.0, 32767.0) / 32768.0
        })
        .collect();
    let mut dyn_a = DynamicsAnalyzer::new(fs, 16, false);
    for chunk in q.chunks(4096) {
        dyn_a.push_stereo(chunk, chunk);
    }
    let mut m = BTreeMap::new();
    let mut d = Vec::new();
    dyn_a.finalize(&mut m, &mut d);
    (m, d)
}

/// DSP-3: an unclipped, dithered 16-bit 40 Hz sine at -0.3 dBFS must not be reported as clipping.
#[test]
fn review_dsp3_unclipped_16bit_bass_sine_is_not_clipping() {
    let (m1k, d1k) = run_dynamics_16bit_sine(1_000.0);
    let c1k = find(&d1k, "clipping");
    assert_ne!(
        c1k.verdict,
        DetectorVerdict::Positive,
        "control 1 kHz: {} {:?}",
        c1k.detail,
        m1k.get("clipped_pct")
    );

    let (m, d) = run_dynamics_16bit_sine(40.0);
    let clip = find(&d, "clipping");
    let lw = find(&d, "loudness_war");
    assert_ne!(
        clip.verdict,
        DetectorVerdict::Positive,
        "40 Hz unclipped sine flagged as clipping: clipped_pct={:?} detail={} loudness_war={}",
        m.get("clipped_pct"),
        clip.detail,
        lw.detail
    );
}

fn noise_i16_stereo(frames: usize, seed: u64) -> Vec<i32> {
    let mut rng = Rng(seed);
    (0..frames * 2)
        .map(|_| (rng.uni() * 30_000.0) as i32)
        .collect()
}

fn run_glitch(raw: &[i32]) -> (BTreeMap<String, f64>, DetectionRecord) {
    let l: Vec<f64> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| p[0] as f64 / 32768.0)
        .collect();
    let r: Vec<f64> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| p[1] as f64 / 32768.0)
        .collect();
    let mut g = GlitchDetector::new(44_100, 16, 2);
    // Feed in odd-sized chunks like the real decoder (4096-frame FLAC blocks).
    let mut i = 0;
    while i < l.len() {
        let j = (i + 4096).min(l.len());
        g.push_stereo(&l[i..j], &r[i..j], Some(&raw[2 * i..2 * j]));
        i = j;
    }
    let mut m = BTreeMap::new();
    let mut d = Vec::new();
    g.finalize(&mut m, &mut d);
    (m, d.remove(0))
}

fn with_repeated_sector(start_frame: usize) -> Vec<i32> {
    let mut raw = noise_i16_stereo(588 * 40, 0x5EC7);
    let src: Vec<i32> = raw[start_frame * 2..(start_frame + 588) * 2].to_vec();
    raw[(start_frame + 588) * 2..(start_frame + 1176) * 2].copy_from_slice(&src);
    raw
}

/// DSP-5: a sector read twice must be found even when it is not aligned to file sample 0
/// (offset-corrected rips, read offset +6).
#[test]
fn review_dsp5_stuck_sector_detected_at_offset_corrected_position() {
    let (m_aligned, _) = run_glitch(&with_repeated_sector(588 * 10));
    assert!(
        m_aligned["glitch_stuck_sectors"] >= 1.0,
        "control (aligned) must detect"
    );

    let m_off = 588 * 10 + (588 - 6);
    let (m, d) = run_glitch(&with_repeated_sector(m_off));
    assert!(
        m["glitch_stuck_sectors"] >= 1.0,
        "repeated sector at frame {m_off} (read offset +6) missed: {}",
        d.detail
    );
}

/// DSP-9: a deliberate one-beat (469 ms) stop to digital zero between loud passages should not
/// be a 0.95 audio_glitch Positive.
#[test]
fn review_dsp9_deliberate_one_beat_stop_is_not_a_glitch() {
    let fs = 44_100usize;
    let mut rng = Rng(128);
    let mut raw = Vec::new();
    let music = |i: usize, rng: &mut Rng| -> i32 {
        let t = i as f64 / fs as f64;
        let v = 0.4 * (2.0 * PI * 110.0 * t).sin()
            + 0.2 * (2.0 * PI * 1_320.0 * t).sin()
            + 0.1 * rng.uni();
        (v * 32767.0) as i32
    };
    for i in 0..fs * 3 {
        let s = music(i, &mut rng);
        raw.extend([s, s / 2 + 7]);
    }
    let gap = (0.469 * fs as f64) as usize;
    raw.extend(std::iter::repeat_n(0, gap * 2));
    for i in 0..fs * 3 {
        let s = music(i, &mut rng);
        raw.extend([s, s / 2 + 7]);
    }
    let (m, d) = run_glitch(&raw);
    assert_ne!(
        d.verdict,
        DetectorVerdict::Positive,
        "deliberate full stop flagged: dropouts={} detail={}",
        m["glitch_zero_dropouts"],
        d.detail
    );
}

/// DSP-6: LFE peaks must be included in multichannel sample peak / true peak.
#[test]
fn review_dsp6_multichannel_peak_includes_lfe() {
    let fs = 48_000usize;
    let scale = 1.0 / 8_388_608.0;
    let n = fs * 3;
    let mut inter = Vec::with_capacity(n * 6);
    let mut left = Vec::with_capacity(n);
    let mut right = Vec::with_capacity(n);
    for i in 0..n {
        let t = i as f64 / fs as f64;
        let main = (0.1 * (2.0 * PI * 1_000.0 * t).sin() * 8_388_607.0) as i32; // -20 dBFS
        let lfe = (0.989 * (2.0 * PI * 50.0 * t).sin() * 8_388_607.0) as i32; // ~-0.1 dBFS
        inter.extend([main, main, main, lfe, main, main]);
        left.push(main as f64 * scale);
        right.push(main as f64 * scale);
    }
    let mut a = DynamicsAnalyzer::new_multichannel(fs as u32, 24, 6, 0x3F);
    a.push_multichannel(&inter, scale, &left, &right);
    let mut m = BTreeMap::new();
    let mut d = Vec::new();
    a.finalize(&mut m, &mut d);
    assert!(
        m["sample_peak_dbfs"] > -1.0 && m["true_peak_dbtp"] > -1.0,
        "LFE at -0.1 dBFS ignored: sample_peak_dbfs={} true_peak_dbtp={}",
        m["sample_peak_dbfs"],
        m["true_peak_dbtp"]
    );
}

fn lavf24_header() -> FlacHeaderInfo {
    FlacHeaderInfo {
        channels: 2,
        channel_mask: 3,
        sample_rate: 44_100,
        bits_per_sample: 24,
        tags: vec![("ENCODER".into(), "Lavf60.16.100".into())],
        vendor_string: Some("Lavf60.16.100".into()),
        ..Default::default()
    }
}

fn run_spectral_lavf24(frames: usize) -> DetectionRecord {
    let fs = 44_100usize;
    let mut rng = Rng(0x1A7F);
    let intro = fs * 2;
    let sig: Vec<f64> = (0..frames)
        .map(|i| {
            if i < intro {
                // bass + quiet low-mid harmonics (active 1-8 kHz band, nothing above ~3 kHz)
                let t = i as f64 / fs as f64;
                0.5 * (2.0 * PI * 55.0 * t).sin()
                    + 0.02 * (2.0 * PI * 1_100.0 * t).sin()
                    + 0.01 * (2.0 * PI * 2_750.0 * t).sin()
            } else {
                // full-band lossless noise, quantised to 24 bits
                ((rng.uni() * 0.5) * 8_388_608.0).round() / 8_388_608.0
            }
        })
        .collect();
    let mut sa = SpectralAnalyzer::new(fs as u32, false);
    let r: Vec<f64> = sig.iter().map(|x| x * 0.9).collect();
    for (a, b) in sig.chunks(4096).zip(r.chunks(4096)) {
        sa.push_stereo(a, b);
    }
    let mut m = BTreeMap::new();
    let mut d = Vec::new();
    sa.finalize(
        &lavf24_header(),
        frames as u64,
        frames as f64 / fs as f64,
        Some(8.0),
        false,
        &mut m,
        &mut d,
    );
    find(&d, "lossy_origin").clone()
}

/// DSP-8: a lossless Lavf 24-bit FLAC whose length happens to be a multiple of 1024 and that has
/// a 2 s bass-only intro must not be hard-gated as lossy.
#[test]
fn review_dsp8_lavf24_length_coincidence_does_not_hard_gate_lossless() {
    let frames = 646 * 1024; // ~15 s, exact multiple of 1024 (and not of 1152)
    let control = run_spectral_lavf24(frames + 1);
    let lo = run_spectral_lavf24(frames);
    assert_ne!(
        lo.verdict,
        DetectorVerdict::Positive,
        "lossless Lavf24 file hard-gated (conf {}): {} ; control (+1 frame) verdict {:?}",
        lo.confidence,
        lo.detail,
        control.verdict
    );
}

/// DSP-10 (cross-platform): non-regular entries named `*.log` / `*.cue` (such as directories)
/// must be skipped by provenance inspection.
#[test]
fn review_dsp10_directory_named_log_is_ignored_by_provenance() {
    let dir = std::env::temp_dir().join(format!("review_mqd_logdir_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("rip.log")).unwrap();
    std::fs::create_dir_all(dir.join("disc.cue")).unwrap();
    let track = dir.join("01.flac");
    std::fs::write(&track, b"").unwrap();

    let rec = inspect_encoder_provenance(&track, &FlacHeaderInfo::default());
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(rec.detail["has_log_file"], false);
    assert_eq!(rec.detail["has_cue_file"], false);
}

/// DSP-10: a FIFO named `*.log` next to the track must not hang provenance inspection.
#[cfg(unix)]
#[test]
fn review_dsp10_fifo_named_log_does_not_block_provenance() {
    use std::sync::mpsc;
    use std::time::Duration;
    let dir = std::env::temp_dir().join(format!("review_mqd_fifo_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fifo = dir.join("rip.log");
    let st = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo");
    assert!(st.success());
    let track = dir.join("01.flac");
    std::fs::write(&track, b"").unwrap();

    let (tx, rx) = mpsc::channel();
    let t2 = track.clone();
    let h = std::thread::spawn(move || {
        let rec = inspect_encoder_provenance(&t2, &FlacHeaderInfo::default());
        let _ = tx.send(rec);
    });
    let res = rx.recv_timeout(Duration::from_secs(5));
    if res.is_err() {
        // Unblock the worker (open the write end, then close it -> reader sees EOF).
        let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
        let _ = h.join();
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        res.is_ok(),
        "inspect_encoder_provenance blocked > 5 s on a FIFO named rip.log"
    );
}
