#!/bin/sh
# Run from the repository root with the matching upstream sources as $1.
set -eu
src=$(cd "$1" && pwd)
out=target/browser
mkdir -p "$out"
cp examples/browser/index.html target/embed/unkernel.wasm target/embed/alpine.erofs "$out/"
esbuild examples/browser/main.ts "$src/js/web/web-worker-entry.ts" \
    "$src/js/web/web-cpu-entry.ts" --alias:unkernel/web="$src/js/web.ts" \
    --bundle --format=esm --entry-names='[name]' --outdir="$out"
# esbuild leaves the module workers' new URL() paths as written in the source.
for file in "$out"/main.js "$out"/web-worker-entry.js; do
    sed 's/-entry\.ts"/-entry.js"/g' "$file" > "$file.tmp"
    mv "$file.tmp" "$file"
done
