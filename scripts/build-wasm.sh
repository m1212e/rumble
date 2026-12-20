#!/usr/bin/env bash
# Builds the wasm engine and the JS glue for Node/Bun and for web/edge runtimes
# into lib/wasm (next to lib/ts, which imports it).
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build -p rumble-wasm --target wasm32-unknown-unknown --release
W=target/wasm32-unknown-unknown/release/rumble_wasm.wasm
OUT=lib/wasm
wasm-bindgen "$W" --target experimental-nodejs-module --out-dir "$OUT/node"
wasm-bindgen "$W" --target web --out-dir "$OUT/web"
# wasm-opt from binaryen (a dev dependency, or on PATH)
OPT=node_modules/.bin/wasm-opt
command -v "$OPT" >/dev/null || OPT=$(command -v wasm-opt || true)
if [ -n "$OPT" ]; then
  "$OPT" -Oz --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext --enable-reference-types --enable-multivalue \
    "$OUT/node/rumble_wasm_bg.wasm" -o "$OUT/node/rumble_wasm_bg.wasm"
  cp "$OUT/node/rumble_wasm_bg.wasm" "$OUT/web/rumble_wasm_bg.wasm"
fi
# the UIs served with the API docs (see scripts/ui-assets.sh)
mkdir -p "$OUT/assets"
cp lib/crates/rumble/assets/*.gz "$OUT/assets/"
