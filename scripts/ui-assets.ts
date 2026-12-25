// Gzips the files of the API docs UIs (GraphiQL, the Scalar API reference) from
// their npm packages into lib/wasm/assets, where lib/ts/wasm.ts reads them.
// Part of `bun run build:wasm`.
import { gzipSync } from "node:zlib";
import uiAssets from "../lib/crates/rumble/ui-assets.json" with {
  type: "json",
};

const root = `${import.meta.dir}/..`;

for (const [name, path] of Object.entries(uiAssets)) {
  const file = await Bun.file(`${root}/node_modules/${path}`).bytes();
  await Bun.write(
    `${root}/lib/wasm/assets/${name}.gz`,
    gzipSync(file, { level: 9 }),
  );
}
