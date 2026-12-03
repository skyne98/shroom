#!/usr/bin/env bash
# Builds build/asm-ext.wasm and installs it where shroom looks for extensions.
set -euo pipefail
cd "$(dirname "$0")"
npx --yes -p assemblyscript@0.28.2 asc src/plugin.ts \
  --outFile build/asm-ext.wasm \
  --optimize --shrinkLevel 1 \
  --runtime stub --noAssert \
  --use abort=src/plugin/abort
target="${XDG_DATA_HOME:-$HOME/.local/share}/shroom/extensions"
mkdir -p "$target"
install -m 644 build/asm-ext.wasm "$target/asm-ext.wasm"
echo "installed $target/asm-ext.wasm"
