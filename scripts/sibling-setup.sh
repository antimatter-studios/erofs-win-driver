#!/usr/bin/env bash
#
# sibling-setup.sh -- the newest published ext4-win-driver x64 installer, as
# the `url=` and `sha256=` lines of a step's output.
#
# The installed matrix puts it beside this driver. The digest is the one
# GitHub's API publishes for the asset, for kept-download.sh to hold the file
# to: the API is not served by the release storage whose outage that covers
# (#48).
set -euo pipefail

repo=antimatter-studios/ext4-win-driver
tag="$(gh release list --repo "$repo" --limit 1 --json tagName --jq '.[0].tagName')"
[ -n "$tag" ] || { echo "::error::$repo has no release" >&2; exit 1; }
asset="$(gh release view "$tag" --repo "$repo" --json assets \
    --jq '.assets[] | select(.name | endswith("-x64-Setup.exe")) | "\(.url) \(.digest)"')"
if ! [[ "$asset" =~ ^(https://[^[:space:]]+)\ sha256:([0-9a-f]{64})$ ]]; then
    echo "::error::$repo $tag has no x64 installer with a SHA-256: ${asset:-none}" >&2
    exit 1
fi
echo "sibling-setup: $repo $tag, ${BASH_REMATCH[2]}" >&2
printf 'url=%s\nsha256=%s\n' "${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}"
