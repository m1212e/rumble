import { access, mkdir, readFile, rm, writeFile } from "node:fs/promises";
import { join } from "node:path";
import {
  getIntrospectedSchema,
  minifyIntrospectionQuery,
} from "@urql/introspection";
import {
  type GraphQLNamedType,
  type GraphQLSchema,
  isObjectType,
  isSpecifiedScalarType,
} from "graphql";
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
 * How the cache finds the key of objects it isn't just the `id` of: by the id
 * field of your choice, the primary key, or not at all, which keeps them with
 * the object they belong to.
 */
function cacheKeys(
  types: GraphQLNamedType[],
  primaryKeys: Record<string, string[]>,
  idField?: string | boolean,
) {
  const keys: Record<string, string> = {};
  for (const type of types.filter(isObjectType)) {
    const has = (field: string) => field in type.getFields();
    const candidates = [
      typeof idField === "string" ? [idField] : [],
      primaryKeys[type.name] ?? [],
      ["id"],
      // urql takes it for an `id`
      ["_id"],
    ];

    const key = candidates.find((key) => key.length > 0 && key.every(has));
    if (!key) {
      keys[type.name] = "() => null";
    } else if (!["id", "_id"].includes(key.join())) {
      keys[type.name] = keyOf(key);
    }
  }

  return keys;
}

/**
 * Code that reads a key of these fields; none when one was not selected.
 */
function keyOf(fields: string[]) {
  if (fields.length === 1) {
    return `(data) => data.${fields[0]} as string | null`;
  }

  const values = fields.map((field) => `data.${field}`);
  const missing = values.map((value) => `${value} == null`).join(" || ");
  return `(data) => ${missing} ? null : JSON.stringify([${values.join(", ")}])`;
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
  primaryKeys = {},
  importExtension = ".js",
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

  const roots: unknown[] = [
    schema.getQueryType(),
    schema.getMutationType(),
    schema.getSubscriptionType(),
  ];

  const types = Object.values(schema.getTypeMap()).filter(
    (type) => !type.name.startsWith("__"),
  );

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

  const schemaFileName = "schema";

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
      `${autoGenerationPreamble}\n${client.imports.join("\n")}\n${code}${client.code}`,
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
