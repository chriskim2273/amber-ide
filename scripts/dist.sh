#!/usr/bin/env bash
# Build distributable amber binaries. Linux → fully static (musl, zero deps):
# amber is the Blood program (blood/build.sh), amber-router is Rust. macOS and
# Windows are all Rust; macOS → universal (x86_64 + arm64) via lipo. Run each on
# its own OS (or use a cross toolchain). Artifacts land in dist/.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${AMBER_DIST_DIR:-$ROOT/dist}"
if [[ "$OUT" != /* ]]; then
    OUT="$ROOT/$OUT"
fi
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
if [[ "$TARGET_DIR" != /* ]]; then
    TARGET_DIR="$ROOT/$TARGET_DIR"
fi
export CARGO_TARGET_DIR="$TARGET_DIR"
mkdir -p "$OUT"

die() {
    echo "error: $*" >&2
    exit 2
}

need() { command -v "$1" >/dev/null 2>&1 || die "$1 not found; $2"; }

# What the Blood build needs, checked before anything is compiled.
check_blood_tools() {
    local pin have
    pin="$(sed -n 's/^ *toolchain: *"\([^"]*\)".*/\1/p' "$ROOT/blood/package.blood")"
    [ -n "$pin" ] || die "no toolchain version in blood/package.blood"
    need blood "install the Blood toolchain $pin"
    have="$(cd "$ROOT/blood" && blood --version)" || die "blood --version failed"
    case "$have" in
        "blood $pin" | "blood $pin "*) ;;
        *) die "blood/package.blood pins Blood $pin, but blood --version says: $have" ;;
    esac
    need "${BLOOD_CC:-clang}" "blood needs Clang 16 or newer (apt install clang, or set BLOOD_CC)"
    need objdump "apt install binutils"
}

# Blood's own default needs AVX2, and the shipped program must run on any
# x86-64. It is built for a generic CPU; this checks what came out. Not for
# amber-router: its TLS library has AVX code that it only runs on CPUs that
# have it.
refuse_avx() {
    local found
    found="$(objdump -d --no-show-raw-insn "$1" |
        awk '/\tv[a-z0-9]+ .*%[xyz]mm|\tvzero(upper|all)/ { n++ } END { print n + 0 }')" ||
        die "objdump could not read $1"
    [ "$found" = 0 ] || die "$1 has $found AVX instructions; it would crash on older CPUs"
}

build_linux() {
    local target=x86_64-unknown-linux-musl
    local amber="$OUT/amber-linux-x86_64"
    local musl_cc
    # A failed build must not leave an older program to be packaged.
    rm -f "$amber" "$amber.unchecked"
    check_blood_tools
    # Blood and `ring` (in amber-router) both compile C against musl. Debian's
    # musl-tools ships one or both of these names.
    if command -v x86_64-linux-musl-gcc >/dev/null 2>&1; then
        musl_cc=x86_64-linux-musl-gcc
    elif command -v musl-gcc >/dev/null 2>&1; then
        musl_cc=musl-gcc
    else
        die "no musl C toolchain (need musl-tools: musl-gcc / x86_64-linux-musl-gcc)"
    fi
    export CC_x86_64_unknown_linux_musl="${CC_x86_64_unknown_linux_musl:-$musl_cc}"

    # BLOOD_CPU is set here so that the caller's own value cannot end up in the
    # shipped program.
    BLOOD_CPU=generic bash "$ROOT/blood/build.sh" --static -o "$amber.unchecked" ||
        die "the Blood build failed (blood/build.sh); there is no Rust fallback"
    refuse_avx "$amber.unchecked"
    mv "$amber.unchecked" "$amber"

    rustup target add "$target"
    cargo build --release --target "$target" --bin amber-router
    cp "$TARGET_DIR/$target/release/amber-router" "$OUT/amber-router-linux-x86_64"
    echo "dist: $amber (static)"
    echo "dist: $OUT/amber-router-linux-x86_64 (static, local proxy)"
    # No aarch64 build yet.
}

build_macos() {
    rustup target add x86_64-apple-darwin aarch64-apple-darwin
    for bin in amber amber-router; do
        cargo build --release --target x86_64-apple-darwin --bin "$bin"
        cargo build --release --target aarch64-apple-darwin --bin "$bin"
        lipo -create -output "$OUT/$bin-macos-universal" \
            "$TARGET_DIR/x86_64-apple-darwin/release/$bin" \
            "$TARGET_DIR/aarch64-apple-darwin/release/$bin"
        echo "dist: $OUT/$bin-macos-universal (universal)"
    done
}

# Intel-only macOS build (x86_64). Use on an Intel Mac when a universal binary
# is not needed — avoids requiring the aarch64-apple-darwin target.
build_macos_intel() {
    rustup target add x86_64-apple-darwin
    for bin in amber amber-router; do
        cargo build --release --target x86_64-apple-darwin --bin "$bin"
        cp "$TARGET_DIR/x86_64-apple-darwin/release/$bin" "$OUT/$bin-x86_64-apple-darwin"
        echo "dist: $OUT/$bin-x86_64-apple-darwin (intel)"
    done
}

build_windows() {
    local target=x86_64-pc-windows-msvc
    rustup target add "$target"
    cargo build --release --target "$target" --bin amber --bin amberd --bin amber-router
    cp "$TARGET_DIR/$target/release/amber.exe" "$OUT/amber-windows-x86_64.exe"
    cp "$TARGET_DIR/$target/release/amberd.exe" "$OUT/amberd-windows-x86_64.exe"
    cp "$TARGET_DIR/$target/release/amber-router.exe" "$OUT/amber-router-windows-x86_64.exe"
    echo "dist: $OUT/amber-router-windows-x86_64.exe (local proxy)"
    echo "dist: $OUT/amber-windows-x86_64.exe (console CLI)"
    echo "dist: $OUT/amberd-windows-x86_64.exe (windowless daemon)"
}

case "$(uname -s)" in
    Linux)  build_linux ;;
    Darwin)
        if [ "${AMBER_MACOS_INTEL:-0}" = "1" ]; then
            build_macos_intel
        else
            build_macos
        fi
        ;;
    MINGW*|MSYS*|CYGWIN*) build_windows ;;
    *) echo "unsupported OS: $(uname -s)"; exit 1 ;;
esac
