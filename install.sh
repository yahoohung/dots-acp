#!/bin/sh
# Install the signed macOS release in a user-owned directory.
set -eu
version=0.5.1
dest=${DOTS_ACP_INSTALL_DIR:-"$HOME/.local/bin"}
[ "$(uname -s)" = Darwin ] || { echo "macOS required" >&2; exit 1; }
case "$(uname -m)" in
  arm64|aarch64) arch=aarch64; digest=bcd6d6493ae20f55a290f82f4f192271945af15c2e19931ffc2a0a12dc74e8fa ;;
  x86_64) arch=x86_64; digest=613500276e5eab63549ffadc97c5eb405a86a5cfc47b0d7a39aea8b240c6973b ;;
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
