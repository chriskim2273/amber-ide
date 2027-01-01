#!/usr/bin/env bash
# compare-tests.sh: every #[test] of crates/amber-core/src must be a Blood test
# of the same name in the same module, or be listed in PORTED.md as a line
# "- not ported: `name` ...". Exits 1 otherwise, and for a stale list entry.
set -euo pipefail
export LC_ALL=C

core="$(cd "$(dirname "$0")" && pwd)"
rust="$core/../../crates/amber-core/src"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# "module name" pairs. The attribute and its fn may have other lines between.
for f in "$rust"/*.rs; do
    awk -v m="$(basename "$f" .rs)" '
        /^[ \t]*#\[(tokio::)?test[]( ]/ { want = 1 }
        want && match($0, /(^|[ \t])fn[ \t]+[A-Za-z0-9_]+/) {
            s = substr($0, RSTART, RLENGTH); sub(/.*fn[ \t]+/, "", s)
            print m, s; want = 0
        }' "$f"
done | sort >"$work/rust"

# Blood: ring_tests, modes_tests, git_tests, proto*_tests, state*_tests and
# config*_tests (the configuration half of state.rs).
for f in "$core"/*_tests.blood; do
    m="$(basename "$f" .blood)"
    m="${m%%_*}"
    [ "$m" = config ] && m=state
    # A test under @skip or @target does not run here, so it does not count.
    awk -v m="$m" '
        /^[ \t]*@(skip|target)/ { off = 1; next }
        /^[ \t]*@/ { next }
        match($0, /^[ \t]*test "[^"]*"/) {
            s = substr($0, RSTART, RLENGTH); sub(/^[ \t]*test "/, "", s); sub(/"$/, "", s)
            if (!off) print m, s
        }
        !/^[ \t]*(\/\/.*)?$/ { off = 0 }' "$f"
done | sort >"$work/blood"

sed -n 's/^- not ported: `\([a-z_]*\)\.\([A-Za-z0-9_]*\)`.*/\1 \2/p' "$core/PORTED.md" | sort >"$work/listed"

comm -23 "$work/rust" "$work/blood" >"$work/absent"
comm -23 "$work/absent" "$work/listed" >"$work/missing"
comm -13 "$work/absent" "$work/listed" >"$work/stale"

printf '%-8s %5s %7s %7s %6s\n' module rust ported listed extra
for m in $(cut -d' ' -f1 "$work/rust" "$work/blood" | sort -u); do
    n() { grep -c "^$m " "$1" || true; }
    comm -12 "$work/rust" "$work/blood" >"$work/both"
    comm -13 "$work/rust" "$work/blood" >"$work/extra"
    printf '%-8s %5s %7s %7s %6s\n' "$m" "$(n "$work/rust")" "$(n "$work/both")" "$(n "$work/listed")" "$(n "$work/extra")"
done
echo "total: rust $(wc -l <"$work/rust"), ported $(comm -12 "$work/rust" "$work/blood" | wc -l), listed $(wc -l <"$work/listed")"

status=0
if [ -s "$work/missing" ]; then
    echo "neither ported nor listed:" >&2
    sed 's/^/  /' "$work/missing" >&2
    status=1
fi
if [ -s "$work/stale" ]; then
    echo "listed in PORTED.md, but ported or not a Rust test:" >&2
    sed 's/^/  /' "$work/stale" >&2
    status=1
fi
exit $status
