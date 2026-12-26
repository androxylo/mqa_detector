// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Standalone single-executable helpers: `doctor`, `mcp config`, `mcp install`, and `licenses`.

use std::fs;
use std::path::{Path, PathBuf};

use mqa_detector_core::{CURRENT_CODE_CHECKSUM, DETECTOR_VERSION};
use mqa_detector_db::Database;
use serde_json::{Map, Value, json};

const THIRD_PARTY_LICENSES: &str = include_str!("../THIRD-PARTY-LICENSES.txt");

pub fn run_licenses() {
    print!("{THIRD_PARTY_LICENSES}");
}

/// Prefer a stable non-versioned executable path (e.g. Scoop `current`, winget `Links`, cargo bin).
fn stable_exe_path() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("mqa-detector"));
    let norm = exe.to_string_lossy().replace('\\', "/");
    if let Some(pos) = norm.to_ascii_lowercase().find("/scoop/apps/mqa-detector/") {
        let root = &norm[..pos + "/scoop/apps/mqa-detector/".len()];
        let current = PathBuf::from(format!("{root}current/mqa-detector.exe"));
        if current.is_file() {
            return current;
        }
    }
    exe
}

fn abs_path(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(p)
    }
}

fn is_exe_on_path(exe: &Path) -> bool {
    let Some(dir) = exe.parent() else {
        return false;
    };
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|p| {
        if cfg!(windows) {
            p.to_string_lossy()
                .trim_end_matches('\\')
                .eq_ignore_ascii_case(dir.to_string_lossy().trim_end_matches('\\'))
        } else {
            p == dir
        }
    })
}

fn claude_desktop_config_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let appdata = std::env::var_os("APPDATA")?;
        Some(
            PathBuf::from(appdata)
                .join("Claude")
                .join("claude_desktop_config.json"),
        )
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")?;
        Some(
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("Claude")
                .join("claude_desktop_config.json"),
        )
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let home = std::env::var_os("HOME")?;
        Some(
            PathBuf::from(home)
                .join(".config")
                .join("Claude")
                .join("claude_desktop_config.json"),
        )
    }
}

pub fn run_doctor(db_override: Option<&Path>, as_json: bool) -> Result<bool, String> {
    let (default_db, source) = Database::default_db_path_with_source();
    let (db_path, db_source) = match db_override {
        Some(p) => (abs_path(p), "--db"),
        None => (default_db, source),
    };
    let db_exists = db_path.is_file();
    let parent_writable = db_path
        .parent()
        .map(|d| {
            d.is_dir()
                && !fs::metadata(d)
                    .map(|m| m.permissions().readonly())
                    .unwrap_or(true)
        })
        .unwrap_or(false);
    let temp_fallback = db_source.starts_with("temp-fallback");
    let exe = stable_exe_path();
    let on_path = is_exe_on_path(&exe);
    let schema_status = if db_exists {
        match Database::open_readonly(&db_path)
            .and_then(|db| db.status().map_err(|e| e.to_string()))
        {
            Ok(st) => format!(
                "schema v{}, {} files ({} fresh, {} stale)",
                st.schema_version, st.total_files, st.fresh_files, st.stale_code_files
            ),
            Err(e) => format!("error opening db: {e}"),
        }
    } else {
        "not created yet (run `mqa-detector scan <folder>`)".to_string()
    };
    let claude_cfg = claude_desktop_config_path();
    let claude_configured = claude_cfg
        .as_ref()
        .and_then(|p| fs::read_to_string(p).ok())
        .is_some_and(|t| t.contains("\"mqa-detector\""));

    let ok = !temp_fallback;
    if as_json {
        let out = json!({
            "schema": "mqa-detector.doctor/1",
            "ok": ok,
            "version": env!("CARGO_PKG_VERSION"),
            "detector_version": DETECTOR_VERSION,
            "code_checksum": CURRENT_CODE_CHECKSUM,
            "db_path": db_path.display().to_string(),
            "db_source": db_source,
            "db_exists": db_exists,
            "db_parent_writable": parent_writable,
            "db_status": schema_status,
            "exe_path": exe.display().to_string(),
            "exe_on_path": on_path,
            "claude_desktop_config": claude_cfg.as_ref().map(|p| p.display().to_string()),
            "claude_desktop_configured": claude_configured,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&out).map_err(|e| format!("{e}"))?
        );
    } else {
        println!("mqa-detector doctor v{}", env!("CARGO_PKG_VERSION"));
        println!("  exe:        {} (on PATH: {on_path})", exe.display());
        println!("  db:         {} (source: {db_source})", db_path.display());
        println!("  db status:  {schema_status}");
        if temp_fallback {
            println!(
                "  [WARN] HOME/XDG_DATA_HOME not set; pass --db to avoid losing the database on reboot."
            );
        }
        if let Some(p) = claude_cfg {
            println!(
                "  claude cfg: {} (configured: {claude_configured})",
                p.display()
            );
        }
    }
    Ok(ok)
}

