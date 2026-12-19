import { defineConfig } from "tsdown";
import packagejson from "./package.json" with { type: "json" };

// The published package: ESM in dist/, the engine (wasm and its glue) and the
// API docs files next to it in wasm/. Each runtime's engine loader is its own
// file, picked by the `#wasm` import conditions of dist/package.json.
export default defineConfig({
  entry: {
    index: "src/index.ts",
    client: "src/client/index.ts",
    wasm: "src/wasm.ts",
    "wasm.workerd": "src/wasm.workerd.ts",
    "wasm.edge-light": "src/wasm.edge-light.ts",
  },
  format: ["esm"],
  outDir: "dist",
  platform: "neutral",
  sourcemap: true,
  dts: true,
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
