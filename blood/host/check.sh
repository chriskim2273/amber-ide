#!/usr/bin/env bash
# host/check.sh: the outside test of the C entry and the trap boundary.
#
# `blood test` can't do this: a trap in a test executable is not contained.
# This builds the program as build.sh ships it (dev, release, static), once
# with --selftest for the scenarios in selftest.blood and once normally for the
# command line. Needs blood, clang and a musl C compiler. Touches no daemon.
set -u

here="$(cd "$(dirname "$0")/.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
failed=0
n=500

ok() { echo "  ok   $1"; }
bad() {
    echo "  FAIL $1"
    failed=1
}
is() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: got '$2', want '$3'"; fi; }
at_most() { if [ "$2" -le "$3" ]; then ok "$1: $2 (limit $3)"; else bad "$1: $2, limit $3"; fi; }

# run NAME ARGS...: output in $log, exit status in $rc.
run() {
    log="$work/out.log"
    timeout 120 "$bin" __selftest "$@" >"$log" 2>&1
    rc=$?
}
has() { if grep -qF -- "$2" "$log"; then ok "$1"; else bad "$1: no '$2'"; tail -5 "$log"; fi; }
count() { grep -c -- "$1" "$log"; }
# field before|after NAME
field() { sed -n "s/^$1 .*\b$2=\([0-9]*\).*/\1/p" "$log"; }
per_trap() { echo $((($(field after "$1") - $(field before "$1")) / n)); }

# traps LABEL KIND WORDS RSS_LIMIT
traps() {
    run traps "$n" "$2" "$3"
    is "$1: exit" "$rc" 0
    has "$1: every worker trapped with its code" "traps=$n wrong=0"
    is "$1: one report per trap" "$(count "^amber: worker 'trap-")" $((n + 50))
    is "$1: no thread left" "$(field after threads)" 1
    is "$1: descriptors" "$(field after fds)" "$(field before fds)"
    # A thread stack left mapped would be 8192 KiB per trap. A trap that
    # abandons heap blocks keeps that thread's 1 MiB arena mapped (measured:
    # 1028 KiB); one that abandons nothing keeps nothing.
    at_most "$1: address space per trap, KiB" "$(per_trap vmsize)" 1200
    at_most "$1: resident memory per trap, KiB" "$(per_trap vmrss)" "$4"
}

