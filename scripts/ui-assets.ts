// The docs UIs (GraphiQL, the Scalar API reference) for the TS package:
// gzipped from their npm packages (pinned in package.json) into lib/wasm/assets,
// which the package ships and serves from (lib/ts/wasm.ts readUiAsset). The
// Rust crate compiles in the same files (lib/crates/rumble/build.rs).
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { gzipSync } from "node:zlib";
import list from "../lib/crates/rumble/ui-assets.json" with { type: "json" };

const out = new URL("../lib/wasm/assets/", import.meta.url);
await mkdir(out, { recursive: true });
for (const [name, path] of Object.entries(list)) {
  const source = await readFile(
    new URL(`../node_modules/${path}`, import.meta.url),
  );
  await writeFile(new URL(`${name}.gz`, out), gzipSync(source, { level: 9 }));
}
