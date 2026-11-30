// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Single-pass streaming FLAC analyzer wiring together all deterministic and soft detectors,
//! integrity verification, and anti-aliased 11,025 Hz mono downsampling for Chromaprint.
//!
//! Note on multichannel (> 2 ch) streams: RFC 9639 MD5, effective bit-depth, and channel-layout
//! inspection cover all channels; stereo/dynamics/spectral metrics are measured on front L/R
//! (channels 0 & 1).

pub mod bitstream;
pub mod dynamics;
pub mod hdcd;
pub mod mqa;
pub mod spectral;
pub mod stereo;

use std::collections::BTreeMap;
use std::f64::consts::PI;
use std::path::Path;

use serde_json::json;

use crate::flac::FlacStreamReader;
use crate::types::{DetectionRecord, DetectorVerdict, TrackAnalysis};

use self::bitstream::BitstreamDetector;
use self::dynamics::DynamicsAnalyzer;
use self::hdcd::BitDepthAndHdcdDetector;
use self::mqa::MqaSignalDetector;
use self::spectral::SpectralAnalyzer;
use self::stereo::StereoDetector;

/// Target sample rate for Chromaprint fingerprinting (11,025 Hz mono, first 120 s).
pub const CHROMAPRINT_SAMPLE_RATE: u32 = 11_025;
const CHROMAPRINT_MAX_SECONDS: usize = 120;

#[derive(Debug, Clone, Copy)]
struct LowpassBiquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    s1: f64,
    s2: f64,
}

