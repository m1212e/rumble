// Loads the engine on Node, Bun and Deno: reads the .wasm file next to the
// glue (lib/wasm, built by `bun run build:wasm`). Edge runtimes import the
// .wasm file as a module instead (wasm.workerd.ts, wasm.edge-light.ts).
import { readFileSync } from "node:fs";
import { initSync } from "../wasm/rumble_wasm.js";

initSync({
  module: readFileSync(new URL("../wasm/rumble_wasm_bg.wasm", import.meta.url)),
});

export type {
  Cors,
  Limits,
  McpConfig,
  Options,
  RestConfig,
  Search,
  Toggle,
} from "../wasm/rumble_wasm.js";
export {
  Engine,
  EngineBuilder,
  type FieldPath,
  Filter,
  GrantAnswer,
  Listener,
  packChanges,
  Session,
  scalarAddressInput,
  scalarEmailAddress,
  scalarPersonName,
  scalarPhoneNumber,
  type Transaction,
} from "../wasm/rumble_wasm.js";

/**
 * Reads a UI file (GraphiQL, the API reference) shipped with the package,
 * so the API docs load nothing from a CDN.
 */
export async function readUiAsset(name: string) {
  const { readFile } = await import("node:fs/promises");
  const file = new URL(`../wasm/assets/${name}.gz`, import.meta.url);
  return readFile(file).then(
    (b) => new Uint8Array(b),
    () => undefined,
  );
}
