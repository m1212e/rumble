import { writeFile } from "node:fs/promises";
import { defineConfig } from "tsdown";
import uiAssets from "./lib/crates/rumble/ui-assets.json" with { type: "json" };
import packagejson from "./package.json" with { type: "json" };

// The published package: ESM in lib/dist with the API docs UIs (copied from
// their npm packages into lib/dist/assets), the engine (wasm and its glue) in lib/wasm. Each runtime's engine loader is
// its own file, picked by the `#wasm` import conditions of lib/dist/package.json.

// lib/dist gets its own package.json: the built files resolve `#wasm` to the
// built engine loader of their runtime, as lib/ts does through the root one.
const loaders = {
  workerd: "wasm.workerd",
  "edge-light": "wasm.edge-light",
  default: "wasm",
};

const distPackage = {
  type: "module",
  imports: {
    "#wasm": Object.fromEntries(
      Object.entries(loaders).map(([condition, file]) => [
        condition,
        { types: `./${file}.d.ts`, default: `./${file}.js` },
      ]),
    ),
  },
};

export default defineConfig({
  entry: {
    index: "lib/ts/index.ts",
    client: "lib/ts/client/index.ts",
    "client/generate": "lib/ts/client/generate/index.ts",
    wasm: "lib/ts/wasm.ts",
    "wasm.workerd": "lib/ts/wasm.workerd.ts",
    "wasm.edge-light": "lib/ts/wasm.edge-light.ts",
  },
  format: ["esm"],
  outDir: "lib/dist",
  platform: "neutral",
  sourcemap: true,
  dts: true,
  copy: Object.entries(uiAssets).map(([name, path]) => ({
    from: `node_modules/${path}`,
    to: "lib/dist/assets",
    rename: name,
  })),
  onSuccess: (config) =>
    writeFile(
      `${config.outDir}/package.json`,
      `${JSON.stringify(distPackage, null, 2)}\n`,
    ),
  deps: {
    neverBundle: [
      /^#wasm$/,
      /^\.\.\/wasm\//,
      /^node:/,
      ...Object.keys(packagejson.dependencies),
      ...Object.keys(packagejson.peerDependencies),
      ...Object.keys(packagejson.devDependencies),
    ],
  },
});
