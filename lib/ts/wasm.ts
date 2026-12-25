// Loads the engine on Node, Bun and Deno from lib/wasm, which
// `bun run build:wasm` fills. Cloudflare Workers import the .wasm file as a
// module instead (wasm.workerd.ts).
import { readFileSync } from "node:fs";
import { readFile } from "node:fs/promises";
import { initSync, provideUiAssets } from "../wasm/rumble_wasm.js";

// a literal path, so deployment tools find the file and ship it
initSync({
  module: readFileSync(new URL("../wasm/rumble_wasm_bg.wasm", import.meta.url)),
});

// the files of GraphiQL and the API reference, so the docs need no CDN
provideUiAssets((name) =>
  readFile(new URL(`../wasm/assets/${name}.gz`, import.meta.url)),
);

export * from "../wasm/rumble_wasm.js";
