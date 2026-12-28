# Changelog

All notable changes to this project are documented here (Keep a Changelog format).

## [Unreleased]

## [0.1.7] - 2026-12-28

### Added
- Per-user checksum-verified installer one-liners (`scripts/install.ps1` for Windows x64/ARM64, `install.sh` for macOS/Linux) attached to releases and verified in CI.
- Linux `.deb` and `.rpm` release packages (`amd64` + `arm64`) built from verified static `musl` archives via `nfpm`.
- Automated multi-arch GHCR container publishing (`ghcr.io/androxylo/mqa-detector`, `linux/amd64` + `linux/arm64`, provenance + SBOM + attestation, gated by `ENABLE_DOCKER_PUBLISH`).
- Nix CI workflow (`.github/workflows/nix.yml`) plus `checks` and `overlays.default` outputs in `flake.nix`.

### Changed
- Bare invocation (`mqa-detector` with no arguments) now prints help and exits `0` instead of exit `2`.
- Removed stale `[workspace.package] homepage` in `Cargo.toml` (defaults cleanly to `repository` without Cargo warnings) and updated crates.io keywords (`flac`, `mqa`, `audio-quality`, `mcp-server`, `lossless`).
- Fixed `Dockerfile.release` `data-init` stage to `FROM --platform=$BUILDPLATFORM alpine:3.21` (avoids QEMU emulation on `arm64`) and added `.dockerignore`.
- Expanded `README.md` with one-liner install commands, Docker usage, other installers, and per-client absolute-path MCP snippets.

## [0.1.5] - 2026-12-26

### Added
- Standalone helpers: `doctor [--json]`, `mcp config [--client ...]`, `mcp install --client claude-desktop [--dry-run]`, and `licenses` (embedded third-party crate license notices).
- `linux-arm64` (`aarch64-unknown-linux-musl`) static build, `windows-arm64` (`aarch64-pc-windows-msvc`) static-CRT build, and triple-named asset copies uploaded and attested in `.github/workflows/release.yml`, plus `binstall` overrides.
- `Dockerfile.release`, `packaging/nfpm.yaml`, `flake.nix`, `packaging/aur/PKGBUILD`, `packaging/mcp/{server.json,manifest.json}`, and visible `mcp-name: io.github.androxylo/mqa-detector` in README and crates.io README.
- `SECURITY.md`, `CHANGELOG.md`, `packaging/README.md`, and upgraded winget manifest templates (`1.28.0`, dropped `mqa` tag/keyword); Scoop marked available; 4-space CRLF `jq` in `publish-packages`.

### Fixed
- Default database path resolver ignores empty or relative `XDG_DATA_HOME`, warns loudly on `$TMPDIR` fallback when `HOME` is unset, and uses `%LOCALAPPDATA%` on Windows (falling back seamlessly if a legacy `%APPDATA%\mqa_detector\library.db` already exists).
- MCP documentation snippets now use absolute executable and `--db` paths so GUI clients without a shell `PATH` succeed.
- Added trademark attributions in `docs/GLOSSARY.md` and `crates/mqa-detector/README.md`.

## [0.1.4] - 2026-12-26
- Prebuilt releases for Windows x64, macOS universal2, and Linux x64 musl (`crates.io` `0.1.4`).
