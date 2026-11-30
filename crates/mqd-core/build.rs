// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Build script that computes a deterministic SHA-256 checksum over all Rust source files
//! in `crates/mqd-core/src` (plus `Cargo.toml`).
//!
//! This checksum (`MQD_CODE_CHECKSUM`) is stored on every analyzed track row in SQLite so
//! that ANY change to detector math, thresholds, or decoding automatically marks previous
//! records as stale and triggers purging on the next scan or `purge` command.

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

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let src_dir = manifest_dir.join("src");

    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=Cargo.toml");

    let mut files = Vec::new();
    collect_rs_files(&src_dir, &mut files);
    files.sort();

    let mut hasher = Sha256::new();
    if let Ok(cargo_toml) = fs::read(manifest_dir.join("Cargo.toml")) {
        hasher.update(b"Cargo.toml\0");
        hasher.update(&cargo_toml);
        hasher.update(b"\0");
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
        if let Ok(bytes) = fs::read(path) {
            // Normalize CRLF -> LF so Windows and Unix builds produce identical code checksums.
            let normalized: Vec<u8> = bytes.into_iter().filter(|&b| b != b'\r').collect();
            hasher.update(&normalized);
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
