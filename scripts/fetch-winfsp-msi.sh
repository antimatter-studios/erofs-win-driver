#!/usr/bin/env bash
#
# fetch-winfsp-msi.sh -- the WinFsp MSI the installer bundles, checked and kept
# in installer/redist, where build.ps1 looks before it downloads (#48).
#
# The version, URL and SHA-256 are build.ps1's own, read from it here: that is
# the one place update-winfsp-pin.sh moves them. build.ps1 checks the file
# again before it bundles it.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
pin() {
    tr -d '\r' <"$here/../installer/build.ps1" |
        sed -n "s/^\\\$$1 *= *[\"']\\([^\"']*\\)[\"'].*/\\1/p"
}
name="$(pin WinFspMsiName)"
url="$(pin WinFspUrl)"
url="${url/\$WinFspMsiName/$name}"
sha256="$(pin WinFspSha256)"
case "$name|$url|$sha256" in
    winfsp-*.msi\|https://*/"$name"\|?*) ;;
    *) echo "::error::no WinFsp MSI, URL and SHA-256 in installer/build.ps1" >&2; exit 1 ;;
esac
bash "$here/kept-download.sh" "$url" "$sha256" installer/redist
