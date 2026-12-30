#!/usr/bin/env bash
# Builds a relocatable Linux archive. The binary is dynamically linked against
# the usual desktop/X11/Wayland libraries, so this is a tarball rather than a
# fully sandboxed AppImage or Flatpak.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/target-thandy}"
export CARGO_TERM_COLOR=never

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)"
ARCH="$(uname -m)"
NAME="thandy-${VERSION}-linux-${ARCH}"
STAGE="dist/${NAME}"

cargo build --release -p thandy-desktop -p thandy-ctl -p thandy-mcp
rm -rf "$STAGE"
mkdir -p "$STAGE/bin" "$STAGE/share/applications" "$STAGE/share/icons/hicolor/256x256/apps"
cp "${CARGO_TARGET_DIR}/release/thandy-desktop" "$STAGE/bin/"
cp "${CARGO_TARGET_DIR}/release/thandy-ctl" "$STAGE/bin/"
cp "${CARGO_TARGET_DIR}/release/thandy-mcp" "$STAGE/bin/"
cp assets/thandy.desktop "$STAGE/share/applications/"
cp assets/icons/thandy-icon-256.png "$STAGE/share/icons/hicolor/256x256/apps/thandy.png"
cp README.md LICENSE "$STAGE/"
mkdir -p dist
tar -C dist -czf "dist/${NAME}.tar.gz" "$NAME"
printf 'wrote %s\n' "dist/${NAME}.tar.gz"
