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
 * How the cache finds the key of objects without an `id`: by the id field of
 * your choice, or not at all, which keeps them with the object they belong to.
 */
function cacheKeys(types: GraphQLNamedType[], idField?: string | boolean) {
  const keys: Record<string, string> = {};
  for (const type of types.filter(isObjectType)) {
    const fields = type.getFields();
    if (typeof idField === "string" && idField !== "id" && fields[idField]) {
      keys[type.name] = `(data) => data.${idField} as string | null`;
    } else if (!fields.id && !fields._id) {
      keys[type.name] = "() => null";
    }
  }

  return keys;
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
    // with the extension, so the import resolves under Node's ESM rules too
    schemaPath: `./${schemaFileName}.js`,
    useExternalUrqlClient,
    rumbleImportPath,
    forceReactivity,
    autoIncludeId: autoIncludeIdField,
    keys: cacheKeys(
      types.filter((type) => !roots.includes(type)),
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
