// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Build script computing a deterministic SHA-256 checksum (`MQD_CODE_CHECKSUM`) over all
//! detector/decoder source files in `crates/mqd-core/src`, `crates/mqd-core/Cargo.toml`,
//! and the locked codec/FFT dependency versions in the workspace `Cargo.lock`.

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
    let workspace_lock = manifest_dir.join("..").join("..").join("Cargo.lock");

    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=Cargo.toml");
    if workspace_lock.exists() {
        println!("cargo:rerun-if-changed={}", workspace_lock.display());
    }

    let mut files = Vec::new();
    collect_rs_files(&src_dir, &mut files);
    files.sort();

    let mut hasher = Sha256::new();
    if let Ok(cargo_toml) = fs::read(manifest_dir.join("Cargo.toml")) {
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
        if let Ok(bytes) = fs::read(path) {
            update_normalized(&mut hasher, &bytes);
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
