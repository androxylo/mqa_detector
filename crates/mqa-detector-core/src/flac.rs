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
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use flac_codec::decode::Metadata;
use flac_codec::metadata::{Cuesheet, VorbisComment};
use flac_codec::stream::{ChannelAssignment, FrameIterator, SubframeWidth};

use crate::hash::{FlacSampleMd5Hasher, bytes_to_hex};
use crate::types::{CuesheetToc, FlacHeaderInfo};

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

/// M4: Skip one or more leading ID3v2 tag blocks (`"ID3"` + 10-byte header + syncsafe size +
/// optional 10-byte footer when flag bit `0x10` is set) before the `fLaC` stream marker.
/// Returns total bytes skipped, rewinding cleanly if the stream does not start with an ID3v2 header.
pub fn skip_id3v2_prefix<R: Read + Seek>(reader: &mut R) -> Result<u64, String> {
    let mut total_skipped = 0u64;
    for _ in 0..4 {
        let start_pos = reader
            .stream_position()
            .map_err(|e| format!("failed to query FLAC stream position: {e}"))?;
        let mut hdr = [0u8; 10];
        let mut got = 0usize;
        while got < hdr.len() {
            match reader.read(&mut hdr[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("failed to probe ID3v2 prefix: {e}")),
            }
        }
        if got < 10
            || &hdr[0..3] != b"ID3"
            || hdr[3] == 0xFF
            || hdr[4] == 0xFF
            || hdr[6..10].iter().any(|&b| b >= 0x80)
        {
            reader
                .seek(SeekFrom::Start(start_pos))
                .map_err(|e| format!("failed to rewind FLAC stream: {e}"))?;
            break;
        }
        let body_size = ((u64::from(hdr[6])) << 21)
            | ((u64::from(hdr[7])) << 14)
            | ((u64::from(hdr[8])) << 7)
            | u64::from(hdr[9]);
        let footer_size = if (hdr[5] & 0x10) != 0 { 10u64 } else { 0u64 };
        let advance = body_size.saturating_add(footer_size);
        let next_pos = start_pos.saturating_add(10).saturating_add(advance);
        reader
            .seek(SeekFrom::Start(next_pos))
            .map_err(|e| format!("failed to skip ID3v2 prefix: {e}"))?;
        total_skipped = total_skipped.saturating_add(10).saturating_add(advance);
    }
    Ok(total_skipped)
}

/// Inspect the end of `path` for benign trailing metadata/padding that is commonly appended to
/// pipe-encoded (`total_samples == 0`) FLAC streams: 128-byte ID3v1 `TAG`, APEv2 `APETAGEX`
/// tag (body + footer + optional 32-byte header), and/or trailing `0x00` padding bytes.
/// Returns candidate total trailer byte lengths (ordered most-likely first).
pub(crate) fn detect_benign_trailer_candidates(path: &Path) -> Vec<u64> {
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };
    let file_len = meta.len();
    if file_len == 0 {
        return Vec::new();
    }

    let mut end = file_len;
    let mut matched_any = false;
    let mut stripped_zeroes = false;

    for _ in 0..4 {
        let prev_end = end;

        // 1. Exact 128-byte ID3v1 tag at `end - 128`.
        if end >= 128 && file.seek(SeekFrom::Start(end - 128)).is_ok() {
            let mut hdr = [0u8; 3];
            if file.read_exact(&mut hdr).is_ok() && &hdr == b"TAG" {
                end -= 128;
                matched_any = true;
                continue;
            }
        }

        // 2. Exact 32-byte APEv2 footer (`APETAGEX`) at `end - 32`.
        if end >= 32 && file.seek(SeekFrom::Start(end - 32)).is_ok() {
            let mut footer = [0u8; 32];
            if file.read_exact(&mut footer).is_ok() && &footer[0..8] == b"APETAGEX" {
                let version = u32::from_le_bytes([footer[8], footer[9], footer[10], footer[11]]);
                let tag_size = u64::from(u32::from_le_bytes([
                    footer[12], footer[13], footer[14], footer[15],
                ]));
                let flags = u32::from_le_bytes([footer[20], footer[21], footer[22], footer[23]]);
                if (version == 1000 || version == 2000) && tag_size >= 32 {
                    let has_header = (flags & (1 << 31)) != 0;
                    let total_ape = tag_size.saturating_add(if has_header { 32 } else { 0 });
                    if total_ape <= end {
                        end -= total_ape;
                        matched_any = true;
                        continue;
                    }
                }
            }
        }

        // 3. Trailing zero padding (which may follow an internally zero-padded ID3v1 tag).
        if end > 0 {
            let probe_len = end.min(64 * 1024) as usize;
            let probe_start = end - (probe_len as u64);
            if file.seek(SeekFrom::Start(probe_start)).is_ok() {
                let mut buf = vec![0u8; probe_len];
                if file.read_exact(&mut buf).is_ok() {
                    let mut zeroes = 0usize;
                    while zeroes < buf.len() && buf[buf.len() - 1 - zeroes] == 0 {
                        zeroes += 1;
                    }
                    if zeroes > 0 {
                        let nz_pos = buf.len() - zeroes;
                        let search_lo = nz_pos.saturating_sub(128);
                        let mut id3_start = None;
                        for pos in search_lo..nz_pos {
                            if pos + 3 <= buf.len()
                                && &buf[pos..pos + 3] == b"TAG"
                                && pos + 128 <= buf.len()
                                && pos + 128 >= nz_pos
                            {
                                id3_start = Some(pos);
                                break;
                            }
                        }
                        if let Some(pos) = id3_start {
                            end = probe_start + (pos as u64);
                            matched_any = true;
                            continue;
                        }
                        end -= zeroes as u64;
                        matched_any = true;
                        stripped_zeroes = true;
                    }
                }
            }
        }

        if end == prev_end {
            break;
        }
    }

    if !matched_any || end >= file_len {
        return Vec::new();
    }
    let total = file_len - end;
    let mut cands = vec![total];
    if stripped_zeroes {
        if total > 1 {
            cands.push(total - 1);
        }
        if total > 2 {
            cands.push(total - 2);
        }
    }
    cands
}

