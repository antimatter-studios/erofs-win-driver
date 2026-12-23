#!/usr/bin/env bash
# Fails unless chores.yml's SKELETON_REF is a tag of winfsp-fs-skeleton, or a
# commit its `main` or one of its tags contains.
#
# GitHub serves a commit of an unmerged pull request by name, so a build from
# one passes until that branch is force-pushed and the commit is dropped
# (btrfs-win-driver#45). Asks the skeleton's repository, so it needs the
# network, and a fetch that fails is a failure.
#
# Usage: scripts/check-skeleton-pin.sh [CHORES_YML]
set -euo pipefail

chores="${1:-$(dirname "$0")/../chores.yml}"
pin() { sed -n "s/^  $1: *//p" "$chores" | tr -d '\r'; }
url="$(pin SKELETON_URL)"
ref="$(pin SKELETON_REF)"
if [ -z "$url" ] || [ -z "$ref" ]; then
  echo "check-skeleton-pin: $chores has no SKELETON_URL or no SKELETON_REF" >&2
  exit 1
fi

parent="${RUNNER_TEMP:-$(cd "$(dirname "$0")/.." && pwd)/target}"
mkdir -p "$parent"
repo="$(mktemp -d "$parent/skeleton-pin.XXXXXX")"
trap 'rm -rf "$repo"' EXIT

# Commits only: what contains the pin is a question about history. Only
# `main` and the tags are fetched, so a commit missing here is on neither.
git init --quiet --bare "$repo"
git -C "$repo" fetch --quiet --filter=tree:0 "$url" \
  '+refs/heads/main:refs/heads/main' '+refs/tags/*:refs/tags/*'

if git -C "$repo" show-ref --verify --quiet "refs/tags/$ref"; then
  echo "check-skeleton-pin: $ref is a tag of winfsp-fs-skeleton"
  exit 0
fi
if [[ "$ref" =~ ^[0-9a-f]{40}$ ]]; then
  holders="$(git -C "$repo" for-each-ref --contains "$ref" --format='%(refname:short)' 2>/dev/null || true)"
  if [ -n "$holders" ]; then
    echo "check-skeleton-pin: $ref is held by" $holders
    exit 0
  fi
fi
echo "::error::SKELETON_REF $ref is not a tag of winfsp-fs-skeleton, nor a commit on its main or in a tag. Merge or tag it there, then pin that." >&2
exit 1
