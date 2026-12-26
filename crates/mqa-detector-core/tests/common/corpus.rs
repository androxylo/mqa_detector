// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Opt-in real-audio corpus harness (`MQD_TEST_CORPUS`).
//!
//! Never fails when `MQD_TEST_CORPUS` is unset. Supports relative paths resolved
//! against the workspace root (`CARGO_MANIFEST_DIR/../..`), rejects UNC network
//! roots, uses deterministic SplitMix64 album-diverse sampling, enforces a
//! wall-clock budget, and prints reproducible seed notices directly to stderr.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static SERIAL: Mutex<()> = Mutex::new(());

pub struct Corpus {
    pub root: PathBuf,
    pub files: Vec<PathBuf>,
    pub seed: u64,
    deadline: Instant,
    pub manifest: Vec<(String, String)>,
    _guard: std::sync::MutexGuard<'static, ()>,
}

/// Write directly to stderr so skip/seed notices remain visible under `cargo test`.
pub fn note(msg: &str) {
    let _ = writeln!(std::io::stderr(), "{msg}");
}

fn env_u64(k: &str, default: u64) -> u64 {
    std::env::var(k)
        .ok()
        .and_then(|v| {
            let v = v.trim();
            v.strip_prefix("0x")
                .or_else(|| v.strip_prefix("0X"))
                .map_or_else(|| v.parse().ok(), |h| u64::from_str_radix(h, 16).ok())
        })
        .unwrap_or(default)
}

fn is_unc_path(p: &Path) -> bool {
    let s = p.to_string_lossy();
    s.starts_with(r"\\") || s.starts_with("//")
}

struct SplitMix64(u64);
impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

fn walk(dir: &Path, exts: &[&str], max_bytes: u64, out: &mut Vec<PathBuf>, cap: usize) {
    if out.len() >= cap {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        if out.len() >= cap {
            break;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        let Ok(ft) = e.file_type() else {
            continue;
        };
        if ft.is_symlink()
            || name.starts_with('.')
            || name == "target"
            || name.eq_ignore_ascii_case("$RECYCLE.BIN")
            || name.eq_ignore_ascii_case("System Volume Information")
        {
            continue;
        }
        let p = e.path();
        if ft.is_dir() {
            walk(&p, exts, max_bytes, out, cap);
        } else if ft.is_file() {
            let ext_ok = p
                .extension()
                .and_then(|x| x.to_str())
                .is_some_and(|x| exts.iter().any(|w| x.eq_ignore_ascii_case(w)));
            if ext_ok && e.metadata().is_ok_and(|m| m.len() <= max_bytes) {
                out.push(p);
            }
        }
    }
}

fn load_manifest() -> Vec<(String, String)> {
    let Some(p) = std::env::var_os("MQD_TEST_MANIFEST").filter(|v| !v.is_empty()) else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(p) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                return None;
            }
            let (label, rel) = t.split_once('\t')?;
            Some((
                label.trim().to_ascii_lowercase(),
                rel.trim().replace('\\', "/"),
            ))
        })
        .collect()
}

/// Open the opt-in real-audio corpus, or print a skip message and return `None` when unset.
pub fn open(test: &str, exts: &[&str]) -> Option<Corpus> {
    let raw = std::env::var_os("MQD_TEST_CORPUS").filter(|v| !v.is_empty());
    let Some(raw_val) = raw else {
        if std::env::var_os("MQD_TEST_REQUIRE_CORPUS")
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        {
            panic!("{test}: MQD_TEST_CORPUS not set");
        }
        note(&format!(
            "{test}: skipped: MQD_TEST_CORPUS not set (real-audio tests are local-only)"
        ));
        return None;
    };

    let p = PathBuf::from(&raw_val);
    assert!(
        !is_unc_path(&p),
        "{test}: refusing UNC/network MQD_TEST_CORPUS root '{}'",
        p.display()
    );
    let root_opt = if p.is_dir() {
        Some(p.clone())
    } else if p.is_relative() {
        let ws = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join(&p);
        if ws.is_dir() { Some(ws) } else { None }
    } else {
        None
    };

    let Some(root) = root_opt else {
        if std::env::var_os("MQD_TEST_REQUIRE_CORPUS")
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        {
            panic!(
                "{test}: MQD_TEST_CORPUS is set but not a directory: '{}'",
                p.display()
            );
        }
        note(&format!(
            "{test}: skipped: MQD_TEST_CORPUS is set but not a directory: '{}'",
            p.display()
        ));
        return None;
    };

    let guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let default_seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x4D51_4431);
    let seed = env_u64("MQD_TEST_SEED", default_seed);
    let max_n = (env_u64("MQD_TEST_MAX_FILES", 6) as usize).max(1);
    let max_bytes = env_u64("MQD_TEST_MAX_FILE_MB", 200) << 20;

    let mut all = Vec::new();
    walk(&root, exts, max_bytes, &mut all, 200_000);
    all.sort();
    if all.is_empty() {
        note(&format!(
            "{test}: skipped: no matching files under MQD_TEST_CORPUS"
        ));
        return None;
    }

    let mut rng = SplitMix64(seed);
    let prefix = all.len().min(max_n.saturating_mul(4));
    for i in 0..prefix {
        let j = i + (rng.next() % (all.len() - i) as u64) as usize;
        all.swap(i, j);
    }

    let mut seen_dirs = BTreeSet::new();
    let mut files: Vec<PathBuf> = Vec::with_capacity(max_n.min(all.len()));
    for p in &all[..prefix] {
        if files.len() >= max_n {
            break;
        }
        let parent = p.parent().map(Path::to_path_buf);
        if seen_dirs.insert(parent) {
            files.push(p.clone());
        }
    }
    if files.len() < max_n {
        for p in &all[..prefix] {
            if files.len() >= max_n {
                break;
            }
            if !files.contains(p) {
                files.push(p.clone());
            }
        }
    }

    note(&format!(
        "{test}: corpus seed=0x{seed:016x} files={}/{} (repro: MQD_TEST_SEED=0x{seed:016x})",
        files.len(),
        all.len()
    ));

    let manifest = load_manifest();
    let budget = Duration::from_secs(env_u64("MQD_TEST_BUDGET_SECS", 60));
    Some(Corpus {
        root,
        files,
        seed,
        deadline: Instant::now() + budget,
        manifest,
        _guard: guard,
    })
}

impl Corpus {
    pub fn rel(&self, p: &Path) -> String {
        p.strip_prefix(&self.root)
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/")
    }

    pub fn each(&self, test: &str, mut f: impl FnMut(&Path, &str)) {
        for (done, p) in self.files.iter().enumerate() {
            if Instant::now() >= self.deadline {
                note(&format!("{test}: budget reached after {done} file(s)"));
                break;
            }
            let rel = self.rel(p);
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(p, &rel)));
            if let Err(e) = r {
                let msg = e
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_string()))
                    .unwrap_or_else(|| "unknown panic".to_string());
                std::panic::resume_unwind(Box::new(format!(
                    "{test}: file '{rel}' failed (seed=0x{:016x}): {msg}",
                    self.seed
                )));
            }
        }
    }

    pub fn label(&self, rel: &str) -> Option<&str> {
        self.manifest
            .iter()
            .find(|(_, r)| r == rel)
            .map(|(l, _)| l.as_str())
    }
}
