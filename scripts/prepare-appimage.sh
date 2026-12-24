#!/usr/bin/env bash
# Prepare AppImage packaging inputs for the current Linux target.
#
# cargo-packager caches a downloaded AppRun without execute permission, and winit
# loads libxkbcommon-x11 dynamically on X11 so the release AppImage includes those
# libraries explicitly. Run this before `cargo packager --formats ...,appimage`; for a
# local dry run, restore crates/kubecraft/Cargo.toml afterwards with
# `git checkout -- crates/kubecraft/Cargo.toml`.
set -euo pipefail

TARGET="${1:-$(rustc -vV | awk '/^host: / { print $2 }')}"
arch="${TARGET%%-*}"
case "$arch" in
  x86_64) checksum=f30140a43a0a59e46db21bdefdf749b9e9f2c6946e92afabbacf98b8ae73fb4f ;;
  aarch64) checksum=072f17c0895a85c490282fe5395c5007e5fc75da727e553b3b8fb680feb11578 ;;
  *) echo "Unsupported AppImage architecture $arch" >&2; exit 1 ;;
esac

launcher="AppRun-$arch"
download="${TMPDIR:-/tmp}/$launcher"
tools_dir="${XDG_CACHE_HOME:-$HOME/.cache}/.cargo-packager/AppImage"
curl --fail --silent --show-error --location --retry 3 \
  "https://github.com/tauri-apps/binary-releases/releases/download/apprun-old/$launcher" -o "$download"
printf '%s  %s\n' "$checksum" "$download" | sha256sum --check
install -Dm755 "$download" "$tools_dir/$launcher"

if ! grep -q '^\[package\.metadata\.packager\.appimage\.files\]$' crates/kubecraft/Cargo.toml; then
  multiarch=$(dpkg-architecture -qDEB_HOST_MULTIARCH)
  {
    printf '\n[package.metadata.packager.appimage.files]\n'
    for lib in libxkbcommon-x11.so.0 libxkbcommon.so.0 libxcb-xkb.so.1; do
      if [ -s "/usr/lib/$multiarch/$lib" ]; then
        printf '"/usr/lib/%s/%s" = "usr/lib/%s"\n' "$multiarch" "$lib" "$lib"
      fi
    done
  } >> crates/kubecraft/Cargo.toml
fi
