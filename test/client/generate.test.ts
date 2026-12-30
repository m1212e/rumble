// The client generator on its own: the client code for each option, the TypeScript types it
// writes for a schema, and the files it leaves on disk.
import { describe, expect, test } from "bun:test";
import {
  mkdtemp,
  readdir,
  readFile,
  rm,
  stat,
  writeFile,
} from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  buildSchema,
  type GraphQLInterfaceType,
  GraphQLScalarType,
  GraphQLString,
  type GraphQLUnionType,
} from "graphql";
import { generateClient } from "../../lib/ts/client/generate/client";
import { generateFromSchema } from "../../lib/ts/client/generate/generate";
import { makeTSRepresentation } from "../../lib/ts/client/generate/tsRepresentation";
import type { JsonSchema } from "../../lib/ts/types/jsonSchema";

const base = {
  rumbleImportPath: "rumble/client",
  schemaPath: "./schema.js",
  useExternalUrqlClient: false as string | boolean,
};

const squash = (s: string) => s.replace(/\s+/g, " ");

describe("generateClient", () => {
  test("by default: its own urql client, the URL given, no id field, no forced reactivity", () => {
    const { imports, code } = generateClient({
      ...base,
      apiUrl: "http://api/graphql",
    });

    expect(imports).toEqual([
      `import { Client as UrqlClient, fetchExchange } from '@urql/core';`,
      `import { cacheExchange } from '@urql/exchange-graphcache';`,
      `import { schema } from './schema.js';`,
      `import { makeMutation, makeSubscription, makeQuery, ResettableClient, rumbleExchange } from 'rumble/client';`,
    ]);

    expect(code).toContain(`url: "http://api/graphql"`);
    expect(code).toContain("new ResettableClient(defaultOptions, {");
    expect(code).toContain("makeMutation<Mutation>(");
    expect(code).toContain("makeSubscription<Subscription, false>(");
    expect(code).toContain("makeQuery<Query, false>(");
    expect(code).not.toContain("autoIncludeIdField");
    expect(code).not.toContain("forceReactivity");
  });

  test("without a URL it says to provide one", () => {
    expect(generateClient(base).code).toContain(
      `url: "PLEASE PROVIDE A URL WHEN GENERATING OR IMPORT AN EXTERNAL URQL CLIENT"`,
    );
  });

  test("an external urql client is imported from its module instead of created", () => {
    const { imports, code } = generateClient({
      ...base,
      useExternalUrqlClient: "./myClient",
    });

    expect(imports[0]).toBe(`import { urqlClient } from "./myClient";`);
    // one that resets fits, too
    expect(squash(code)).toContain(
      "createClient = (urqlClient: UrqlClient | ResettableClient) => clientOn(urqlClient)",
    );

    expect(code).toContain("client = clientOn(new ExportedClient(urqlClient))");
    expect(code).not.toContain("new ResettableClient(");

    // `true`: the code that uses it provides urqlClient itself
    const own = generateClient({ ...base, useExternalUrqlClient: true });
    expect(own.imports.some((i) => i.includes("urqlClient"))).toBe(false);
    expect(own.code).not.toContain("new ResettableClient(");
  });

  test("autoIncludeId adds the id field to every request and to the result types", () => {
    const withId = squash(
      generateClient({ ...base, autoIncludeId: true }).code,
    );

    expect(withId).toContain("makeMutation<Mutation, 'id'>(");
    expect(withId).toContain("makeQuery<Query, false, 'id'>(");
    expect(withId.match(/autoIncludeIdField: 'id'/g)).toHaveLength(3);

    const named = squash(
      generateClient({ ...base, autoIncludeId: "uuid" }).code,
    );

    expect(named).toContain("makeSubscription<Subscription, false, 'uuid'>(");
    expect(named.match(/autoIncludeIdField: 'uuid'/g)).toHaveLength(3);

    const off = generateClient({ ...base, autoIncludeId: false }).code;
    expect(off).not.toContain("autoIncludeIdField");
  });

  test("forceReactivity applies to queries and subscriptions, not mutations", () => {
    const code = squash(
      generateClient({ ...base, forceReactivity: true }).code,
    );

    expect(code).toContain("makeQuery<Query, true>(");
    expect(code).toContain("makeSubscription<Subscription, true>(");
    expect(code.match(/forceReactivity: true/g)).toHaveLength(2);
    expect(code).toContain("makeMutation<Mutation>(");
  });
});