pub fn run_mcp_config(client: &str, db_path: &Path) -> Result<(), String> {
    let exe = stable_exe_path();
    let abs_db = abs_path(db_path);
    match client.to_ascii_lowercase().as_str() {
        "claude-code" => {
            println!(
                "claude mcp add mqa-detector -- \"{}\" mcp --db \"{}\"",
                exe.display(),
                abs_db.display()
            );
            Ok(())
        }
        "vscode" => {
            let v = json!({
                "servers": {
                    "mqa-detector": {
                        "type": "stdio",
                        "command": exe.display().to_string(),
                        "args": ["mcp", "--db", abs_db.display().to_string()]
                    }
                }
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&v).map_err(|e| format!("{e}"))?
            );
            Ok(())
        }
        "claude-desktop" | "cursor" | "generic" => {
            let v = json!({
                "mcpServers": {
                    "mqa-detector": {
                        "command": exe.display().to_string(),
                        "args": ["mcp", "--db", abs_db.display().to_string()]
                    }
                }
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&v).map_err(|e| format!("{e}"))?
            );
            Ok(())
        }
        other => Err(format!(
            "unknown --client '{other}'; expected claude-desktop, claude-code, cursor, vscode, or generic"
        )),
    }
}

pub fn run_mcp_install(client: &str, db_path: &Path, dry_run: bool) -> Result<(), String> {
    let exe = stable_exe_path();
    let abs_db = abs_path(db_path);
    if client.eq_ignore_ascii_case("claude-code") {
        println!("Run this command to register with Claude Code:");
        println!(
            "  claude mcp add mqa-detector -- \"{}\" mcp --db \"{}\"",
            exe.display(),
            abs_db.display()
        );
        return Ok(());
    }
    if !client.eq_ignore_ascii_case("claude-desktop") {
        return Err(format!(
            "automatic install supports 'claude-desktop' (for '{client}', use `mqa-detector mcp config --client {client}`)"
        ));
    }
    let cfg_path = claude_desktop_config_path()
        .ok_or_else(|| "cannot locate Claude Desktop config directory for this user".to_string())?;
    let mut root: Map<String, Value> = if cfg_path.is_file() {
        let raw = fs::read_to_string(&cfg_path)
            .map_err(|e| format!("failed to read {}: {e}", cfg_path.display()))?;
        serde_json::from_str::<Value>(&raw)
            .map_err(|e| format!("existing {} is invalid JSON: {e}", cfg_path.display()))?
            .as_object()
            .cloned()
            .ok_or_else(|| format!("existing {} root must be a JSON object", cfg_path.display()))?
    } else {
        Map::new()
    };
    let servers = root
        .entry("mcpServers".to_string())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| "existing 'mcpServers' field is not a JSON object".to_string())?;
    servers.insert(
        "mqa-detector".to_string(),
        json!({
            "command": exe.display().to_string(),
            "args": ["mcp", "--db", abs_db.display().to_string()]
        }),
    );
    let rendered =
        serde_json::to_string_pretty(&Value::Object(root)).map_err(|e| format!("{e}"))?;
    if dry_run {
        println!("Would write {}:\n{rendered}", cfg_path.display());
        return Ok(());
    }
    if let Some(parent) = cfg_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    if cfg_path.is_file() {
        let bak = cfg_path.with_extension("json.bak");
        let _ = fs::copy(&cfg_path, &bak);
    }
    let tmp = cfg_path.with_extension("json.tmp");
    fs::write(&tmp, rendered).map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, &cfg_path)
        .map_err(|e| format!("failed to update {}: {e}", cfg_path.display()))?;
    println!(
        "Updated {}. Restart Claude Desktop to load the MCP server.",
        cfg_path.display()
    );
    Ok(())
}
