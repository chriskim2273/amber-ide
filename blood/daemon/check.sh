#!/usr/bin/env bash
# daemon/check.sh [amber binary]: check.py on the built program, inside
# blood-parity/daemon/sandbox.sh (own /tmp and processes, no network).
# Without an argument it builds the program first.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
if [ $# -gt 0 ]; then
    cp "$1" "$work/amber"
else
    "$here/../build.sh" -o "$work/amber" >/dev/null
fi
cp "$here/check.py" "$work/check.py"
"$here/../../blood-parity/daemon/sandbox.sh" "$work" python3 -I /tmp/amb/check.py /tmp/amb/amber
