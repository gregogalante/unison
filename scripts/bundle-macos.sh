#!/usr/bin/env bash
# Build Unison.app locally and copy it to ~/Applications (or the folder given as $1).
set -euo pipefail
cd "$(dirname "$0")/../src-tauri"
command -v cargo-tauri >/dev/null || cargo install tauri-cli --version "^2" --locked
CARGO_RESOLVER_INCOMPATIBLE_RUST_VERSIONS=fallback cargo tauri build --bundles app
dest="${1:-$HOME/Applications}"
mkdir -p "$dest"
rm -rf "$dest/Unison.app"
cp -R target/release/bundle/macos/Unison.app "$dest/"
echo "Installed: $dest/Unison.app"
