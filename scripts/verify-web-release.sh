#!/usr/bin/env bash
# Linux user-service verification. Pass the fresh build artifacts for this release.
#
# Production entry point (unchanged contract):
#   verify-web-release.sh <built-amber> <built-web-directory> <server-origin>
# additionally checks the running `amber-web.service` executable and PID.
#
# Fixtures may instead run the bundle checks alone against a private origin
# (never the live unit):
#   verify-web-release.sh --bundle-only <built-web-directory> <server-origin>
set -euo pipefail

bundle_only=0
if [[ ${1:-} == --bundle-only ]]; then
  bundle_only=1
  shift
fi

if [[ $bundle_only == 1 ]]; then
  if [[ $# != 2 ]]; then
    echo "usage: $0 --bundle-only <built-web-directory> <server-origin>" >&2
    exit 2
  fi
  binary=""
  bundle=${1%/}
  origin=${2%/}
  pid=""
else
  if [[ $# != 3 ]]; then
    echo "usage: $0 <built-amber> <built-web-directory> <server-origin>" >&2
    exit 2
  fi
  binary=$1
  bundle=${2%/}
  origin=${3%/}
  pid=$(systemctl --user show amber-web.service --property=MainPID --value)
  [[ $pid =~ ^[1-9][0-9]*$ ]]
  cmp "$binary" "/proc/$pid/exe"
fi

test -s "$bundle/index.html"
test -d "$bundle/assets"
temp=$(mktemp)
headers=$(mktemp)
trap 'rm -f "$temp" "$headers"' EXIT

# Decode a negotiated representation from stdin via Node's zlib (the same
# deterministic codecs that produced the .gz/.br siblings; no extra tools).
decode() {
  node -e '
    const zlib = require("node:zlib"), fs = require("node:fs");
    const fn = process.argv[1] === "br" ? zlib.brotliDecompressSync : zlib.gunzipSync;
    process.stdout.write(fn(fs.readFileSync(0)));
  ' "$1"
}

file_size() { wc -c < "$1" | tr -d ' '; }

# Header assertions against the most recent --dump-header capture.
expect_header() { # <grep-pattern> <description>
  grep -qiE "$1" "$headers" || { echo "FAIL: $2 (headers: $(tr '\r\n' ' ' < "$headers"))" >&2; exit 1; }
}
reject_header() {
  if grep -qiE "$1" "$headers"; then
    echo "FAIL: $2 (headers: $(tr '\r\n' ' ' < "$headers"))" >&2
    exit 1
  fi
}

checked_suffix_refusal=0
while IFS= read -r -d '' file; do
  route=${file#"$bundle/"}
  rel=$route
  # Compressed siblings are representations, not routes: they are verified
  # through negotiation below and must never be served by direct suffix.
  case $route in
    *.gz|*.br) continue ;;
  esac
  if [[ $route == index.html ]]; then route=app; fi
  url="$origin/$route"
  curl --fail --silent --show-error --max-time 15 --dump-header "$headers" "$url" > "$temp"
  cmp "$file" "$temp"
  if [[ $route == app ]]; then
    expect_header '^cache-control:[[:space:]]*no-store[[:space:]]*$' "index must stay no-store"
  fi

  # Content-hashed JS/CSS: immutable caching, Vary, and byte-exact
  # negotiated representations (decoded bytes must equal the built file).
  if [[ $rel =~ ^assets/.+-[A-Za-z0-9_-]{8}\.(js|css)$ ]]; then
    expect_header '^cache-control:[[:space:]]*public, max-age=31536000, immutable[[:space:]]*$' \
      "$rel must be immutable-cached"
    expect_header '^vary:.*accept-encoding' "$rel must Vary on Accept-Encoding"
    reject_header '^content-encoding:' "$rel identity response must not claim an encoding"
    for enc in gzip br; do
      suffix=gz; [[ $enc == br ]] && suffix=br
      encoded="$file.$suffix"
      [[ -f $encoded ]] || continue
      curl --fail --silent --show-error --max-time 15 --dump-header "$headers" \
        -H "Accept-Encoding: $enc" "$url" > "$temp"
      expect_header "^content-encoding:[[:space:]]*$enc[[:space:]]*$" "$rel must negotiate $enc"
      expect_header "^content-length:[[:space:]]*$(file_size "$encoded")[[:space:]]*$" \
        "$rel $enc Content-Length must equal the encoded sibling size"
      decode "$enc" < "$temp" | cmp - "$file"
      # HEAD agrees with GET on the negotiated representation.
      curl --fail --silent --show-error --max-time 15 --dump-header "$headers" --head \
        -H "Accept-Encoding: $enc" "$url" > /dev/null
      expect_header "^content-length:[[:space:]]*$(file_size "$encoded")[[:space:]]*$" \
        "$rel HEAD $enc Content-Length must equal the encoded sibling size"
    done
    if [[ $checked_suffix_refusal == 0 && -f "$file.gz" ]]; then
      checked_suffix_refusal=1
      if curl --silent --show-error --max-time 15 --fail "$url.gz" > /dev/null 2>&1; then
        echo "FAIL: direct compressed-suffix request $rel.gz must not be served" >&2
        exit 1
      fi
    fi
  fi
done < <(find "$bundle" -type f -print0 | sort -z)

if [[ $bundle_only == 1 ]]; then
  echo "Verified the served bundle at $origin (bundle-only; live unit not consulted)."
else
  test "$pid" = "$(systemctl --user show amber-web.service --property=MainPID --value)"
  echo "Verified the running web executable (PID $pid) and served bundle."
fi
