#!/usr/bin/env bash
# stress.sh <amber binary> [seed] [seconds of load before the first kill]:
# stress.py in sandbox.sh, about 50 s.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/bin" "$work/fake" "$work/harness"
cp "$1" "$work/bin/amber"
for name in fakesh claude codex grok opencode pi muse hermes; do
    cp "$here/fake.py" "$work/fake/$name"
    chmod 755 "$work/fake/$name"
done
cp "$here/session.py" "$here/stress.py" "$work/harness/"
"$here/sandbox.sh" "$work" timeout -s KILL 300 python3 -I /tmp/amb/harness/stress.py "${2:-$RANDOM}" "${3:-20}"
