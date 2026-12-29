import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

// Ported from schemaConstellations.test.ts and enumArrayWhere.test.ts (the
// Postgres parts), with round trips through the database.

const mood = pg.pgEnum("mood_array_native", ["sad", "ok", "happy"]);
const things = pg.pgTable("things", {
  id: pg.serial().primaryKey(),
  small: pg.smallint(),
  big: pg.bigint({ mode: "number" }),
  real: pg.real(),
  double: pg.doublePrecision(),
  price: pg.numeric({ precision: 10, scale: 2 }),
  flag: pg.boolean(),
  name: pg.varchar({ length: 256 }),
  code: pg.char({ length: 3 }),
  uid: pg.uuid(),
  doc: pg.json(),
  docb: pg.jsonb(),
  at: pg.timestamp(),
  atz: pg.timestamp({ withTimezone: true }),
  day: pg.date(),
  clock: pg.time(),
  span: pg.interval(),
  ip: pg.inet(),
  net: pg.cidr(),
  mac: pg.macaddr(),
  spot: pg.point(),
  tags: pg.text().array(),
  nums: pg.integer().array(),
  ids: pg.uuid().array(),
  stamps: pg.timestamp().array(),
  mood: mood(),
  moods: mood().array().notNull().default([]),
});

const relations = defineRelations({ things, mood }, () => ({ things: {} }));

const DDL = `
  create type mood_array_native as enum ('sad', 'ok', 'happy');
  create table things (
    id serial primary key, small smallint, big bigint, real real, double double precision,
    price numeric(10, 2), flag boolean, name varchar(256), code char(3), uid uuid, doc json, docb jsonb,
    at timestamp, atz timestamptz, day date, clock time, span interval, ip inet, net cidr, mac macaddr,
    spot point, tags text[], nums integer[], ids uuid[], stamps timestamp[], mood mood_array_native,
    moods mood_array_native[] not null default '{}'
  );
  insert into things (small, big, real, double, price, flag, name, code, uid, doc, docb, at, atz, day, clock,
    span, ip, net, mac, spot, tags, nums, ids, stamps, mood, moods)
  values (1, 9007199254740991, 1.5, 2.25, 12.34, true, 'first', 'abc', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11',
    '{"a": 1}', '{"b": [1, 2]}', '2024-05-01 10:00:00', '2024-05-01 10:00:00+02', '2024-05-01', '12:30:00',
    '1 day', '10.0.0.1', '10.0.0.0/8', '08:00:2b:01:02:03', '(1,2)', '{a,b}', '{1,2,3}',
    '{a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11}', '{"2024-05-01 10:00:00"}', 'happy', '{happy,ok}'),
  (2, 1, 0.5, 0.25, 0.5, false, 'second', 'xyz', null, null, '{"b": []}', '2023-01-01 00:00:00', null,
    '2023-12-31', null, null, null, null, null, null, '{c}', '{}', '{}', '{}', 'sad', '{sad}');
`;

async function instance() {
  const db = await makeDBForTest(DDL, relations);
  const r = await rumble({ db });
  r.abilities.things.allow("read");
  r.implementObject({ table: "things", refName: "Thing" });
  r.implementQuery({ table: "things" });
  return r;
}

const run = async (
  r: Awaited<ReturnType<typeof instance>>,
  query: string,
  variables?: Record<string, unknown>,
) => {
  const result: any = await r.execute({ query, variables }, {});
  expect(result.errors).toBeUndefined();
  return result.data;
};

