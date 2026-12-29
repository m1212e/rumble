// Rows in resolvers have the values Drizzle's types promise, for every column
// type, and can be written, filtered by and returned as they are.
import { beforeAll, describe, expect, test } from "bun:test";
import { defineRelations, eq } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

const money = pg.customType<{ data: { cents: number }; driverData: string }>({
  dataType: () => "numeric(10, 2)",
  toDriver: ({ cents }) => (cents / 100).toFixed(2),
  fromDriver: (text) => ({ cents: Math.round(Number(text) * 100) }),
});

const settings = pg.customType<{
  data: Map<string, number>;
  driverData: unknown;
}>({
  dataType: () => "jsonb",
  toDriver: (map) => JSON.stringify(Object.fromEntries(map)),
  fromDriver: (json) => new Map(Object.entries(json as any)),
});

const moment = pg.customType<{ data: { ms: number }; driverData: string }>({
  dataType: () => "timestamp",
  toDriver: ({ ms }) => new Date(ms).toISOString(),
  // as postgres writes it
  fromDriver: (text) => ({ ms: Date.parse(`${text.replace(" ", "T")}Z`) }),
});

const ticket = pg.customType<{ data: string; driverData: number }>({
  dataType: () => "integer",
  toDriver: (text) => Number(text.slice(1)),
  fromDriver: (number) => `#${number}`,
});

const mood = pg.pgEnum("mood", ["sad", "ok"]);
const at = new Date("2024-05-01T10:00:00.123Z");

/**
 * By column: how it is declared, its SQL type and a value.
 */
const COLUMNS = {
  small: [pg.smallint(), "smallint", 3],
  int: [pg.integer(), "integer", 4],
  big: [pg.bigint({ mode: "bigint" }), "bigint", 9007199254740993n],
  bigNumber: [pg.bigint({ mode: "number" }), "bigint", 5],
  bigText: [pg.bigint({ mode: "string" }), "bigint", "9007199254740993"],
  counter: [pg.bigserial({ mode: "bigint" }), "bigserial", 7n],
  real: [pg.real(), "real", 0.1],
  double: [pg.doublePrecision(), "double precision", 2.25],
  endless: [pg.doublePrecision(), "double precision", Infinity],
  noNumber: [pg.doublePrecision(), "double precision", NaN],
  price: [pg.numeric(), "numeric", "1.50"],
  priceNumber: [pg.numeric({ mode: "number" }), "numeric", 1.5],
  priceBig: [pg.numeric({ mode: "bigint" }), "numeric", 12345678901234567890n],
  flag: [pg.boolean(), "boolean", true],
  text: [pg.text(), "text", 'a\'b "c" ö\n'],
  char: [pg.char({ length: 3 }), "char(3)", "ab "],
  uid: [pg.uuid(), "uuid", "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"],
  json: [pg.json(), "json", { b: 1, a: [null, "x"] }],
  jsonb: [pg.jsonb(), "jsonb", { a: 1 }],
  jsonText: [pg.jsonb(), "jsonb", "text"],
  at: [pg.timestamp(), "timestamp", at],
  atZone: [pg.timestamp({ withTimezone: true }), "timestamptz", at],
  atText: [
    pg.timestamp({ mode: "string" }),
    "timestamp",
    "2024-05-01 10:00:00.123456",
  ],
  atZoneText: [
    pg.timestamp({ mode: "string", withTimezone: true, precision: 3 }),
    "timestamptz(3)",
    "2024-05-01 10:00:00.5+00",
  ],
  day: [pg.date(), "date", "2024-05-01"],
  dayDate: [pg.date({ mode: "date" }), "date", new Date("2024-05-01")],
  time: [pg.time(), "time", "12:30:00"],
  interval: [pg.interval(), "interval", "1 day"],
  ip: [pg.inet(), "inet", "10.0.0.1"],
  bytes: [pg.bytea(), "bytea", Buffer.from([1, 255])],
  point: [pg.point(), "point", [1, 2]],
  pointXy: [pg.point({ mode: "xy" }), "point", { x: 1, y: 2 }],
  line: [pg.line(), "line", [1, 2, 3]],
  lineAbc: [pg.line({ mode: "abc" }), "line", { a: 1, b: 2, c: 3 }],
  mood: [mood(), "mood", "ok"],
  bits: [pg.bit({ dimensions: 3 }), "bit(3)", "101"],
  money: [money(), "numeric(10, 2)", { cents: 150 }],
  settings: [settings(), "jsonb", new Map([["a", 1]])],
  moment: [moment(), "timestamp", { ms: +at }],
  ticket: [ticket(), "integer", "#5"],
  ints: [pg.integer().array(), "integer[]", [1, 2]],
  bigs: [pg.bigint({ mode: "bigint" }).array(), "bigint[]", [2n ** 60n + 1n]],
  prices: [pg.numeric().array(), "numeric[]", ["1.50"]],
  ats: [pg.timestamp().array(), "timestamp[]", [at]],
  days: [pg.date({ mode: "date" }).array(), "date[]", [new Date("2024-05-01")]],
  texts: [pg.text().array(), "text[]", ["a", "b,c", 'q"']],
  jsons: [pg.jsonb().array(), "jsonb[]", [{ a: 1 }]],
  moods: [mood().array(), "mood[]", ["ok"]],
  points: [pg.point().array(), "point[]", [[1, 2]]],
} satisfies Record<string, [pg.AnyPgColumnBuilder, string, unknown]>;

