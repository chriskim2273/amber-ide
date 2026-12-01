#!/usr/bin/env bash
# Linux user-service verification. Pass the fresh build artifacts for this release.
set -euo pipefail
if [[ $# != 3 ]]; then
  echo "usage: $0 <built-amber> <built-web-directory> <server-origin>" >&2
  exit 2
fi
binary=$1
bundle=$2
origin=${3%/}
pid=$(systemctl --user show amber-web.service --property=MainPID --value)
[[ $pid =~ ^[1-9][0-9]*$ ]]
cmp "$binary" "/proc/$pid/exe"
test -s "$bundle/index.html"
test -d "$bundle/assets"
temp=$(mktemp)
trap 'rm -f "$temp"' EXIT
while IFS= read -r -d '' file; do
  route=${file#"$bundle/"}
  if [[ $route == index.html ]]; then route=app; fi
  curl --fail --silent --show-error --max-time 15 "$origin/$route" > "$temp"
  cmp "$file" "$temp"
done < <(find "$bundle" -type f -print0)
test "$pid" = "$(systemctl --user show amber-web.service --property=MainPID --value)"
echo "Verified the running web executable (PID $pid) and served bundle."