describe("makeTSRepresentation", () => {
  const schema = buildSchema(/* GraphQL */ `
    scalar Mystery
    enum Color {
      RED
      GREEN
    }
    scalar BigInt
    scalar Decimal
    input Filter {
      price: Decimal
      name: String
      ids: [ID!]!
      sizes: [[BigInt!]]
      color: Color!
      limit: Int! = 5
    }
    type Tag {
      label: String!
    }
    type Item {
      id: ID!
      tags: [Tag!]!
      grid: [[Int!]!]!
      "The first tag"
      first: Tag @deprecated(reason: "use tags")
      children(limit: Int!, colors: [Color!], where: Filter): [Item]
      search(term: String): [Item]
      count: Int
      total: BigInt!
      price: Decimal!
    }
    interface Named {
      name: String
    }
    union Thing = Item | Tag
  `);

  const rep = (name: string) =>
    squash(makeTSRepresentation(schema.getType(name) as any));

  test("objects: scalars as values, relations and fields with arguments as functions", () => {
    expect(rep("Item")).toBe(
      squash(`{
  id: ID,
  tags: () => Tag[],
  grid: Int[][],
  /**
   * The first tag
   * @deprecated use tags
   */
  first: () => Tag | null,
  children: (p: {
    limit: Int,
    colors?: Color[] | null | undefined,
    where?: Filter | null | undefined
  }) => (Item | null)[] | null,
  search: (p?: {
    term?: String | null | undefined
  }) => (Item | null)[] | null,
  count: Int | null,
  total: BigInt,
  price: Decimal
}`),
    );
  });

  test("input objects: optional unless required, bigints and numbers next to scalars", () => {
    expect(rep("Filter")).toBe(
      squash(`{
  price?: Decimal | number | null | undefined,
  name?: String | null | undefined,
  ids: ID[],
  sizes?: ((BigInt | bigint)[] | null)[] | null | undefined,
  color: Color,
  limit?: Int | undefined
}`),
    );
  });

  test("enums are unions of their values, scalars their TypeScript type", () => {
    expect(rep("Color")).toBe(`"RED" | "GREEN"`);
    expect(makeTSRepresentation(GraphQLString)).toBe("string");
    expect(rep("Mystery")).toBe("unknown");
  });

  test("own scalars have the type of their JSON Schema", () => {
    const specified = (specifiedByURL: string) =>
      makeTSRepresentation(
        new GraphQLScalarType({ name: "Own", specifiedByURL }),
      );

    const own = (schema: JsonSchema) =>
      specified(
        `data:application/schema+json,${encodeURIComponent(JSON.stringify(schema))}`,
      );

    expect(own({ type: "string", pattern: "^a" })).toBe("string");
    expect(own({ type: "integer" })).toBe("number");
    expect(own({ enum: ["a", 1] })).toBe(`"a" | 1`);
    expect(own({ type: "array", items: { type: "number" } })).toBe(
      "(number)[]",
    );

    expect(own({ type: "array" })).toBe("(unknown)[]");
    expect(specified("https://example.org/own")).toBe("unknown");
    // else the client would ask for a selection of its fields
    expect(own({ type: "object" })).toBe("unknown");
  });

  test("interfaces and unions are refused", () => {
    expect(() =>
      makeTSRepresentation(
        schema.getType("Named") as GraphQLInterfaceType as any,
      ),
    ).toThrow("Unknown model type: Named");

    expect(() =>
      makeTSRepresentation(schema.getType("Thing") as GraphQLUnionType as any),
    ).toThrow("Unknown model type: Thing");
  });
});

