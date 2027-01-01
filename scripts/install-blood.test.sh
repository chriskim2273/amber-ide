#!/usr/bin/env bash
# install-blood.test.sh: install-blood.sh refuses a wrong archive and leaves an
# installation as it is. No network.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
script="$ROOT/scripts/install-blood.sh"
sha="$(sed -n 's/^sha256=//p' "$script")"
version="$(sed -n 's/^version=//p' "$script")"

# The version is the one the package asks for.
grep -q "toolchain: \"$version\"" "$ROOT/blood/package.blood"

# A wrong checksum: refused, and nothing is installed.
echo 'not the archive' >"$TMP/wrong.tar.gz"
mkdir "$TMP/a"
if HOME="$TMP/a" BLOOD_ARCHIVE_URL="file://$TMP/wrong.tar.gz" bash "$script" >"$TMP/log" 2>&1; then
    exit 1
fi
grep -q 'wrong checksum' "$TMP/log"
[[ -z "$(ls -A "$TMP/a/.blood/toolchains")" && ! -e "$TMP/a/.blood/bin" ]]

# The right installation: nothing is downloaded or changed, and the default stays.
dir="$TMP/b/.blood/toolchains/v$version"
mkdir -p "$dir"
echo "$sha" >"$dir/.archive-sha256"
echo mine >"$dir/blood"
chmod +x "$dir/blood"
ln -s toolchains/other "$TMP/b/.blood/default"
HOME="$TMP/b" BLOOD_ARCHIVE_URL="file://$TMP/none" bash "$script" >/dev/null
[[ "$(cat "$dir/blood")" == mine && "$(readlink "$TMP/b/.blood/default")" == toolchains/other ]]

# Another installation under the same version: refused, and left as it is.
echo 0000 >"$dir/.archive-sha256"
if HOME="$TMP/b" BLOOD_ARCHIVE_URL="file://$TMP/none" bash "$script" >"$TMP/log" 2>&1; then
    exit 1
fi
grep -q 'not from the pinned archive' "$TMP/log"
[[ "$(cat "$dir/blood")" == mine ]]

echo 'install-blood: PASS'
