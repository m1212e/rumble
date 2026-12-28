// The OpenAPI document and the schemas of the MCP tools as a contract: what
// they describe is accepted, and the answers are what they describe.
import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { emailAddress, rumble, scalar } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { mcp, restBody, restGet } from "./everyTransport";

const Slug = scalar("Slug", {
  parse: (value) => String(value).toLowerCase(),
  jsonSchema: { type: "string", pattern: "^[a-z-]+$" },
});

const genre = pg.pgEnum("genre", ["novel", "essay"]);

const author = pg.pgTable("author", {
  id: pg.text().primaryKey(),
  name: pg.text().notNull(),
  email: emailAddress().notNull(),
});

const book = pg.pgTable("book", {
  id: pg.integer().primaryKey(),
  title: pg.text().notNull(),
  slug: Slug.column().notNull(),
  genre: genre().notNull(),
  pages: pg.integer().notNull(),
  copies: pg.bigint({ mode: "number" }).notNull(),
  price: pg.numeric({ precision: 10, scale: 2 }).notNull(),
  weight: pg.doublePrecision().notNull(),
  inPrint: pg.boolean().notNull(),
  published: pg.date().notNull(),
  addedAt: pg.timestamp({ withTimezone: true }).notNull(),
  tags: pg.text().array().notNull(),
  scores: pg.integer().array().notNull(),
  extra: pg.jsonb().notNull(),
  isbn: pg.uuid().notNull(),
  opens: pg.time().notNull(),
  authorId: pg.text().notNull(),
});

const relations = defineRelations({ author, book, genre }, (r) => ({
  author: { books: r.many.book({ from: r.author.id, to: r.book.authorId }) },
  book: {
    author: r.one.author({
      from: r.book.authorId,
      to: r.author.id,
      optional: false,
    }),
  },
}));

const DDL = `
  create extension if not exists pg_trgm schema public;
  create type genre as enum ('novel', 'essay');
  create table author (id text primary key, name text not null, email text not null);
  create table book (
    id integer primary key, title text not null, slug text not null,
    genre genre not null, pages integer not null, copies bigint not null,
    price numeric(10, 2) not null, weight double precision not null,
    "inPrint" boolean not null, published date not null,
    "addedAt" timestamptz not null, tags text[] not null,
    scores integer[] not null, extra jsonb not null, isbn uuid not null,
    opens time not null, "authorId" text not null
  );
  insert into author values ('a1', 'Ursula', 'ursula@example.org');
  insert into book values (1, 'The Dispossessed', 'the-dispossessed', 'novel',
    387, 9007199254740991, 12.50, 0.45, true, '1974-05-01',
    '2024-02-29T23:59:59.123Z', '{sf}', '{1,2}', '{"a": 1}',
    '6f1c2f5e-0a3b-4d57-9b1e-1f2a3b4c5d6e', '09:30', 'a1');
`;

async function setup() {
  const db = await makeDBForTest(DDL, relations);
  const r = await rumble({
    db,
    rest: { relationDepth: 2 },
    mcp: { mutations: true },
  });

  r.abilities.author.allow("read");
  r.abilities.book.allow(["read", "update"]);
  r.implementObject({ table: "author" });
  const Book = r.implementObject({ table: "book" });
  r.implementQuery({ table: "author" });
  r.implementQuery({ table: "book" });
  r.implementCount({ table: "book" });
  r.queryField("everyArgument", {
    type: "JSON",
    args: {
      count: "Int",
      factor: "Float",
      sure: "Boolean",
      big: "BigInt",
      day: "Date",
      at: "DateTime",
      slug: Slug,
      email: "EmailAddress",
      list: ["Int"],
      json: { type: "JSON", nullable: true },
    },
    resolve: ({ args }) => args,
  });

  r.mutationField("renameBook", {
    type: Book,
    args: { id: "ID", title: "String" },
    resolve: ({ args, guarded }) =>
      guarded.book.updateOne({
        where: { id: Number(args.id) },
        set: { title: args.title },
      }),
  });

  return { r, document: r.openapi() as any };
}

/**
 * What a `$ref` points to in `root`, or the schema itself.
 */
function resolved(schema: any, root: any): any {
  const { $ref } = schema;
  return $ref
    ? resolved(
        ($ref as string)
          .slice(2)
          .split("/")
          .reduce((at, key) => at[key], root),
        root,
      )
    : schema;
}

const TYPES: Record<string, (value: any) => boolean> = {
  array: Array.isArray,
  boolean: (value) => typeof value === "boolean",
  integer: Number.isInteger,
  number: (value) => typeof value === "number",
  object: (value) =>
    typeof value === "object" && value !== null && !Array.isArray(value),
  string: (value) => typeof value === "string",
};

const FORMATS: Record<string, (value: any) => boolean> = {
  date: (value) => /^\d{4}-\d\d-\d\d$/.test(value),
  "date-time": (value) => new Date(value).toISOString() === value,
  email: (value) => /^\S+@\S+$/.test(value),
  int64: Number.isInteger,
};