/// Reader adapter that replays up to 10 probed non-ID3 header bytes before reading from `inner`.
pub struct PrefixReader<R: Read> {
    prefix: [u8; 10],
    pos: usize,
    len: usize,
    inner: R,
}

impl<R: Read> Read for PrefixReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos < self.len {
            let take = (self.len - self.pos).min(buf.len());
            buf[..take].copy_from_slice(&self.prefix[self.pos..self.pos + take]);
            self.pos += take;
            return Ok(take);
        }
        self.inner.read(buf)
    }
}

/// Sequentially skip up to 4 leading ID3v2 tag headers without seeking so a wrapping
/// `TeeIdentityReader` / `SharedTeeReader` hashes every byte from offset 0.
pub fn skip_id3v2_prefix_streaming<R: Read>(mut reader: R) -> Result<PrefixReader<R>, String> {
    let mut drain_buf = [0u8; 16 * 1024];
    for _ in 0..4 {
        let mut hdr = [0u8; 10];
        let mut got = 0usize;
        while got < hdr.len() {
            match reader.read(&mut hdr[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("failed to probe ID3v2 prefix: {e}")),
            }
        }
        if got < 10
            || &hdr[0..3] != b"ID3"
            || hdr[3] == 0xFF
            || hdr[4] == 0xFF
            || hdr[6..10].iter().any(|&b| b >= 0x80)
        {
            return Ok(PrefixReader {
                prefix: hdr,
                pos: 0,
                len: got,
                inner: reader,
            });
        }
        let body_size = ((u64::from(hdr[6])) << 21)
            | ((u64::from(hdr[7])) << 14)
            | ((u64::from(hdr[8])) << 7)
            | u64::from(hdr[9]);
        let footer_size = if (hdr[5] & 0x10) != 0 { 10u64 } else { 0u64 };
        let mut remaining = body_size.saturating_add(footer_size);
        while remaining > 0 {
            let want = (drain_buf.len() as u64).min(remaining) as usize;
            match reader.read(&mut drain_buf[..want]) {
                Ok(0) => {
                    return Ok(PrefixReader {
                        prefix: [0u8; 10],
                        pos: 0,
                        len: 0,
                        inner: reader,
                    });
                }
                Ok(n) => remaining -= n as u64,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("failed to skip ID3v2 prefix: {e}")),
            }
        }
    }
    Ok(PrefixReader {
        prefix: [0u8; 10],
        pos: 0,
        len: 0,
        inner: reader,
    })
}

impl FlacStreamReader<BufReader<File>> {
    /// Open a local FLAC file strictly read-only, transparently skipping any leading ID3v2 tag.
    pub fn open(path: &Path) -> Result<Self, String> {
        let mut file = File::open(path)
            .map_err(|e| format!("failed to open FLAC '{}': {e}", path.display()))?;
        skip_id3v2_prefix(&mut file)
            .map_err(|e| format!("failed to parse FLAC '{}': {e}", path.display()))?;
        Self::from_reader(BufReader::with_capacity(64 * 1024, file))
            .map_err(|e| format!("failed to parse FLAC '{}': {e}", path.display()))
    }
}

