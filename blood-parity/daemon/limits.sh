#!/usr/bin/env bash
# limits.sh <amber binary> [amber binary for the other commands]: the Rust tests
# with real memory limits (`limits` in tests.tsv), against any daemon binary.
# They can't run inside sandbox.sh: systemd must delegate a control group. Each
# daemon is a transient user unit of its own (amber-task*, amber-tasks-test-*),
# with its own folder and socket, and is stopped and removed by its test. Needs
# a systemd user manager and about 1 GB of free memory. About a minute.
#
# The second binary runs every command but daemon, run, hook and __cgroup-exec.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
repo="${AMBER_REPO:-$(cd "$here/../.." && pwd)}"
binary="$(realpath "$1")"
cli="$(realpath "${2:-$1}")"
# Not under /tmp: another user could prepare a folder of a known name there.
# A folder of its own: rust-tests.sh builds the same test programs without the
# `limits` tests, and cargo would take those for up to date (0 tests run).
target="${CARGO_TARGET_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/amber-daemon-tests-target}/limits"
work="$(mktemp -d "${TMPDIR:-/tmp}/amber-limits.XXXXXX")"
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/home" "$work/tree" "$work/tmp"
"$here/dispatch.sh" "$binary" "$cli" "$work/bin" "$work/bin"

for part in Cargo.toml Cargo.lock crates vendor infra; do
    [ ! -e "$repo/$part" ] || cp -r "$repo/$part" "$work/tree/"
done
sed -i "s#env!(\"CARGO_BIN_EXE_amber\")#\"$work/bin/amber\"#" "$work"/tree/crates/amber/tests/{claude_supervise,task_manager}.rs

want=$(awk -F'\t' '!/^#/ && $3 == "limits"' "$here/tests.tsv" | wc -l)
passed=0 failed=0
for name in claude_supervise task_manager; do
    program=$(cd "$work/tree" && CARGO_TARGET_DIR="$target" cargo test --offline --locked -j4 -p amber --test "$name" \
        --no-run --message-format=json 2>"$work/build.log" | python3 -I -c '
import json,sys
for line in sys.stdin:
    m=json.loads(line)
    if m.get("reason")=="compiler-artifact" and m.get("executable") and "test" in m["target"]["kind"]: print(m["executable"])') ||
        { tail -40 "$work/build.log"; exit 1; }
    (cd "$work/tree/crates/amber" && timeout 300 env -i PATH="$PATH" HOME="$work/home" TMPDIR="$work/tmp" \
        XDG_RUNTIME_DIR="/run/user/$(id -u)" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$(id -u)/bus" \
        SHELL=/bin/bash USER="$(id -un)" LANG=C.UTF-8 TERM=xterm-256color \
        "$program" --ignored --test-threads=1) >"$work/$name.log" 2>&1 || cat "$work/$name.log"
    p=$(sed -n 's/^test result: .* \([0-9]*\) passed; \([0-9]*\) failed.*/\1 \2/p' "$work/$name.log" | tail -1)
    [ -n "$p" ] || p="0 1"
    passed=$((passed + ${p% *})) failed=$((failed + ${p#* }))
done
echo "memory limit tests against $binary: $passed passed, $failed failed, $want listed"
[ "$failed" = 0 ] && [ "$passed" = "$want" ]
