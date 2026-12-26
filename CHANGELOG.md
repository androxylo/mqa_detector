# Changelog

All notable changes to this project are documented here (Keep a Changelog format).

## [Unreleased]

### Added
- Standalone helpers: `doctor [--json]`, `mcp config [--client ...]`, `mcp install --client claude-desktop [--dry-run]`, and `licenses` (embedded third-party crate license notices).
- `linux-arm64` (`aarch64-unknown-linux-musl`) static build + triple-named asset copies in `.github/workflows/release.yml`, plus `binstall` overrides for ARM Linux.
- `SECURITY.md`, `CHANGELOG.md`, `packaging/README.md`, and upgraded winget manifest templates (`1.28.0`, dropped `mqa` tag/keyword).

### Fixed
- Default database path resolver ignores empty or relative `XDG_DATA_HOME`, warns loudly on `$TMPDIR` fallback when `HOME` is unset, and uses `%LOCALAPPDATA%` on Windows (falling back seamlessly if a legacy `%APPDATA%\mqa_detector\library.db` already exists).
- MCP documentation snippets now use absolute executable and `--db` paths so GUI clients without a shell `PATH` succeed.

## [0.1.4] - 2026-12-26
- Prebuilt releases for Windows x64, macOS universal2, and Linux x64 musl (`crates.io` `0.1.4`).
