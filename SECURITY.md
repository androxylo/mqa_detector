# Security Policy

## Supported Versions

Only the latest release on `main` receives fixes.

## Reporting a Vulnerability

Please report security issues privately through GitHub Security Advisories at
<https://github.com/androxylo/mqa_detector/security/advisories/new> instead of opening a public issue.

## Scope & Privacy

- `mqa-detector` is strictly read-only toward audio files and never writes, renames, tags, or deletes music.
- `mqa-detector mcp` is strictly read-only toward SQLite; responses include absolute library root paths and relative file paths stored in the local database. Use only with trusted local stdio MCP clients.

## Verifying Downloads

Release binaries are **not Authenticode code-signed**. Verify against `SHA256SUMS` from the same GitHub Release:
- Windows: `(Get-FileHash .\mqa-detector-vX.Y.Z-win-x64.zip -Algorithm SHA256).Hash.ToLower()`
- macOS: `grep ' mqa-detector-vX.Y.Z-macos-universal.tar.gz$' SHA256SUMS | shasum -a 256 -c`
- Linux: `sha256sum -c --ignore-missing SHA256SUMS`
- Provenance: `gh attestation verify <file> -R androxylo/mqa_detector`

## Code signing policy

Free code signing provided by [SignPath.io](https://signpath.io/), certificate by [SignPath Foundation](https://signpath.org/) (onboarding in progress; releases before onboarding completes remain unsigned).

| Role | Maintainer |
|---|---|
| Author / Committer | `androxylo` |
| Reviewer | `androxylo` |
| Approver | `androxylo` |

- **Build provenance:** Release binaries are built exclusively by GitHub Actions on GitHub-hosted runners from public git tags; each signing request is manually approved.
- **Privacy:** `mqa-detector` is strictly read-only and offline; it sends no telemetry or network requests.
