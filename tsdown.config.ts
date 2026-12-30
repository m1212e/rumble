import { writeFile } from "node:fs/promises";
import { defineConfig } from "tsdown";
import packagejson from "./package.json" with { type: "json" };

// The published package: ESM in lib/dist, the engine (wasm, its glue and the API
// docs UIs) in lib/wasm. Each runtime's engine loader is its own file, picked by
// the `#wasm` import conditions of lib/dist/package.json.

// lib/dist gets its own package.json: the built files resolve `#wasm` to the
// built engine loader of their runtime, as lib/ts does through the root one.
const loaders = {
  workerd: "wasm.workerd",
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
    error: "lib/ts/error.ts",
    client: "lib/ts/client/index.ts",
    "client/generate": "lib/ts/client/generate/index.ts",
    wasm: "lib/ts/wasm.ts",
    "wasm.workerd": "lib/ts/wasm.workerd.ts",
  },
  format: ["esm"],
  outDir: "lib/dist",
  platform: "neutral",
  sourcemap: true,
  dts: true,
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
