# Releasing mqa_detector

This guide covers cutting multi-OS releases of `mqa_detector` and publishing crates to crates.io.

## Release Procedure

1. Bump `[workspace.package].version` and internal crate dependency versions in root `Cargo.toml`.
2. Verify locally:
   - `cargo fmt --all -- --check`
   - `cargo clippy --workspace --all-targets --locked -- -D warnings`
   - `cargo test --workspace --locked`
3. Commit, push `main`, and wait for CI green (Ubuntu, Windows, macOS, and MSRV `1.88`).
4. Tag and push: `git tag -a vX.Y.Z -m "mqa_detector vX.Y.Z"` and `git push origin vX.Y.Z`.
5. `release.yml` runs:
   - `build` matrix: Windows x64 (static CRT + `dumpbin` gate), macOS universal2 (`arm64` + `x86_64` via `lipo`), and Linux x64 (`musl`).
   - `publish-release`: bundles `THIRD-PARTY-LICENSES.txt`, versioned + version-less archives, `SHA256SUMS`, and GitHub Build Provenance attestations.
   - `publish-crates`: publishes all 5 crates in dependency order via crates.io Trusted Publishing (OIDC).

## Package Managers

After a stable release publishes, update `version` and `hash` (from `SHA256SUMS`) in:
- `packaging/scoop/mqa-detector.json`
- `packaging/winget/androxylo.MQADetector*.yaml`

Never overwrite a published release tag; bump the patch version for follow-up fixes.
