#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
mkdir -p "$TMP/bin" "$TMP/repo/scripts"
cp "$ROOT/scripts/dist.sh" "$TMP/repo/scripts/dist.sh"

# The Linux branch only, whatever the host. The tools it may use are these and
# the fakes, so that a compiler of the host cannot hide a missing one.
mkdir -p "$TMP/repo/blood" "$TMP/tools"
printf '    toolchain: "9.9.9"\n' >"$TMP/repo/blood/package.blood"
cat >"$TMP/repo/blood/build.sh" <<'EOF'
printf '%s cpu=%s\n' "$*" "${BLOOD_CPU:-}" >>"$FAKE_BUILD_LOG"
[[ "$1 $2" == '--static -o' ]] || exit 2
[[ -z "${FAKE_BUILD_FAILS:-}" ]] || exit 1
echo blood >"$3"
EOF
for tool in bash env sed awk mkdir cp mv rm dirname touch cat chmod; do
    ln -s "$(command -v "$tool")" "$TMP/tools/$tool"
done

fake() {
    printf '#!/usr/bin/env bash\n%s\n' "$2" >"$TMP/bin/$1"
    chmod +x "$TMP/bin/$1"
}
reset_fakes() {
    rm -rf "${TMP:?}/bin" "${TMP:?}/repo/dist" "${TMP:?}/repo/cargo-target"
    rm -f "${TMP:?}/cargo.log" "${TMP:?}/build.log"
    mkdir -p "$TMP/bin"
    fake uname 'echo Linux'
    fake rustup 'exit 0'
    fake blood 'echo "blood 9.9.9 (#0)"'
    fake clang 'exit 0'
    fake musl-gcc 'exit 0'
    fake objdump 'printf "  401000:\\tmovups %%xmm0,(%%rdi)\\n"'
    fake cargo 'printf "%s\n" "$*" >>"$FAKE_CARGO_LOG"
out="${CARGO_TARGET_DIR:?}/x86_64-unknown-linux-musl/release"
mkdir -p "$out"
echo rust >"$out/amber"
echo rust >"$out/amber-router"'
}
run_dist() {
    FAKE_CARGO_LOG="$TMP/cargo.log" FAKE_BUILD_LOG="$TMP/build.log" PATH="$TMP/bin:$TMP/tools" \
        CARGO_TARGET_DIR="cargo-target" AMBER_DIST_DIR="dist" BLOOD_CC='' \
        bash "$TMP/repo/scripts/dist.sh" >"$TMP/out.log" 2>&1
}
fail() {
    echo "dist: FAIL: $1" >&2
    cat "$TMP/out.log" >&2
    exit 1
}
# refused <message>: dist.sh must fail with it, and leave no amber to package,
# neither a new one nor an older one.
refused() {
    mkdir -p "$TMP/repo/dist"
    echo old >"$TMP/repo/dist/amber-linux-x86_64"
    if run_dist; then fail "passed, expected: $1"; fi
    grep -qF -- "$1" "$TMP/out.log" || fail "expected: $1"
    [[ ! -e "$TMP/repo/dist/amber-linux-x86_64" ]] || fail "left an amber after: $1"
    [[ ! -e "$TMP/cargo.log" ]] || fail "went on to cargo after: $1"
}

reset_fakes
run_dist || fail 'the build failed'
[[ "$(cat "$TMP/repo/dist/amber-linux-x86_64")" == blood ]] || fail 'amber is not the Blood build'
[[ "$(cat "$TMP/repo/dist/amber-router-linux-x86_64")" == rust ]] || fail 'no amber-router'
grep -q -- '--bin amber-router' "$TMP/cargo.log" || fail 'cargo did not build amber-router'
if grep -qE -- '--bin amber( |$)' "$TMP/cargo.log"; then fail 'cargo was asked for amber'; fi

# The caller's BLOOD_CPU must not reach the shipped program.
reset_fakes
BLOOD_CPU=x86-64-v2 run_dist || fail 'the build failed with BLOOD_CPU set'
grep -q ' cpu=generic$' "$TMP/build.log" || fail "built for the caller's CPU"

reset_fakes; rm "${TMP:?}/bin/blood"
refused 'blood not found; install the Blood toolchain 9.9.9'
reset_fakes; fake blood 'echo "blood 9.9.90 (#0)"'
refused 'pins Blood 9.9.9'
reset_fakes; rm "${TMP:?}/bin/clang"
refused 'clang not found'
reset_fakes; rm "${TMP:?}/bin/musl-gcc"
refused 'no musl C toolchain'
reset_fakes; rm "${TMP:?}/bin/objdump"
refused 'objdump not found'
reset_fakes; export FAKE_BUILD_FAILS=1
refused 'the Blood build failed'
unset FAKE_BUILD_FAILS
reset_fakes; fake objdump 'printf "  401000:\\tvpaddd %%ymm1,%%ymm0,%%ymm0\\n  401004:\\tvzeroupper\\n"'
refused 'has 2 AVX instructions'
reset_fakes; fake objdump 'exit 1'
refused 'objdump could not read'

echo 'dist: PASS'
