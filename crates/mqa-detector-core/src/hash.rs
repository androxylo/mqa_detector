// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! File checksums (SHA-256, 4 KiB FNV-1a 128 head hash) and streaming RFC 9639 §8.2
//! FLAC unencoded PCM sample MD5 verification.

use std::cell::RefCell;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;
use std::rc::Rc;
use std::time::UNIX_EPOCH;

use sha2::{Digest, Sha256};

use crate::types::FileIdentity;

/// Compute lowercase hex string for an arbitrary byte slice.
pub fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

/// FNV-1a 128-bit hash of a byte slice (32 lowercase hex chars).
pub fn fnv1a_128_hex(data: &[u8]) -> String {
    const OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut h = OFFSET_BASIS;
    for &b in data {
        h ^= u128::from(b);
        h = h.wrapping_mul(PRIME);
    }
    format!("{h:032x}")
}

/// Read file metadata `(size, mtime_secs, mtime_subsec_ns, created_at_secs)` without opening file contents.
pub fn stat_file_meta_ns(path: &Path) -> Result<(u64, i64, u32, Option<i64>), String> {
    let meta =
        std::fs::metadata(path).map_err(|e| format!("failed to stat '{}': {e}", path.display()))?;
    let size = meta.len();
    let (mtime, mtime_subsec_ns) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| (d.as_secs() as i64, d.subsec_nanos()))
        .unwrap_or((0, 0));
    let created_at = meta
        .created()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64);
    Ok((size, mtime, mtime_subsec_ns, created_at))
}

/// Read file metadata `(size, mtime_secs, created_at_secs)` without opening file contents.
pub fn stat_file_meta(path: &Path) -> Result<(u64, i64, Option<i64>), String> {
    let (size, mtime, _ns, created_at) = stat_file_meta_ns(path)?;
    Ok((size, mtime, created_at))
}

struct TeeState<R> {
    inner: R,
    sha: Sha256,
    head: Vec<u8>,
}

impl<R: Read> TeeState<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            sha: Sha256::new(),
            head: Vec::with_capacity(4096),
        }
    }

    fn read_and_hash(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            if self.head.len() < 4096 {
                let take = (4096 - self.head.len()).min(n);
                self.head.extend_from_slice(&buf[..take]);
            }
            self.sha.update(&buf[..n]);
        }
        Ok(n)
    }

    fn drain_and_finalize(
        mut self,
        size: u64,
        mtime: i64,
        mtime_subsec_ns: u32,
        created_at: Option<i64>,
    ) -> Result<FileIdentity, String> {
        let mut buf = [0u8; 64 * 1024];
        loop {
            match self.read_and_hash(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("failed to drain file for SHA-256: {e}")),
            }
        }
        Ok(FileIdentity {
            size,
            mtime,
            mtime_subsec_ns,
            created_at,
            file_sha256: bytes_to_hex(&self.sha.finalize()),
            head_hash: fnv1a_128_hex(&self.head),
        })
    }
}

/// Reader wrapper that tees every read byte into a SHA-256 digest and 4 KiB head hash so
/// decoding and file identity hashing share a single sequential pass over disk/NAS.
pub struct TeeIdentityReader<R: Read>(TeeState<R>);

impl<R: Read> TeeIdentityReader<R> {
    pub fn new(inner: R) -> Self {
        Self(TeeState::new(inner))
    }

    pub fn into_inner(self) -> R {
        self.0.inner
    }

    pub fn drain_and_finalize(
        self,
        size: u64,
        mtime: i64,
        created_at: Option<i64>,
    ) -> Result<FileIdentity, String> {
        self.0.drain_and_finalize(size, mtime, 0, created_at)
    }

    pub fn drain_and_finalize_ns(
        self,
        size: u64,
        mtime: i64,
        mtime_subsec_ns: u32,
        created_at: Option<i64>,
    ) -> Result<FileIdentity, String> {
        self.0
            .drain_and_finalize(size, mtime, mtime_subsec_ns, created_at)
    }
}

impl<R: Read> Read for TeeIdentityReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read_and_hash(buf)
    }
}

/// Cloneable single-threaded tee handle allowing `drain_and_finalize` after a decoder that
/// takes ownership of its `Read` stream (such as `flac_codec::stream::FrameIterator`) drops.
pub struct SharedTeeReader<R: Read>(Rc<RefCell<TeeState<R>>>);

