// Loads the engine. Node and Bun read the .wasm file next to the glue;
// edge runtimes import the web build (see ../wasm/web).
export type {
  Cors,
  Limits,
  McpConfig,
  Options,
  RestConfig,
  Search,
  Toggle,
} from "../wasm/node/rumble_wasm.js";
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
} from "../wasm/node/rumble_wasm.js";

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
