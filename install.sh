#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Installer for mqa-detector: downloads a GitHub Release archive, verifies it
# against the release SHA256SUMS, and installs the binary per-user (no sudo).
#
#   curl -fsSL https://github.com/androxylo/mqa_detector/releases/latest/download/install.sh | sh
#   curl -fsSL .../install.sh | sh -s -- --version 0.1.6 --bin-dir "$HOME/bin"
#
# Platforms without an archive in SHA256SUMS are rejected with a clear message.
set -eu

REPO="androxylo/mqa_detector"
BIN="mqa-detector"

say() { printf '%s\n' "$*" >&2; }
err() { say "error: $*"; exit 1; }
need() { command -v "$1" >/dev/null 2>&1 || err "'$1' is required"; }

usage() {
  cat >&2 <<USAGE
Usage: install.sh [--version X.Y.Z] [--bin-dir DIR]
  --version  install a specific release (default: latest)
  --bin-dir  install directory (default: \$${ENV_PREFIX}_INSTALL_DIR or ~/.local/bin)
USAGE
}

fetch() {
  curl --proto '=https' --tlsv1.2 -fsSL --retry 3 --connect-timeout 15 --max-time 300 -o "$1" "$2"
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    err "need sha256sum or shasum to verify the download"
  fi
}

main() {
  ENV_PREFIX=$(printf '%s' "$BIN" | tr 'a-z-' 'A-Z_')
  version=""
  eval "bin_dir=\${${ENV_PREFIX}_INSTALL_DIR:-\$HOME/.local/bin}"
  while [ $# -gt 0 ]; do
    case "$1" in
      --version) [ $# -ge 2 ] || err "--version needs a value"; version="${2#v}"; shift 2 ;;
      --bin-dir) [ $# -ge 2 ] || err "--bin-dir needs a value"; bin_dir="$2"; shift 2 ;;
      -h|--help) usage; return 0 ;;
      *) usage; err "unknown option: $1" ;;
    esac
  done

  need curl; need tar; need uname; need mktemp; need awk

  os=$(uname -s); arch=$(uname -m)
  case "$os" in
    Darwin) plat="macos-universal" ;;
    Linux)
      case "$arch" in
        x86_64|amd64) plat="linux-x64" ;;
        aarch64|arm64) plat="linux-arm64" ;;
        *) err "unsupported Linux architecture: $arch" ;;
      esac ;;
    *) err "unsupported OS: $os (on Windows use: irm https://github.com/$REPO/releases/latest/download/install.ps1 | iex)" ;;
  esac

  if [ -n "$version" ]; then
    base="https://github.com/$REPO/releases/download/v$version"
    asset="$BIN-v$version-$plat.tar.gz"
  else
    base="https://github.com/$REPO/releases/latest/download"
    asset="$BIN-$plat.tar.gz"
  fi

  tmp=$(mktemp -d 2>/dev/null || mktemp -d -t "$BIN")
  trap 'rm -rf "$tmp"' EXIT INT TERM

  fetch "$tmp/SHA256SUMS" "$base/SHA256SUMS" || err "could not download $base/SHA256SUMS"
  expected=$(awk -v f="$asset" '$2 == f || $2 == "*" f {print $1}' "$tmp/SHA256SUMS")
  [ -n "$expected" ] || err "no $plat build in this release ($asset is not listed in SHA256SUMS)"

  say "downloading $asset"
  fetch "$tmp/$asset" "$base/$asset" || err "could not download $base/$asset"
  actual=$(sha256_of "$tmp/$asset")
  [ "$actual" = "$expected" ] || err "checksum mismatch for $asset (expected $expected, got $actual)"
  say "checksum OK ($actual)"

  mkdir -p "$tmp/x"
  tar -xzf "$tmp/$asset" -C "$tmp/x"
  [ -f "$tmp/x/$BIN" ] || err "$BIN not found in $asset"
  mkdir -p "$bin_dir"
  # Write to a temp name, then rename, so a running copy is never half-overwritten.
  cp "$tmp/x/$BIN" "$bin_dir/.$BIN.new"
  chmod 0755 "$bin_dir/.$BIN.new"
  mv -f "$bin_dir/.$BIN.new" "$bin_dir/$BIN"

  say "installed: $("$bin_dir/$BIN" --version 2>/dev/null || echo "$bin_dir/$BIN")"
  case ":$PATH:" in
    *":$bin_dir:"*) ;;
    *) say "note: $bin_dir is not on PATH; add it to your shell profile, e.g.:"
       say "  export PATH=\"$bin_dir:\$PATH\"" ;;
  esac
}

main "$@"
