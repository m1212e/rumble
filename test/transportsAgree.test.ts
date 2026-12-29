// The same request over every transport: the same rows and values, the same
// errors, and every write once.
import { describe, expect, test } from "bun:test";
import { defineRelations, eq } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { emailAddress, RumbleError, rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import {
  GRAPHQL,
  mcp,
  restBody,
  restGet,
  SUBSCRIPTION,
} from "./everyTransport";
import { type Random, random, SEED } from "./random";

const genre = pg.pgEnum("genre", ["novel", "essay"]);

const author = pg.pgTable("author", {
  id: pg.text().primaryKey(),
  name: pg.text().notNull(),
  email: emailAddress(),
});

const book = pg.pgTable("book", {
  id: pg.integer().primaryKey(),
  title: pg.text().notNull(),
  genre: genre(),
  pages: pg.integer(),
  copies: pg.bigint({ mode: "number" }),
  price: pg.numeric({ precision: 10, scale: 2 }),
  weight: pg.doublePrecision(),
  isbn: pg.uuid(),
  inPrint: pg.boolean(),
  published: pg.date(),
  addedAt: pg.timestamp({ withTimezone: true }),
  tags: pg.text().array(),
  extra: pg.jsonb(),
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
  create type genre as enum ('novel', 'essay');
  create table author (id text primary key, name text not null, email text);
  create table book (
    id integer primary key, title text not null, genre genre, pages integer,
    copies bigint, price numeric(10, 2), weight double precision, isbn uuid,
    "inPrint" boolean, published date, "addedAt" timestamptz, tags text[],
    extra jsonb, "authorId" text not null
  );
  insert into author values ('a1', 'Ursula', 'ursula@example.org'), ('a2', 'Terry', null);
  insert into book values
    (1, E'The "Dispossessed"\\n\\\\ 👻', 'novel', 387, 9007199254740991, 12.50, 0.45,
      '6f1c2f5e-0a3b-4d57-9b1e-1f2a3b4c5d6e', true, '1974-05-01',
      '2024-02-29T23:59:59.123Z', '{sf,"a,b"}', '{"a": [1, null], "b": "ü"}', 'a1'),
    (2, '', null, null, null, null, null, null, null, null, null, null, null, 'a2');
`;

const EVERY_COLUMN = `
  id title genre pages copies price weight isbn inPrint published addedAt tags
  extra authorId author { id }
`;

const FULL = {
  id: "1",
  title: 'The "Dispossessed"\n\\ 👻',
  genre: "novel",
  pages: 387,
  copies: 9007199254740991,
  price: "12.50",
  weight: 0.45,
  isbn: "6f1c2f5e-0a3b-4d57-9b1e-1f2a3b4c5d6e",
  inPrint: true,
  published: "1974-05-01",
  addedAt: "2024-02-29T23:59:59.123Z",
  tags: ["sf", "a,b"],
  extra: { a: [1, null], b: "ü" },
  authorId: "a1",
  author: { id: "a1" },
};

const EMPTY = {
  id: "2",
  title: "",
  genre: null,
  pages: null,
  copies: null,
  price: null,
  weight: null,
  isbn: null,
  inPrint: null,
  published: null,
  addedAt: null,
  tags: null,
  extra: null,
  authorId: "a2",
  author: { id: "a2" },
};

async function setup() {
  const db = await makeDBForTest(DDL, relations);
  const r = await rumble({
    db,
    rest: true,
    mcp: { mutations: true, relationDepth: 0 },
    apiDocs: false,
  });

  r.abilities.author.allow("read");
  r.abilities.book.allow(["read", "update"]);
  r.implementObject({ table: "author" });
  const Book = r.implementObject({ table: "book" });
  r.implementQuery({ table: "book" });

  r.queryField("echo", {
    type: "String",
    args: { text: "String" },
    resolve: ({ args }) => args.text,
  });

  r.queryField("echoId", {
    type: "String",
    args: { id: "ID" },
    resolve: ({ args }) => args.id,
  });

  r.queryField("fail", {
    type: "String",
    nullable: true,
    args: { how: "String" },
    resolve: ({ args: { how } }) => {
      if (how === "internal") {
        throw new Error("the password is hunter2");
      }

      throw how === "no code"
        ? new RumbleError("no code")
        : new RumbleError(`it is ${how}`, { code: how as "TIMEOUT" });
    },
  });

  // reads and writes, so running it twice shows
  r.mutationField("addPages", {
    type: Book,
    args: { id: "ID", by: "Int" },
    resolve: async ({ args, guarded }) => {
      const where = { id: Number(args.id) };
      const { pages } = await guarded.book.findFirstOrThrow({ where });
      return guarded.book.updateOne({
        where,
        set: { pages: pages! + args.by },
      });
    },
  });

  return { r, db };
}

describe("a row with every type of column, full and empty", () => {
  const list = `books(orderBy: { id: asc }) { ${EVERY_COLUMN} }`;

  for (const [name, send] of Object.entries(GRAPHQL)) {
    test(`is the same over ${name}`, async () => {
      const { r } = await setup();
      expect(await send(r, { query: `{ ${list} }` })).toEqual({
        data: { books: [FULL, EMPTY] },
      });
    });
  }

  for (const [name, send] of Object.entries(SUBSCRIPTION)) {
    test(`is the same as a subscription over ${name}`, async () => {
      const { r } = await setup();
      expect(await send(r, { query: `subscription { ${list} }` })).toEqual({
        data: { books: [FULL, EMPTY] },
      });
    });
  }

  test("is the same over REST and MCP, alone and in a list", async () => {
    const { r } = await setup();
    const orderBy = { id: "asc" };
    const rows = { status: 200, body: [FULL, EMPTY] };
    expect(await restGet(r, "books", { orderBy })).toEqual(rows);
    expect(await restBody(r, "QUERY", "books", { orderBy })).toEqual(rows);

    expect(await restGet(r, "book", { id: 1 }, ["id"])).toEqual({
      status: 200,
      body: FULL,
    });

    const tool = { name: "books", arguments: { orderBy } };
    const called = await mcp(r, "tools/call", tool);
    expect(called.structuredContent).toEqual({ result: [FULL, EMPTY] });
    expect(JSON.parse(called.content[0].text)).toEqual([FULL, EMPTY]);

    const read = await mcp(r, "resources/read", { uri: "rumble://book/1" });
    expect(JSON.parse(read.contents[0].text)).toEqual(FULL);
  });
});

/**
 * Text full of characters that URLs, JSON or GraphQL treat specially.
 */
function oddText({ int, pick }: Random) {
  const pieces = [
    ..."ab +%&=#?/\\\"'{}[]:;,<>^|~$",
    "%20",
    "%2F",
    "%zz",
    "\\u0041",
    "\\n",
    "\n",
    "\t",
    "\u2028",
    "é",
    "👻",
    "...",
    "null",
    "$text",
  ];

  // starts with a letter: `.` and `..` are no path segments of their own
  return `x${Array.from({ length: int(0, 12) }, () => pick(pieces)).join("")}`;
}

test("odd characters in an argument arrive unchanged over every transport", async () => {
  const { r } = await setup();
  const values = random();
  for (let i = 0; i < 60; i++) {
    const text = oddText(values);
    const args = { text };
    const query = "query ($text: String!) { echo(text: $text) }";
    const got: Record<string, unknown> = {};
    for (const [name, send] of Object.entries(GRAPHQL)) {
      got[name] = (await send(r, { query, variables: args })).data?.echo;
    }

    got.literal = (
      await r.execute({ query: `{ echo(text: ${JSON.stringify(text)}) }` }, {})
    ).data?.echo;

    got.path = (await restGet(r, "echoId", { id: text }, ["id"])).body;
    got["query string"] = (await restGet(r, "echo", args)).body;
    got["REST body"] = (await restBody(r, "QUERY", "echo", args)).body;

    const tool = { name: "echo", arguments: args };
    got.MCP = (await mcp(r, "tools/call", tool)).structuredContent?.result;

    const wrong = Object.entries(got).filter(([, value]) => value !== text);
    expect({ seed: SEED, text, wrong }).toEqual({
      seed: SEED,
      text,
      wrong: [],
    });
  }
});

/**
 * Arguments of the list query, which are Drizzle's as well.
 */
function listArguments({ int, pick, chance }: Random) {
  const condition = (): Record<string, any> =>
    pick([
      () => ({ pages: { gte: int(0, 9) } }),
      () => ({ pages: { lt: int(0, 9), ne: int(0, 9) } }),
      () => ({ pages: { isNull: true } }),
      () => ({ title: { in: [pick(["a+b", "50%"]), "c&d"] } }),
      () => ({ title: { like: pick(["%+%", "%&_", "5%"]) } }),
      () => ({ inPrint: { eq: chance(0.5) } }),
      () => ({ genre: { eq: pick(["novel", "essay"]) } }),
      () => ({ author: { name: { eq: pick(["Ursula", "Terry"]) } } }),
      () => ({ OR: [condition(), condition()] }),
      () => ({ AND: [condition(), condition()] }),
    ])();

  return {
    where: chance(0.9) ? condition() : undefined,
    orderBy: { id: pick(["asc", "desc"]) },
    limit: chance(0.5) ? int(1, 12) : undefined,
    offset: chance(0.3) ? int(1, 5) : undefined,
  };
}

test("filters, order and pages select the rows Drizzle selects, over every transport", async () => {
  const { r, db } = await setup();
  const values = random();
  const { int, pick, chance } = values;
  await db.insert(book).values(
    Array.from({ length: 30 }, (_, i) => ({
      id: 10 + i,
      title: pick(["a+b", "50%", "c&d", "50 percent"]),
      pages: chance(0.2) ? null : int(0, 9),
      inPrint: pick([true, false, null]),
      genre: pick(["novel", "essay", null] as const),
      authorId: pick(["a1", "a2"]),
    })),
  );

  const query = `query (
    $where: BookWhereInputArgument, $orderBy: BookOrderInputArgument,
    $limit: Int, $offset: Int
  ) { books(where: $where, orderBy: $orderBy, limit: $limit, offset: $offset) { id } }`;

  let some = 0;
  for (let i = 0; i < 40; i++) {
    const args: Record<string, any> = Object.fromEntries(
      Object.entries(listArguments(values)).filter(([, v]) => v !== undefined),
    );

    const rows = await db.query.book.findMany({
      ...args,
      columns: { id: true },
    });

    const expected = rows.map((row) => `${row.id}`);

    some += expected.length > 0 && expected.length < 32 ? 1 : 0;

    const got: Record<string, { id: string }[]> = {};
    for (const [name, send] of Object.entries(GRAPHQL)) {
      got[name] = (await send(r, { query, variables: args })).data?.books;
    }

    got["query string"] = (await restGet(r, "books", args)).body;
    got["REST body"] = (await restBody(r, "QUERY", "books", args)).body;

    const tool = { name: "books", arguments: args };
    got.MCP = (await mcp(r, "tools/call", tool)).structuredContent?.result;

    for (const [name, rows] of Object.entries(got)) {
      const ids = Array.isArray(rows) ? rows.map((row) => row.id) : rows;
      expect({ seed: SEED, name, args, ids }).toEqual({
        seed: SEED,
        name,
        args,
        ids: expected,
      });
    }
  }

  // most cases tell rows apart
  expect(some).toBeGreaterThanOrEqual(25);
});

describe("an error has the same text and code over every transport", () => {
  const cases = [
    { how: "BAD_REQUEST", status: 400 },
    { how: "UNAUTHENTICATED", status: 401 },
    { how: "FORBIDDEN", status: 403 },
    { how: "NOT_FOUND", status: 404 },
    { how: "TIMEOUT", status: 504 },
    { how: "no code", status: 400, message: "no code", code: undefined },
    {
      how: "internal",
      status: 500,
      message: "Unexpected error.",
      code: "INTERNAL_SERVER_ERROR",
    },
  ];

  for (const { how, status, ...rest } of cases) {
    test(`${how}, with the status ${status} over REST`, async () => {
      const { message, code } = { message: `it is ${how}`, code: how, ...rest };
      const { r } = await setup();
      const query = "query ($how: String!) { fail(how: $how) }";
      for (const [name, send] of Object.entries(GRAPHQL)) {
        const { errors } = await send(r, { query, variables: { how } });
        const got = errors?.map((e) => [e.message, e.extensions?.code]);
        expect({ name, got }).toEqual({ name, got: [[message, code]] });
      }

      for (const answer of [
        await restGet(r, "fail", { how }),
        await restBody(r, "QUERY", "fail", { how }),
      ]) {
        const [error] = answer.body.errors;
        expect(answer.status).toBe(status);
        expect([error.message, error.extensions?.code]).toEqual([
          message,
          code,
        ]);
      }

      const tool = { name: "fail", arguments: { how } };
      expect(await mcp(r, "tools/call", tool)).toEqual({
        content: [{ type: "text", text: message }],
        isError: true,
      });
    });
  }
});

test("a mutation runs once and answers the written row, over every transport", async () => {
  const { r, db } = await setup();
  const query =
    "mutation ($id: ID!, $by: Int!) { addPages(id: $id, by: $by) { id pages } }";

  const args = { id: "1", by: 1 };
  const over = (send: (typeof GRAPHQL)["POST"]) => async () =>
    (await send(r, { query, variables: args })).data?.addPages;

  const ways: Record<string, () => Promise<{ id: string; pages: number }>> = {
    execute: over(GRAPHQL.execute),
    subscribe: over(GRAPHQL.subscribe),
    POST: over(GRAPHQL.POST),
    WebSocket: over(GRAPHQL.WebSocket),
    REST: async () => (await restBody(r, "POST", "addPages", args)).body,
    MCP: async () =>
      (await mcp(r, "tools/call", { name: "addPages", arguments: args }))
        .structuredContent?.result,
  };

  let pages = 387;
  for (const [name, run] of Object.entries(ways)) {
    pages += 1;
    const answered = await run();
    expect({ name, answered }).toMatchObject({
      name,
      answered: { id: "1", pages },
    });

    const [row] = await db.select().from(book).where(eq(book.id, 1));
    expect({ name, stored: row?.pages }).toEqual({ name, stored: pages });
  }
});
