// Input made to break things: requests damaged at random, documents that would
// exhaust the engine, and values that look right but aren't.
import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { GRAPHQL, mcp, restGet } from "./everyTransport";
import { isolated } from "./isolated";
import { SEED } from "./random";

test("damaged requests to every endpoint get a proper answer and the API keeps working", async () => {
  const { failures, statuses, mutations } = await isolated("hostileRequests", [
    `${SEED}`,
  ]);

  expect({ seed: SEED, failures }).toEqual({ seed: SEED, failures: [] });

  // some of the damage does no harm, the rest fails in many ways
  expect(statuses[200]).toBeGreaterThan(200);
  expect(statuses[400]).toBeGreaterThan(150);
  expect(statuses[404]).toBeGreaterThan(10);
  expect(statuses[405]).toBeGreaterThan(30);
  expect(statuses[415]).toBeGreaterThan(5);
  expect(mutations).toBeGreaterThan(5);
}, 20_000);

describe("a document nested far too deep", () => {
  const next = { data: { __typename: "Query" } };

  test("is refused in its selections, and the next request works", async () => {
    expect(await isolated("hostileDocument", ["selection"])).toEqual({
      answer: {
        data: null,
        errors: [{ message: "the document is nested deeper than 64 levels" }],
      },
      next,
    });
  });

  // The parser and the checks behind it use the stack for every level: 8 KB of
  // brackets would overflow it, and the engine were down until the process
  // restarts. The bound therefore holds with every limit lifted, too.
  test("is refused in its values, and the next request works", async () => {
    const kinds = ["list", "filter", "unclosed"];
    const got = await Promise.all(
      kinds.flatMap((kind) => [
        isolated("hostileDocument", [kind]),
        isolated("hostileDocument", [kind, "lifted"]),
      ]),
    );

    expect(got.map((result) => result.next)).toEqual(got.map(() => next));
    // longer than the 15 s an isolated fixture may take: a hung one fails here
  }, 20_000);
});

describe("the next request works after a document", () => {
  test.each([
    ["with a text that never ends", "text", "a block string is not closed"],
    ["with a variable of no known type", "type", 'Unknown type "Unknown"'],
  ])("%s", async (_, kind, message) => {
    const { answer, next } = await isolated("hostileDocument", [kind]);
    expect(answer.errors).toMatchObject([{ message }]);
    expect(next).toEqual({ data: { __typename: "Query" } });
  });
});

// Every level would double the time the checks take, so less than 2 KB could
// keep the process busy for minutes.
test("fragments that double on every level are refused at once", async () => {
  const { answer } = await isolated("hostileDocument", ["fragments"], {
    ms: 4000,
  });
  expect(answer.data).toBeNull();
}, 10_000);

const visit = pg.pgTable("visit", {
  id: pg.text().primaryKey(),
  at: pg.timestamp({ withTimezone: true }).notNull(),
});

const relations = defineRelations({ visit });

async function setup() {
  const db = await makeDBForTest(
    `create table visit (id text primary key, at timestamptz not null);
     insert into visit values ('a', '2024-02-29T12:00:00Z');`,
    relations,
  );

  const internalErrors: string[] = [];
  const received: unknown[] = [];
  const r = await rumble({
    db,
    rest: true,
    mcp: true,
    onError: (message) => internalErrors.push(message),
  });

  r.abilities.visit.allow("read");
  r.implementObject({ table: "visit" });
  r.implementQuery({ table: "visit" });
  r.queryField("remind", {
    type: "Boolean",
    args: {
      at: { type: "DateTime", nullable: true },
      factor: { type: "Float", nullable: true },
    },
    resolve: ({ args }) => {
      received.push(args.at ?? args.factor);
      return true;
    },
  });

  return { r, internalErrors, received };
}

test("a variable takes 64 levels of lists and objects, and no more", async () => {
  const { r, received } = await setup();
  r.queryField("keep", {
    type: "Boolean",
    args: { value: "JSON" },
    resolve: ({ args }) => received.push(args.value) > 0,
  });

  const nested = (levels: number) => {
    let value: unknown = 1;
    for (let level = 0; level < levels; level++) {
      value = level % 2 ? [value] : { value };
    }

    return value;
  };

  const query = "query ($value: JSON!) { keep(value: $value) }";
  const keep = (value: unknown) =>
    r.execute({ query, variables: { value } }, {});

  expect(await keep(nested(64))).toEqual({ data: { keep: true } });
  expect(received).toEqual([nested(64)]);

  expect(await keep(nested(65))).toMatchObject({
    data: null,
    errors: [
      { message: 'the variable "$value" is nested deeper than 64 levels' },
    ],
  });
  expect(received).toHaveLength(1);
});

describe("an id that no row has", () => {
  test("is not found", async () => {
    const { r } = await setup();
    const { status, body } = await restGet(r, "visit", { id: "b" }, ["id"]);
    expect(status).toBe(404);
    expect(body.errors[0].extensions).toEqual({ code: "NOT_FOUND" });
    expect((await restGet(r, "visit", { id: "a" }, ["id"])).status).toBe(200);
  });

  // Postgres takes no NUL character in text.
  test("is refused when it has a NUL character", async () => {
    const { r, internalErrors } = await setup();
    const { status } = await restGet(r, "visit", { id: "a\0" }, ["id"]);
    expect({ status, internalErrors }).toEqual({
      status: 400,
      internalErrors: [],
    });
  });
});

