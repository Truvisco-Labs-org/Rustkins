#!/bin/sh
# Build the Rustkins release binary with Docker and install it for hot reload.
set -eu

repo_dir=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
dest=${1:-"$HOME/.local/share/rustkins/bin"}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT HUP INT TERM

docker buildx build --target binary --output "type=local,dest=$tmp" "$repo_dir"

if [ ! -x "$tmp/rustkins" ] || ! "$tmp/rustkins" --version >/dev/null 2>&1; then
    echo "build_binary: build did not produce a runnable rustkins binary" >&2
    exit 1
fi

mkdir -p "$dest"
install -m 755 "$tmp/rustkins" "$dest/rustkins.new"
mv -f "$dest/rustkins.new" "$dest/rustkins"
echo "build_binary: installed $dest/rustkins"
