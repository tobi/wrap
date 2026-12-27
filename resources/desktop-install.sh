# Run in the VM by `wrap desktop`: fetch what the desktop needs, on first use
# only. A VM that never runs `wrap desktop` never downloads any of it.
set -eu
version=v0.1.0-261208-e72f4c9
web_sha=14125b134a8772a858565dcd8dd5de5b531c2e53a570cc6c2bff9a00c0ebe0cb
case "$(uname -m)" in
  x86_64) arch=x64 relay_sha=ca50e570d06f08cce074a1760cf8cce844a8a47074800bb0417c635d090e6bd0 ;;
  aarch64) arch=arm64 relay_sha=87fea9c5ad35a13b0e35c71b90e5fd31f9f844e2257e4348316d22f6b238f0ab ;;
  *) echo "no wland build for $(uname -m)" >&2; exit 1 ;;
esac
dir=/opt/wland/$version

missing=
for tool in chromium thunar foot socat; do
  command -v "$tool" >/dev/null 2>&1 || missing=1
done
if [ -n "$missing" ]; then
  echo "installing the desktop apps (first use in this VM, about 250 MB)"
  sudo pacman -Syu --needed --noconfirm chromium thunar foot socat ttf-dejavu
fi

if [ ! -x "$dir/wlandr" ]; then
  echo "installing wland $version"
  tmp=$(mktemp -d)
  release=https://github.com/pithings/wland/releases/download/$version
  curl -fsSL -o "$tmp/relay.tgz" "$release/wlandr-linux-$arch.tar.gz"
  curl -fsSL -o "$tmp/web.tgz" "$release/wland.tgz"
  printf '%s  %s\n' "$relay_sha" "$tmp/relay.tgz" "$web_sha" "$tmp/web.tgz" | sha256sum -c --quiet
  tar -xzf "$tmp/relay.tgz" -C "$tmp" wlandr
  tar -xzf "$tmp/web.tgz" -C "$tmp" package/dist
  sudo install -d "$dir/web"
  sudo cp "$tmp"/package/dist/index.html "$tmp"/package/dist/wland.wasm "$tmp"/package/dist/*.mjs "$dir/web/"
  # Last, so a half-finished install is redone rather than trusted.
  sudo install -m 0755 "$tmp/wlandr" "$dir/wlandr"
  rm -rf "$tmp"
fi
