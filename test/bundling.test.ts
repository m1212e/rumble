// What a bundler finds when it follows the package's imports. An app that
// doesn't trace has no `@opentelemetry/api` to give it.
import { expect, test } from "bun:test";
import { fileURLToPath } from "node:url";

const entry = (path: string) =>
  fileURLToPath(new URL(`../lib/ts/${path}`, import.meta.url));

/**
 * The packages a bundle of `path` needs, dynamic imports included.
 */
async function packagesOf(path: string) {
  const found = new Set<string>();
  const { success, logs } = await Bun.build({
    entrypoints: [entry(path)],
    target: "node",
    plugins: [
      {
        name: "packages",
        setup(build) {
          build.onResolve({ filter: /^[^./]/ }, ({ path }) => {
            found.add(path);
            return { path, external: true };
          });
        },
      },
    ],
  });

  expect({ success, logs }).toEqual({ success: true, logs: [] });
  return [...found].filter((name) => !name.startsWith("node:"));
}

test("the server needs no package that is optional", async () => {
  const packages = await packagesOf("index.ts");
  expect(packages).toContain("drizzle-orm");
  expect(packages).not.toContain("@opentelemetry/api");
});

test("the error class comes without the engine", async () => {
  expect(await packagesOf("error.ts")).toEqual([]);
});

test("the client needs nothing of the server", async () => {
  const packages = await packagesOf("client/index.ts");
  expect(packages).toContain("@urql/core");
  expect(
    packages.filter((name) => /drizzle|wasm|telemetry/.test(name)),
  ).toEqual([]);
});
