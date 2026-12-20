// lib/dist gets its own package.json: the built files resolve `#wasm` to the
// built engine loader of their runtime, as lib/ts does through the root package.json.
const loaders = {
  workerd: "wasm.workerd",
  "edge-light": "wasm.edge-light",
  default: "wasm",
};
const imports = {
  "#wasm": Object.fromEntries(
    Object.entries(loaders).map(([condition, file]) => [
      condition,
      { types: `./${file}.d.ts`, default: `./${file}.js` },
    ]),
  ),
};
await Bun.write(
  new URL("../lib/dist/package.json", import.meta.url),
  `${JSON.stringify({ type: "module", imports }, null, 2)}\n`,
);