for flavour in dev release static; do
    case $flavour in
        dev) flags=(--dev) ;;
        release) flags=() ;;
        static) flags=(--static) ;;
    esac
    echo "== $flavour"
    bin="$work/$flavour-selftest"
    "$here/build.sh" "${flags[@]}" --selftest -o "$bin" >"$work/build.log" 2>&1 || {
        bad "build --selftest"
        cat "$work/build.log"
        continue
    }
    # Named `amber`: usage lines show the file name of the program.
    mkdir -p "$work/$flavour.d"
    plain="$work/$flavour.d/amber"
    "$here/build.sh" "${flags[@]}" -o "$plain" >"$work/build.log" 2>&1 || {
        bad "build"
        cat "$work/build.log"
        continue
    }

    run args "" $'a\nb' $'\xff\x01' "two words" ""
    is "arguments arrive unchanged" "$(tr '\n' '|' <"$log")" "arg |arg 610a62|arg ff01|arg 74776f20776f726473|arg |"

    run signals
    blocked=$((16#$(sed -n 's/.*blocked=\([0-9a-f]*\).*/\1/p' "$log")))
    ignored=$((16#$(sed -n 's/.*ignored=\([0-9a-f]*\).*/\1/p' "$log")))
    caught=$((16#$(sed -n 's/.*caught=\([0-9a-f]*\).*/\1/p' "$log")))
    is "SIGINT and SIGTERM blocked" $((blocked & 0x4002)) $((0x4002))
    is "SIGPIPE has a handler, so a child gets the default" "$((caught & 0x1000)) $((ignored & 0x1000))" "4096 0"
    has "one thread when Blood starts" "threads=1"

    traps "all four kinds" 0 0 16
    has "the report names function, file and line" "amber.host.trap_now at host/selftest.blood:"
    for code in bounds_check integer_overflow division_by_zero assertion_failed; do
        has "$code contained" "$code"
    done
    traps "index trap over 64 KiB of heap" 1 8192 96

    run echo "$n"
    has "normal results arrive" "echo sum=$((n * (n - 1) / 2))"
    is "descriptors after normal workers" "$(field after fds)" "$(field before fds)"

    run crowd 100
    is "crowd: exit" "$rc" 0
    is "crowd: every trap has its own whole report" \
        "$(grep -c "^amber: worker 'crowd-[0-9]*' trapped: code 4: .*host/selftest.blood:" "$log") $(grep -o "^amber: worker 'crowd-[0-9]*'" "$log" | sort -u | wc -l)" "50 50"
    has "100 at once, half trapping" "crowd trapped=50 done=50"
    is "crowd: no thread left" "$(field after threads)" 1
    is "crowd: descriptors" "$(field after fds)" "$(field before fds)"

    run nest
    has "a worker starts and joins a worker" "nest done 2"

    run backstop
    has "the join alone contains a trap" "backstop trapped 4"
    has "a thread that trapped outside the export counts as finished" "backstop finished=true"

    run stay "$work/$flavour.flag"
    has "a running long-lived worker is not reaped" "early=0 running=1"
    has "its end is reported" "ended timer done 0"

    # No thread can be started: the spawn fails, and nothing is left behind.
    if [ "$(id -u)" != 0 ] && command -v prlimit >/dev/null; then
        log="$work/out.log"
        timeout 120 prlimit --nproc=1 "$bin" __selftest nothread >"$log" 2>&1
        rc=$?
        is "no thread available: exit" "$rc" 0
        has "the spawn reports it" "cannot start worker thread"
        has "and closes the descriptors it was given" "nothread closed=true"
    fi

    run full
    is "full box table: exit" "$rc" 0
    is "full box table: threads refused" "$(count "^full free=[0-2] cannot start worker thread echo: ")" 3
    has "full box table: three free boxes are enough" "full free=3 done 7"

    run lock
    is "poisoned lock: exit" "$rc" 101
    has "the lock is seen as poisoned" "locker trapped 4 poisoned=true"
    has "a later locker traps and is contained" "second trapped 5"
    has "the abort says why" "amber: fatal: a worker trapped while holding the session table lock"
    is "nothing runs after the abort" "$(count "NOT ABORTED")" 0

    # The terminal after a trap, in a pty of its own (util-linux `script`).
    log="$work/out.log"
    timeout 60 script -qec "stty ixany; stty -g; '$bin' __selftest tty-trap; echo \" rc=\$?\"; stty -g" /dev/null </dev/null |
        tr -d '\r' >"$log"
    has "trap in raw mode: raw mode was on" "raw=0"
    has "and the armed bytes are written before the report" "<undone>amber: trapped: code"
    has "and it exits 101" " rc=101"
    is "and the settings are as before" "$(tail -1 "$log")" "$(head -1 "$log")"

    run main-trap
    is "trap on the main thread: exit" "$rc" 101
    has "and it is reported" "amber: trapped: code 1"

    bin="$plain"
    for name in err.version err.version-short; do
        arg=--version
        [ $name = err.version-short ] && arg=-V
        "$bin" $arg >"$work/o" 2>"$work/e"
        is "$arg: exit" "$?" "$(cat "$here/fixtures/cli/expected/$name.code")"
        if cmp -s "$work/o" "$here/fixtures/cli/expected/$name.out" &&
            cmp -s "$work/e" "$here/fixtures/cli/expected/$name.err"; then
            ok "$arg: same bytes as the Rust build"
        else
            bad "$arg: differs from fixtures/cli/expected/$name"
        fi
    done
    "$bin" __selftest main-trap >"$work/o" 2>&1
    is "the normal binary has no self-test" "$? $(head -1 "$work/o")" "2 error: unrecognized subcommand '__selftest'"
    # No daemon at that path: the message can't be written, as in the Rust build.
    "$bin" ls --socket "$work/none.sock" 2>&-
    is "closed stderr is harmless" "$?" 1
    # Output that can't be written ends the command as Rust's println! does.
    mkdir -p "$work/home"
    HOME="$work/home" "$bin" ctl install-codex-skill >/dev/full 2>"$work/e"
    is "full standard output" "$? $(cat "$work/e")" "101 failed printing to stdout: No space left on device (os error 28)"
    echo "  size $(stat -c %s "$plain") bytes"
done

if command -v file >/dev/null 2>&1 && [ -f "$work/static.d/amber" ]; then
    case "$(file -b "$work/static.d/amber")" in
        *"statically linked"* | *"static-pie linked"*) ok "the static build is static" ;;
        *) bad "the static build is dynamic: $(file -b "$work/static.d/amber")" ;;
    esac
fi

if [ "$failed" = 0 ]; then echo "check.sh: all passed"; else echo "check.sh: FAILED"; fi
exit "$failed"