/**
 * Postgres can't compare these types.
 */
const NOT_COMPARABLE = ["json", "point", "pointXy", "points"];

const names = Object.keys(COLUMNS) as (keyof typeof COLUMNS)[];
const values: any = Object.fromEntries(names.map((n) => [n, COLUMNS[n][2]]));

const things: any = pg.pgTable("things", {
  id: pg.integer().primaryKey(),
  parentId: pg.integer(),
  ...Object.fromEntries(names.map((n) => [n, COLUMNS[n][0]])),
} as any);

const relations: any = defineRelations({ things }, (r: any) => ({
  things: {
    children: r.many.things({ from: r.things.id, to: r.things.parentId }),
  },
}));

const DDL = `
  create type mood as enum ('sad', 'ok');
  create table things (id integer primary key, "parentId" integer,
    ${names.map((n) => `"${n}" ${COLUMNS[n][1]}`).join(", ")});
  alter table things alter column counter drop not null;
`;

let db: any;
let seen: { parent: any[]; entities: any[] };
let run: (body: (guarded: any) => Promise<void>) => Promise<void>;
let r: any;

const stored = async (id: number) =>
  (await db.select().from(things).where(eq(things.id, id)))[0];

beforeAll(async () => {
  db = await makeDBForTest(DDL, relations);
  seen = { parent: [], entities: [] };
  r = await rumble({ db });
  r.abilities.things.allow(["read", "create", "update", "delete"]);
  r.abilities.things.filter("read").by(({ entities }: any) => {
    seen.entities.push(...entities);
    return entities;
  });

  r.implementObject({
    table: "things",
    fields: (t: any) => ({
      seen: t.field({
        type: "Boolean",
        resolve: ({ parent }: any) => seen.parent.push(parent) > 0,
      }),
    }),
  });

  r.implementQuery({ table: "things" });

  let body: (guarded: any) => Promise<void>;
  r.queryField("run", {
    type: "Boolean",
    resolve: async ({ guarded }: any) => {
      await body(guarded);
      return true;
    },
  });

  run = async (fn) => {
    let failed: unknown;
    body = (guarded) =>
      fn(guarded).catch((e) => {
        failed = e;
      });

    expect((await r.execute({ query: "{ run }" }, {})).errors).toBeUndefined();
    if (failed) {
      throw failed;
    }
  };

  await db.insert(things).values([
    { id: 1, ...values },
    { id: 2, parentId: 1, ...values },
    { id: 3, counter: null },
  ]);
});

describe("rows in resolvers", () => {
  test("drizzle reads what the columns hold", async () => {
    // so the other tests compare with the right values
    expect(await stored(1)).toEqual({ id: 1, parentId: null, ...values });
  });

  test("`guarded` reads the same as drizzle", () =>
    run(async (guarded) => {
      const row = await guarded.things.findFirst({ where: { id: 1 } });
      expect(row).toStrictEqual(await stored(1));
      expect(Object.keys(row)).toEqual(Object.keys(await stored(1)));
      expect(Object.keys(row.json)).toEqual(["b", "a"]);
      expect(Buffer.isBuffer(row.bytes)).toBe(true);

      const empty = await guarded.things.findFirst({ where: { id: 3 } });
      expect(empty).toStrictEqual(await stored(3));
    }));

  test("`parent` and `entities` do too, also in relations", async () => {
    seen.parent = [];
    seen.entities = [];

    const { errors } = await r.execute(
      { query: "{ things(where: { id: { eq: 1 } }) { children { seen } } }" },
      {},
    );

    expect(errors).toBeUndefined();
    expect(seen.parent).toStrictEqual([await stored(2)]);
    expect(seen.entities).toContainEqual(await stored(1));
    expect(seen.entities).toContainEqual(await stored(2));
  });

  test("a row can be inserted and set again as it was read", () =>
    run(async (guarded) => {
      const row = await guarded.things.findFirst({ where: { id: 1 } });
      const added = await guarded.things.insert({ ...row, id: 10 });
      expect(added).toStrictEqual({ ...(await stored(1)), id: 10 });
      expect(await stored(10)).toStrictEqual(added);

      const { id: _, ...set } = row;
      await guarded.things.insert({ id: 11 });
      const [changed] = await guarded.things.update({ where: { id: 11 }, set });
      expect(changed).toStrictEqual({ ...(await stored(1)), id: 11 });

      const deleted = await guarded.things.delete({
        where: { id: { in: [10, 11] } },
      });

      expect(deleted).toStrictEqual([added, changed]);
    }));

  test.each(names.filter((n) => !NOT_COMPARABLE.includes(n)))(
    "`%s` can be filtered by the value it is read as",
    (name) =>
      run(async (guarded) => {
        const { [name]: value } = await stored(1);
        const where = (p: any) => p[name].eq(value);
        expect(await guarded.things.count({ where })).toBe(2);
        expect(
          await guarded.things.count({ where: { [name]: { in: [value] } } }),
        ).toBe(2);
      }),
  );
});

