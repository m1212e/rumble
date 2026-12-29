// Gzips the files of the API docs UIs (GraphiQL, the Scalar API reference) from
// their npm packages into the directory named on the command line:
// lib/wasm/assets, where lib/ts/wasm.ts reads them (`bun run build:wasm`), or
// lib/crates/rumble/ui-assets, which goes into the published Rust crate
// (`bun run ui-assets:rust`).
import { gzipSync } from "node:zlib";
import uiAssets from "../lib/crates/rumble/ui-assets.json" with {
  type: "json",
};

const [target] = process.argv.slice(2);
if (!target) {
  throw new Error("usage: bun scripts/ui-assets.ts <directory>");
}

const root = `${import.meta.dir}/..`;

for (const [name, path] of Object.entries(uiAssets)) {
  const file = await Bun.file(`${root}/node_modules/${path}`).bytes();
  await Bun.write(`${root}/${target}/${name}.gz`, gzipSync(file, { level: 9 }));
}
