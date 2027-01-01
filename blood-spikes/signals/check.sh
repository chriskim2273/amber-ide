#!/bin/sh
# Usage: ./check.sh [--release | path/to/signals]
# Builds (dev by default, `blood build`'s default profile with --release) and
# drives the program from outside. Exit status 0 only if every requirement passes.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
profile=--dev
bin=
case "${1:-}" in
    --release) profile= ;;
    "") ;;
    *) bin=$(realpath "$1") ;;
esac
if [ -z "$bin" ]; then
    mkdir -p "$here/build"
    (cd "$here" && BLOOD_JOBS="${BLOOD_JOBS:-4}" blood build . --emit staticlib $profile -o build/libsignals.a >&2)
    "${BLOOD_CC:-clang}" -O2 "$here/shim.c" "$here/build/libsignals.a" -lpthread -lm -ldl -o "$here/build/signals"
    bin=$here/build/signals
fi
work=$(mktemp -d "${XDG_RUNTIME_DIR:-/tmp}/sig.XXXXXX")
trap 'rm -rf "$work"' EXIT INT TERM
python3 -I "$here/check.py" "$bin" "$work"
