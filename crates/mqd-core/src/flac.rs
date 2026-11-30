// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Streaming RFC 9639 FLAC decoder supporting 1..=8 channels, raw integer PCM access,
//! CRC-8/CRC-16 frame verification, Vorbis comment extraction, Cuesheet pre-emphasis,
//! and incremental RFC 9639 §8.2 audio MD5 verification.
//!
//! Adapted from `audiophile_player`'s `SafeFlacSampleReader` (same author, GPL-3.0-or-later)
//! to avoid `flac-codec 1.3.3`'s zero-sample-partition bug and to expose full multichannel
//! raw `i32` samples directly for bit-exact MQA, DTS/IEC 61937, and HDCD inspection.

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use flac_codec::decode::Metadata;
use flac_codec::metadata::{Cuesheet, VorbisComment};
use flac_codec::stream::{ChannelAssignment, FrameIterator, SubframeWidth};

use crate::hash::{FlacSampleMd5Hasher, bytes_to_hex};
use crate::types::FlacHeaderInfo;

/// Streaming multichannel FLAC frame reader returning interleaved raw `i32` frames.
pub struct FlacStreamReader<R: Read> {
    frames: FrameIterator<R>,
    header: FlacHeaderInfo,
    md5_hasher: Option<FlacSampleMd5Hasher>,
    finalized_md5: Option<String>,
    saw_error: bool,
    decoded_frames: u64,
    ch_bufs: Vec<Vec<i64>>,
    interleaved: Vec<i32>,
}

impl FlacStreamReader<BufReader<File>> {
    /// Open a local FLAC file strictly read-only.
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = File::open(path)
            .map_err(|e| format!("failed to open FLAC '{}': {e}", path.display()))?;
        Self::from_reader(BufReader::with_capacity(64 * 1024, file))
            .map_err(|e| format!("failed to parse FLAC '{}': {e}", path.display()))
    }
}

/// Fast header-only FLAC metadata read (STREAMINFO + VorbisComment + Cuesheet) without decoding
/// any audio frames; used by the scanner's STREAMINFO MD5 retag/move fast path (M8).
pub fn read_flac_header_only(path: &Path) -> Result<FlacHeaderInfo, String> {
    let reader = FlacStreamReader::open(path)?;
    Ok(reader.header().clone())
}

impl<R: Read> FlacStreamReader<R> {
    pub fn from_reader(reader: R) -> Result<Self, String> {
        let frames = FrameIterator::new(reader).map_err(|e| format!("{e}"))?;
        let channels = frames.channel_count();
        let sample_rate = frames.sample_rate();
        let bits_per_sample = frames.bits_per_sample();

        if channels == 0 || channels > 8 {
            return Err(format!("invalid FLAC channel count: {channels}"));
        }
        if sample_rate == 0 {
            return Err("invalid FLAC sample rate: 0 Hz".to_string());
        }
        if bits_per_sample == 0 || bits_per_sample > 32 {
            return Err(format!("invalid FLAC bit depth: {bits_per_sample}"));
        }

        let mask: u32 = frames.channel_mask().into();
        let streaminfo_md5 = frames.md5().and_then(|m| {
            if m.iter().all(|&b| b == 0) {
                None
            } else {
                Some(bytes_to_hex(m))
            }
        });

        let mut tags = Vec::new();
        if let Some(vc) = frames.metadata().get::<VorbisComment>() {
            for field in &vc.fields {
                if let Some((k, v)) = field.split_once('=') {
                    tags.push((k.trim().to_ascii_uppercase(), v.to_string()));
                }
            }
        }

        let cuesheet_pre_emphasis = frames
            .metadata()
            .get::<Cuesheet>()
            .map(parse_cuesheet_track1_pre_emphasis)
            .unwrap_or(false);

        let header = FlacHeaderInfo {
            channels,
            channel_mask: mask,
            sample_rate,
            bits_per_sample: bits_per_sample as u16,
            total_samples: frames.total_samples(),
            streaminfo_md5,
            tags,
            cuesheet_pre_emphasis,
        };

        let ch_bufs = (0..usize::from(channels)).map(|_| Vec::new()).collect();
        let md5_hasher = Some(FlacSampleMd5Hasher::new(header.bits_per_sample));

        Ok(Self {
            frames,
            header,
            md5_hasher,
            finalized_md5: None,
            saw_error: false,
            decoded_frames: 0,
            ch_bufs,
            interleaved: Vec::new(),
        })
    }

    pub fn header(&self) -> &FlacHeaderInfo {
        &self.header
    }

    pub fn decoded_frames(&self) -> u64 {
        self.decoded_frames
    }

    /// Recomputed RFC 9639 §8.2 audio MD5 (available only after clean EOF with zero errors).
    pub fn computed_md5(&self) -> Option<&str> {
        self.finalized_md5.as_deref()
    }

    fn decode_subframe_i64(sf: &SubframeWidth, out: &mut Vec<i64>) {
        out.clear();
        match sf {
            SubframeWidth::Common(sub) => out.extend(sub.decode().map(i64::from)),
            SubframeWidth::Wide(sub) => out.extend(sub.decode()),
        }
    }