impl LowpassBiquad {
    fn new(fs: f64, fc: f64, q: f64) -> Self {
        let fc = fc.clamp(500.0, fs * 0.45);
        let k = (PI * fc / fs).tan();
        let a0 = 1.0 + k / q + k * k;
        Self {
            b0: (k * k) / a0,
            b1: 2.0 * (k * k) / a0,
            b2: (k * k) / a0,
            a1: 2.0 * (k * k - 1.0) / a0,
            a2: (1.0 - k / q + k * k) / a0,
            s1: 0.0,
            s2: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.s1;
        self.s1 = self.b1 * x - self.a1 * y + self.s2;
        self.s2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// Anti-aliased streaming mono downsampler to 11,025 Hz `i16` for Chromaprint (M14).
/// Applies a 4th-order Butterworth low-pass at 4,600 Hz before decimation so hi-res 96/192 kHz
/// ultrasonic energy never folds into the Chromaprint band.
struct MonoDownsampler11k {
    ratio: f64,
    phase: f64,
    prev: f64,
    has_prev: bool,
    filter_active: bool,
    lp1: LowpassBiquad,
    lp2: LowpassBiquad,
    max_samples: usize,
    out: Vec<i16>,
}

impl MonoDownsampler11k {
    fn new(input_rate: u32) -> Self {
        let fs = input_rate.max(8_000) as f64;
        let ratio = fs / (CHROMAPRINT_SAMPLE_RATE as f64);
        let filter_active = input_rate > CHROMAPRINT_SAMPLE_RATE;
        // 4th-order Butterworth Q values: 0.5411961 and 1.3065630
        Self {
            ratio,
            phase: 0.0,
            prev: 0.0,
            has_prev: false,
            filter_active,
            lp1: LowpassBiquad::new(fs, 4_600.0, 0.541_196_1),
            lp2: LowpassBiquad::new(fs, 4_600.0, 1.306_563_0),
            max_samples: CHROMAPRINT_SAMPLE_RATE as usize * CHROMAPRINT_MAX_SECONDS,
            out: Vec::with_capacity(65_536),
        }
    }

    fn push_stereo(&mut self, left: &[f64], right: &[f64]) {
        if self.out.len() >= self.max_samples {
            return;
        }
        let n = left.len().min(right.len());
        for i in 0..n {
            let mut cur = 0.5 * (left[i] + right[i]);
            if self.filter_active {
                cur = self.lp2.process(self.lp1.process(cur));
            }
            if !self.has_prev {
                self.prev = cur;
                self.has_prev = true;
                let s = (cur * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
                self.out.push(s);
                self.phase += self.ratio;
                continue;
            }
            while self.phase <= 1.0 && self.out.len() < self.max_samples {
                let interp = self.prev + (cur - self.prev) * self.phase;
                let s = (interp * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
                self.out.push(s);
                self.phase += self.ratio;
            }
            self.phase -= 1.0;
            self.prev = cur;
            if self.out.len() >= self.max_samples {
                break;
            }
        }
    }
}

/// Analyze a FLAC file in a single streaming decode pass (strictly read-only).
pub fn analyze_flac_file(path: &Path) -> Result<TrackAnalysis, String> {
    let mut reader = FlacStreamReader::open(path)?;
    let header = reader.header().clone();

    let ch = usize::from(header.channels);
    let sr = header.sample_rate;
    let bps = header.bits_per_sample;
    let scale = 1.0 / ((1u64 << (bps.saturating_sub(1))) as f64);

    let mut mqa_det = MqaSignalDetector::new(sr, bps);
    let mut bitstream_det = BitstreamDetector::new(sr, bps);
    let mut stereo_det = StereoDetector::new(header.channels, header.channel_mask, sr);
    let mut dynamics_det = DynamicsAnalyzer::new(sr, bps, ch == 1);
    let mut spectral_det = SpectralAnalyzer::new(sr, ch == 1);
    let mut hdcd_det = BitDepthAndHdcdDetector::new(sr, bps);
    let mut downsampler = MonoDownsampler11k::new(sr);

    let mut left_f64 = Vec::with_capacity(4096);
    let mut right_f64 = Vec::with_capacity(4096);
    let mut lr_raw_scratch = Vec::with_capacity(8192);
    let mut decode_error: Option<String> = None;

    loop {
        match reader.next_frame() {
            Ok(Some(interleaved)) => {
                let frame_count = interleaved.len() / ch;
                left_f64.clear();
                right_f64.clear();
                left_f64.reserve(frame_count);
                right_f64.reserve(frame_count);

                let raw_lr_slice: Option<&[i32]> = match ch {
                    1 => {
                        for &s in interleaved {
                            let v = (s as f64) * scale;
                            left_f64.push(v);
                            right_f64.push(v);
                        }
                        None
                    }
                    2 => {
                        for pair in interleaved.chunks_exact(2) {
                            left_f64.push((pair[0] as f64) * scale);
                            right_f64.push((pair[1] as f64) * scale);
                        }
                        Some(interleaved)
                    }
                    _ => {
                        lr_raw_scratch.clear();
                        lr_raw_scratch.reserve(frame_count * 2);
                        for frame in interleaved.chunks_exact(ch) {
                            lr_raw_scratch.push(frame[0]);
                            lr_raw_scratch.push(frame[1]);
                            left_f64.push((frame[0] as f64) * scale);
                            right_f64.push((frame[1] as f64) * scale);
                        }
                        Some(&lr_raw_scratch)
                    }
                };

                if ch == 2 {
                    mqa_det.push_stereo_i32(interleaved);
                    bitstream_det.push_raw_i32(interleaved);
                }
                hdcd_det.push(interleaved, &left_f64, &right_f64, raw_lr_slice);

                stereo_det.push_stereo(&left_f64, &right_f64, raw_lr_slice);
                dynamics_det.push_stereo(&left_f64, &right_f64);
                spectral_det.push_stereo(&left_f64, &right_f64);
                downsampler.push_stereo(&left_f64, &right_f64);
            }
            Ok(None) => break,
            Err(e) => {
                decode_error = Some(e);
                break;
            }
        }
    }

    let decoded_frames = reader.decoded_frames();
    let duration_s = (decoded_frames as f64) / (sr.max(1) as f64);
    let audio_md5 = reader.computed_md5().map(str::to_string);

    let md5_matches = match (&header.streaminfo_md5, &audio_md5) {
        (Some(expected), Some(actual)) => Some(expected.eq_ignore_ascii_case(actual)),
        _ => None,
    };

    let truncated = header
        .total_samples
        .is_some_and(|expected| expected > 0 && decoded_frames < expected);

    let mut metrics = BTreeMap::new();
    let mut detections = Vec::new();

    let integrity_bad = decode_error.is_some() || md5_matches == Some(false) || truncated;
    let integrity_inconclusive = !integrity_bad && header.streaminfo_md5.is_none();
    let integrity_verdict = if integrity_bad {
        DetectorVerdict::Positive
    } else if integrity_inconclusive {
        DetectorVerdict::Inconclusive
    } else {
        DetectorVerdict::Negative
    };
    detections.push(DetectionRecord::new(
        "integrity_error",
        integrity_verdict,
        if integrity_bad { 1.0 } else { 0.95 },
        json!({
            "decode_error": decode_error,
            "streaminfo_md5_unset": header.streaminfo_md5.is_none(),
            "md5_matches": md5_matches,
            "truncated": truncated,
            "expected_frames": header.total_samples,
            "decoded_frames": decoded_frames,
        }),
    ));

    // Finalize stereo FIRST so we know whether the track is dual_mono for M17 spectral guard.
    stereo_det.finalize(&header, &mut metrics, &mut detections);
    let is_dual_mono = detections
        .iter()
        .any(|d| d.detector == "dual_mono" && d.verdict == DetectorVerdict::Positive);

    let (lra, loudness_envelope_db) = dynamics_det.finalize(&mut metrics, &mut detections);
    let spectral_mqa_hint = spectral_det.finalize(
        &header,
        duration_s,
        lra,
        is_dual_mono,
        &mut metrics,
        &mut detections,
    );
    hdcd_det.finalize(&mut metrics, &mut detections);

    if ch == 2 {
        let (dts_rec, iec_rec) = bitstream_det.finalize();
        detections.push(dts_rec);
        detections.push(iec_rec);
        let (mqa_sig, mqa_tag) = mqa_det.finalize(&header, spectral_mqa_hint);
        detections.push(mqa_sig);
        detections.push(mqa_tag);
    } else {
        let (_, mqa_tag) = mqa_det.finalize(&header, false);
        detections.push(DetectionRecord::new(
            "dts_bitstream",
            DetectorVerdict::Negative,
            1.0,
            json!({ "channels": ch }),
        ));
        detections.push(DetectionRecord::new(
            "iec61937_bitstream",
            DetectorVerdict::Negative,
            1.0,
            json!({ "channels": ch }),
        ));
        detections.push(DetectionRecord::new(
            "mqa_signal",
            DetectorVerdict::Negative,
            1.0,
            json!({ "channels": ch }),
        ));
        detections.push(mqa_tag);
    }

    Ok(TrackAnalysis {
        header,
        decoded_frames,
        duration_s,
        audio_md5,
        md5_matches,
        decode_error,
        metrics,
        detections,
        loudness_envelope_db,
        chromaprint_pcm_11025: downsampler.out,
    })
}
