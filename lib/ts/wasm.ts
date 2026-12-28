// Loads the engine on Node, Bun and Deno from lib/wasm, which
// `bun run build:wasm` fills. Cloudflare Workers import the .wasm file as a
// module instead (wasm.workerd.ts).
import { existsSync, readFileSync } from "node:fs";
import { readFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { pathToFileURL } from "node:url";
import { initSync, provideUiAssets } from "../wasm/rumble_wasm.js";

/**
 * Where the engine's files are. A bundler that takes this file into the app's
 * own code leaves them behind (Vite does for SvelteKit), so they are then read
 * from the installed package.
 */
function locateEngine(): URL {
  // a literal path, so deployment tools find the file and ship it
  const beside = new URL("../wasm/rumble_wasm_bg.wasm", import.meta.url);
  if (existsSync(beside)) {
    return beside;
  }

  try {
    const require = createRequire(import.meta.url);
    const installed = require.resolve("@m1212e/rumble/package.json");
    return new URL("lib/wasm/rumble_wasm_bg.wasm", pathToFileURL(installed));
  } catch (cause) {
    throw new Error(
      `rumble's engine is neither at ${beside.pathname} nor in an installed @m1212e/rumble. Install the package where the app runs (as one of its \`dependencies\`), or keep it out of the bundle.`,
      { cause },
    );
  }
}

const engine = locateEngine();

initSync({ module: readFileSync(engine) });

// the files of GraphiQL and the API reference, so the docs need no CDN
provideUiAssets((name) => readFile(new URL(`assets/${name}.gz`, engine)));

export * from "../wasm/rumble_wasm.js";
