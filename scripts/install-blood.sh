#!/usr/bin/env bash
# install-blood.sh: install the Blood toolchain that blood/ is built with into
# ~/.blood. It takes the release archive that Blood's own installer takes, and
# checks it against the SHA-256 written here. An installation made from that
# archive is left as it is. BLOOD_ARCHIVE_URL takes the archive from elsewhere;
# the checksum still has to match.
set -euo pipefail

version=0.0.29
sha256=9b79537d6096747979ea1d63d92a14aacd4a041ab8e1b4c6e8e74329ab421083
url="${BLOOD_ARCHIVE_URL:-https://github.com/anomalyco/blood/releases/download/v$version/blood-$version-linux-x86_64.tar.gz}"

die() { echo "install-blood.sh: $*" >&2; exit 1; }

[ "$(uname -s) $(uname -m)" = "Linux x86_64" ] || die "Linux x86_64 only"
root="$HOME/.blood" # `blood` looks for its toolchains here
dir="$root/toolchains/v$version"

if [ -e "$dir" ] || [ -L "$dir" ]; then
    if [ ! -x "$dir/blood" ] || [ "$(cat "$dir/.archive-sha256" 2>/dev/null)" != "$sha256" ]; then
        die "$dir is not from the pinned archive; move it away and run this again"
    fi
    echo "blood $version is already installed at $dir"
else
    mkdir -p "$root/toolchains"
    work="$(mktemp -d "$root/toolchains/.stage-$version.XXXXXX")"
    trap 'rm -rf -- "${work:?}"' EXIT
    echo "downloading $url"
    curl -fsSL --proto '=https,file' --retry 3 -o "$work/blood.tar.gz" "$url" || die "download failed"
    got="$(sha256sum "$work/blood.tar.gz" | cut -d' ' -f1)"
    [ "$got" = "$sha256" ] || die "wrong checksum: got $got, expected $sha256"
    mkdir "$work/new"
    tar -xzf "$work/blood.tar.gz" -C "$work/new"
    says="$(BLOOD_TOOLCHAIN=local BLOOD_TOOLCHAIN_AUTO=0 "$work/new/blood" --version)"
    case "$says" in
        "blood $version "*) ;;
        *) die "the unpacked blood says '$says'" ;;
    esac
    # What Blood's installer records, so that it sees this installation as its own.
    echo "$sha256" >"$work/new/.archive-sha256"
    echo anomalyco/blood >"$work/new/.source-repo"
    chmod 0755 "$work/new"
    mv "$work/new" "$dir"
    echo "installed blood $version at $dir"
fi

# The links that Blood's installer makes. What is there already stays.
link() { [ -e "$2" ] || [ -L "$2" ] || ln -s "$1" "$2"; }
mkdir -p "$root/bin"
link "toolchains/v$version" "$root/default"
link ../default/blood "$root/bin/blood"
link ../default/blood-dev "$root/bin/blood-dev"
echo "add $root/bin to your PATH"
