#!/usr/bin/env bash
# build.sh [--dev] [--static] [--selftest] [-o FILE]
#
# The program is the Blood package as a static library, linked under host/main.c.
# Default: release, dynamic glibc, stripped, written to ./amber (ignored by git).
# --static builds the static x86_64 musl binary that is shipped. It runs on any
# x86-64; Blood's own default needs AVX2 and would end with an illegal instruction
# on older and on low-end CPUs. BLOOD_CPU overrides. --selftest is for host/check.sh.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
mode=--release
static=0
out="$here/amber"
defines=()
while [ $# -gt 0 ]; do
    case "$1" in
        --dev) mode=--dev ;;
        --static) static=1 ;;
        --selftest) defines+=(-DAMBER_SELFTEST) ;;
        -o)
            [ $# -ge 2 ] || { echo "build.sh: -o needs a file" >&2; exit 2; }
            out="$2"
            shift
            ;;
        *) echo "usage: build.sh [--dev] [--static] [--selftest] [-o FILE]" >&2; exit 2 ;;
    esac
    shift
done
case "$out" in
    /*) ;;
    *) out="$PWD/$out" ;;
esac

need() { command -v "$1" >/dev/null 2>&1 || { echo "build.sh: $1 not found; $2" >&2; exit 1; }; }
need blood "install the Blood toolchain 0.0.29"
clang="${BLOOD_CC:-clang}"
need "$clang" "blood needs Clang 16 or newer (apt install clang, or set BLOOD_CC)"

cc="$clang"
target=()
link=()
if [ "$static" = 1 ]; then
    if command -v x86_64-linux-musl-gcc >/dev/null 2>&1; then
        cc=x86_64-linux-musl-gcc
    else
        need musl-gcc "--static needs the musl C compiler (apt install musl-tools)"
        cc=musl-gcc
    fi
    target=(--target x86_64-linux-musl)
    export BLOOD_CPU="${BLOOD_CPU:-generic}"
    link=(-static)
fi

opt=(-O2)
[ "$mode" = --dev ] && opt=(-O0 -g)

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

(cd "$here" && blood build . "$mode" ${target[@]+"${target[@]}"} --emit staticlib -o "$work/libamber.a")
"$cc" -std=c11 -D_GNU_SOURCE -Wall -Wextra -Werror "${opt[@]}" ${defines[@]+"${defines[@]}"} ${link[@]+"${link[@]}"} \
    "$here/host/main.c" "$work/libamber.a" -lpthread -lm -ldl -Wl,--gc-sections \
    -Wl,--wrap=posix_spawnp -o "$work/amber"
if [ "$mode" = --release ]; then
    need strip "apt install binutils"
    strip "$work/amber"
fi
# A rename over the old file, so that a running copy is not written into. The
# temporary directory may be on another file system, where mv copies, so the
# binary goes beside the target first.
cp "$work/amber" "$out.new.$$"
mv -f "$out.new.$$" "$out"
echo "built $out"