describe("column types", () => {
  test("map to GraphQL types", async () => {
    const sdl = (await instance()).sdl();
    const type = sdl.match(/type Thing \{[^}]*\}/)![0];
    for (const [field, gql] of Object.entries({
      id: "ID!",
      small: "Int",
      big: "BigInt",
      real: "Float",
      double: "Float",
      price: "Decimal",
      flag: "Boolean",
      name: "String",
      code: "String",
      uid: "String",
      doc: "JSON",
      docb: "JSON",
      at: "DateTime",
      atz: "DateTime",
      day: "Date",
      clock: "String",
      span: "String",
      ip: "String",
      spot: "JSON",
      tags: "[String!]",
      nums: "[Int!]",
      stamps: "[DateTime!]",
      mood: "MoodArrayNativeEnum",
      moods: "[MoodArrayNativeEnum!]!",
    })) {
      expect(type).toContain(`${field}: ${gql}\n`);
    }

    expect(sdl).toContain("enum MoodArrayNativeEnum");
  });

  test("bigint filters take numbers and text, beyond what a number holds", async () => {
    const r = await instance();
    const ids = async (big: object) => {
      const data = await run(
        r,
        "query ($big: BigIntWhereInputArgument) { things(where: { big: $big }, orderBy: { id: asc }) { id } }",
        { big },
      );

      return data.things.map((t: { id: string }) => t.id);
    };

    expect(await ids({ eq: 1 })).toEqual(["2"]);
    expect(await ids({ eq: "9007199254740991" })).toEqual(["1"]);
    expect(await ids({ lt: String(2n ** 62n) })).toEqual(["1", "2"]);
    expect(await ids({ gt: 2n ** 62n })).toEqual([]);
  });

  test("where inputs follow the column types", async () => {
    const sdl = (await instance()).sdl();
    expect(sdl).toMatch(/big: BigIntWhereInputArgument/);
    expect(sdl).toMatch(/at: DateTimeWhereInputArgument/);
    expect(sdl).toMatch(/tags: StringArrayWhereInputArgument/);
    expect(sdl).toMatch(/nums: IntArrayWhereInputArgument/);

    const strings = sdl.match(
      /input StringArrayWhereInputArgument \{[^}]*\}/,
    )![0];

    expect(strings).toMatch(/eq: \[String!\]/);
    expect(strings).toMatch(/in: \[\[String!\]!\]/);
    expect(strings).toMatch(/arrayContains: \[String!\]/);

    const moods = sdl.match(
      /input MoodArrayNativeEnumArrayWhereInputArgument \{[^}]*\}/,
    )![0];

    expect(moods).toMatch(/eq: \[MoodArrayNativeEnum!\]\n/);
    expect(moods).toMatch(/notIn: \[\[MoodArrayNativeEnum!\]!\]/);
    expect(moods).toMatch(/arrayOverlaps: \[MoodArrayNativeEnum!\]/);
    expect(moods).toMatch(/arrayContained: \[MoodArrayNativeEnum!\]/);
  });

  test("order inputs list columns, not relations", async () => {
    const sdl = (await instance()).sdl();
    expect(sdl).toMatch(
      /input ThingOrderInputArgument \{[^}]*price: SortingParameter/,
    );
  });

  test("values read back", async () => {
    const data = await run(
      await instance(),
      `{ things(where: { id: { eq: 1 } }) { small big real double price flag name code uid doc docb at atz day clock span ip net mac spot tags nums ids stamps mood moods } }`,
    );

    expect(data.things[0]).toEqual({
      small: 1,
      big: 9007199254740991,
      real: 1.5,
      double: 2.25,
      price: "12.34",
      flag: true,
      name: "first",
      code: "abc",
      uid: "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11",
      doc: { a: 1 },
      docb: { b: [1, 2] },
      at: "2024-05-01T10:00:00.000Z",
      atz: "2024-05-01T08:00:00.000Z",
      day: "2024-05-01",
      clock: "12:30:00",
      span: "1 day",
      ip: "10.0.0.1",
      net: "10.0.0.0/8",
      mac: "08:00:2b:01:02:03",
      spot: { x: 1, y: 2 },
      tags: ["a", "b"],
      nums: [1, 2, 3],
      ids: ["a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"],
      stamps: ["2024-05-01T10:00:00.000Z"],
      mood: "happy",
      moods: ["happy", "ok"],
    });
  });

  const ids = async (where: string, variables?: Record<string, unknown>) =>
    (
      await run(
        await instance(),
        `{ things(where: ${where}, orderBy: { id: asc }) { id } }`,
        variables,
      )
    ).things.map((t: any) => Number(t.id)); // keys are ID: strings

  test("filters compare in the column's type", async () => {
    expect(await ids(`{ big: { gt: 100 } }`)).toEqual([1]);
    expect(await ids(`{ price: { lt: 1 } }`)).toEqual([2]);
    expect(await ids(`{ at: { gte: "2024-01-01T00:00:00Z" } }`)).toEqual([1]);
    expect(await ids(`{ day: { eq: "2023-12-31" } }`)).toEqual([2]);

    expect(
      await ids(`{ uid: { eq: "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11" } }`),
    ).toEqual([1]);

    expect(await ids(`{ mood: { in: [sad] } }`)).toEqual([2]);
    expect(await ids(`{ docb: { eq: { b: [] } } }`)).toEqual([2]);
    expect(await ids(`{ ip: { eq: "10.0.0.1" } }`)).toEqual([1]);
  });

  test("array filters", async () => {
    expect(await ids(`{ tags: { arrayContains: ["a"] } }`)).toEqual([1]);

    expect(await ids(`{ tags: { arrayOverlaps: ["b", "c"] } }`)).toEqual([
      1, 2,
    ]);

    expect(await ids(`{ tags: { arrayContained: ["a", "b", "z"] } }`)).toEqual([
      1,
    ]);

    expect(await ids(`{ tags: { eq: ["c"] } }`)).toEqual([2]);
    expect(await ids(`{ moods: { arrayContains: [ok] } }`)).toEqual([1]);
    expect(await ids(`{ moods: { in: [[sad], [ok]] } }`)).toEqual([2]);
    expect(await ids(`{ nums: { arrayContains: [2] } }`)).toEqual([1]);
  });
});
