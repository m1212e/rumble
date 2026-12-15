#!/usr/bin/env bash
# Builds the wasm engine and the JS glue for Node and for web/edge runtimes.
set -euo pipefail
cd "$(dirname "$0")"
cargo build -p rumble-wasm --target wasm32-unknown-unknown --release
W=target/wasm32-unknown-unknown/release/rumble_wasm.wasm
wasm-bindgen "$W" --target experimental-nodejs-module --out-dir spike/pkg-node
wasm-bindgen "$W" --target web --out-dir spike/pkg-web