impl<R: Read> Clone for SharedTeeReader<R> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<R: Read> SharedTeeReader<R> {
    pub fn new(inner: R) -> Self {
        Self(Rc::new(RefCell::new(TeeState::new(inner))))
    }

    pub fn drain_and_finalize(
        self,
        size: u64,
        mtime: i64,
        created_at: Option<i64>,
    ) -> Result<FileIdentity, String> {
        self.drain_and_finalize_ns(size, mtime, 0, created_at)
    }

    pub fn drain_and_finalize_ns(
        self,
        size: u64,
        mtime: i64,
        mtime_subsec_ns: u32,
        created_at: Option<i64>,
    ) -> Result<FileIdentity, String> {
        let cell = Rc::try_unwrap(self.0)
            .map_err(|_| "internal error: shared tee reader still in use".to_string())?;
        cell.into_inner()
            .drain_and_finalize(size, mtime, mtime_subsec_ns, created_at)
    }
}

impl<R: Read> Read for SharedTeeReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().read_and_hash(buf)
    }
}

/// Compute `size`, `mtime`, `mtime_subsec_ns`, `created_at` (OS birthtime), full-file `file_sha256`, and 4 KiB `head_hash` in a single sequential read.
pub fn compute_file_identity(path: &Path) -> Result<FileIdentity, String> {
    let (size, mtime, mtime_subsec_ns, created_at) = stat_file_meta_ns(path)?;
    let file = File::open(path).map_err(|e| format!("failed to open '{}': {e}", path.display()))?;
    let tee = TeeIdentityReader::new(BufReader::with_capacity(64 * 1024, file));
    tee.drain_and_finalize_ns(size, mtime, mtime_subsec_ns, created_at)
        .map_err(|e| format!("failed to read '{}': {e}", path.display()))
}

/// Fast stat-only `(size, mtime_secs, mtime_subsec_ns)` lookup used for incremental scan skip checks before hashing.
pub fn stat_size_mtime_ns(path: &Path) -> Result<(u64, i64, u32), String> {
    let meta =
        std::fs::metadata(path).map_err(|e| format!("failed to stat '{}': {e}", path.display()))?;
    let size = meta.len();
    let (mtime, mtime_subsec_ns) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| (d.as_secs() as i64, d.subsec_nanos()))
        .unwrap_or((0, 0));
    Ok((size, mtime, mtime_subsec_ns))
}

/// Fast stat-only `(size, mtime)` lookup used for incremental scan skip checks before hashing.
pub fn stat_size_mtime(path: &Path) -> Result<(u64, i64), String> {
    let (size, mtime, _ns) = stat_size_mtime_ns(path)?;
    Ok((size, mtime))
}

/// Incremental RFC 1321 MD5 hasher (clean-room safe Rust, zero external crypto crates).
#[derive(Debug, Clone)]
pub struct Md5Hasher {
    state: [u32; 4],
    total_bytes: u64,
    buf: [u8; 64],
    buf_len: usize,
}

impl Default for Md5Hasher {
    fn default() -> Self {
        Self::new()
    }
}

const MD5_S: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
    14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15,
    21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

const MD5_K: [u32; 64] = [
    0xd76a_a478,
    0xe8c7_b756,
    0x2420_70db,
    0xc1bd_ceee,
    0xf57c_0faf,
    0x4787_c62a,
    0xa830_4613,
    0xfd46_9501,
    0x6980_98d8,
    0x8b44_f7af,
    0xffff_5bb1,
    0x895c_d7be,
    0x6b90_1122,
    0xfd98_7193,
    0xa679_438e,
    0x49b4_0821,
    0xf61e_2562,
    0xc040_b340,
    0x265e_5a51,
    0xe9b6_c7aa,
    0xd62f_105d,
    0x0244_1453,
    0xd8a1_e681,
    0xe7d3_fbc8,
    0x21e1_cde6,
    0xc337_07d6,
    0xf4d5_0d87,
    0x455a_14ed,
    0xa9e3_e905,
    0xfcef_a3f8,
    0x676f_02d9,
    0x8d2a_4c8a,
    0xfffa_3942,
    0x8771_f681,
    0x6d9d_6122,
    0xfde5_380c,
    0xa4be_ea44,
    0x4bde_cfa9,
    0xf6bb_4b60,
    0xbebf_bc70,
    0x289b_7ec6,
    0xeaa1_27fa,
    0xd4ef_3085,
    0x0488_1d05,
    0xd9d4_d039,
    0xe6db_99e5,
    0x1fa2_7cf8,
    0xc4ac_5665,
    0xf429_2244,
    0x432a_ff97,
    0xab94_23a7,
    0xfc93_a039,
    0x655b_59c3,
    0x8f0c_cc92,
    0xffef_f47d,
    0x8584_5dd1,
    0x6fa8_7e4f,
    0xfe2c_e6e0,
    0xa301_4314,
    0x4e08_11a1,
    0xf753_7e82,
    0xbd3a_f235,
    0x2ad7_d2bb,
    0xeb86_d391,
];

