#!/bin/sh
# usage: ./check.sh [BINARY]   (builds one with `blood build` when not given)
# Only writes cgroups inside transient `blood-spike-*` units that it starts.
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d "${TMPDIR:-/var/tmp}/blood-spike-check.XXXXXX") || exit 1
trap 'rm -rf "$tmp"' EXIT INT TERM
bin=${1:-}
if [ -z "$bin" ]; then
    bin=$tmp/proccg
    (cd "$here" && BLOOD_JOBS=4 "${BLOOD:-blood}" build -o "$bin" >"$tmp/build.log" 2>&1) || {
        cat "$tmp/build.log"
        echo "FAIL build"
        exit 1
    }
fi
python3 -I "$here/check.py" "$(realpath "$bin")" "$tmp"