    /// Decode the next FLAC frame into an interleaved raw `i32` slice (`frames * channels` samples).
    /// Returns `Ok(None)` cleanly at EOF.
    pub fn next_frame(&mut self) -> Result<Option<&[i32]>, String> {
        self.interleaved.clear();

        let frame = match self.frames.next() {
            None => {
                if !self.saw_error {
                    if let Some(hasher) = self.md5_hasher.take() {
                        self.finalized_md5 = Some(hasher.finalize_hex());
                    }
                }
                return Ok(None);
            }
            Some(Ok((f, _offset))) => f,
            Some(Err(e)) => {
                self.saw_error = true;
                self.md5_hasher = None;
                return Err(format!("FLAC frame decode error: {e}"));
            }
        };

        let block_size = usize::from(u16::from(frame.header.block_size));
        let expected_ch = usize::from(self.header.channels);

        match frame.header.channel_assignment {
            ChannelAssignment::Independent(ch_count) => {
                let n_ch = usize::from(ch_count as u8);
                if n_ch != expected_ch || frame.subframes.len() != n_ch {
                    self.saw_error = true;
                    self.md5_hasher = None;
                    return Err(format!(
                        "FLAC channel count mismatch: frame has {n_ch}, header has {expected_ch}"
                    ));
                }
                for (ch_idx, sf) in frame.subframes.iter().enumerate() {
                    Self::decode_subframe_i64(sf, &mut self.ch_bufs[ch_idx]);
                    if self.ch_bufs[ch_idx].len() != block_size {
                        self.saw_error = true;
                        self.md5_hasher = None;
                        return Err("FLAC subframe length mismatch".to_string());
                    }
                }
                self.interleaved.reserve(block_size * n_ch);
                for i in 0..block_size {
                    for ch in &self.ch_bufs[..n_ch] {
                        self.interleaved.push(ch[i] as i32);
                    }
                }
            }
            ChannelAssignment::LeftSide => {
                if expected_ch != 2 || frame.subframes.len() != 2 {
                    self.saw_error = true;
                    self.md5_hasher = None;
                    return Err("FLAC LeftSide frame on non-stereo stream".to_string());
                }
                let (first, rest) = self.ch_bufs.split_at_mut(1);
                Self::decode_subframe_i64(&frame.subframes[0], &mut first[0]);
                Self::decode_subframe_i64(&frame.subframes[1], &mut rest[0]);
                if first[0].len() != block_size || rest[0].len() != block_size {
                    self.saw_error = true;
                    self.md5_hasher = None;
                    return Err("FLAC LeftSide subframe length mismatch".to_string());
                }
                self.interleaved.reserve(block_size * 2);
                for (&left, &side) in first[0].iter().zip(rest[0].iter()) {
                    let right = left - side;
                    self.interleaved.push(left as i32);
                    self.interleaved.push(right as i32);
                }
            }
            ChannelAssignment::SideRight => {
                if expected_ch != 2 || frame.subframes.len() != 2 {
                    self.saw_error = true;
                    self.md5_hasher = None;
                    return Err("FLAC SideRight frame on non-stereo stream".to_string());
                }
                let (first, rest) = self.ch_bufs.split_at_mut(1);
                Self::decode_subframe_i64(&frame.subframes[0], &mut first[0]);
                Self::decode_subframe_i64(&frame.subframes[1], &mut rest[0]);
                if first[0].len() != block_size || rest[0].len() != block_size {
                    self.saw_error = true;
                    self.md5_hasher = None;
                    return Err("FLAC SideRight subframe length mismatch".to_string());
                }
                self.interleaved.reserve(block_size * 2);
                for (&side, &right) in first[0].iter().zip(rest[0].iter()) {
                    let left = side + right;
                    self.interleaved.push(left as i32);
                    self.interleaved.push(right as i32);
                }
            }
            ChannelAssignment::MidSide => {
                if expected_ch != 2 || frame.subframes.len() != 2 {
                    self.saw_error = true;
                    self.md5_hasher = None;
                    return Err("FLAC MidSide frame on non-stereo stream".to_string());
                }
                let (first, rest) = self.ch_bufs.split_at_mut(1);
                Self::decode_subframe_i64(&frame.subframes[0], &mut first[0]);
                Self::decode_subframe_i64(&frame.subframes[1], &mut rest[0]);
                if first[0].len() != block_size || rest[0].len() != block_size {
                    self.saw_error = true;
                    self.md5_hasher = None;
                    return Err("FLAC MidSide subframe length mismatch".to_string());
                }
                self.interleaved.reserve(block_size * 2);
                for (&mid, &side) in first[0].iter().zip(rest[0].iter()) {
                    let sum = (mid << 1) + (side & 1);
                    let left = (sum + side) >> 1;
                    let right = (sum - side) >> 1;
                    self.interleaved.push(left as i32);
                    self.interleaved.push(right as i32);
                }
            }
        }

        if let Some(hasher) = &mut self.md5_hasher {
            hasher.update_raw_samples(&self.interleaved);
        }
        self.decoded_frames = self.decoded_frames.saturating_add(block_size as u64);

        Ok(Some(&self.interleaved))
    }
}

fn parse_cuesheet_track1_pre_emphasis(cuesheet: &Cuesheet) -> bool {
    for track in cuesheet.tracks() {
        if track.number.is_none() || track.non_audio {
            continue;
        }
        return track.pre_emphasis;
    }
    false
}
