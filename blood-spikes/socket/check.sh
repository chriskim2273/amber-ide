#!/bin/sh
# Drives the socket server from outside. BIN=<binary> skips the (--dev) build.
set -u
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/sockspike.XXXXXX") || exit 1
trap 'rm -rf "$tmp"' EXIT INT TERM
if [ -z "${BIN:-}" ]; then
    BIN="$tmp/sockspike"
    (cd "$here" && blood build --dev -o "$BIN") >"$tmp/build.log" 2>&1 || { cat "$tmp/build.log"; echo "FAIL build"; exit 1; }
fi
python3 -I "$here/check.py" "$BIN" "$tmp"
