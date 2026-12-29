// Clients see times in milliseconds while Postgres keeps microseconds: their
// filters and keys find what they saw.

import { beforeAll, describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { until } from "./until";

const events = pg.pgTable("events", {
  id: pg.integer().primaryKey(),
  at: pg.timestamp(),
  atZone: pg.timestamp({ withTimezone: true }),
  short: pg.timestamp({ precision: 3 }),
});

const logs = pg.pgTable(
  "logs",
  {
    host: pg.text(),
    at: pg.timestamp({ withTimezone: true }),
    text: pg.text(),
  },
  (t) => [pg.primaryKey({ columns: [t.host, t.at] })],
);

const TIMES = [
  "2024-03-01 12:30:00.122999",
  "2024-03-01 12:30:00.123",
  "2024-03-01 12:30:00.123456",
  "2024-03-01 12:30:00.123999",
  "2024-03-01 12:30:00.124",
];

const SEEN = "2024-03-01T12:30:00.123Z";

async function setup() {
  const rows = TIMES.map((at, i) => `(${i + 1}, '${at}', '${at}+00', '${at}')`);

  const db = await makeDBForTest(
    `create table events (id integer primary key, at timestamp,
       "atZone" timestamptz, short timestamp(3));
     insert into events values ${rows.join(", ")},
       (6, null, null, null), (7, 'infinity', 'infinity', 'infinity');
     create table logs (host text, at timestamptz, text text, primary key (host, at));
     insert into logs values
       ('a', '2024-03-01 12:30:00.123456+00', 'found'),
       ('b', '2024-03-01 12:30:00.123456+00', 'one'),
       ('b', '2024-03-01 12:30:00.123457+00', 'two');`,
    defineRelations({ events, logs }, () => ({})),
  );

  const r = await rumble({ db });
  r.abilities.events.allow("read");
  r.abilities.logs.allow(["read", "update"]);
  r.implementObject({ table: "events" });
  r.implementQuery({ table: "events" });
  r.implementObject({ table: "logs" });
  r.implementQuery({ table: "logs" });
  return { r, db, statements: db.statements };
}

let world: Awaited<ReturnType<typeof setup>>;
beforeAll(async () => {
  world = await setup();
});

const run = (query: string, variables?: Record<string, unknown>) =>
  world.r.execute({ query, variables }, {}) as Promise<any>;

async function find(where: Record<string, unknown>) {
  const { data, errors } = await run(
    `query ($where: EventWhereInputArgument) {
      events(where: $where, orderBy: { id: asc }) { id }
    }`,
    { where },
  );

  expect(errors).toBeUndefined();
  return data.events.map((event: any) => Number(event.id));
}

describe.each(["at", "atZone"])("a filter of `%s`", (column) => {
  test("compares by the millisecond", async () => {
    for (const [operator, value, ids] of [
      ["eq", SEEN, [2, 3, 4]],
      ["ne", SEEN, [1, 5, 7]],
      ["in", [SEEN, "2024-03-01T12:30:00.124Z"], [2, 3, 4, 5]],
      ["in", [], []],
      ["notIn", [SEEN, "2024-03-01T12:30:00.124Z"], [1, 7]],
      ["notIn", [], [1, 2, 3, 4, 5, 6, 7]],
      ["gt", SEEN, [5, 7]],
      ["gte", SEEN, [2, 3, 4, 5, 7]],
      ["lt", SEEN, [1]],
      ["lte", SEEN, [1, 2, 3, 4]],
      ["eq", "2024-03-01T14:30:00.123+02:00", [2, 3, 4]],
      ["eq", "infinity", [7]],
      ["lt", "infinity", [1, 2, 3, 4, 5]],
    ] as const) {
      expect({
        operator,
        value,
        ids: await find({ [column]: { [operator]: value } }),
      }).toEqual({ operator, value, ids: ids as any });
    }
  });

  test("compares a time with microseconds exactly", async () => {
    const at = "2024-03-01T12:30:00.123456Z";
    expect(await find({ [column]: { eq: at } })).toEqual([3]);
    expect(await find({ [column]: { gt: at } })).toEqual([4, 5, 7]);
    expect(await find({ [column]: { in: [at, "infinity"] } })).toEqual([3, 7]);
  });

  test("NOT finds the others", async () => {
    expect(await find({ [column]: { NOT: { eq: SEEN } } })).toEqual([1, 5, 7]);
    expect(await find({ NOT: { [column]: { ne: SEEN } } })).toEqual([2, 3, 4]);
  });
});

test("every time a client reads finds its row, and `gt` the rows after it", async () => {
  const { data } = await run("{ events { id at atZone } }");
  for (const { id, at, atZone } of data.events.filter((e: any) => e.at)) {
    expect(await find({ at: { eq: at } })).toContain(Number(id));
    expect(await find({ at: { gt: at } })).not.toContain(Number(id));
    expect(await find({ atZone: { eq: atZone } })).toContain(Number(id));
  }
});

test("a column that ends at the millisecond is compared as it is", async () => {
  world.statements.length = 0;
  expect(await find({ short: { eq: SEEN } })).toEqual([1, 2, 3]);
  expect(world.statements.at(-1)).not.toMatch(/"short"[^,]*(>=|<)/);

  await find({ at: { eq: SEEN } });
  expect(world.statements.at(-1)).toMatch(/"at"[^,]*>=/);
});

describe("a key with a time", () => {
  const log = (host: string, at: string) =>
    run(
      `query ($host: ID!, $at: DateTime!) { log(host: $host, at: $at) { text } }`,
      { host, at },
    );

  test("finds the row a client saw", async () => {
    expect((await log("a", SEEN)).data).toEqual({ log: { text: "found" } });
    expect((await log("a", "2024-03-01T12:30:00.124Z")).errors[0].message).toBe(
      "log not found",
    );
  });

  test("is refused when it fits several", async () => {
    expect((await log("b", SEEN)).errors[0]).toMatchObject({
      message:
        "several rows have this key: their times differ by less than a millisecond",
      extensions: { code: "BAD_REQUEST" },
    });

    expect((await log("b", "2024-03-01T12:30:00.123457Z")).data).toEqual({
      log: { text: "two" },
    });
  });

  test("is watched by a subscription", async () => {
    const results: any[] = [];
    const stream = world.r.subscribe(
      { query: `subscription { log(host: "a", at: "${SEEN}") { text } }` },
      {},
    );

    const reading = (async () => {
      for await (const result of stream as AsyncIterable<any>) {
        results.push(result.data?.log.text);
      }
    })();

    await until(() => results.length === 1);
    await world.db.$client.query(
      `update logs set text = 'changed' where host = 'a'`,
    );

    world.r.changed("logs");
    await until(() => results.length === 2);
    expect(results).toEqual(["found", "changed"]);
    await stream.return?.();
    await reading;
  });
});
