#!/usr/bin/env bash
# cgroup_check.sh [BINARY]
#
# The checks that need a real delegated cgroup (Rust keeps them ignored). It
# builds the check program unless one is given, and runs it inside a transient
# scope in a slice of its own. It writes only below that scope, and removes it.
# Needs a systemd user manager; set XDG_RUNTIME_DIR and
# DBUS_SESSION_BUS_ADDRESS to reach it.
#
# With CGROUP_CHECK_TRACE=FILE the program's cgroup system calls are written to
# FILE, normalised, so that two builds can be compared.
set -u
here="$(cd "$(dirname "$0")" && pwd)"

if [ "${1:-}" != --inside ]; then
    work="$(mktemp -d "${TMPDIR:-/var/tmp}/bloodcheck.XXXXXX")" || exit 1
    slice="bloodcheck$$.slice"
    trap 'systemctl --user stop "$slice" >/dev/null 2>&1; rm -rf "$work"' EXIT
    bin="${1:-}"
    if [ -z "$bin" ]; then
        bin="$work/probe"
        "$here/cgroup_check/build.sh" "$bin" >"$work/build.log" 2>&1 || { cat "$work/build.log"; echo "FAIL build"; exit 1; }
    fi
    systemd-run --user --scope --quiet --collect -p Delegate=yes -p MemoryMax=2G -p MemorySwapMax=256M \
        --slice="$slice" --unit="bloodcheck$$" -- "$here/cgroup_check.sh" --inside "$(realpath "$bin")" "$work"
    status=$?
    group="$(systemctl --user show -p ControlGroup --value "$slice" 2>/dev/null)"
    systemctl --user stop "$slice" >/dev/null 2>&1
    left="$(find "/sys/fs/cgroup/user.slice/user-$(id -u).slice/user@$(id -u).service" -type d -name "*bloodcheck$$*" 2>/dev/null)"
    if [ -z "$left" ]; then echo "ok   cgroups removed (${group:-slice already gone})"; else echo "FAIL left behind: $left"; status=1; fi
    exit $status
fi

bin="$2"
work="$3"
scope="/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)"
case "$scope" in */bloodcheck*.scope) ;; *) echo "FAIL not in the scope: $scope"; exit 1 ;; esac
svc="$scope/svc"
# This shell and the tracer stay out of the group the program takes over.
mkdir "$scope/driver" "$svc" && echo $$ >"$scope/driver/cgroup.procs" && echo "+memory +cpu +pids" >"$scope/cgroup.subtree_control" || exit 1

failed=0
check() { # check NAME EXPECTED ACTUAL
    if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected '$2', got '$3'"; failed=1; fi
}
mkfifo "$work/go"
n=0
reached() { # wait until the program has stopped for the n-th time
    n=$((n + 1))
    for _ in $(seq 400); do
        [ "$(grep -c '^waiting$' "$work/out")" -ge "$n" ] && return 0
        sleep 0.05
    done
    echo "FAIL the program never reached pause $n"; cat "$work/out"; exit 1
}
go() { timeout 20 sh -c 'echo go >"$1"' sh "$work/go"; }
answer() { sed -n "s/^$1 //p" "$work/out" | sed -n "${2:-1}p"; }
w1="$svc/session-1/workload"
into() { # into GROUP COMMAND...: run COMMAND as a member of GROUP
    local group="$1"; shift
    sh -c 'echo $$ >"$1/cgroup.procs" || exit 97; shift; exec "$@"' sh "$group" "$@"
}

W="wait:$work/go"
steps=(create:1 create:2 weights:1 limit:1:524288 freeze:1 frozen:1 thaw:0 unlimit:1 limit:1:524288 "$W"
       freeze:1 pids:1 create:1 pids:1 frozen:1 limit:1:524288 "$W"
       kills:1 hits:1 "$W" kills:1 freeze:1 pids:1 killw:1 frozen:1 "$W" kill:1 remove:1 remove:2)
tracer=()
[ -n "${CGROUP_CHECK_TRACE:-}" ] && tracer=(strace -f -y -qq -s 200 -o "$work/strace" -e trace=mkdir,mkdirat,rmdir,unlinkat,openat,write,setxattr,kill,newfstatat,statx,stat)
: >"$work/out"
${tracer[@]+"${tracer[@]}"} sh -c 'echo $$ >"$1/cgroup.procs" || exit 97; shift; exec "$@"' sh "$svc" "$bin" life "${steps[@]}" >"$work/out" 2>&1 &
program=$!

