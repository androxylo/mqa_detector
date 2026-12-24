#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 androxylo
#
# Publish this workspace's crates to crates.io in the given (dependency) order, skipping any
# crate whose current version is already on crates.io. Safe to re-run after a partial failure.
#
#   scripts/publish-crates.sh <crate> [<crate> ...]          # real publish (needs a token)
#   DRY_RUN=1 scripts/publish-crates.sh <crate> [...]        # package + verify everything, upload nothing
#
# Auth: CARGO_REGISTRY_TOKEN (CI: from rust-lang/crates-io-auth-action; local: `cargo login`).
# `cargo publish` blocks until each crate is visible in the index, so dependents never race.
# Env: PUBLISH_RETRY_SECONDS (default 660), PUBLISH_MAX_ATTEMPTS (default 12) for HTTP 429 retries.
set -euo pipefail

[ "$#" -ge 1 ] || { echo "usage: $0 <crate> [<crate> ...]  (dependency order)" >&2; exit 2; }
cd "$(git rev-parse --show-toplevel)"

if [ -f .cargo/config.toml ] && grep -q '^\[patch' .cargo/config.toml; then
  echo "error: .cargo/config.toml contains [patch] overrides; remove it before publishing" >&2
  exit 1
fi

if [ "${DRY_RUN:-0}" = "1" ]; then
  # `cargo package --workspace` resolves unpublished workspace crates through a local overlay,
  # so the whole dependency chain is verified before anything exists on crates.io.
  exec cargo package --workspace --locked
fi

index_path() { # sparse-index path for a crate name (lowercase)
  local n; n=$(printf '%s' "$1" | tr 'A-Z' 'a-z')
  case ${#n} in
    1) echo "1/$n" ;; 2) echo "2/$n" ;; 3) echo "3/${n:0:1}/$n" ;;
    *) echo "${n:0:2}/${n:2:2}/$n" ;;
  esac
}

is_published() { # <crate> <version>
  local body
  body=$(curl -fsS --max-time 20 -A 'publish-crates.sh' "https://index.crates.io/$(index_path "$1")" 2>/dev/null) || return 1
  printf '%s\n' "$body" | grep -q "\"vers\":\"$2\""
}

for crate in "$@"; do
  pkgid=$(cargo pkgid -p "$crate")
  version=${pkgid##*[@#]}
  if is_published "$crate" "$version"; then
    echo "skip: $crate $version is already on crates.io"
    continue
  fi
  echo "publish: $crate $version"
  # crates.io rate-limits NEW crate names (small burst, then ~1 per 10 min). The first release of
  # this workspace creates several new crates, so wait and retry on HTTP 429 instead of failing.
  attempt=1
  until out=$(cargo publish -p "$crate" --locked 2>&1); do
    printf '%s\n' "$out" >&2
    if printf '%s' "$out" | grep -qiE '429|too many|rate limit|try again after'; then
      [ "$attempt" -lt "${PUBLISH_MAX_ATTEMPTS:-12}" ] || { echo "error: still rate-limited, giving up" >&2; exit 1; }
      echo "rate-limited by crates.io; sleeping ${PUBLISH_RETRY_SECONDS:-660}s (attempt $attempt)" >&2
      sleep "${PUBLISH_RETRY_SECONDS:-660}"
      attempt=$((attempt + 1))
      if is_published "$crate" "$version"; then break; fi
      continue
    fi
    exit 1
  done
  printf '%s\n' "$out"
done
echo "done: all crates published"