/**
 * Where a value isn't what the schema says. Properties that the schema leaves
 * out count as well, and so does a missing one.
 */
function mismatches(
  schema: any,
  value: any,
  root: any,
  at = "answer",
): string[] {
  const {
    type,
    format,
    pattern,
    enum: values,
    items,
    properties,
  } = resolved(schema, root);

  if (type && !TYPES[type]!(value)) {
    return [`${at} is ${JSON.stringify(value)} and no ${type}`];
  }

  if (
    (format && !FORMATS[format]!(value)) ||
    (pattern && !new RegExp(pattern).test(value)) ||
    (values && !values.includes(value))
  ) {
    return [`${at} is ${JSON.stringify(value)}`];
  }

  if (items) {
    return value.flatMap((item: unknown, i: number) =>
      mismatches(items, item, root, `${at}[${i}]`),
    );
  }

  return [
    ...new Set([
      ...Object.keys(properties ?? {}),
      ...(properties ? Object.keys(value) : []),
    ]),
  ].flatMap((name) =>
    name in value && name in properties
      ? mismatches(properties[name], value[name], root, `${at}.${name}`)
      : [
          `${at}.${name} is only in ${name in value ? "the answer" : "the schema"}`,
        ],
  );
}

/**
 * Values for the arguments, by the names of the fields and columns they are for.
 */
const VALUES: Record<string, unknown> = {
  id: "1",
  title: "Dispossessed",
  slug: "the-dispossessed",
  genre: "novel",
  pages: 387,
  copies: 5,
  price: 12.5,
  weight: 0.45,
  inPrint: true,
  published: "1974-05-01",
  addedAt: "2024-02-29T23:59:59.123Z",
  tags: ["sf"],
  scores: [1, 2],
  extra: { a: 1 },
  isbn: "6f1c2f5e-0a3b-4d57-9b1e-1f2a3b4c5d6e",
  opens: "09:30",
  authorId: "a1",
  name: "Ursula",
  email: "ursula@example.org",
};

/**
 * One filter for every operator the schema has for every column of a filter.
 */
function filters(schema: any, root: any): Record<string, any>[] {
  const { properties } = resolved(schema, root);
  return Object.entries(properties).flatMap(([column, operators]) => {
    if (!(column in VALUES)) {
      return [];
    }

    const names = Object.keys(resolved(operators, root).properties);
    return names.map((operator) => {
      const value = VALUES[column];
      const operand = /^is/.test(operator)
        ? true
        : /^(in|notIn)$/.test(operator)
          ? [value]
          : /^(AND|OR)$/.test(operator)
            ? [{ eq: value }]
            : operator === "NOT"
              ? { eq: value }
              : value;

      return { [column]: { [operator]: operand } };
    });
  });
}

/**
 * Postgres has no pattern matching for these, see the failing test.
 */
const NO_PATTERNS = ["isbn", "opens"];

