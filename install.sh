#!/bin/sh
# Installs dev from a release of https://github.com/McPatate/dev: the binaries
# and the Neovim plugin, of one version.
#
#   curl -fsSL https://github.com/McPatate/dev/releases/latest/download/install.sh | sh
#
# DEV_VERSION     the release to install, as `v0.1.0` (default: the latest)
# DEV_BIN_DIR     where the binaries go (default: ~/.local/bin)
# DEV_PLUGIN_DIR  where dev.nvim goes (default: $XDG_DATA_HOME/dev/dev.nvim)
# DEV_INSTALL_FROM  a URL that holds the archives, instead of a release
set -eu

repo="https://github.com/McPatate/dev"
bin_dir="${DEV_BIN_DIR:-$HOME/.local/bin}"
plugin_dir="${DEV_PLUGIN_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/dev/dev.nvim}"

fail() {
  echo "install: $*" >&2
  exit 1
}

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) target="x86_64-unknown-linux-gnu" ;;
  Linux-aarch64 | Linux-arm64) target="aarch64-unknown-linux-gnu" ;;
  Darwin-arm64) target="aarch64-apple-darwin" ;;
  *) fail "no build for $(uname -s) $(uname -m): build from source with cargo, see the README" ;;
esac

command -v curl >/dev/null || fail "curl is needed"
command -v tar >/dev/null || fail "tar is needed"

if [ -n "${DEV_INSTALL_FROM:-}" ]; then
  base="$DEV_INSTALL_FROM"
elif [ -n "${DEV_VERSION:-}" ]; then
  base="$repo/releases/download/$DEV_VERSION"
else
  base="$repo/releases/latest/download"
fi
archive="dev-$target.tar.gz"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

echo "downloading $base/$archive"
curl -fsSL "$base/$archive" -o "$tmp/$archive" || fail "cannot download $base/$archive"
curl -fsSL "$base/$archive.sha256" -o "$tmp/$archive.sha256" || fail "cannot download the checksum"

want="$(cut -d' ' -f1 "$tmp/$archive.sha256")"
if command -v sha256sum >/dev/null; then
  got="$(sha256sum "$tmp/$archive" | cut -d' ' -f1)"
elif command -v shasum >/dev/null; then
  got="$(shasum -a 256 "$tmp/$archive" | cut -d' ' -f1)"
else
  fail "sha256sum or shasum is needed"
fi
[ "$want" = "$got" ] || fail "the checksum of $archive does not match"

tar -xzf "$tmp/$archive" -C "$tmp"
src="$tmp/dev-$target"

# A running daemon keeps the binary it started from: each file is replaced by a
# rename, never written in place.
mkdir -p "$bin_dir"
for file in "$src"/bin/*; do
  name="$(basename "$file")"
  cp "$file" "$bin_dir/.$name.new"
  chmod 755 "$bin_dir/.$name.new"
  mv -f "$bin_dir/.$name.new" "$bin_dir/$name"
done

mkdir -p "$(dirname "$plugin_dir")"
rm -rf "$plugin_dir.new"
cp -R "$src/dev.nvim" "$plugin_dir.new"
rm -rf "$plugin_dir"
mv "$plugin_dir.new" "$plugin_dir"

echo
echo "installed $("$bin_dir/dev" --version) in $bin_dir"
echo "dev.nvim is in $plugin_dir"
case ":$PATH:" in
  *":$bin_dir:"*) ;;
  *) echo "add $bin_dir to your PATH: Neovim must find dev-ls there" ;;
esac
echo
echo "A daemon that runs keeps the old version until it restarts:"
echo "run :DevRestart in Neovim (it stops the agents at work), then restart Neovim."
