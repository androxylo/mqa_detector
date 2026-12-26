// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Single-pass streaming FLAC analyzer wiring together all deterministic and soft detectors,
//! integrity verification, and anti-aliased 11,025 Hz mono downsampling for Chromaprint.
//!
//! Note on multichannel (> 2 ch) streams: RFC 9639 MD5, effective bit-depth, and channel-layout
//! inspection cover all channels; stereo/dynamics/spectral metrics are measured on front L/R
//! (channels 0 & 1).

pub mod accuraterip;
pub mod bitstream;
pub mod dynamics;
pub mod glitches;
pub mod hdcd;
pub mod mqa;
pub mod provenance;
pub mod spectral;
pub mod stereo;

use std::collections::BTreeMap;
use std::f64::consts::{FRAC_1_SQRT_2, PI};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use serde_json::json;

use crate::flac::{FlacStreamReader, skip_id3v2_prefix_streaming};
use crate::hash::{SharedTeeReader, stat_file_meta_ns};
use crate::types::{DetectionRecord, DetectorVerdict, FileIdentity, TrackAnalysis};

use self::accuraterip::AccurateRipDetector;
use self::bitstream::BitstreamDetector;
use self::dynamics::DynamicsAnalyzer;
use self::glitches::GlitchDetector;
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
        let s1 = self.b1 * x - self.a1 * y + self.s2;
        let s2 = self.b2 * x - self.a2 * y;
        // M8: Flush both states together when below 1e-30 during digital silence.
        if s1.abs() < 1e-30 && s2.abs() < 1e-30 {
            self.s1 = 0.0;
            self.s2 = 0.0;
        } else {
            self.s1 = s1;
            self.s2 = s2;
        }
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
        let ratio = (input_rate.max(1) as f64) / (CHROMAPRINT_SAMPLE_RATE as f64);
        let filter_fs = input_rate.max(8_000) as f64;
        let filter_active = input_rate > CHROMAPRINT_SAMPLE_RATE;
        // 4th-order Butterworth Q values: 0.5411961 and 1.3065630
        Self {
            ratio,
            phase: 0.0,
            prev: 0.0,
            has_prev: false,
            filter_active,
            lp1: LowpassBiquad::new(filter_fs, 4_600.0, 0.541_196_1),
            lp2: LowpassBiquad::new(filter_fs, 4_600.0, 1.306_563_0),
            max_samples: CHROMAPRINT_SAMPLE_RATE as usize * CHROMAPRINT_MAX_SECONDS,
            out: Vec::with_capacity(65_536),
        }
    }

    #[inline]
    fn is_full(&self) -> bool {
        self.out.len() >= self.max_samples
    }

    fn push_mono(&mut self, mono: &[f64]) {
        if self.out.len() >= self.max_samples {
            return;
        }
        for &raw in mono {
            let mut cur = raw;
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

/// M25: Polarity-safe and multichannel-aware mono downmixer for Chromaprint fingerprinting.
/// - For 2-ch stereo, tracks both `(L + R) / 2` and `(L - R) / 2` over the first 120 s and selects
///   `(L - R) / 2` if the file is polarity-inverted (`L ≈ -R`), preventing cancellation to silence.
/// - For multichannel (`>= 3` ch), includes Front Center (weighted by `1/sqrt(2)`) and non-LFE
///   surround channels per ITU-R BS.775 / RFC 9639 channel ordering so center-heavy 5.1 mixes
///   still match their stereo counterparts.
struct ChromaprintDownmixer {
    channels: usize,
    fc_idx: Option<usize>,
    lfe_idx: Option<usize>,
    sum: MonoDownsampler11k,
    diff: Option<MonoDownsampler11k>,
    sum_energy: f64,
    diff_energy: f64,
    mono_scratch: Vec<f64>,
    diff_scratch: Vec<f64>,
}

impl ChromaprintDownmixer {
    fn new(input_rate: u32, channels: u8, channel_mask: u32) -> Self {
        let ch = usize::from(channels);
        let (fc_idx, lfe_idx) = if ch >= 3 {
            if channel_mask != 0 {
                let fc = if (channel_mask & 0x04) != 0 {
                    let idx = (channel_mask & 0x03).count_ones() as usize;
                    (idx >= 2 && idx < ch).then_some(idx)
                } else {
                    None
                };
                let lfe = if (channel_mask & 0x08) != 0 {
                    let idx = (channel_mask & 0x07).count_ones() as usize;
                    (idx >= 2 && idx < ch).then_some(idx)
                } else {
                    None
                };
                (fc, lfe)
            } else {
                // Standard RFC 9639 / FLAC channel order:
                // 3ch: L R C; 4ch: FL FR BL BR; 5ch: FL FR FC BL BR; 6+ch: FL FR FC LFE ...
                let fc = if ch == 3 || ch >= 5 { Some(2) } else { None };
                let lfe = if ch >= 6 { Some(3) } else { None };
                (fc, lfe)
            }
        } else {
            (None, None)
        };

        Self {
            channels: ch,
            fc_idx,
            lfe_idx,
            sum: MonoDownsampler11k::new(input_rate),
            diff: (ch == 2).then(|| MonoDownsampler11k::new(input_rate)),
            sum_energy: 0.0,
            diff_energy: 0.0,
            mono_scratch: Vec::with_capacity(4096),
            diff_scratch: Vec::with_capacity(if ch == 2 { 4096 } else { 0 }),
        }
    }

    fn push_frame(&mut self, interleaved: &[i32], scale: f64, left: &[f64], right: &[f64]) {
        if self.sum.is_full() {
            return;
        }
        match self.channels {
            0 => {}
            1 => {
                self.sum.push_mono(left);
            }
            2 => {
                let n = left.len().min(right.len());
                self.mono_scratch.clear();
                self.diff_scratch.clear();
                self.mono_scratch.reserve(n);
                self.diff_scratch.reserve(n);
                for i in 0..n {
                    let m = 0.5 * (left[i] + right[i]);
                    let d = 0.5 * (left[i] - right[i]);
                    self.sum_energy += m * m;
                    self.diff_energy += d * d;
                    self.mono_scratch.push(m);
                    self.diff_scratch.push(d);
                }
                self.sum.push_mono(&self.mono_scratch);
                if let Some(diff) = &mut self.diff {
                    diff.push_mono(&self.diff_scratch);
                }
            }
            ch => {
                let frame_count = interleaved.len() / ch;
                self.mono_scratch.clear();
                self.mono_scratch.reserve(frame_count);

                let surround_count = (2..ch)
                    .filter(|&i| Some(i) != self.fc_idx && Some(i) != self.lfe_idx)
                    .count();
                let mut weight_sum = 1.0_f64;
                if self.fc_idx.is_some() {
                    weight_sum += FRAC_1_SQRT_2;
                }
                if surround_count > 0 {
                    weight_sum += 0.5;
                }
                let inv_weight = 1.0 / weight_sum;
                let surround_gain = if surround_count > 0 {
                    0.5 / (surround_count as f64)
                } else {
                    0.0
                };

                for frame in interleaved.chunks_exact(ch) {
                    let mut acc = 0.5 * ((frame[0] as f64) + (frame[1] as f64));
                    if let Some(ci) = self.fc_idx {
                        acc += FRAC_1_SQRT_2 * (frame[ci] as f64);
                    }
                    if surround_count > 0 {
                        let mut sur = 0.0;
                        for (idx, &sample) in frame.iter().enumerate().skip(2) {
                            if Some(idx) != self.fc_idx && Some(idx) != self.lfe_idx {
                                sur += sample as f64;
                            }
                        }
                        acc += surround_gain * sur;
                    }
                    self.mono_scratch.push(acc * scale * inv_weight);
                }
                self.sum.push_mono(&self.mono_scratch);
            }
        }
    }

    fn finalize(self, polarity_inverted: bool) -> Vec<i16> {
        if let Some(diff) = self.diff
            && (polarity_inverted
                || (self.sum_energy < 0.25 * self.diff_energy && self.diff_energy > 1e-10))
        {
            return diff.out;
        }
        self.sum.out
    }
}

/// Analyze a FLAC file in a single streaming decode pass (strictly read-only).
pub fn analyze_flac_file(path: &Path) -> Result<TrackAnalysis, String> {
    let mut reader = FlacStreamReader::open(path)?;
    Ok(analyze_flac_reader(path, &mut reader))
}

/// Analyze a FLAC file AND compute its full-file SHA-256 + 4 KiB head hash in a single
/// sequential read pass (strictly read-only). Drains any trailing bytes after FLAC EOF so
/// `FileIdentity` matches `compute_file_identity` bit-for-bit.
pub fn analyze_flac_file_with_identity(
    path: &Path,
) -> Result<(FileIdentity, TrackAnalysis), String> {
    let (size, mtime, mtime_subsec_ns, created_at) = stat_file_meta_ns(path)?;
    let file =
        File::open(path).map_err(|e| format!("failed to open FLAC '{}': {e}", path.display()))?;
    let tee = SharedTeeReader::new(BufReader::with_capacity(64 * 1024, file));
    let analysis = {
        let prefixed = skip_id3v2_prefix_streaming(tee.clone())
            .map_err(|e| format!("failed to parse FLAC '{}': {e}", path.display()))?;
        let mut reader = FlacStreamReader::from_reader(prefixed)
            .map_err(|e| format!("failed to parse FLAC '{}': {e}", path.display()))?;
        analyze_flac_reader(path, &mut reader)
    };
    let identity = tee
        .drain_and_finalize_ns(size, mtime, mtime_subsec_ns, created_at)
        .map_err(|e| format!("failed to hash FLAC '{}': {e}", path.display()))?;
    Ok((identity, analysis))
}

fn analyze_flac_reader<R: Read>(path: &Path, reader: &mut FlacStreamReader<R>) -> TrackAnalysis {
    let header = reader.header().clone();

    let ch = usize::from(header.channels);
    let sr = header.sample_rate;
    let bps = header.bits_per_sample;
    let scale = 1.0 / ((1u64 << (bps.saturating_sub(1))) as f64);

    let mut mqa_det = MqaSignalDetector::new(sr, bps);
    let mut bitstream_det = BitstreamDetector::new(sr, bps);
    let mut stereo_det = StereoDetector::new(header.channels, header.channel_mask, sr);
    let mut dynamics_det =
        DynamicsAnalyzer::new_multichannel(sr, bps, header.channels, header.channel_mask);
    let mut spectral_det = SpectralAnalyzer::new(sr, ch == 1);
    let mut hdcd_det = BitDepthAndHdcdDetector::new(sr, bps);
    let mut glitch_det = GlitchDetector::new(sr, bps, header.channels);
    let mut ar_det = AccurateRipDetector::new(sr, bps, header.channels);
    let mut downsampler = ChromaprintDownmixer::new(sr, header.channels, header.channel_mask);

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
                        for pair in interleaved.as_chunks::<2>().0 {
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
                    ar_det.push_stereo_i32(interleaved);
                }
                hdcd_det.push(interleaved, &left_f64, &right_f64, raw_lr_slice);
                glitch_det.push_stereo(
                    &left_f64,
                    &right_f64,
                    if ch == 1 {
                        Some(interleaved)
                    } else {
                        raw_lr_slice
                    },
                );

                stereo_det.push_stereo(&left_f64, &right_f64, raw_lr_slice);
                dynamics_det.push_multichannel(interleaved, scale, &left_f64, &right_f64);
                spectral_det.push_stereo(&left_f64, &right_f64);
                downsampler.push_frame(interleaved, scale, &left_f64, &right_f64);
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
    let mut audio_md5 = reader.computed_md5().map(str::to_string);
    let mut trailing_benign_bytes: Option<u64> = None;

    // For pipe-encoded streams with unknown STREAMINFO `total_samples` (`None`), a sync error
    // after >= 1 good frame may be caused solely by benign trailing ID3v1/APEv2/zero padding.
    // Re-verify the exact file minus the detected trailer; only clear `decode_error` if every
    // preceding frame decodes cleanly to EOF with the identical frame count.
    if header.total_samples.is_none()
        && decoded_frames > 0
        && decode_error.is_some()
        && let Some((trailer_len, verified_md5)) =
            FlacStreamReader::<BufReader<File>>::verify_benign_trailer_at_path(path, decoded_frames)
    {
        decode_error = None;
        audio_md5 = verified_md5;
        trailing_benign_bytes = Some(trailer_len);
    }

    let md5_matches = match (&header.streaminfo_md5, &audio_md5) {
        (Some(expected), Some(actual)) => Some(expected.eq_ignore_ascii_case(actual)),
        _ => None,
    };

    let truncated = header
        .total_samples
        .is_some_and(|expected| expected > 0 && decoded_frames < expected);
    let length_unverifiable = header.total_samples.is_none();

    let mut metrics = BTreeMap::new();
    let mut detections = Vec::new();

    let integrity_bad = decode_error.is_some() || md5_matches == Some(false) || truncated;
    let integrity_inconclusive =
        !integrity_bad && (header.streaminfo_md5.is_none() || length_unverifiable);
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
            "length_unverifiable": length_unverifiable,
            "trailing_benign_bytes": trailing_benign_bytes,
            "expected_frames": header.total_samples,
            "decoded_frames": decoded_frames,
        }),
    ));

    // Finalize stereo FIRST so we know whether the track is dual_mono for M17 spectral guard
    // and whether polarity is inverted for M25 Chromaprint downmix selection.
    stereo_det.finalize(&header, &mut metrics, &mut detections);
    let is_dual_mono = detections
        .iter()
        .any(|d| d.detector == "dual_mono" && d.verdict == DetectorVerdict::Positive);
    let is_polarity_inverted = detections
        .iter()
        .any(|d| d.detector == "polarity_inverted" && d.verdict == DetectorVerdict::Positive);

    let effective_bits = hdcd_det.effective_bits();
    let (lra, loudness_envelope_db) = dynamics_det.finalize_with_effective_bits(
        (effective_bits > 0).then_some(effective_bits),
        &mut metrics,
        &mut detections,
    );
    let spectral_mqa_hint = spectral_det.finalize(
        &header,
        decoded_frames,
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

    glitch_det.finalize(&mut metrics, &mut detections);
    detections.push(ar_det.finalize(&header));
    detections.push(provenance::inspect_encoder_provenance(path, &header));

    // M3: When decoding stopped early due to a frame error or truncation, never grade
    // non-integrity detectors on partial audio at full confidence — downgrade them to
    // Inconclusive and scale confidence.
    if decode_error.is_some() || truncated {
        apply_partial_decode_downgrade(&mut detections, decoded_frames, header.total_samples);
    }

    TrackAnalysis {
        header,
        decoded_frames,
        duration_s,
        audio_md5,
        md5_matches,
        decode_error,
        metrics,
        detections,
        loudness_envelope_db,
        chromaprint_pcm_11025: downsampler.finalize(is_polarity_inverted),
    }
}