describe("generateFromSchema", () => {
  const schema = buildSchema(/* GraphQL */ `
    scalar Date
    "The end of a web address"
    scalar Slug
    type Item {
      id: ID!
      slug: Slug
      day: Date
    }
    type Query {
      items: [Item!]!
    }
  `);

  const fresh = async () => mkdtemp(join(tmpdir(), "rumble-generate-"));

  test("writes client and schema into a directory it creates, and names missing root types", async () => {
    const root = await fresh();
    const out = join(root, "nested", "client");
    try {
      await generateFromSchema({ outputPath: out, schema, apiUrl: "http://x" });
      expect((await readdir(out)).sort()).toEqual(["client.ts", "schema.ts"]);

      const client = await readFile(join(out, "client.ts"), "utf8");
      expect(client).toStartWith("// This file is auto-generated.");
      expect(client).toContain("export type Item = {");
      expect(client).toContain("export type Mutation = {};");
      expect(client).toContain("export type Subscription = {};");
      expect(client).not.toContain("export type Query = {};");
      // scalars are aliases of their TypeScript type
      expect(client).toContain("export type ID = string;");
      expect(client).toMatch(
        /The end of a web address\s+\*\/\s+export type Slug =/,
      );
      // GraphQL's own scalars need no explanation
      expect(client).toMatch(/[;}]\s+export type ID =/);
      // the global one: an alias of itself is an error
      expect(client).not.toContain("export type Date =");

      const schemaFile = await readFile(join(out, "schema.ts"), "utf8");
      // readable: indented, one entry per line
      expect(schemaFile.split("\n").length).toBeGreaterThan(20);
      expect(schemaFile).toContain(`"name": "Item"`);
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  });

  test("the cache gets the keys of types without an id", async () => {
    const out = await fresh();
    try {
      const keys = async (autoIncludeIdField?: string) => {
        await generateFromSchema({
          outputPath: out,
          autoIncludeIdField,
          schema: buildSchema(/* GraphQL */ `
            type Client {
              id: ID!
            }
            type Place {
              city: String
            }
            type Tag {
              slug: ID!
            }
            type Query {
              client: Client
              place: Place
              tag: Tag
            }
          `),
        });

        const client = await readFile(join(out, "client.ts"), "utf8");
        return squash(client.match(/keys: \{([^}]*)\}/)![1]!).trim();
      };

      expect(await keys()).toBe("Place: () => null, Tag: () => null,");
      expect(await keys("slug")).toBe(
        "Place: () => null, Tag: (data) => data.slug as string | null,",
      );
    } finally {
      await rm(out, { recursive: true, force: true });
    }
  });

  test("the cache gets the primary keys it can read", async () => {
    const out = await fresh();
    try {
      await generateFromSchema({
        outputPath: out,
        primaryKeys: {
          User: ["id"],
          Member: ["team", "id"],
          Tag: ["slug"],
          // one of them is not in the schema
          Seat: ["room", "secret"],
          Gone: ["id"],
        },
        schema: buildSchema(/* GraphQL */ `
          type User { id: ID! }
          type Member { team: ID! id: ID! }
          type Tag { slug: ID! }
          type Seat { room: ID! }
          type Query { user: User member: Member tag: Tag seat: Seat }
        `),
      });

      const client = await readFile(join(out, "client.ts"), "utf8");
      const [, code] = client.match(/keys: (\{[^}]*\})/)!;
      const keys = new Function(
        `return ${code!.replaceAll(/ as [^,]*(?=,\n)/g, "")}`,
      )();

      expect(Object.keys(keys).sort()).toEqual(["Member", "Seat", "Tag"]);
      expect(keys.Tag({ slug: "a" })).toBe("a");
      expect(keys.Seat({ room: "a" })).toBeNull();

      // without one of its columns nobody knows which row it is
      expect(keys.Member({ id: "1" })).toBeNull();
      const members = [
        ["a", "1"],
        ["b", "1"],
        ["a,1", ""],
        ["a", ",1"],
      ];
      const found = members.map(([team, id]) => keys.Member({ team, id }));
      expect(new Set(found).size).toBe(members.length);
    } finally {
      await rm(out, { recursive: true, force: true });
    }
  });

  test.each([".js", ".ts", ""] as const)(
    "imports the schema with the extension %p",
    async (importExtension) => {
      const out = await fresh();
      try {
        await generateFromSchema({ outputPath: out, schema, importExtension });
        expect(await readFile(join(out, "client.ts"), "utf8")).toContain(
          `import { schema } from './schema${importExtension}';`,
        );
      } finally {
        await rm(out, { recursive: true, force: true });
      }
    },
  );

  test("minifySchema writes the schema on one line", async () => {
    const out = await fresh();
    try {
      await generateFromSchema({ outputPath: out, schema, minifySchema: true });

      const schemaFile = await readFile(join(out, "schema.ts"), "utf8");
      const line = schemaFile
        .split("\n")
        .find((l) => l.startsWith("export const schema"))!;

      expect(line).toContain(`"name":"Item"`);
      expect(line).toEndWith("as IntrospectionQuery;");
    } finally {
      await rm(out, { recursive: true, force: true });
    }
  });

  test("clears the directory first, unless told not to", async () => {
    const out = await fresh();
    try {
      await writeFile(join(out, "stale.ts"), "old");

      await generateFromSchema({
        outputPath: out,
        schema,
        removeExisting: false,
      });

      expect((await readdir(out)).sort()).toEqual([
        "client.ts",
        "schema.ts",
        "stale.ts",
      ]);

      await generateFromSchema({ outputPath: out, schema });
      expect((await readdir(out)).sort()).toEqual(["client.ts", "schema.ts"]);
    } finally {
      await rm(out, { recursive: true, force: true });
    }
  });

  test("leaves files whose content did not change untouched", async () => {
    const out = await fresh();
    try {
      await generateFromSchema({ outputPath: `${out}/`, schema });

      const before = (await stat(join(out, "client.ts"))).mtimeMs;
      await new Promise((r) => setTimeout(r, 20));

      await generateFromSchema({ outputPath: out, schema });

      expect((await stat(join(out, "client.ts"))).mtimeMs).toBe(before);

      // a changed schema is written
      await generateFromSchema({
        outputPath: out,
        schema: buildSchema("type Query { other: Int }"),
        removeExisting: false,
      });

      expect(await readFile(join(out, "client.ts"), "utf8")).toContain(
        "other: Int | null",
      );
    } finally {
      await rm(out, { recursive: true, force: true });
    }
  });
});
