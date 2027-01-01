#!/usr/bin/env bash
# compare-tests.sh: every #[test] of crates/amber must be one of
#   a Blood test of the same name (daemon/, pty/, host/, cli/, web/, main.blood), or
#   an integration test that blood-parity/daemon/rust-tests.sh or limits.sh runs, or
#   a line in daemon/, cli/ or web/PORTED.md:
#     - not ported: `module.name` reason
#     - in check.sh: `module.name` reason     (checked on the built binary)
#     - later phase: `module` reason          (the whole Rust module)
# Exits 1 otherwise, and for a stale list entry. A module is the file under src/
# without ".rs"; an integration file is "tests/name".
set -euo pipefail
export LC_ALL=C

daemon="$(cd "$(dirname "$0")" && pwd)"
blood="$daemon/.."
amber="$blood/../crates/amber"
notes=("$daemon/PORTED.md" "$blood/cli/PORTED.md" "$blood/web/PORTED.md")
tsv="$blood/../blood-parity/daemon/tests.tsv"
work="$(mktemp -d)"
trap 'rm -rf -- "${work:?}"' EXIT

# "module name" pairs. The attribute and its fn may have other lines between.
(cd "$amber" && find src tests -name '*.rs' | sort) | while read -r f; do
    m="${f#src/}"
    awk -v m="${m%.rs}" '
        /^[ \t]*#\[(tokio::)?test[]( ]/ { want = 1 }
        want && match($0, /(^|[ \t])fn[ \t]+[A-Za-z0-9_]+/) {
            s = substr($0, RSTART, RLENGTH); sub(/.*fn[ \t]+/, "", s)
            print m, s; want = 0
        }' "$amber/$f"
done | sort -u >"$work/rust"

# A test under @skip or @target does not run here, so it does not count.
find "$blood/daemon" "$blood/pty" "$blood/host" "$blood/cli" "$blood/web" "$blood/main.blood" -name '*.blood' -print0 |
    xargs -0 awk '
        FNR == 1 { off = 0 }
        /^[ \t]*@(skip|target)/ { off = 1; next }
        /^[ \t]*@/ { next }
        match($0, /^[ \t]*test "[^"]*"/) {
            s = substr($0, RSTART, RLENGTH); sub(/^[ \t]*test "/, "", s); sub(/"$/, "", s)
            if (!off) print s
        }
        !/^[ \t]*(\/\/.*)?$/ { off = 0 }' | sort -u >"$work/blood"

awk -F'\t' '!/^#/ && ($3 == "as-is" || $3 == "daemon" || $3 == "web" || $3 == "limits") { print "tests/" $1, $2 }' "$tsv" | sort -u >"$work/run"
cat "${notes[@]}" | sed -n 's/^- \(not ported\|in check\.sh\): `\([A-Za-z0-9_/]*\)\.\([A-Za-z0-9_]*\)`.*/\2 \3/p' | sort >"$work/listed"
cat "${notes[@]}" | sed -n 's/^- later phase: `\([A-Za-z0-9_/]*\)`.*/\1/p' | sort >"$work/later"

# What still needs a line.
awk 'FILENAME == ARGV[1] { ported[$1] = 1; next }
     FILENAME == ARGV[2] { run[$0] = 1; next }
     FILENAME == ARGV[3] { later[$1] = 1; next }
     !($2 in ported) && !($0 in run) && !($1 in later)' \
    "$work/blood" "$work/run" "$work/later" "$work/rust" >"$work/absent"

comm -23 "$work/absent" "$work/listed" >"$work/missing"
comm -13 "$work/absent" "$work/listed" >"$work/stale"
comm -23 "$work/later" <(cut -d' ' -f1 "$work/rust" | sort -u) >"$work/gone"

ported=$(awk 'FILENAME == ARGV[1] { p[$1] = 1; next } $2 in p' "$work/blood" "$work/rust" | wc -l)
run=$(awk 'FILENAME == ARGV[1] { p[$1] = 1; next } FILENAME == ARGV[2] { r[$0] = 1; next } !($2 in p) && ($0 in r)' \
    "$work/blood" "$work/run" "$work/rust" | wc -l)
later=$(awk 'FILENAME == ARGV[1] { p[$1] = 1; next } FILENAME == ARGV[2] { l[$1] = 1; next } !($2 in p) && ($1 in l)' \
    "$work/blood" "$work/later" "$work/rust" | wc -l)
echo "rust $(wc -l <"$work/rust"): blood test $ported, only rust-tests.sh or limits.sh $run, later phase $later, listed $(wc -l <"$work/listed")"

status=0
report() {
    if [ -s "$1" ]; then
        echo "$2" >&2
        sed 's/^/  /' "$1" >&2
        status=1
    fi
}
report "$work/missing" "neither ported nor listed:"
report "$work/stale" "listed in a PORTED.md, but covered or not a Rust test:"
report "$work/gone" "later-phase module in PORTED.md with no Rust test:"
exit $status
