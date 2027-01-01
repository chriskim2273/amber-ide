#!/usr/bin/env bash
# build.sh OUT: the containment modules and their check program as one binary.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
blood_dir="$(cd "$here/../.." && pwd)"
out="$(realpath -m "${1:?usage: build.sh OUT}")"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir "$work/core" "$work/daemon"
for f in "$blood_dir"/core/*.blood; do
    case "$f" in *_tests.blood) ;; *) cp "$f" "$work/core/" ;; esac
done
for m in cgroup cgroup_sys cgroup_path pane_limit memory_history; do
    cp "$blood_dir/daemon/$m.blood" "$work/daemon/"
done
cp "$here/main.blood.in" "$work/main.blood"
cp "$here/package.blood.in" "$work/package.blood"
cp "$blood_dir/package.lock" "$work/"
(cd "$work" && blood build main.blood --dev -o "$out")
