// Writes the files of a typed client.

import { mkdir, readdir, readFile, rm, writeFile } from "node:fs/promises";
import { join } from "node:path";
import {
  getIntrospectedSchema,
  minifyIntrospectionQuery,
} from "@urql/introspection";
import {
  type GraphQLNamedType,
  type GraphQLSchema,
  isSpecifiedScalarType,
} from "graphql";
import { cacheKeys } from "./cacheKeys";
import { autoGenerationPreamble, generateClient } from "./client";
import { doc, makeTSRepresentation } from "./tsRepresentation";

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
 * Empties `folder`, but for the files in `kept`.
 */
async function removeOthers(folder: string, kept: string[]) {
  const others = (await readdir(folder)).filter((name) => !kept.includes(name));
  await Promise.all(
    others.map((name) => rm(join(folder, name), { recursive: true })),
  );
}

/**
 * The TypeScript types of the schema's types, as code.
 */
function typeDeclarations(schema: GraphQLSchema, types: GraphQLNamedType[]) {
  let code = "";
  for (const type of types) {
    const representation = makeTSRepresentation(type);
    // `Date` is the global one
    if (representation !== type.name) {
      const comment = isSpecifiedScalarType(type) ? "" : doc(type);
      code += `\n${comment}export type ${type.name} = ${representation};\n`;
    }
  }

  // the client names all three root types, also the ones a schema lacks
  for (const root of ["Query", "Mutation", "Subscription"]) {
    if (!schema.getType(root)) {
      code += `\nexport type ${root} = {};\n`;
    }
  }

  return code;
}

export type GenerateOptions = {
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
   * Deletes everything else in `outputPath`.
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

  /**
   * The fields that identify an object, by type, for types where that is not
   * the `id` alone. The cache would mix rows up otherwise. `r.clientCreator`
   * fills them in.
   *
   * @example
   * ```ts
   * primaryKeys: { Member: ["teamId", "userId"] },
   * ```
   */
  primaryKeys?: Record<string, string[]>;

  /**
   * How `client.ts` imports `schema.ts`. `.js` works in bundlers that know
   * TypeScript and once `tsc` has compiled both. Use `.ts` to run the files as
   * they are in Node, and `""` for webpack.
   *
   * @default ".js"
   */
  importExtension?: ".js" | ".ts" | "";
};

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
  primaryKeys = {},
  importExtension = ".js",
}: GenerateOptions) {
  await mkdir(outputPath, { recursive: true });

  const roots: unknown[] = [
    schema.getQueryType(),
    schema.getMutationType(),
    schema.getSubscriptionType(),
  ];

  const types = Object.values(schema.getTypeMap()).filter(
    (type) => !type.name.startsWith("__"),
  );

  const schemaFileName = "schema";
  if (removeExisting) {
    await removeOthers(outputPath, ["client.ts", `${schemaFileName}.ts`]);
  }

  const client = generateClient({
    apiUrl,
    schemaPath: `./${schemaFileName}${importExtension}`,
    useExternalUrqlClient,
    rumbleImportPath,
    forceReactivity,
    autoIncludeId: autoIncludeIdField,
    keys: cacheKeys(
      types.filter((type) => !roots.includes(type)),
      primaryKeys,
      autoIncludeIdField,
    ),
  });

  await Promise.all([
    writeFileIfChanged(
      join(outputPath, "client.ts"),
      `${autoGenerationPreamble}\n${client.imports.join("\n")}\n${typeDeclarations(schema, types)}${client.code}`,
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
