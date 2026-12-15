#!/usr/bin/env bash
# Builds the wasm engine and the JS glue for Node/Bun and for web/edge runtimes.
set -euo pipefail
cd "$(dirname "$0")"
cargo build -p rumble-wasm --target wasm32-unknown-unknown --release
W=target/wasm32-unknown-unknown/release/rumble_wasm.wasm
wasm-bindgen "$W" --target experimental-nodejs-module --out-dir ts/wasm/node
wasm-bindgen "$W" --target web --out-dir ts/wasm/web
if command -v wasm-opt >/dev/null; then
  for f in ts/wasm/node/rumble_wasm_bg.wasm ts/wasm/web/rumble_wasm_bg.wasm; do
    wasm-opt -Oz --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext "$f" -o "$f"
  done
fi
