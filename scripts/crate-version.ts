// Gives the Rust crates the version of package.json. `npm version` runs it
// (the "version" script), so that its commit and tag hold both.
import { $ } from "bun";
import { version } from "../package.json" with { type: "json" };

const root = `${import.meta.dir}/..`;
const cargoToml = `${root}/Cargo.toml`;
const readme = `${root}/lib/crates/rumble/README.md`;

/** Replaces every match, and fails if there are not as many as expected. */
async function replace(
  file: string,
  pattern: RegExp,
  expected: number,
  replacement: string,
) {
  const text = await Bun.file(file).text();
  const found = text.match(pattern)?.length ?? 0;
  if (found !== expected) {
    throw new Error(`${file}: ${found} matches of ${pattern}, not ${expected}`);
  }
  await Bun.write(file, text.replace(pattern, replacement));
}

await replace(cargoToml, /^version = ".*"$/gm, 1, `version = "${version}"`);
// the crates of one release belong together, hence the `=`
await replace(
  cargoToml,
  /^(rumble-\w+ = .*version = )"=.*?"/gm,
  2,
  `$1"=${version}"`,
);
await replace(readme, /^(rumble = .*version = )".*?"/gm, 1, `$1"${version}"`);

await $`cargo update --workspace --quiet`.cwd(root);
await $`git add Cargo.toml Cargo.lock ${readme}`.cwd(root);
