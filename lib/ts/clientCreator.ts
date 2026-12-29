// Generates the typed client of an instance.

import type { Engine } from "#wasm";
import type { GenerateOptions } from "./client/generate/generate";

/**
 * What `r.clientCreator` can't fill in itself.
 */
export type ClientCreatorOptions = Omit<
  GenerateOptions,
  "schema" | "primaryKeys"
>;

/**
 * Generates the client. `graphql` and the generator are loaded here, as only
 * development needs them.
 */
export async function createClient(
  engine: () => Engine,
  config: ClientCreatorOptions,
) {
  if (globalThis.process?.env?.NODE_ENV !== "development") {
    console.warn(
      `Running rumble client generation in non development mode. Are you sure this is correct? Called with arguments: ${JSON.stringify(config)}`,
    );
  }

  const [{ buildSchema }, { generateFromSchema }] = await Promise.all([
    import("graphql"),
    import("./client/generate/generate"),
  ]);

  await generateFromSchema({
    ...config,
    schema: buildSchema(engine().sdl()),
    primaryKeys: JSON.parse(engine().primaryKeys()),
  });
}