reached
check "containment is on, with CPU weights" "enabled=true cpu=true" "$(head -1 "$work/out")"
check "the program moved to _daemon" 1 "$(wc -l <"$svc/_daemon/cgroup.procs")"
check "daemon memory.low" 134217728 "$(cat "$svc/_daemon/memory.low")"
check "daemon cpu.weight" 10000 "$(cat "$svc/_daemon/cpu.weight")"
check "focused cpu.weight" 1000 "$(cat "$svc/session-1/cpu.weight")"
check "background cpu.weight" 100 "$(cat "$svc/session-2/cpu.weight")"
check "memory.max" 536870912 "$(cat "$w1/memory.max")"
check "memory.swap.max" 67108864 "$(cat "$w1/memory.swap.max")"
check "memory.high" 520093696 "$(cat "$w1/memory.high")"
check "freeze" "ok true" "$(answer freeze:1)"
check "frozen is read back" true "$(answer frozen:1)"
check "thaw_all" "ok 1" "$(answer thaw:0)"

# isolated_delegated_cgroup_places_workloads_and_weights_sessions
for role in supervisor workload; do
    got="$(into "$svc/_daemon" "$bin" place 2 "$role" cat /proc/self/cgroup)"
    check "a launcher lands in session-2/$role" "0::${svc#/sys/fs/cgroup}/session-2/$role" "$got"
done
# real_nested_cgroup_cleanup, and recovery from a group a crash left populated
mkdir "$w1/nested"
into "$w1/nested" sleep 300 >/dev/null 2>&1 &
nested=$!
into "$w1" sleep 300 >/dev/null 2>&1 &
sleeper=$!
for _ in $(seq 100); do [ "$(cat "$w1/nested/cgroup.procs" "$w1/cgroup.procs" | wc -l)" = 2 ] && break; sleep 0.02; done
go; reached
check "pids include the nested group" 2 "$(answer pids:1 1)"
wait "$sleeper"; check "the leftover job was killed" 137 "$?"
wait "$nested"; check "the nested job was killed" 137 "$?"
check "the group was made again, empty" 0 "$(answer pids:1 2)"
check "and not frozen" false "$(answer frozen:1 2)"
check "the nested group is gone" no "$([ -e "$w1/nested" ] && echo yes || echo no)"

# a_runaway_job_is_killed_and_named_while_its_shell_lives (the cgroup's part)
into "$w1" sleep 300 >/dev/null 2>&1 &
shell=$!
into "$w1" sh -c 'echo 800 >/proc/self/oom_score_adj; exec python3 -I -c "x = b\"x\" * (1 << 30)"' >/dev/null 2>&1
check "the runaway job was killed" 137 "$?"
check "its shell lives" yes "$(kill -0 "$shell" 2>/dev/null && echo yes || echo no)"
go; reached
check "the kill is counted" "ok some 1" "$(answer kills:1)"
check "the limit was hit" yes "$([ "$(answer hits:1 | sed 's/some //')" -ge 1 ] 2>/dev/null && echo yes || echo no)"

# a_job_that_streams_a_file_twice_its_limit_is_not_killed
into "$w1" sh -c 'dd if=/dev/zero of="$1" bs=1M count=1024 status=none && cat "$1" >/dev/null' sh "$work/big"
check "a job streaming twice its limit finishes" 0 "$?"
rm -f "$work/big"
go; reached
check "no further kill" "ok some 1" "$(answer kills:1 2)"

# a_runaway_pane_is_paused_...: a paused workload can still be ended
check "a pane with a job pauses" "ok true" "$(answer freeze:1 2)"
check "kill_workload" "ok true" "$(answer killw:1)"
check "and leaves it thawed" false "$(answer frozen:1 3)"
wait "$shell"; check "the paused shell was killed" 137 "$?"

go
wait "$program"; check "the program ended" 0 "$?"
check "kill_session" "ok true" "$(answer kill:1)"
check "both sessions removed" "" "$(ls -d "$svc"/session-* 2>/dev/null)"
echo "--- program"
cat "$work/out"

if [ -n "${CGROUP_CHECK_TRACE:-}" ]; then
    python3 -I "$here/cgroup_check/normalise.py" "$work/strace" "$svc" >"$CGROUP_CHECK_TRACE"
fi
exit $failed
