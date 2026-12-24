#!/bin/sh
# Install the signed macOS release in a user-owned directory.
set -eu
version=0.4.1
dest=${DOTS_ACP_INSTALL_DIR:-"$HOME/.local/bin"}
[ "$(uname -s)" = Darwin ] || { echo "macOS required" >&2; exit 1; }
case "$(uname -m)" in
  arm64|aarch64) arch=aarch64; digest=3763af615671fee6fa109b826df8f94ca012ab75baf388b6f6e007f13aa47d52 ;;
  x86_64) arch=x86_64; digest=7fe8ad71c4e68381dafe00d00f1cf6c149d7f687d5b6b1d2d55c2a8fdf56b7a1 ;;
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
