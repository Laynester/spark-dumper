#!/usr/bin/env bash
# Compute the next release version from git tags: patch bump over the newest
# vX.Y.Z tag (v0.1.0 when no tags exist yet). Prints the full tag, e.g. v0.1.1.
#
# Simple model: every master push that passes CI becomes a release with the
# next patch version. If you want semantic versions later (feat -> minor,
# BREAKING -> major), parse `git log <last-tag>..HEAD --format=%s` here and
# bump accordingly.
set -euo pipefail

tag="$(git describe --tags --abbrev=0 --match 'v*' 2>/dev/null || true)"

major=0
minor=1
patch=0
if [ -n "$tag" ]; then
  if [[ ! "$tag" =~ ^v([0-9]+)\.([0-9]+)\.([0-9]+)$ ]]; then
    echo "next-version: unexpected tag format \"$tag\" (want vX.Y.Z)" >&2
    exit 1
  fi
  major=${BASH_REMATCH[1]}
  minor=${BASH_REMATCH[2]}
  # 10# forces decimal so leading zeros (e.g. v0.1.01) can't be read as octal
  patch=$((10#${BASH_REMATCH[3]} + 1))
fi
echo "v${major}.${minor}.${patch}"