impl<R: Read + Seek> FlacStreamReader<R> {
    /// Open a seekable FLAC stream, transparently skipping any leading ID3v2 tag prefix (M4).
    pub fn from_seekable_reader(mut reader: R) -> Result<Self, String> {
        skip_id3v2_prefix(&mut reader)?;
        Self::from_reader(reader)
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

        let mut vendor_string = None;
        let mut tags = Vec::new();
        if let Some(vc) = frames.metadata().get::<VorbisComment>() {
            let trimmed_vendor = vc.vendor_string.trim();
            if !trimmed_vendor.is_empty() {
                vendor_string = Some(trimmed_vendor.to_string());
            }
            for field in &vc.fields {
                if let Some((k, v)) = field.split_once('=') {
                    tags.push((k.trim().to_ascii_uppercase(), v.to_string()));
                }
            }
        }

        let (cuesheet_pre_emphasis, cuesheet_toc) = frames
            .metadata()
            .get::<Cuesheet>()
            .map(|cs| {
                (
                    parse_cuesheet_track1_pre_emphasis(cs),
                    parse_cuesheet_toc(cs),
                )
            })
            .unwrap_or((false, None));

        let header = FlacHeaderInfo {
            channels,
            channel_mask: mask,
            sample_rate,
            bits_per_sample: bits_per_sample as u16,
            total_samples: frames.total_samples(),
            streaminfo_md5,
            vendor_string,
            tags,
            cuesheet_pre_emphasis,
            cuesheet_toc,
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

    /// Re-open a `total_samples == None` file truncated before a verified benign trailing
    /// ID3v1 / APEv2 / zero-padding region and confirm it decodes cleanly to EOF with the
    /// exact same frame count, returning the recomputed MD5 on success.
    pub(crate) fn verify_benign_trailer_at_path(
        path: &Path,
        expected_decoded_frames: u64,
    ) -> Option<(u64, Option<String>)> {
        let candidates = detect_benign_trailer_candidates(path);
        if candidates.is_empty() {
            return None;
        }
        let file_len = File::open(path).ok()?.metadata().ok()?.len();
        for trailer_len in candidates {
            if trailer_len == 0 || trailer_len >= file_len {
                continue;
            }
            let body_len = file_len - trailer_len;
            let Ok(file) = File::open(path) else {
                return None;
            };
            let limited = file.take(body_len);
            let Ok(prefixed) =
                skip_id3v2_prefix_streaming(BufReader::with_capacity(64 * 1024, limited))
            else {
                continue;
            };
            let Ok(mut reader) = FlacStreamReader::from_reader(prefixed) else {
                continue;
            };
            let mut ok = true;
            loop {
                match reader.next_frame() {
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok && reader.decoded_frames() == expected_decoded_frames {
                return Some((trailer_len, reader.computed_md5().map(str::to_string)));
            }
        }
        None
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

fn parse_cuesheet_toc(cuesheet: &Cuesheet) -> Option<CuesheetToc> {
    let is_cdda = matches!(cuesheet, Cuesheet::CDDA { .. });
    let mut track_offsets_samples = Vec::new();
    let mut lead_out_samples = 0u64;
    for track in cuesheet.tracks() {
        if track.number.is_none() {
            lead_out_samples = track.offset;
        } else if !track.non_audio {
            let index01_rel = track
                .index_points
                .iter()
                .find(|p| p.number == 1)
                .map_or(0, |p| p.offset);
            track_offsets_samples.push(track.offset.saturating_add(index01_rel));
        }
    }
    if track_offsets_samples.is_empty() && lead_out_samples == 0 {
        None
    } else {
        Some(CuesheetToc {
            is_cdda,
            track_offsets_samples,
            lead_out_samples,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn encode_test_flac_bytes(samples: &[i32]) -> Vec<u8> {
        use flac_codec::encode::{FlacSampleWriter, Options};
        let mut out = Cursor::new(Vec::new());
        let mut writer = FlacSampleWriter::new(
            &mut out,
            Options::default(),
            44_100,
            16,
            2,
            Some(samples.len() as u64),
        )
        .expect("create flac writer");
        writer.write(samples).expect("write samples");
        writer.finalize().expect("finalize flac");
        out.into_inner()
    }

    fn build_id3v2_tag(body_len: usize, with_footer: bool) -> Vec<u8> {
        let mut tag = Vec::new();
        tag.extend_from_slice(b"ID3");
        tag.push(if with_footer { 4 } else { 3 }); // version 2.4 or 2.3
        tag.push(0); // revision
        tag.push(if with_footer { 0x10 } else { 0x00 }); // flags
        // Syncsafe 28-bit size
        tag.push(((body_len >> 21) & 0x7F) as u8);
        tag.push(((body_len >> 14) & 0x7F) as u8);
        tag.push(((body_len >> 7) & 0x7F) as u8);
        tag.push((body_len & 0x7F) as u8);
        tag.extend(std::iter::repeat_n(0x5Au8, body_len));
        if with_footer {
            tag.extend_from_slice(b"3DI");
            tag.extend_from_slice(&[4, 0, 0x10, 0, 0, 0, 0]);
        }
        tag
    }

    #[test]
    fn m4_opens_flac_with_leading_id3v2_tag_and_optional_footer() {
        let samples: Vec<i32> = (0..4096)
            .flat_map(|i| {
                let s = ((i * 17) % 10_000) as i32 - 5_000;
                [s, -s]
            })
            .collect();
        let raw_flac = encode_test_flac_bytes(&samples);

        // Plain FLAC (no ID3v2 prefix)
        let mut plain_reader =
            FlacStreamReader::from_seekable_reader(Cursor::new(raw_flac.clone()))
                .expect("open plain FLAC");
        let mut decoded_plain = Vec::new();
        while let Some(frame) = plain_reader.next_frame().expect("decode plain") {
            decoded_plain.extend_from_slice(frame);
        }
        assert_eq!(decoded_plain, samples);
        let expected_md5 = plain_reader.computed_md5().unwrap().to_string();

        // ID3v2.3 prefix (no footer) + ID3v2.4 prefix (with 10-byte footer)
        for with_footer in [false, true] {
            let mut prefixed = build_id3v2_tag(180, with_footer);
            prefixed.extend_from_slice(&raw_flac);
            let mut reader = FlacStreamReader::from_seekable_reader(Cursor::new(prefixed))
                .expect("open ID3v2-prefixed FLAC");
            let mut decoded = Vec::new();
            while let Some(frame) = reader.next_frame().expect("decode prefixed") {
                decoded.extend_from_slice(frame);
            }
            assert_eq!(decoded, samples);
            assert_eq!(reader.computed_md5(), Some(expected_md5.as_str()));
        }
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;
    use crate::detectors::accuraterip::compute_disc_id;

    const CUE_PREGAPS: &str = "FILE \"disc.wav\" WAVE
  TRACK 01 AUDIO
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 00 03:00:00
    INDEX 01 03:02:00
  TRACK 03 AUDIO
    INDEX 00 06:10:30
    INDEX 01 06:12:30
";

    /// DSP-4: the AccurateRip/CDDB TOC must use INDEX 01 (track start), not INDEX 00 (pregap).
    #[test]
    fn review_dsp4_cuesheet_toc_uses_index01_not_pregap() {
        let total = 588u64 * 75 * 60 * 9; // 9 minutes
        let cs = Cuesheet::parse(total, CUE_PREGAPS).expect("parse cue");
        let toc = parse_cuesheet_toc(&cs).expect("toc");
        let f = |m: u64, s: u64, fr: u64| ((m * 60 + s) * 75 + fr) * 588;
        assert_eq!(
            toc.track_offsets_samples,
            vec![0, f(3, 2, 0), f(6, 12, 30)],
            "TOC took the INDEX 00 pregap offsets"
        );

        // Equivalent disc without pregaps (INDEX 01 at the same positions) must give the same ID.
        let no_gap = "FILE \"disc.wav\" WAVE
  TRACK 01 AUDIO
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 01 03:02:00
  TRACK 03 AUDIO
    INDEX 01 06:12:30
";
        let toc2 = parse_cuesheet_toc(&Cuesheet::parse(total, no_gap).unwrap()).unwrap();
        assert_eq!(
            compute_disc_id(&toc).map(|d| d.formatted),
            compute_disc_id(&toc2).map(|d| d.formatted),
            "AccurateRip disc id changes when pregaps are present"
        );
    }

    /// Roundtrip: CUESHEET text -> flac-codec Cuesheet -> CuesheetToc keeps lead-out and CD-DA flag
    /// and every offset stays on a 588-sample CD frame boundary.
    #[test]
    fn review_cuesheet_toc_lead_out_and_frame_alignment() {
        let total = 588u64 * 75 * 60 * 9;
        let toc = parse_cuesheet_toc(&Cuesheet::parse(total, CUE_PREGAPS).unwrap()).unwrap();
        assert!(toc.is_cdda);
        assert_eq!(toc.lead_out_samples, total);
        assert!(toc.track_offsets_samples.iter().all(|o| o % 588 == 0));
    }
}
