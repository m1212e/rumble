#!/usr/bin/env bash
# Builds the wasm engine and the JS glue for Node/Bun and for web/edge runtimes.
set -euo pipefail
cd "$(dirname "$0")"
cargo build -p rumble-wasm --target wasm32-unknown-unknown --release
W=target/wasm32-unknown-unknown/release/rumble_wasm.wasm
wasm-bindgen "$W" --target experimental-nodejs-module --out-dir ts/wasm/node
wasm-bindgen "$W" --target web --out-dir ts/wasm/web
# wasm-opt from binaryen (a dev dependency of ts/, or on PATH)
OPT=ts/node_modules/.bin/wasm-opt
command -v "$OPT" >/dev/null || OPT=$(command -v wasm-opt || true)
if [ -n "$OPT" ]; then
  "$OPT" -Oz --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext --enable-reference-types --enable-multivalue \
    ts/wasm/node/rumble_wasm_bg.wasm -o ts/wasm/node/rumble_wasm_bg.wasm
  cp ts/wasm/node/rumble_wasm_bg.wasm ts/wasm/web/rumble_wasm_bg.wasm
fi
# the UIs served with the API docs (see scripts/ui-assets.sh)
mkdir -p ts/wasm/assets
cp crates/rumble/assets/*.gz ts/wasm/assets/
