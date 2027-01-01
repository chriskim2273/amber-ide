#!/bin/sh
# dispatch.sh <daemon binary> <command binary> <dir> <dir as the tests see it>:
# make <dir>/amber. The first binary serves daemon, run, hook and __cgroup-exec,
# the second every other command. So the daemon is judged before the commands
# are ported, and one build's commands against the other build's daemon.
set -e
mkdir -p "$3"
if cmp -s "$1" "$2"; then
    cp "$1" "$3/amber"
    exit
fi
mkdir "$3/daemon" "$3/cli"
cp "$1" "$3/daemon/amber"
cp "$2" "$3/cli/amber"
cat >"$3/amber" <<END
#!/bin/sh
case "\$1" in
daemon | run | hook | __cgroup-exec) exec $4/daemon/amber "\$@" ;;
esac
exec $4/cli/amber "\$@"
END
chmod 755 "$3/amber"
