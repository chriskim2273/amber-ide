#!/usr/bin/env bash
# store_diff.sh <rust program> <blood program> <empty work directory>
# Both builds write and change a store with 50 sessions, alone and on each
# other's directory. Every file and mode must be the same.
set -u
R=$1 B=$2 D=$3
cd "$D" || exit 2
snap() { (cd $1 && find . -type f | LC_ALL=C sort | while read -r f; do printf '%s %s ' "$f" "$(stat -c %a "$f")"; sha256sum < "$f"; done); }
rc=0
# same operations, each implementation alone: identical files
for who in R B; do bin=${!who}; $bin write $D/w$who || rc=1; done
diff <(snap wR) <(snap wB) && echo "write: identical files ($(snap wR | wc -l))" || rc=1
# Rust writes, Blood mutates; control: Rust mutates
cp -a wR cross_RB; cp -a wR control_R
$B mutate $D/cross_RB || rc=1; $R mutate $D/control_R || rc=1
diff <(snap control_R) <(snap cross_RB) && echo "rust->blood mutate: identical files ($(snap cross_RB | wc -l))" || rc=1
$R dump $D/cross_RB > r.txt || rc=1; $B dump $D/cross_RB > b.txt || rc=1
$R dump $D/control_R > c.txt || rc=1
cmp r.txt c.txt && echo "rust reads blood result: agrees ($(wc -l < r.txt) lines)" || rc=1
cmp r.txt b.txt && echo "dumps identical" || rc=1
# Blood writes, Rust mutates, Blood reads
cp -a wB cross_BR; cp -a wB control_B
$R mutate $D/cross_BR || rc=1; $B mutate $D/control_B || rc=1
diff <(snap control_B) <(snap cross_BR) && echo "blood->rust mutate: identical files" || rc=1
$B dump $D/cross_BR > b2.txt || rc=1; $B dump $D/control_B > c2.txt || rc=1
cmp b2.txt c2.txt && echo "blood reads rust result: agrees ($(wc -l < b2.txt) lines)" || rc=1
exit $rc
