#!/usr/bin/env bash
# run.sh [seed]: the Rust amber-core and its Blood port do the same work on
# generated input, and the results must agree. About a minute after the first
# build. Everything happens in a temporary directory with an empty environment,
# so a running daemon is never touched. Needs cargo, blood, git and python3.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="$(dirname "$here")"
seed="${1:-$RANDOM}"
work="$(mktemp -d "${TMPDIR:-/tmp}/amber-parity.XXXXXX")"
trap 'kill $(jobs -p) 2>/dev/null || true; rm -rf "$work"' EXIT
mkdir "$work/home"
target="${CARGO_TARGET_DIR:-$here/target}"
clean() {
    env -i PATH="$PATH" HOME="$work/home" LANG=C.UTF-8 CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" \
        RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" CARGO_TARGET_DIR="$target" BLOOD_JOBS=4 \
        BLOOD_PKG_CACHE="${BLOOD_PKG_CACHE:-$HOME/.cache/blood/v1/pkgs}" "$@"
}
echo "seed $seed"

core() { # the port's sources without its tests
    mkdir -p "$1/core"
    cp "$root"/blood/core/*.blood "$1/core/"
    rm -f "$1"/core/*_tests.blood "$1/core/state_test_support.blood"
    cp "$root/blood/package.lock" "$1/"
}
driver() { # name, namespace of its main
    core "$work/$1"
    cp "$here/drivers/$1.blood" "$work/$1/main.blood"
    printf 'Package {\n    name: "amber"\n    version: "0.0.0"\n    toolchain: "0.0.29"\n    entry: "%s.main"\n    deps: [Dep { name: "toml", source: .Blood }]\n}\n' "$2" > "$work/$1/package.blood"
    (cd "$work/$1" && clean blood build -o "$work/$1-blood") > "$work/$1.build" 2>&1 || { cat "$work/$1.build"; return 1; }
}

pids=()
(cd "$here" && clean cargo build --offline --quiet --bins) & pids+=($!)
driver ring amber & pids+=($!)
driver wire amber & pids+=($!)
driver store amber.state & pids+=($!)
for p in "${pids[@]}"; do wait "$p"; done
for b in ring wire store config; do cp "$target/debug/$b" "$work/$b-rust"; done

ring() {
    clean "$work/ring-rust" > "$work/r.rust"
    clean "$work/ring-blood" > "$work/r.blood"
    cmp "$work/r.rust" "$work/r.blood"
    echo "ring and modes: $(wc -l < "$work/r.rust") steps, identical"
}
wire() {
    python3 -I "$here/wire_gen.py" "$root/blood/fixtures" "$seed" 40000 "$work/w"
    clean "$work/wire-rust" "$work/w.bin" > "$work/w.rust"
    clean "$work/wire-blood" "$work/w.bin" > "$work/w.blood"
    python3 -I "$here/wire_cmp.py" "$work/w"
}
store() {
    mkdir "$work/sd"
    clean bash "$here/store_diff.sh" "$work/store-rust" "$work/store-blood" "$work/sd"
}
kills() { # writer, recoverer, number of this part
    mkdir "$work/k$3"
    clean python3 "$here/store_kill.py" "$work/store-$1" "$work/store-$2" "$work/k$3" 40 "$((seed + $3))"
}
config() {
    mkdir "$work/c" "$work/repos"
    cp -r "$root"/blood/{core,daemon,host,pty,cli,web,main.blood,package.blood,package.lock} "$work/c/"
    # host/assets.c takes these files in, by a path beside the package.
    mkdir -p "$work/crates/amber"
    cp -r "$root/crates/amber/assets" "$work/crates/amber/"
    for t in config git; do sed "s#@WORK@#$work#" "$here/drivers/${t}_parity_tests.blood" > "$work/c/core/${t}_parity_tests.blood"; done
    clean bash "$here/mkrepos.sh" "$work/repos" > /dev/null 2>&1
    clean "$work/config-rust" "$seed" 3000 > "$work/config.json"
    # From the folder the Blood side runs in: some cases are relative paths.
    (cd "$work/c" && clean "$work/config-rust" git "$work/repos") > "$work/git.json"
    if (cd "$work/c" && clean blood test core/config_parity_tests.blood core/git_parity_tests.blood --show-output) > "$work/c.log" 2>&1; then
        grep -ho 'reads .*\|dirs .*' "$work/c.log" | sed 's/^/config and git: /'
    else
        cut -c1-600 "$work/c.log"
        return 1
    fi
}

names=() pids=()
start() { ("$@") > "$work/out.${#names[@]}" 2>&1 & names+=("$*") pids+=($!); }
start ring
start wire
start store
start config
start kills blood rust 1
start kills blood rust 2
start kills rust blood 3
start kills rust blood 4
bad=0
for i in "${!names[@]}"; do
    if wait "${pids[$i]}"; then cat "$work/out.$i"; else echo "FAILED: ${names[$i]}"; cat "$work/out.$i"; bad=1; fi
done
[ "$bad" = 0 ] && echo "parity: all agree"
exit "$bad"
