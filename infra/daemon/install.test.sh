#!/usr/bin/env bash
# install.test.sh: which programs install.sh builds and installs. Everything it
# starts is a fake, in a temporary HOME: no service manager is reached.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
repo="$TMP/repo"
mkdir -p "$repo/infra/daemon" "$repo/scripts" "$TMP/fakes" "$TMP/tools"
cp "$ROOT"/infra/daemon/{install.sh,amber.service,com.amber-ide.daemon.plist.in} "$repo/infra/daemon/"
for tool in bash env dirname mkdir install sed chmod cat rm; do
    ln -s "$(command -v "$tool")" "$TMP/tools/$tool"
done

fake() {
    printf '#!/usr/bin/env bash\n%s\n' "$2" >"$1"
    chmod +x "$1"
}
# A program that says what built it, and notes how it was called.
program() { printf '#!/usr/bin/env bash\n# %s\necho "amber $*" >>"$FAKE_LOG"\n' "$1"; }
program blood >"$TMP/from-blood"
program rust >"$TMP/from-cargo"
fake "$TMP/fakes/uname" 'case "${1:-}" in -m) echo "$FAKE_ARCH" ;; *) echo "$FAKE_OS" ;; esac'
fake "$TMP/fakes/cargo" 'echo "cargo $*" >>"$FAKE_LOG"
mkdir -p target/release
cat "$FAKE_TMP/from-cargo" >target/release/amber
cat "$FAKE_TMP/from-cargo" >target/release/amber-router'
for tool in systemctl loginctl launchctl; do
    fake "$TMP/fakes/$tool" "echo \"$tool \$*\" >>\"\$FAKE_LOG\""
done
fake "$repo/scripts/dist.sh" 'echo "dist.sh $AMBER_DIST_DIR" >>"$FAKE_LOG"
[[ -z "${FAKE_DIST_FAILS:-}" ]] || exit 2
mkdir -p "$AMBER_DIST_DIR"
cat "$FAKE_TMP/from-blood" >"$AMBER_DIST_DIR/amber-linux-x86_64"
cat "$FAKE_TMP/from-cargo" >"$AMBER_DIST_DIR/amber-router-linux-x86_64"'

home="$TMP/home"
bin="$home/.local/bin"
# run <os> <arch>: a fresh HOME that already has an older amber.
run() {
    rm -rf "${home:?}" "${repo:?}/dist" "${repo:?}/target" "${TMP:?}/log"
    mkdir -p "$bin"
    echo old >"$bin/amber"
    (cd "$TMP" && env -i HOME="$home" USER=someone PATH="$TMP/fakes:$TMP/tools" FAKE_TMP="$TMP" \
        FAKE_LOG="$TMP/log" FAKE_OS="$1" FAKE_ARCH="$2" FAKE_DIST_FAILS="${FAKE_DIST_FAILS:-}" \
        bash "$repo/infra/daemon/install.sh" >"$TMP/out" 2>&1)
}
fail() {
    echo "install: FAIL: $1" >&2
    cat "$TMP/out" "$TMP/log" >&2
    exit 1
}
built_by() { grep -q "^# $1\$" "$bin/$2" || fail "$2 is not from $1"; }

# Linux x86_64: the Blood program, from the script that also packages it.
run Linux x86_64 || fail 'Linux x86_64'
built_by blood amber
built_by rust amber-router
grep -qx "dist.sh $repo/dist" "$TMP/log" || fail 'dist.sh was not used'
if grep -q '^cargo' "$TMP/log"; then fail 'cargo was used for amber'; fi
grep -q '^systemctl --user restart amber.service' "$TMP/log" || fail 'the service was not restarted'

# When that build fails, there is no other one, and nothing is replaced.
if FAKE_DIST_FAILS=1 run Linux x86_64; then fail 'a failed build passed'; fi
[[ "$(cat "$bin/amber")" == old ]] || fail 'the old amber was replaced after a failed build'
[[ "$(cat "$TMP/log")" == "dist.sh $repo/dist" ]] || fail 'it went on after a failed build'

# Blood has no build for the others.
for host in 'Linux aarch64' 'Darwin arm64' 'Darwin x86_64'; do
    read -r os arch <<<"$host"
    run "$os" "$arch" || fail "$host"
    built_by rust amber
    built_by rust amber-router
    if grep -q '^dist.sh' "$TMP/log"; then fail "$host used dist.sh"; fi
done

echo 'install: PASS'