impl Md5Hasher {
    pub fn new() -> Self {
        Self {
            state: [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476],
            total_bytes: 0,
            buf: [0u8; 64],
            buf_len: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);

        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }

        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }

        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 16] {
        let total_bits = self.total_bytes.wrapping_mul(8);
        self.update(&[0x80]);
        let pad_zeros = if self.buf_len <= 56 {
            56 - self.buf_len
        } else {
            120 - self.buf_len
        };
        let zeros = [0u8; 64];
        let mut rem = pad_zeros;
        while rem > 0 {
            let step = rem.min(64);
            self.update(&zeros[..step]);
            rem -= step;
        }
        self.update(&total_bits.to_le_bytes());

        let mut out = [0u8; 16];
        for (i, &w) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    #[inline]
    fn compress(&mut self, block: &[u8; 64]) {
        let mut m = [0u32; 16];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            m[i] = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }

        let [mut a, mut b, mut c, mut d] = self.state;
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) & 15),
                32..=47 => (b ^ c ^ d, (3 * i + 5) & 15),
                _ => (c ^ (b | (!d)), (7 * i) & 15),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(MD5_K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(MD5_S[i]));
            a = temp;
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
    }
}

/// Streaming RFC 9639 §8.2 FLAC audio MD5 verifier over raw interleaved integer samples
/// (original channel count, sign-extended to `ceil(bits_per_sample / 8)` little-endian bytes).
#[derive(Debug, Clone)]
pub struct FlacSampleMd5Hasher {
    hasher: Md5Hasher,
    bytes_per_sample: usize,
    scratch: Vec<u8>,
}

impl FlacSampleMd5Hasher {
    pub fn new(bits_per_sample: u16) -> Self {
        let bps = usize::from(bits_per_sample.clamp(1, 32)).div_ceil(8);
        Self {
            hasher: Md5Hasher::new(),
            bytes_per_sample: bps,
            scratch: Vec::with_capacity(4096),
        }
    }

    pub fn update_raw_samples(&mut self, interleaved: &[i32]) {
        let bps = self.bytes_per_sample;
        self.scratch.clear();
        self.scratch.reserve(interleaved.len().saturating_mul(bps));
        match bps {
            1 => {
                for &s in interleaved {
                    self.scratch.push(s as u8);
                }
            }
            2 => {
                for &s in interleaved {
                    self.scratch.extend_from_slice(&(s as i16).to_le_bytes());
                }
            }
            3 => {
                for &s in interleaved {
                    let le = s.to_le_bytes();
                    self.scratch.extend_from_slice(&le[0..3]);
                }
            }
            _ => {
                for &s in interleaved {
                    self.scratch.extend_from_slice(&s.to_le_bytes());
                }
            }
        }
        self.hasher.update(&self.scratch);
    }

    pub fn finalize_hex(self) -> String {
        bytes_to_hex(&self.hasher.finalize())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc1321_md5_vectors() {
        let vectors = [
            ("", "d41d8cd98f00b204e9800998ecf8427e"),
            ("abc", "900150983cd24fb0d6963f7d28e17f72"),
            (
                "abcdefghijklmnopqrstuvwxyz",
                "c3fcd3d76192e4007dfb496cca67e13b",
            ),
        ];
        for (input, expected) in vectors {
            let mut h = Md5Hasher::new();
            for chunk in input.as_bytes().chunks(5) {
                h.update(chunk);
            }
            assert_eq!(bytes_to_hex(&h.finalize()), expected);
        }
    }

    #[test]
    fn file_identity_computes_sha256_and_head_hash() {
        let p = std::env::temp_dir().join(format!("mqd_hash_test_{}.bin", std::process::id()));
        std::fs::write(&p, b"hello flac world").unwrap();
        let id = compute_file_identity(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        assert_eq!(id.size, 16);
        assert_eq!(id.file_sha256.len(), 64);
        assert_eq!(id.head_hash.len(), 32);
    }
}
