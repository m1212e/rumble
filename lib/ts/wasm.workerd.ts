// Cloudflare Workers (workerd): .wasm files import as compiled modules.
import { initSync } from "../wasm/rumble_wasm.js";
import module from "../wasm/rumble_wasm_bg.wasm";

// no `provideUiAssets`: Workers have no package files, so they don't serve the
// API docs pages
initSync({ module });

export * from "../wasm/rumble_wasm.js";
