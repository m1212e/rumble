import { access, mkdir, readFile, rm, writeFile } from "node:fs/promises";
import { join } from "node:path";
import {
  getIntrospectedSchema,
  minifyIntrospectionQuery,
} from "@urql/introspection";
import type { GraphQLSchema } from "graphql";
import { autoGenerationPreamble, generateClient } from "./client";
import { makeTSRepresentation } from "./tsRepresentation";

// Writes only when the content differs. Rewriting an identical file still
// counts as a change to a file watcher, and Vite reloads every open page for it.
async function writeFileIfChanged(path: string, content: string) {
  try {
    if ((await readFile(path, "utf8")) === content) {
      return;
    }
  } catch {}

  await writeFile(path, content);
}

// The introspection is always reduced to what the client needs. Minified, it is
// written as one-line JSON; otherwise as indented JSON, one entry per line, so a
// schema change shows up in git as a small, readable diff.
function serializeSchema(schema: GraphQLSchema, minify: boolean) {
  const introspection = minifyIntrospectionQuery(
    getIntrospectedSchema(schema),
    { includeEnums: true, includeScalars: true, includeInputs: true },
  );

  return JSON.stringify(introspection, null, minify ? undefined : 2);
}

/**
 * Writes a typed client for any GraphQL schema. With a rumble instance, use
 * `r.clientCreator` instead.
 *
 * @example
 * ```ts
 * await generateFromSchema({ schema, outputPath: "./src/generated" });
 * ```
 */
export async function generateFromSchema({
  outputPath,
  schema,
  rumbleImportPath = "@m1212e/rumble/client",
  apiUrl,
  useExternalUrqlClient = false,
  removeExisting = true,
  forceReactivity,
  autoIncludeIdField,
  minifySchema = false,
}: {
  /**
   * The schema to generate the client for.
   */
  schema: GraphQLSchema;

  /**
   * The folder to write the client to.
   */
  outputPath: string;

  /**
   * Where the generated code imports the client runtime from.
   *
   * @default "@m1212e/rumble/client"
   */
  rumbleImportPath?: string;

  /**
   * The URL the client sends its requests to.
   */
  apiUrl?: string;

  /**
   * Uses your own urql client. Pass the module that exports it as
   * `urqlClient`.
   */
  useExternalUrqlClient?: boolean | string;

  /**
   * Clears `outputPath` before writing.
   *
   * @default true
   */
  removeExisting?: boolean;

  /**
   * Resolves queries to a store to subscribe to, instead of to their data.
   */
  forceReactivity?: boolean;

  /**
   * Adds the id field to every selection, so caches can match rows. Pass a
   * name if your id field is not `id`.
   */
  autoIncludeIdField?: string | boolean;

  /**
   * Writes the schema file on one line instead of indented.
   */
  minifySchema?: boolean;
}) {
  if (removeExisting) {
    try {
      await access(outputPath);
      await rm(outputPath, { recursive: true, force: true });
    } catch (_error) {}
  }

  await mkdir(outputPath, { recursive: true });

  if (!outputPath.endsWith("/")) {
    outputPath += "/";
  }

  const imports: string[] = [];
  let code = "";

  const typeMap = new Map<string, any>();
  for (const [key, object] of Object.entries(schema.getTypeMap())) {
    if (key.startsWith("__")) {
      continue;
    }

    typeMap.set(key, object);
  }

  for (const [key, object] of typeMap.entries()) {
    const rep = makeTSRepresentation(object);

    if (rep === key) {
      continue;
    }

    code += `
export type ${key} = ${rep};
		`;
  }

  // the client names all three root types, also the ones a schema lacks
  for (const root of ["Query", "Mutation", "Subscription"]) {
    if (!typeMap.has(root)) {
      code += `\nexport type ${root} = {};\n`;
    }
  }

  const schemaFileName = "schema";

  const c = generateClient({
    apiUrl,
    // with the extension, so the import resolves under Node's ESM rules too
    schemaPath: `./${schemaFileName}.js`,
    useExternalUrqlClient,
    rumbleImportPath,
    forceReactivity,
    autoIncludeId: autoIncludeIdField,
  });

  imports.push(...c.imports);
  code += c.code;

  await Promise.all([
    writeFileIfChanged(
      join(outputPath, "client.ts"),
      `${autoGenerationPreamble}\n${imports.join("\n")}\n${code}`,
    ),
    writeFileIfChanged(
      join(outputPath, `${schemaFileName}.ts`),
      `${autoGenerationPreamble}
import type { IntrospectionQuery } from "graphql";
export const schema = ${serializeSchema(schema, minifySchema)} as IntrospectionQuery;
`,
    ),
  ]);
}
