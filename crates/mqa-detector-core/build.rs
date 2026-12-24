// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Build script computing a deterministic SHA-256 checksum (`MQD_CODE_CHECKSUM`) over all
//! detector/decoder source files in `crates/mqa-detector-core/src`, `crates/mqa-detector-core/Cargo.toml`,
//! and the locked codec/FFT dependency versions in the workspace `Cargo.lock` (or, for a
//! published crate, the packaged `Cargo.toml.orig` and `Cargo.lock`).

use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn skip_string_or_raw(bytes: &[u8], i: usize) -> Option<usize> {
    let n = bytes.len();
    // Byte string b"..."
    if bytes[i] == b'b' && i + 1 < n && bytes[i + 1] == b'"' {
        return Some(skip_quoted(bytes, i + 2, b'"'));
    }
    // Raw string r#"..."# or br#"..."#
    let raw_start = if bytes[i] == b'r' {
        Some(i + 1)
    } else if bytes[i] == b'b' && i + 1 < n && bytes[i + 1] == b'r' {
        Some(i + 2)
    } else {
        None
    };
    if let Some(mut j) = raw_start {
        let mut hashes = 0usize;
        while j < n && bytes[j] == b'#' {
            hashes += 1;
            j += 1;
        }
        if j < n && bytes[j] == b'"' {
            j += 1;
            while j < n {
                if bytes[j] == b'"' {
                    let mut ok = true;
                    for h in 0..hashes {
                        if j + 1 + h >= n || bytes[j + 1 + h] != b'#' {
                            ok = false;
                            break;
                        }
                    }
                    if ok {
                        return Some(j + 1 + hashes);
                    }
                }
                j += 1;
            }
            return Some(n);
        }
    }
    // Regular string "..."
    if bytes[i] == b'"' {
        return Some(skip_quoted(bytes, i + 1, b'"'));
    }
    // Char literal 'x', '\n', '\x1b', '\u{1234}' (avoid confusing lifetimes like `'a`)
    if bytes[i] == b'\'' && i + 2 < n {
        if bytes[i + 1] == b'\\' {
            let mut j = i + 2;
            while j < n && j <= i + 12 {
                if bytes[j] == b'\'' {
                    return Some(j + 1);
                }
                j += 1;
            }
        } else if bytes[i + 2] == b'\'' {
            return Some(i + 3);
        }
    }
    None
}

fn skip_quoted(bytes: &[u8], mut j: usize, delim: u8) -> usize {
    let n = bytes.len();
    while j < n {
        if bytes[j] == b'\\' {
            j = (j + 2).min(n);
            continue;
        }
        if bytes[j] == delim {
            return j + 1;
        }
        j += 1;
    }
    n
}

fn skip_block_comment(bytes: &[u8], mut j: usize) -> usize {
    let n = bytes.len();
    let mut depth = 1usize;
    while j < n && depth > 0 {
        if j + 1 < n && bytes[j] == b'/' && bytes[j + 1] == b'*' {
            depth += 1;
            j += 2;
        } else if j + 1 < n && bytes[j] == b'*' && bytes[j + 1] == b'/' {
            depth -= 1;
            j += 2;
        } else {
            j += 1;
        }
    }
    j
}

fn match_cfg_test_attr(bytes: &[u8], i: usize) -> Option<usize> {
    let n = bytes.len();
    if i + 1 >= n || bytes[i] != b'#' {
        return None;
    }
    let mut j = i + 1;
    while j < n && bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    if j >= n || bytes[j] != b'[' {
        return None;
    }
    j += 1;
    let start_inner = j;
    let mut depth = 1usize;
    while j < n && depth > 0 {
        match bytes[j] {
            b'[' => depth += 1,
            b']' => depth -= 1,
            _ => {}
        }
        j += 1;
    }
    if depth != 0 {
        return None;
    }
    let inner = std::str::from_utf8(&bytes[start_inner..j - 1]).ok()?;
    let compact: String = inner.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if compact == "cfg(test)" {
        Some(j)
    } else {
        None
    }
}

