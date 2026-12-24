#!/bin/sh
# Build and package a relocatable macOS binary archive for ACP Registry distribution.
set -eu
cd "$(dirname "$0")"
ROOT=$(pwd -P)
CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-"$ROOT/target"}
OUT_DIR=${OUT_DIR:-"$CARGO_TARGET_DIR/dist"}

./build-release.sh

binary="$CARGO_TARGET_DIR/release/dots-acp"
version=$("$binary" --version)
arch=$(uname -m)
case "$arch" in
    arm64|aarch64) target="darwin-aarch64" ;;
    x86_64)        target="darwin-x86_64" ;;
    *)
        echo "Unsupported macOS architecture: $arch" >&2
        exit 1
        ;;
esac

mkdir -p "$OUT_DIR"
OUT_DIR=$(cd "$OUT_DIR" && pwd -P)
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

cp "$binary" "$stage/dots-acp"
chmod 0755 "$stage/dots-acp"

archive_name="dots-acp-${version}-${target}.tar.gz"
archive_path="$OUT_DIR/$archive_name"
COPYFILE_DISABLE=1 tar -C "$stage" -czf "$archive_path" dots-acp

# Smoke-test extraction and passive commands in a clean HOME.
verify=$(mktemp -d)
trap 'rm -rf "$stage" "$verify"' EXIT
tar -C "$verify" -xzf "$archive_path"
clean_home="$verify/home"
mkdir -p "$clean_home"
HOME="$clean_home" "$verify/dots-acp" --version >/dev/null
HOME="$clean_home" "$verify/dots-acp" --help >/dev/null
HOME="$clean_home" "$verify/dots-acp" --check >/dev/null
if [ -n "$(ls -A "$clean_home")" ]; then
    echo "Passive CLI check wrote into clean HOME." >&2
    exit 1
fi

sha=$(shasum -a 256 "$archive_path" | awk '{print $1}')
printf '%s  %s\n' "$sha" "$archive_name" > "$archive_path.sha256"
echo "Archive: $archive_path"
echo "Target:  $target"
echo "SHA-256: $sha"