describe("a date", () => {
  test("reaches a resolver and a filter in any form Postgres reads", async () => {
    const { r, received } = await setup();
    const at = "2024-02-29T13:00:00+01:00";
    const query = `{ remind(at: "${at}") visits(where: { at: { eq: "${at}" } }) { id } }`;
    expect(await GRAPHQL.POST(r, { query })).toEqual({
      data: { remind: true, visits: [{ id: "a" }] },
    });

    expect(received).toEqual([at]);
  });

  test("that is none is refused as a bad request", async () => {
    const { r, internalErrors, received } = await setup();
    const where = { at: { gt: "yesterday" } };
    const statuses = [
      (await restGet(r, "remind", { at: "yesterday" })).status,
      (await restGet(r, "visits", { where })).status,
    ];

    expect({ statuses, received, internalErrors }).toEqual({
      statuses: [400, 400],
      received: [],
      internalErrors: [],
    });
  });
});

describe("a number in the query string", () => {
  test("arrives as it is, and other text is refused", async () => {
    const { r, received } = await setup();
    for (const factor of ["-1.5", "2e3", "0"]) {
      expect((await restGet(r, "remind", { factor })).status).toBe(200);
    }

    expect(received).toEqual([-1.5, 2000, 0]);
    expect((await restGet(r, "remind", { factor: "much" })).status).toBe(400);
    expect(received).toHaveLength(3);
  });

  // As null, the argument would look as if the caller had left it out.
  test("that JSON has no form for is refused", async () => {
    const { r, received } = await setup();
    const statuses: number[] = [];
    for (const factor of ["NaN", "inf", "1e999"]) {
      statuses.push((await restGet(r, "remind", { factor })).status);
    }

    expect({ statuses, received }).toEqual({
      statuses: [400, 400, 400],
      received: [],
    });
  });
});

// Such a mutation would otherwise delete by a filter of the caller's own.
test("an argument has its type when it names a variable that isn't sent", async () => {
  const db = await makeDBForTest(
    `create table visit (id text primary key, at timestamptz not null);
     insert into visit values ('a', now()), ('b', now())`,
    relations,
  );

  const r: any = await rumble({ db });
  r.abilities.visit.allow(["read", "delete"]);
  r.implementObject({ table: "visit" });
  r.implementQuery({ table: "visit" });
  r.mutationField("deleteVisit", {
    type: "Int",
    args: { id: "ID" },
    resolve: async ({ args, guarded }: any) =>
      (await guarded.visit.delete({ where: { id: args.id } })).length,
  });

  const { data, errors } = await r.execute(
    { query: 'mutation ($x: String = "x") { deleteVisit(id: { ne: $x }) }' },
    {},
  );

  expect(data).toBeNull();
  expect(errors).toHaveLength(1);
  expect(await db.$count(visit)).toBe(2);
});

test("a filter that is no object is refused instead of left out", async () => {
  const { r } = await setup();
  const where = '{"id":{"eq":"b"}}';
  const tool = { name: "visits", arguments: { where } };
  const { isError, structuredContent } = await mcp(r, "tools/call", tool);
  const { status } = await restGet(r, "visits", { where: 5 });
  expect({ isError, structuredContent, status }).toEqual({
    isError: true,
    structuredContent: undefined,
    status: 400,
  });
});

// Written out at every use, it would keep the engine busy for seconds.
test("a large variable that fragments use a thousand times is refused", async () => {
  const { r } = await setup();
  const ids = Array.from({ length: 50_000 }, (_, i) => `${i}`);
  const run = (uses: number) =>
    r.execute(
      {
        query: `query ($ids: [ID!]) { ${"...F ".repeat(uses)} }
          fragment F on Query { visits(where: { id: { in: $ids } }) { id } }`,
        variables: { ids },
      },
      {},
    );

  expect((await run(1)).errors).toBeUndefined();
  expect((await run(1000)).errors).toMatchObject([
    { message: "Query is too complex." },
  ]);
});

// 16 KB of text were a gigabyte of values, and two seconds in which nobody
// else got an answer.
test("a small variable that a short document names thousands of times is refused", async () => {
  const { r } = await setup();
  const ids = Array.from({ length: 100 }, (_, i) => `visit ${i}`);
  const run = (uses: number) =>
    r.execute(
      {
        query: `query ($v: VisitWhereInputArgument!) {
          visits(where: { OR: [${"$v,".repeat(uses)}] }) { id }
        }`,
        variables: { v: { id: { in: ids } } },
      },
      {},
    );

  expect((await run(10)).errors).toBeUndefined();
  expect((await run(4000)).errors).toMatchObject([
    { message: "Query is too complex." },
  ]);
});

// Postgres refuses them with an error that reads like one of the server.
test("more values than one statement takes are a bad request", async () => {
  const { r, internalErrors } = await setup();
  const OR = Array.from({ length: 66_000 }, (_, i) => ({ id: { ne: `${i}` } }));
  const { errors } = await r.execute(
    {
      query: `query ($where: VisitWhereInputArgument) {
        visits(where: $where) { id }
      }`,
      variables: { where: { OR } },
    },
    {},
  );

  expect(errors).toMatchObject([
    {
      message:
        "the request compares with 66000 values, one statement takes at most 65535",
      extensions: { code: "BAD_REQUEST" },
    },
  ]);
  expect(internalErrors).toEqual([]);
});
