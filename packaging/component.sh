#!/bin/bash
# usage: [NEXUS_UPDATE_URL=<address>] packaging/component.sh worker-<windows-x64|macos-arm64|linux-x64|linux-arm64> <x.y.z>
# Use WSL for Windows, an Apple silicon Mac for macOS, and a matching Linux machine for the Linux worker.
set -euo pipefail
if ! [[ $# = 2 && $1 =~ ^worker-(windows-x64|macos-arm64|linux-x64|linux-arm64)$ && $2 =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    sed -n 's/^# usage: /usage: /p' "$0" >&2
    exit 2
fi
cd "$(dirname "$0")/.."

platform=${1#*-} version=$2
suffix=""
case $platform in
    windows-x64) suffix=.exe ;;
    macos-arm64)
        if [ "$(uname -sm)" != "Darwin arm64" ]; then
            echo "Build for macOS on a Mac with an Apple chip." >&2
            exit 1
        fi
        export MACOSX_DEPLOYMENT_TARGET=13.3
        # shellcheck source=packaging/macos/sign.sh
        . packaging/macos/sign.sh
        ;;
esac
target=$(cargo metadata --locked --no-deps --format-version 1 | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
[ -n "$target" ]
out=$target/installer
mkdir -p "$out"
file=$out/$1-$version$suffix
export NEXUS_UPDATE_URL="${NEXUS_UPDATE_URL:-}"
export NEXUS_WORKER_VERSION="$version"
builder=(cargo)
case $platform in
    windows-x64) builder+=(xwin); triple=x86_64-pc-windows-msvc ;;
    macos-arm64) triple=aarch64-apple-darwin ;;
    linux-x64) triple=x86_64-unknown-linux-gnu ;;
    linux-arm64) triple=aarch64-unknown-linux-gnu ;;
esac
"${builder[@]}" build --release --locked --target "$triple" --bin nexus-worker
cp "$target/$triple/release/nexus-worker$suffix" "$file"
if [ "$platform" = macos-arm64 ]; then
    sign --identifier "io.n2ns.nexus-next.worker" "$file"
    codesign --verify --strict "$file"
fi
echo "$file"
