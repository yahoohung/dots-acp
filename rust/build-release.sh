#!/bin/sh
# Build a relocatable binary without embedding local checkout/toolchain paths.
set -eu
cd "$(dirname "$0")"
ROOT=$(pwd -P)
CARGO_HOME=${CARGO_HOME:-"$HOME/.cargo"}
RUSTUP_HOME=${RUSTUP_HOME:-"$HOME/.rustup"}
CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-"$ROOT/target"}
mkdir -p "$CARGO_TARGET_DIR"
CARGO_TARGET_DIR=$(cd "$CARGO_TARGET_DIR" && pwd -P)
export CARGO_TARGET_DIR CARGO_HOME RUSTUP_HOME
export CARGO_ENCODED_RUSTFLAGS
CARGO_ENCODED_RUSTFLAGS=$(printf '%s\037%s\037%s\037%s' \
    "--remap-path-prefix=$ROOT=." \
    "--remap-path-prefix=$CARGO_HOME=/cargo" \
    "--remap-path-prefix=$RUSTUP_HOME=/rustup" \
    "--remap-path-prefix=$CARGO_TARGET_DIR=/target")
cargo build --locked --release
binary="$CARGO_TARGET_DIR/release/dots-acp"
if strings "$binary" | grep -F -q -e "$ROOT/" -e "$HOME/" -e "$CARGO_HOME/" -e "$RUSTUP_HOME/" -e "$CARGO_TARGET_DIR/"; then
    echo 'Release artifact contains a machine-specific build path.' >&2
    exit 1
fi
"$binary" --version
shasum -a 256 "$binary" | awk '{print $1 "  dots-acp"}'
