#!/bin/bash
# CLI transcripts of an amber binary.
#
#   run.sh <amber-binary> <output-dir>      record every case of cases.tsv
#   run.sh --compare <amber-binary> [dir]   run again and list what differs from
#                                           dir (default: expected/ beside this)
#
# Each case gets <id>.out, <id>.err and <id>.code. Everything runs inside bwrap:
# the filesystem is read-only except one temporary directory, there is no
# network, /run is empty (no user bus, no live daemon socket), the cgroup tree
# is read-only and the processes are in their own PID namespace. systemctl,
# tailscale, curl and friends are stubs. Without bwrap the script refuses.
set -u
here=$(cd "$(dirname "$0")" && pwd)

if [ "${1:-}" = --compare ]; then
    [ $# -ge 2 ] || { echo "usage: $0 --compare <amber-binary> [expected-dir]" >&2; exit 2; }
    expected=${3:-$here/expected}
    got=$(mktemp -d /tmp/amcmp.XXXXXX)
    bash "$here/run.sh" "$2" "$got" >/dev/null || { echo "run failed" >&2; rm -rf "$got"; exit 2; }
    report=$(diff -rq "$expected" "$got")
    if [ -z "$report" ]; then
        echo "no differences"; rm -rf "$got"; exit 0
    fi
    printf '%s\n' "$report" | sed "s|$got|<got>|g; s|$expected|<expected>|g"
    echo "differing files: $(printf '%s\n' "$report" | wc -l); actual output kept in $got"
    exit 1
fi

if [ "${1:-}" != --inside ]; then
    [ $# -eq 2 ] || { echo "usage: $0 <amber-binary> <output-dir>" >&2; exit 2; }
    command -v bwrap >/dev/null || { echo "bwrap is required" >&2; exit 2; }
    [ -x "$1" ] || { echo "not an executable: $1" >&2; exit 2; }
    # A fixed-length name keeps column padding stable between runs.
    work=$(mktemp -d /tmp/amcli.XXXXXX)
    trap 'rm -rf "$work"' EXIT
    mkdir -p "$work/bin" "$work/stubs" "$work/agents" "$work/out" "$work/tmp"
    cp "$1" "$work/bin/amber"
    stub() { printf '#!/bin/sh\n%s\n' "$2" > "$1"; chmod +x "$1"; }
    for s in systemctl tailscale curl journalctl launchctl xdg-open open systemd-run; do
        stub "$work/stubs/$s" 'exit 1'
    done
    # $SHELL: answers the login-shell questions, and otherwise idles as a pane.
    # The login shell sees only stubs (and fake agents), never this machine's tools.
    stub "$work/stubs/sh" 'case "${1:-}" in -lic|-lc|-c) PATH=${PATH%:/usr/bin:/bin} exec /bin/sh -c "$2";; esac
exec /bin/sleep 600'
    for a in claude grok codex opencode hermes pi muse; do stub "$work/agents/$a" 'exit 0'; done
    bwrap --ro-bind / / --dev /dev --proc /proc --tmpfs /run \
        --ro-bind /sys/fs/cgroup /sys/fs/cgroup --bind "$work" "$work" \
        --unshare-net --unshare-pid --die-with-parent --new-session \
        /usr/bin/env -i PATH=/usr/bin:/bin /bin/bash "$here/run.sh" --inside "$work" || exit 2
    mkdir -p "$2"
    rm -f "$2"/*.out "$2"/*.err "$2"/*.code
    cp "$work/out/"* "$2/"
    echo "$(ls "$work/out" | grep -c '\.code$') cases written to $2"
    exit 0
fi

# ---- inside the sandbox ----
work=$2
amber=$work/bin/amber
cd "$work" || exit 2
export TMPDIR=$work/tmp
base_path=$work/stubs:/usr/bin:/bin
[ "$(PATH=$base_path command -v systemctl)" = "$work/stubs/systemctl" ] || exit 2

fresh() { # <dir>: private HOME, state and runtime directories
    mkdir -p "$1/home/proj" "$1/state" "$1/run"
    chmod 700 "$1/run" "$1/state"
}

in_env() { # <dir> <path> <extra K=V...> -- <command...>
    local dir=$1 path=$2; shift 2
    local extra=()
    while [ "$1" != -- ]; do extra+=("$1"); shift; done
    shift
    (cd "$dir/home/proj" && exec env -i PATH="$path" HOME="$dir/home" XDG_STATE_HOME="$dir/state" \
        XDG_RUNTIME_DIR="$dir/run" TMPDIR="$TMPDIR" SHELL="$work/stubs/sh" USER=amber \
        LANG=C.UTF-8 TERM=xterm-256color "${extra[@]}" "$@")
}

# Rows below the table header come in hash-map order.
sort_rows() { # <header-regex> <file>
    awk -v head="$1" 'found { rows[++n] = $0; next } { print } $0 ~ head { found = 1 }
        END { for (i = 2; i <= n; i++) { v = rows[i]; for (j = i - 1; j >= 1 && rows[j] > v; j--) rows[j+1] = rows[j]; rows[j+1] = v }
              for (i = 1; i <= n; i++) print rows[i] }' "$2" > "$2.sorted"
    mv "$2.sorted" "$2"
}

normalize() { # <kind> <file>
    local kind=$1 file=$2
    sed -i -E \
        -e "s|$work/(off\|on)\.d|<TMP>|g" -e "s|$work|<TMP>|g" \
        -e 's|[^ "]*/infra/daemon/install\.sh|<REPO>/infra/daemon/install.sh|g' \
        -e 's|<amber-repo>|<amber-repo>|g' \
        -e 's/\b0\.0\.2\b/<VERSION>/g' \
        "$file"
    case $kind in
        token) sed -i -E 's/#t=[A-Za-z0-9_+\/=-]+/#t=<TOKEN>/g' "$file" ;;
        # Ages, free space and counts of the state volume.
        health) sed -i -E \
            -e 's/[0-9]+(\.[0-9]+)? ?(B|KiB|MiB|GiB|TiB|KB|MB|GB|TB|K|M|G)\b/<SIZE>/g' \
            -e 's/[0-9]+ ?(s|m|h|d) ago/<AGE> ago/g' \
            -e 's/[0-9]+ inodes?/<N> inodes/g' "$file" ;;
        num) sed -i -E 's/[0-9]+(\.[0-9]+)?/<N>/g; s/ +/ /g' "$file"
             sort_rows '^session current ' "$file" ;;
        # The process table: figures differ in width, so squeeze spaces too.
        top) sed -i -E 's/[0-9]+(\.[0-9]+)?/<N>/g; s/ +/ /g; s/<N> ?(B|KB|MB|GB|K|M|G|s|m|h)\b/<N>/g' "$file"
             sort_rows 'COUNT/ID PANE' "$file" ;;
        json) /usr/bin/python3 -I - "$file" <<'PY'