describe("the API", () => {
  test("keeps its own form of the values", async () => {
    const { data } = await r.execute(
      {
        query:
          "{ thing(id: 1) { id big price real at atText atZoneText dayDate } }",
      },
      {},
    );

    expect(data.thing).toEqual({
      id: "1",
      // as a number, it would be 9007199254740992 once parsed
      big: "9007199254740993",
      price: "1.50",
      real: 0.1,
      at: "2024-05-01T10:00:00.123Z",
      atText: "2024-05-01T10:00:00.123Z",
      atZoneText: "2024-05-01T10:00:00.500Z",
      dayDate: "2024-05-01",
    });
  });

  test("takes the values of rows as results", async () => {
    const own: any = await rumble({ db });
    own.abilities.things.allow("read");
    const Summary = own.objectType("Summary", {
      fields: { at: "DateTime", day: "Date", bigs: ["BigInt"] },
    });

    own.implementObject({
      table: "things",
      fields: (t: any) => ({
        key: t.field({ type: "ID", resolve: ({ parent }: any) => parent.id }),
        summary: t.field({
          type: Summary,
          resolve: ({ parent: p }: any) => ({
            at: p.at,
            day: p.dayDate,
            bigs: [p.counter],
          }),
        }),
      }),
    });

    own.implementQuery({ table: "things" });

    const { data, errors }: any = await own.execute(
      { query: "{ thing(id: 1) { key summary { at day bigs } } }" },
      {},
    );

    expect(errors).toBeUndefined();
    expect(data.thing).toEqual({
      key: "1",
      summary: {
        at: "2024-05-01T10:00:00.123Z",
        day: "2024-05-01",
        bigs: [7],
      },
    });
  });
});

test("custom types work as primary key and default", async () => {
  const prefixed = pg.customType<{ data: string; driverData: number }>({
    dataType: () => "integer",
    toDriver: (id) => Number(id.slice(4)),
    fromDriver: (id) => `usr_${id}`,
  });

  const users = pg.pgTable("users", {
    id: prefixed().primaryKey(),
    credit: money().$defaultFn(() => ({ cents: 250 })),
    seenAt: pg.timestamp().$onUpdate(() => at),
  });

  const db = await makeDBForTest(
    `create table users (id integer primary key, credit numeric(10, 2), "seenAt" timestamp);`,
    defineRelations({ users }, () => ({ users: {} })),
  );

  const own: any = await rumble({ db });

  own.abilities.users.allow(["read", "create", "update"]);
  const User = own.implementObject({ table: "users" });
  own.implementQuery({ table: "users" });
  own.queryField("add", {
    type: User,
    args: { id: "Int" },
    resolve: async ({ guarded, args }: any) => {
      const user = await guarded.users.insert({ id: `usr_${args.id}` });
      expect(user).toEqual({
        id: `usr_${args.id}`,
        credit: { cents: 250 },
        seenAt: at,
      });

      return user;
    },
  });

  own.queryField("byKey", { type: [User], resolve: () => ["usr_7"] });

  const added = await own.execute({ query: "{ add(id: 7) { credit } }" }, {});
  expect(added).toEqual({ data: { add: { credit: "2.50" } } });
  expect(await own.execute({ query: "{ byKey { credit } }" }, {})).toEqual({
    data: { byKey: [{ credit: "2.50" }] },
  });

  // `updated` takes the keys as rows have them
  const events = own.subscribe(
    { query: "subscription { users { credit } }" },
    {},
  );

  expect((await events.next()).value.data.users).toHaveLength(1);
  const next = events.next();
  await db.update(users).set({ credit: { cents: 5 } });
  own.updated("users", ["usr_7"]);
  expect((await next).value.data.users).toEqual([{ credit: "0.05" }]);
  await events.return?.(undefined);
});