fn skip_cfg_test_item(bytes: &[u8], mut j: usize) -> usize {
    let n = bytes.len();
    // Advance past optional chained attributes, whitespace, and comments until `{` or `;`.
    while j < n {
        if bytes[j].is_ascii_whitespace() {
            j += 1;
        } else if j + 1 < n && bytes[j] == b'/' && bytes[j + 1] == b'/' {
            while j < n && bytes[j] != b'\n' {
                j += 1;
            }
        } else if j + 1 < n && bytes[j] == b'/' && bytes[j + 1] == b'*' {
            j = skip_block_comment(bytes, j + 2);
        } else if bytes[j] == b'#' && j + 1 < n && bytes[j + 1] == b'[' {
            j += 2;
            let mut bdepth = 1usize;
            while j < n && bdepth > 0 {
                if let Some(end) = skip_string_or_raw(bytes, j) {
                    j = end;
                    continue;
                }
                match bytes[j] {
                    b'[' => bdepth += 1,
                    b']' => bdepth -= 1,
                    _ => {}
                }
                j += 1;
            }
        } else if bytes[j] == b';' {
            return j + 1;
        } else if bytes[j] == b'{' {
            j += 1;
            let mut brace_depth = 1usize;
            while j < n && brace_depth > 0 {
                if let Some(end) = skip_string_or_raw(bytes, j) {
                    j = end;
                    continue;
                }
                if j + 1 < n && bytes[j] == b'/' && bytes[j + 1] == b'/' {
                    while j < n && bytes[j] != b'\n' {
                        j += 1;
                    }
                    continue;
                }
                if j + 1 < n && bytes[j] == b'/' && bytes[j + 1] == b'*' {
                    j = skip_block_comment(bytes, j + 2);
                    continue;
                }
                match bytes[j] {
                    b'{' => brace_depth += 1,
                    b'}' => brace_depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            return j;
        } else if let Some(end) = skip_string_or_raw(bytes, j) {
            j = end;
        } else {
            j += 1;
        }
    }
    n
}

/// Strip `//` line comments, nested `/* ... */` block comments, `#[cfg(test)]` items, and
/// empty/whitespace-only lines before hashing so test-only or comment-only edits do not
/// needlessly invalidate scanned database rows.
fn strip_comments_and_tests(src: &str) -> String {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut out = Vec::with_capacity(n);
    let mut i = 0usize;

    while i < n {
        if let Some(end) = skip_string_or_raw(bytes, i) {
            out.extend_from_slice(&bytes[i..end]);
            i = end;
            continue;
        }
        if i + 1 < n && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < n && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i = skip_block_comment(bytes, i + 2);
            out.push(b' ');
            continue;
        }
        if let Some(attr_end) = match_cfg_test_attr(bytes, i) {
            i = skip_cfg_test_item(bytes, attr_end);
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }

    let text = String::from_utf8_lossy(&out);
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn update_normalized(hasher: &mut Sha256, bytes: &[u8]) {
    for &b in bytes {
        if b != b'\r' {
            hasher.update([b]);
        }
    }
}

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let src_dir = manifest_dir.join("src");
    // Published crates (crates.io / `cargo install`) carry their own `Cargo.lock` (cargo >= 1.84
    // packages it for every crate) and the original manifest as `Cargo.toml.orig` (`Cargo.toml` is
    // rewritten by `cargo package`). Prefer those so a crates.io build of a given commit yields the
    // SAME checksum as a git-checkout build and does not needlessly purge scanned records.
    let packaged_lock = manifest_dir.join("Cargo.lock");
    let workspace_lock = if packaged_lock.is_file() {
        packaged_lock
    } else {
        manifest_dir.join("..").join("..").join("Cargo.lock")
    };
    let manifest_orig = manifest_dir.join("Cargo.toml.orig");
    let manifest_file = if manifest_orig.is_file() {
        manifest_orig
    } else {
        manifest_dir.join("Cargo.toml")
    };

    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=Cargo.toml");
    if workspace_lock.exists() {
        println!("cargo:rerun-if-changed={}", workspace_lock.display());
    }

    let mut files = Vec::new();
    collect_rs_files(&src_dir, &mut files);
    files.sort();

    let mut hasher = Sha256::new();
    if let Ok(cargo_toml) = fs::read(&manifest_file) {
        hasher.update(b"Cargo.toml\0");
        update_normalized(&mut hasher, &cargo_toml);
        hasher.update(b"\0");
    }

    // Hash locked versions of core DSP/codec dependencies so upgrading flac-codec/realfft
    // also invalidates stale database records automatically.
    if let Ok(lock_txt) = fs::read_to_string(&workspace_lock) {
        hasher.update(b"deps\0");
        for block in lock_txt.split("[[package]]") {
            let mut name = "";
            let mut ver = "";
            for line in block.lines() {
                let t = line.trim();
                if let Some(n) = t.strip_prefix("name = ") {
                    name = n.trim_matches('"');
                } else if let Some(v) = t.strip_prefix("version = ") {
                    ver = v.trim_matches('"');
                }
            }
            if matches!(name, "flac-codec" | "realfft" | "rustfft") {
                hasher.update(name.as_bytes());
                hasher.update(b"=");
                hasher.update(ver.as_bytes());
                hasher.update(b"\0");
            }
        }
    }

    for path in &files {
        println!("cargo:rerun-if-changed={}", path.display());
        let rel = path
            .strip_prefix(&manifest_dir)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        if let Ok(src) = fs::read_to_string(path) {
            let stripped = strip_comments_and_tests(&src);
            hasher.update(stripped.as_bytes());
            hasher.update(b"\0");
        }
    }

    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }

    println!("cargo:rustc-env=MQD_CODE_CHECKSUM={hex}");
}