import json, sys
path = sys.argv[1]
text = open(path).read()
def norm(v):
    if isinstance(v, str):
        # Clock-derived ids travel as strings of digits.
        return "0" if v.isdigit() and len(v) >= 10 else v
    if isinstance(v, bool) or v is None:
        return v
    if isinstance(v, (int, float)):
        return 0
    if isinstance(v, list):
        return [norm(x) for x in v]
    # The daemon lists panes in hash-map order: sort them by name.
    v = {k: (sorted(x, key=lambda r: r["name"]) if k in ("sessions", "panes") and isinstance(x, list) else x)
         for k, x in v.items()}
    # Sample histories grow with time: keep the keys, drop the samples.
    return {k: ({h: "<samples>" for h in x} if k == "history" and isinstance(x, dict) else
                norm(x)) for k, x in v.items()}
try:
    value = json.loads(text)
except ValueError:
    sys.exit(0)
# Keep the wire's key order.
open(path, "w").write(json.dumps(norm(value), indent=2, ensure_ascii=False) + "\n")
PY
        ;;
    esac
}

run_case() { # <id> <dir> <token...>
    local id=$1 dir=$2; shift 2
    local extra=() path=$base_path stdin= norm=none args=() a
    while [ $# -gt 0 ]; do
        case $1 in
            env:FAKE_AGENTS=*) path=$work/agents:$base_path; shift ;;
            env:*) extra+=("${1#env:}"); shift ;;
            stdin:*) stdin=${1#stdin:}; shift ;;
            norm:*) norm=${1#norm:}; shift ;;
            *) break ;;
        esac
    done
    for a in "$@"; do
        a=${a//'{CWD}'/$dir/home/proj}
        a=${a//'{HOME}'/$dir/home}
        args+=("$a")
    done
    printf '%s' "$stdin" | in_env "$dir" "$path" "${extra[@]}" -- \
        timeout 30 "$amber" "${args[@]}" >"$work/out/$id.out" 2>"$work/out/$id.err"
    echo "${PIPESTATUS[1]}" > "$work/out/$id.code"
    normalize "$norm" "$work/out/$id.out"
    normalize "$norm" "$work/out/$id.err"
}

daemon_pid=
start_daemon() {
    fresh "$work/on.d"
    in_env "$work/on.d" "$base_path" -- "$amber" daemon >"$work/daemon.log" 2>&1 &
    daemon_pid=$!
    local i
    for i in $(seq 100); do
        in_env "$work/on.d" "$base_path" -- "$amber" ls >/dev/null 2>&1 && return 0
        sleep 0.1
    done
    # Record the daemon cases anyway: their differences are the report.
    echo "private daemon did not start:" >&2; head -20 "$work/daemon.log" >&2
}

while IFS=$'\t' read -r -a f <&3; do
    [[ ${f[0]} == \#* ]] && continue
    id=${f[0]} mode=${f[1]}
    if [ "$mode" = on ]; then
        if [ -z "$daemon_pid" ]; then
            start_daemon
            sleep 1 # the first usage poll
        fi
        run_case "$id" "$work/on.d" "${f[@]:2}"
    else
        # A fresh home per case, at one path so that lengths never differ.
        rm -rf "$work/off.d"
        fresh "$work/off.d"
        run_case "$id" "$work/off.d" "${f[@]:2}"
    fi
done 3< "$here/cases.tsv"

if [ -n "$daemon_pid" ]; then
    kill "$daemon_pid" 2>/dev/null
    wait "$daemon_pid" 2>/dev/null
fi
exit 0