/// M3: Downgrade every non-integrity detector to `Inconclusive` with confidence scaled by the
/// decoded fraction whenever a FLAC stream aborts early on a frame decode error.
fn apply_partial_decode_downgrade(
    detections: &mut [DetectionRecord],
    decoded_frames: u64,
    expected_frames: Option<u64>,
) {
    let decoded_fraction = expected_frames
        .filter(|&exp| exp > 0)
        .map(|exp| (decoded_frames as f64 / exp as f64).clamp(0.0, 1.0));
    let scale = decoded_fraction.unwrap_or(0.5).clamp(0.05, 0.50);

    for det in detections.iter_mut() {
        if det.detector == "integrity_error" {
            continue;
        }
        let orig_verdict = det.verdict.as_str().to_string();
        det.verdict = DetectorVerdict::Inconclusive;
        det.confidence = (det.confidence * scale).clamp(0.05, 0.50);
        if let Some(obj) = det.detail.as_object_mut() {
            obj.insert("partial_decode".into(), json!(true));
            obj.insert("decoded_fraction".into(), json!(decoded_fraction));
            obj.insert("original_verdict".into(), json!(orig_verdict));
        } else {
            det.detail = json!({
                "partial_decode": true,
                "decoded_fraction": decoded_fraction,
                "original_verdict": orig_verdict,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m25_downmixer_preserves_polarity_inverted_stereo_and_multichannel_center() {
        let sr = 44_100u32;
        let n = sr as usize * 2;
        let scale = 1.0 / 32768.0;

        let mut left = Vec::with_capacity(n);
        let mut right_clean = Vec::with_capacity(n);
        let mut right_inv = Vec::with_capacity(n);
        for i in 0..n {
            let t = i as f64 / sr as f64;
            let l = 0.5 * (2.0 * PI * 440.0 * t).sin() + 0.25 * (2.0 * PI * 660.0 * t).sin();
            let r = 0.45 * (2.0 * PI * 440.0 * t).sin() + 0.20 * (2.0 * PI * 880.0 * t).sin();
            left.push(l);
            right_clean.push(r);
            right_inv.push(-r);
        }

        let mut dm_clean = ChromaprintDownmixer::new(sr, 2, 0x03);
        dm_clean.push_frame(&[], scale, &left, &right_clean);
        let pcm_clean = dm_clean.finalize(false);

        let mut dm_inv = ChromaprintDownmixer::new(sr, 2, 0x03);
        dm_inv.push_frame(&[], scale, &left, &right_inv);
        let pcm_inv = dm_inv.finalize(true);

        assert_eq!(pcm_clean.len(), pcm_inv.len());
        // (L - (-R))/2 == (L + R)/2, so polarity-inverted stereo matches clean stereo downmix!
        assert_eq!(pcm_clean, pcm_inv);
        let peak_inv = pcm_inv.iter().map(|&s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(
            peak_inv > 10_000,
            "polarity-inverted downmix must not cancel to silence (peak={peak_inv})"
        );

        // 5.1 multichannel stream with signal ONLY in Front Center (channel index 2):
        let mut interleaved_51 = vec![0i32; n * 6];
        for i in 0..n {
            let t = i as f64 / sr as f64;
            let center_sample = (0.7 * (2.0 * PI * 523.25 * t).sin() * 32767.0).round() as i32;
            interleaved_51[i * 6 + 2] = center_sample;
        }
        let zeros = vec![0.0; n];
        let mut dm_51 = ChromaprintDownmixer::new(sr, 6, 0x3F);
        dm_51.push_frame(&interleaved_51, scale, &zeros, &zeros);
        let pcm_51 = dm_51.finalize(false);
        let peak_51 = pcm_51.iter().map(|&s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(
            peak_51 > 5_000,
            "5.1 downmix must include Front Center channel (peak={peak_51})"
        );
    }

    #[test]
    fn m3_partial_decode_downgrades_non_integrity_detectors_and_avoids_false_lossy_deduction() {
        let mut dets = vec![
            DetectionRecord::new(
                "integrity_error",
                DetectorVerdict::Positive,
                1.0,
                json!({"decode_error": "bad CRC"}),
            ),
            DetectionRecord::new(
                "mqa_signal",
                DetectorVerdict::Negative,
                0.99,
                json!({"sync_hits": 0}),
            ),
            DetectionRecord::new("lossy_origin", DetectorVerdict::Negative, 0.90, json!({})),
            DetectionRecord::new(
                "clipping",
                DetectorVerdict::Positive,
                0.96,
                json!({"clipped_runs": 12}),
            ),
        ];
        // Only 5 s decoded out of 200 s
        apply_partial_decode_downgrade(&mut dets, 5 * 44_100, Some(200 * 44_100));

        let integ = dets
            .iter()
            .find(|d| d.detector == "integrity_error")
            .unwrap();
        assert_eq!(integ.verdict, DetectorVerdict::Positive);
        assert_eq!(integ.confidence, 1.0);

        for name in ["mqa_signal", "lossy_origin", "clipping"] {
            let rec = dets.iter().find(|d| d.detector == name).unwrap();
            assert_eq!(
                rec.verdict,
                DetectorVerdict::Inconclusive,
                "{name} should be Inconclusive"
            );
            assert!(
                rec.confidence <= 0.50,
                "{name} confidence should be scaled down"
            );
            assert_eq!(rec.detail["partial_decode"], true);
        }

        // Scoring should hard-gate on integrity_error without adding a false "lossy suspected" penalty
        let mut metrics = BTreeMap::new();
        metrics.insert("dr".into(), 12.0);
        let input = crate::scoring::ScoringInput {
            channels: 2,
            sample_rate: 44_100,
            bits_per_sample: 16,
            metrics,
            detections: dets,
        };
        let score = crate::scoring::score_track(&input, &crate::scoring::ScoringWeights::default());
        assert_eq!(score.grade, crate::types::QualityGrade::F);
        assert_eq!(score.hard_gate.as_deref(), Some("integrity_error"));
        assert!(
            !score.deductions.iter().any(|d| d.label.contains("lossy")),
            "partial-decode inconclusive lossy_origin must not emit a false lossy deduction"
        );
    }

    #[test]
    fn m8_downsampler_lowpass_flushes_subnormals_to_zero() {
        let mut lp = LowpassBiquad::new(96_000.0, 4_600.0, 0.541_196_1);
        let _ = lp.process(1.0);
        for _ in 0..100_000 {
            let y = lp.process(0.0);
            assert!(!y.is_subnormal());
            assert!(!lp.s1.is_subnormal() && !lp.s2.is_subnormal());
        }
        assert_eq!(lp.s1, 0.0);
        assert_eq!(lp.s2, 0.0);
    }

    #[test]
    fn downsampler_preserves_ratio_below_8khz() {
        // At 4,000 Hz -> 11,025 Hz, 4,000 input samples (~1 s) must produce ~11,025 output samples
        // (ratio = 4000 / 11025 ≈ 0.3628), NOT ~5,512 from clamping input_rate to 8,000.
        let mut ds = MonoDownsampler11k::new(4_000);
        let input = vec![0.25_f64; 4_000];
        ds.push_mono(&input);
        assert!(
            ds.out.len() >= 10_900 && ds.out.len() <= 11_150,
            "unexpected upsampled length for 4 kHz -> 11.025 kHz: {}",
            ds.out.len()
        );
    }

    #[test]
    fn single_pass_tee_matches_separate_hash_and_decode_plain_and_id3v2() {
        use flac_codec::encode::{FlacSampleWriter, Options};
        use std::io::Cursor;

        let samples: Vec<i32> = (0..4_096)
            .flat_map(|i| {
                let s = ((i * 31) % 12_000) - 6_000;
                [s, -s]
            })
            .collect();
        let mut cur = Cursor::new(Vec::new());
        let mut writer = FlacSampleWriter::new(
            &mut cur,
            Options::default(),
            44_100,
            16,
            2,
            Some(samples.len() as u64),
        )
        .unwrap();
        writer.write(&samples).unwrap();
        writer.finalize().unwrap();
        let raw_flac = cur.into_inner();

        let dir = std::env::temp_dir().join(format!("mqd_tee_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let plain_path = dir.join("plain.flac");
        std::fs::write(&plain_path, &raw_flac).unwrap();

        // ID3v2.3 tag prefix + trailing padding bytes to confirm drain_and_finalize hashes everything!
        let mut id3_bytes = Vec::from(&b"ID3\x03\x00\x00\x00\x00\x00\x20"[..]);
        id3_bytes.extend(std::iter::repeat_n(0x41u8, 32));
        id3_bytes.extend_from_slice(&raw_flac);
        id3_bytes.extend_from_slice(b"TRAILING_BYTES_FOR_TEE_DRAIN");
        let id3_path = dir.join("id3_prefixed.flac");
        std::fs::write(&id3_path, &id3_bytes).unwrap();

        for p in [&plain_path, &id3_path] {
            let expected_id = crate::hash::compute_file_identity(p).unwrap();
            let expected_an = analyze_flac_file(p).unwrap();
            let (tee_id, tee_an) = analyze_flac_file_with_identity(p).unwrap();
            assert_eq!(
                tee_id,
                expected_id,
                "tee identity mismatch for {}",
                p.display()
            );
            assert_eq!(tee_an.decoded_frames, expected_an.decoded_frames);
            assert_eq!(tee_an.audio_md5, expected_an.audio_md5);
            assert_eq!(tee_an.detections.len(), expected_an.detections.len());
            assert_eq!(tee_an.metrics, expected_an.metrics);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
