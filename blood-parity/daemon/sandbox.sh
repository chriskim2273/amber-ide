#!/bin/sh
# sandbox.sh <dir seen as /tmp/amb> <command...>: the command sees the whole file
# system read-only, its own /tmp, no network, no processes of ours, no control
# groups and none of the user's amber, agent or systemd state. Everything it
# started dies with it.
work=$1
shift
real=$(getent passwd "$(id -u)" | cut -d: -f6)
for d in "$real/.local/state" "$real/.local/share" "$real/.local/bin" "$real/.config" \
    "$real/.claude" "$real/.codex" "$real/.pi"; do
    [ -d "$d" ] && set -- --tmpfs "$d" "$@"
done
exec bwrap --ro-bind / / --dev /dev --proc /proc --tmpfs /sys/fs/cgroup --tmpfs /run/user \
    --tmpfs /tmp --bind "$work" /tmp/amb --unshare-pid --unshare-net --die-with-parent "$@"
