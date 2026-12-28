// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

#[test]
fn bare_invocation_prints_help_and_exits_zero() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_mqa-detector"))
        .output()
        .expect("spawn");
    assert!(out.status.success(), "exit status {:?}", out.status);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Usage:"),
        "expected Usage: in stdout, got:\n{stdout}"
    );
}