describe("the OpenAPI document", () => {
  test("describes the answer of every read, down to its related rows", async () => {
    const { r, document } = await setup();
    const reads = Object.entries<any>(document.paths).filter(
      ([, methods]) => methods.get,
    );

    const calls: Record<string, string> = {
      "/api/author/{id}": "author/a1",
      "/api/authors": "authors",
      "/api/book/{id}": "book/1",
      "/api/books": "books",
      "/api/booksCount": "booksCount",
    };

    for (const [path, { get }] of reads) {
      if (!(path in calls)) {
        // the one that needs arguments, see below
        expect(path).toBe("/api/everyArgument");
        continue;
      }

      const { status, body } = await restGet(r, calls[path]!);
      const { schema } = get.responses[status].content["application/json"];
      expect({ path, found: mismatches(schema, body, document) }).toEqual({
        path,
        found: [],
      });
    }

    expect(reads).toHaveLength(6);
  });

  test("describes the answer of a write and of an error", async () => {
    const { r, document } = await setup();
    const { responses } = document.paths["/api/renameBook"].post;
    const args = { id: "1", title: "x" };
    const written = await restBody(r, "POST", "renameBook", args);
    expect(written.body.title).toBe("x");

    const { schema } = responses[200].content["application/json"];
    expect(mismatches(schema, written.body, document)).toEqual([]);

    const missing = await restBody(r, "POST", "renameBook", {
      ...args,
      id: "2",
    });
    expect(missing.status).toBe(404);
    expect(responses[404]).toBeUndefined();
    const error = responses.default.content["application/json"].schema;
    expect(mismatches(error, missing.body, document)).toEqual([]);
  });

  test("names the arguments of a route, and each arrives over the query string and the body", async () => {
    const { r, document } = await setup();
    const { get, query } = document.paths["/api/everyArgument"];
    const args = {
      count: -3,
      factor: 0.5,
      sure: false,
      big: 9007199254740991,
      day: "2024-02-29",
      at: "2024-02-29T12:00:00.000Z",
      slug: "a-b",
      email: "a@example.org",
      list: [1, 2],
      json: { a: [null, "x"] },
    };

    const { schema } = query.requestBody.content["application/json"];
    expect(mismatches(schema, args, document)).toEqual([]);
    expect(schema.required.toSorted()).toEqual(
      Object.keys(args)
        .filter((name) => name !== "json")
        .toSorted(),
    );

    const parameters = Object.fromEntries(
      get.parameters.map((p: any) => [p.name, p.required]),
    );

    expect(parameters).toEqual(
      Object.fromEntries(Object.keys(args).map((k) => [k, k !== "json"])),
    );

    const answer = { status: 200, body: args };
    expect(await restGet(r, "everyArgument", args)).toEqual(answer);
    expect(await restBody(r, "QUERY", "everyArgument", args)).toEqual(answer);

    for (const name of schema.required) {
      const { [name]: _, ...rest } = args as Record<string, unknown>;
      const { status } = await restBody(r, "QUERY", "everyArgument", rest);
      expect({ name, status }).toEqual({ name, status: 400 });
    }
  });

  /**
   * The status of the list for every filter the document has for the columns
   * that `picked` keeps.
   */
  async function filtered(picked: (filter: string) => boolean) {
    const { r, document } = await setup();
    const { schema } =
      document.paths["/api/books"].query.requestBody.content[
        "application/json"
      ];

    const { where } = schema.properties;
    const got: Record<string, number> = {};
    for (const filter of filters(where, document)) {
      if (picked(JSON.stringify(filter))) {
        const { status } = await restBody(r, "QUERY", "books", {
          where: filter,
        });
        got[JSON.stringify(filter)] = status;
      }
    }

    return {
      count: Object.keys(got).length,
      failed: Object.keys(got).filter((filter) => got[filter] !== 200),
    };
  }

  const pattern = (filter: string) =>
    NO_PATTERNS.some((column) => filter.startsWith(`{"${column}"`)) &&
    /like/i.test(filter);

  test("has only filters that work, for every type of column", async () => {
    const { count, failed } = await filtered((filter) => !pattern(filter));
    expect(failed).toEqual([]);
    expect(count).toBeGreaterThan(200);
  });

  // They count as text, so the filter has `like` and its kin. Postgres has none
  // for these types and every use ends as an internal error.
  test.failing("has only filters that work, for uuid and time columns", async () => {
    const { failed } = await filtered(pattern);
    expect(failed).toEqual([]);
  });

  // JSON Schema wants a string here, and strict readers refuse the document.
  test.failing("has text or nothing as a description", async () => {
    const { r, document } = await setup();
    const { tools } = await mcp(r, "tools/list");
    const text = JSON.stringify([document, tools]);
    expect(text.match(/"description":(?!")/g) ?? []).toEqual([]);
  });
});

test("every tool takes the arguments its schema describes, and no call without a required one", async () => {
  const { r } = await setup();
  const { tools } = await mcp(r, "tools/list");
  const call = (name: string, args: object) =>
    mcp(r, "tools/call", { name, arguments: args });

  const args: Record<string, Record<string, unknown>> = {
    author: { id: "a1" },
    authors: { limit: 1, orderBy: { name: "asc" } },
    book: { id: "1" },
    books: {
      search: { term: "dispossessed", fields: ["title"] },
      orderBy: { id: "desc" },
      limit: 5,
      offset: 0,
    },
    booksCount: {},
    everyArgument: {
      count: 1,
      factor: 2,
      sure: true,
      big: 3,
      day: "2024-02-29",
      at: "2024-02-29T12:00:00.000Z",
      slug: "a",
      email: "a@example.org",
      list: [],
    },
    renameBook: { id: "1", title: "Dispossessed" },
  };

  expect(tools.map((tool: any) => tool.name).toSorted()).toEqual(
    Object.keys(args),
  );

  for (const { name, inputSchema } of tools) {
    const { properties, required } = inputSchema;
    const given = args[name]!;
    for (const [argument, value] of Object.entries(given)) {
      expect({
        name,
        argument,
        found: mismatches(
          { ...properties[argument], properties: undefined },
          value,
          inputSchema,
        ).filter((m) => !m.includes("only in")),
      }).toEqual({ name, argument, found: [] });
    }

    const result = await call(name, given);
    expect({ name, error: result.isError }).toEqual({ name, error: false });

    for (const argument of required) {
      const { [argument]: _, ...rest } = given;
      const { isError } = await call(name, rest);
      expect({ name, argument, isError }).toEqual({
        name,
        argument,
        isError: true,
      });
    }

    if (name === "books") {
      for (const where of filters(properties.where, inputSchema)) {
        const [column] = Object.keys(where);
        if (!NO_PATTERNS.includes(column!)) {
          const { isError } = await call(name, { where });
          expect({ where, isError }).toEqual({ where, isError: false });
        }
      }
    }
  }
});
