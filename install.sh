#!/bin/sh
# Install the signed macOS release in a user-owned directory.
set -eu
version=0.6.0
dest=${DOTS_ACP_INSTALL_DIR:-"$HOME/.local/bin"}
[ "$(uname -s)" = Darwin ] || { echo "macOS required" >&2; exit 1; }
case "$(uname -m)" in
  arm64|aarch64) arch=aarch64; digest=249d3d21ab185c5ec80013a1f9ab55f9673b480b776c7a14bad26c87eb15944b ;;
  x86_64) arch=x86_64; digest=5e3c625b200ef7ede363b69a71f32daa95a2c1c18335c088c16061dc0bd8eac3 ;;
  *) echo "Unsupported Mac architecture" >&2; exit 1 ;;
esac
archive="dots-acp-$version-darwin-$arch.tar.gz"
url="https://github.com/yahoohung/dots-acp/releases/download/v$version/$archive"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
curl --proto '=https' --proto-redir '=https' -fsSL --retry 3 "$url" -o "$tmp/$archive"
(cd "$tmp" && printf '%s  %s\n' "$digest" "$archive" | shasum -a 256 -c -)
tar -xzf "$tmp/$archive" -C "$tmp" dots-acp
/usr/bin/codesign --verify --strict -R='anchor apple generic and identifier "io.github.yahoohung.dots-acp" and certificate leaf[field.1.2.840.113635.100.6.1.13] exists' "$tmp/dots-acp"
mkdir -p "$dest"
install -m 0755 "$tmp/dots-acp" "$dest/dots-acp"
echo "Installed $dest/dots-acp"
"$dest/dots-acp" --version
