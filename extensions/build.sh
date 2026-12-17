#!/usr/bin/env bash
# Builds every extension here and installs it where shroom looks
# (${XDG_DATA_HOME:-~/.local/share}/shroom/extensions). A running shroom picks
# up the new build within a quarter second, its state migrated.
#
#   ./build.sh            build and install all
#   ./build.sh tasks      just one
#   NO_INSTALL=1 ./build.sh   build only (into build/)
set -euo pipefail
cd "$(dirname "$0")"
[ -d node_modules ] || bun install --frozen-lockfile
names=("$@")
[ ${#names[@]} -gt 0 ] || names=(tasks goal skills)
dest="${XDG_DATA_HOME:-$HOME/.local/share}/shroom/extensions"
mkdir -p build
for name in "${names[@]}"; do
  bun x asc "$name/$name.ts" --outFile "build/$name.wasm" \
    --optimize --shrinkLevel 1 --runtime incremental --noAssert \
    --use abort=sdk/io/abort
  if [ -z "${NO_INSTALL:-}" ]; then
    mkdir -p "$dest"
    # Atomic: the watcher never loads a half-written module.
    cp "build/$name.wasm" "$dest/.$name.wasm.tmp"
    mv "$dest/.$name.wasm.tmp" "$dest/$name.wasm"
    echo "installed $dest/$name.wasm ($(stat -c %s "build/$name.wasm") bytes)"
  else
    echo "built build/$name.wasm ($(stat -c %s "build/$name.wasm") bytes)"
  fi
done
