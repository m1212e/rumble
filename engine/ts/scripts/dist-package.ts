// dist/ gets its own package.json: the built files resolve `#wasm` to the
// built engine loader of their runtime, as src/ does through ../package.json.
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
  new URL("../dist/package.json", import.meta.url),
  `${JSON.stringify({ type: "module", imports }, null, 2)}\n`,
);
