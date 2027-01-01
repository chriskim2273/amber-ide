#!/usr/bin/env bash
# rust-tests.sh <amber binary> [filter]: the integration tests of crates/amber,
# run against any daemon binary. tests.tsv says which ones and how. The tree is
# copied and changed outside the repository; tests run inside sandbox.sh.
# AMBER_CLI=<amber binary> serves every command but daemon, run and hook
# (dispatch.sh). AMBER_TEST_FILES="web web_assets" runs only those test files.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
repo="${AMBER_REPO:-$(cd "$here/../.." && pwd)}"
binary="$(realpath "$1")"
filter="${2:-}"
# Not under /tmp: another user could prepare a folder of a known name there.
target="${CARGO_TARGET_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/amber-daemon-tests-target}"
tree="$target/daemon-tree"
work="$(mktemp -d "${TMPDIR:-/tmp}/amber-rust-tests.XXXXXX")"
trap '[ -n "${LOGS:-}" ] && cp "$work"/*.log "$LOGS"/ ; rm -rf "$work"' EXIT
mkdir -p "$work/bin" "$work/home" "$work/run"
"$here/dispatch.sh" "$binary" "${AMBER_CLI:-$binary}" "$work/bin" /tmp/amb/bin
python3 -I "$here/prepare.py" "$repo" "$tree"

# One test program per file that has something to run.
names=${AMBER_TEST_FILES:-$(awk -F'\t' '!/^#/ && $3 != "no" && $3 != "limits" {print $1}' "$here/tests.tsv" | sort -u)}
args=()
for n in $names; do args+=(--test "$n"); done
(cd "$tree" && CARGO_TARGET_DIR="$target" cargo build --offline --locked -j4 -p amber "${args[@]}" \
    --keep-going --message-format=json 2> "$work/build.log") > "$work/build.json" ||
    { grep -E '^(error|  -->)' -A6 "$work/build.log" | head -60; python3 -I -c '
import json,sys
for line in open(sys.argv[1]):
    m=json.loads(line).get("message")
    if m and m["level"]=="error": print(m["rendered"])' "$work/build.json" | head -80; exit 1; }

programs=$(python3 -I -c '
import json,sys
for line in open(sys.argv[1]):
    m=json.loads(line)
    if m.get("reason")=="compiler-artifact" and m.get("executable") and "test" in m["target"]["kind"]:
        print(m["target"]["name"], m["executable"])' "$work/build.json" | sort)

passed=0 failed=0
while read -r name program; do
    if timeout -s KILL 180 "$here/sandbox.sh" "$work" --ro-bind "$target" "$target" --chdir "$tree/crates/amber" \
        env -i PATH="$PATH" HOME=/tmp/amb/home XDG_RUNTIME_DIR=/tmp/amb/run SHELL=/bin/bash USER="$(id -un)" \
        LANG=C.UTF-8 TERM=xterm-256color "$program" --test-threads=4 $filter > "$work/$name.log" 2>&1; then
        :
    else
        echo "--- $name failed"
        grep -vE '^test .* ok$' "$work/$name.log" | tail -40
    fi
    p=$(sed -n 's/^test result: .* \([0-9]*\) passed; \([0-9]*\) failed.*/\1 \2/p' "$work/$name.log" | tail -1)
    [ -n "$p" ] || p="0 1"
    passed=$((passed + ${p% *})) failed=$((failed + ${p#* }))
    printf '%-18s %s\n' "$name" "$(grep '^test result' "$work/$name.log" | tail -1 | cut -c14-70)"
done <<< "$programs"
echo "rust tests against $binary${AMBER_CLI:+ with the commands of $AMBER_CLI}: $passed passed, $failed failed"
[ "$failed" = 0 ]
