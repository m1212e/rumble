// Loads the engine on Node, Bun and Deno: reads the .wasm file next to the
// glue (lib/wasm, built by `bun run build:wasm`). Edge runtimes import the
// .wasm file as a module instead (wasm.workerd.ts, wasm.edge-light.ts).
import { readFileSync } from "node:fs";
import { gzipSync } from "node:zlib";
import { memoize } from "es-toolkit";
import uiAssets from "../crates/rumble/ui-assets.json" with { type: "json" };
import { initSync, provideUiAssets } from "../wasm/rumble_wasm.js";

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
  Telemetry,
  Toggle,
  WebhookOptions,
} from "../wasm/rumble_wasm.js";

export {
  and,
  createBuilder,
  Engine,
  type EngineBuilder,
  type FieldPath,
  Filter,
  GrantAnswer,
  Listener,
  not,
  or,
  Session,
  scalarAddressInput,
  scalarEmailAddress,
  scalarPersonName,
  scalarPhoneNumber,
  type Transaction,
} from "../wasm/rumble_wasm.js";

/**
 * A UI file of the API docs (GraphiQL, the API reference), gzipped, so the
 * docs load nothing from a CDN. The package ships them next to this file
 * (tsdown copies them from their npm packages into `assets/`); from source
 * they come straight from those packages, the repository's dev dependencies.
 */
const readUiAsset = memoize(async (name: string) => {
  const path = (uiAssets as Record<string, string>)[name];

  return path
    ? readShipped(name, path).then(
        (b) => new Uint8Array(gzipSync(b)),
        () => undefined,
      )
    : undefined;
});

provideUiAssets(readUiAsset);

async function readShipped(name: string, path: string) {
  const { readFile } = await import("node:fs/promises");

  return readFile(new URL(`./assets/${name}`, import.meta.url)).catch(() =>
    readFile(new URL(`../../node_modules/${path}`, import.meta.url)),
  );
}
