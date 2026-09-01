#!/usr/bin/env bash
# Bump the workspace crate versions to <x.y.z> (arg 1) and resync
# Cargo.lock. Idempotent: when a version is unchanged it is left alone, and
# when nothing changes the lockfile is not touched, so the release job's
# "no version changes to commit" check works.
set -euo pipefail

ver="$1"
if [[ ! "$ver" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "bump-versions: usage <x.y.z>, got \"$ver\"" >&2
  exit 1
fi

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$root"

files=(
  director-rifx/Cargo.toml
  director-core/Cargo.toml
  director-dump/Cargo.toml
)

changed=0
for f in "${files[@]}"; do
  if grep -q "^version = \"$ver\"$" "$f"; then
    echo "unchanged: $f is already $ver"
    continue
  fi
  # Bump only the [package] version key (the top-level `version = "..."`
  # after the first `[package]` header), not any dependency's `version`.
  awk -v ver="$ver" '
    /^\[package\]/ { in_package = 1 }
    in_package && /^version = "/ {
      sub(/^version = ".*"$/, "version = \"" ver "\"")
      in_package = 0
    }
    { print }
  ' "$f" > "$f.tmp" && mv "$f.tmp" "$f"
  echo "bumped: $f -> $ver"
  changed=1
done

if [ "$changed" -eq 1 ]; then
  cargo update -w
fi