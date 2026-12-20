import { defineConfig } from "tsdown";
import packagejson from "./package.json" with { type: "json" };

// The published package: ESM in lib/dist, the engine (wasm and its glue) and
// the API docs files next to it in lib/wasm. Each runtime's engine loader is
// its own file, picked by the `#wasm` import conditions of lib/dist/package.json.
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
