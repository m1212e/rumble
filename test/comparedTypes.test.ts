// Comparisons of columns Postgres has no operator for, or that a client can
// send a wrong value for.
import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { insideResolver } from "./insideResolver";

const things = pg.pgTable("things", {
  id: pg.integer().primaryKey(),
  data: pg.json(),
  tags: pg.text().array(),
  uid: pg.uuid(),
  day: pg.date(),
  at: pg.timestamp({ mode: "string" }),
  small: pg.smallint(),
});

const uid = "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11";

describe("comparisons", async () => {
  const db = await makeDBForTest(
    `create table things (id integer primary key, data json, tags text[], uid uuid, day date, at timestamp, small smallint);
     insert into things values
       (1, '{"b": 1, "a": 2}', '{a,b}', '${uid}', '0044-03-15 BC', '2024-01-01 10:00:00', 1),
       (2, '[3]', '{a,c}', null, '12024-01-01', '12024-01-01 10:00:00', 2),
       (3, '2', '{}', null, '2024-01-01', null, 3);`,
    defineRelations({ things }, () => ({})),
  );

  const errors: string[] = [];
  const r: any = await rumble({
    db,
    rest: true,
    onError: (error: unknown) => errors.push(String(error)),
  } as any);
  r.abilities.things.allow("read");
  r.implementObject({ table: "things" });
  r.implementQuery({ table: "things" });
  const resolver = insideResolver(r);

  const type = r.sdl().match(/things\(where: (\w+)/)[1];

  const ask = (where: unknown) =>
    r.execute(
      {
        query: `query ($where: ${type}) { things(where: $where, orderBy: { id: asc }) { id } }`,
        variables: { where },
      },
      {},
    );

  const matches: [string, unknown, number[]][] = [
    ["json equal to a document", { data: { eq: { a: 2, b: 1 } } }, [1]],
    ["json other than a document", { data: { ne: 2 } }, [1, 2]],
    ["json in a list", { data: { in: [[3], 2] } }, [2, 3]],
    ["json in a list of one", { data: { in: [2] } }, [3]],
    ["json not in a list", { data: { notIn: [[3], 2] } }, [1]],
    ["a list in lists", { tags: { in: [["a", "b"], []] } }, [1, 3]],
    ["a list not in lists", { tags: { notIn: [["a"], []] } }, [1, 2]],
  ];

  for (const [name, where, ids] of matches) {
    test(`${name}, for a client and in a resolver`, async () => {
      const { data, errors } = await ask(where);
      expect(errors).toBeUndefined();
      expect(data.things.map((thing: any) => Number(thing.id))).toEqual(ids);

      const found = await resolver<any[]>((guarded) =>
        guarded.things.findMany({ where }),
      );
      expect(found.map((thing: any) => thing.id).sort()).toEqual(ids);
    });
  }

  test("a single value for a list column is a list of one", async () => {
    const { data, errors } = await ask({ tags: { arrayContains: "a" } });
    expect(errors).toBeUndefined();
    expect(data.things).toHaveLength(2);
  });

  test("json columns have an order", async () => {
    const { data, errors } = await r.execute(
      { query: "{ things(orderBy: { data: asc }) { id } }" },
      {},
    );
    expect(errors).toBeUndefined();
    // numbers, then arrays, then objects
    expect(data.things.map((thing: any) => Number(thing.id))).toEqual([
      3, 2, 1,
    ]);
  });

  test("years with a sign, as JavaScript writes them", async () => {
    for (const [where, id] of [
      [{ day: { eq: "-000043-03-15" } }, 1],
      [{ day: { eq: "+012024-01-01" } }, 2],
      [{ at: { eq: "+012024-01-01T10:00:00.000Z" } }, 2],
    ] as const) {
      const { data, errors } = await ask(where);
      expect(errors).toBeUndefined();
      expect(data.things.map((thing: any) => Number(thing.id))).toEqual([id]);
    }
  });

  const wrong: [string, unknown][] = [
    ["a word before BC", { day: { eq: "foo BC" } }],
    ["a long year without a day", { day: { eq: "99999-foo" } }],
    ["only digits", { day: { eq: "12345" } }],
    ["a day the year doesn't have", { day: { eq: "12025-02-29" } }],
    ["a time beyond the last", { at: { eq: "294277-01-01T00:00:00" } }],
    ["a uuid with a letter too many", { uid: { eq: `${uid}a` } }],
    ["a uuid that is none, in a list", { uid: { in: [uid, "x"] } }],
    ["a number too large for the column", { small: { eq: 40_000 } }],
  ];

  for (const [name, where] of wrong) {
    test(`${name} is the client's mistake`, async () => {
      errors.length = 0;
      const answer = await ask(where);
      expect(answer.errors).toHaveLength(1);
      expect(answer.errors[0].message).not.toContain("syntax");
      expect(errors).toEqual([]);

      const query = new URLSearchParams({ where: JSON.stringify(where) });
      const rest = await r.handle(
        new Request(`http://localhost/api/things?${query}`),
      );
      expect(rest.status).toBe(400);
    });
  }

  test("uuids are read in every form Postgres knows", async () => {
    for (const form of [
      uid.toUpperCase(),
      uid.replaceAll("-", ""),
      `{${uid}}`,
    ]) {
      const { data, errors } = await ask({ uid: { eq: form } });
      expect(errors).toBeUndefined();
      expect(data.things).toHaveLength(1);
    }
  });
});

test("tables and columns with a quote in their name are written", async () => {
  const odd = pg.pgTable('a"b', {
    id: pg.integer().primaryKey(),
    note: pg.text('no"te'),
  });

  const db = await makeDBForTest(
    `create table "a""b" (id integer primary key, "no""te" text);
     insert into "a""b" values (1, 'x');`,
    defineRelations({ odd }, () => ({})),
  );

  const r: any = await rumble({ db });
  r.abilities.odd.allow(["read", "create", "update", "delete"]);
  r.implementObject({ table: "odd" });
  const resolver = insideResolver(r);
  const written = await resolver(async (guarded) => [
    await guarded.odd.insert({ id: 2, note: "y" }),
    await guarded.odd.updateOne({ where: { id: 1 }, set: { note: "z" } }),
    await guarded.odd.delete({ where: { id: 2 } }),
    await guarded.odd.findMany({}),
  ]);

  expect(written).toEqual([
    { id: 2, note: "y" },
    { id: 1, note: "z" },
    [{ id: 2, note: "y" }],
    [{ id: 1, note: "z" }],
  ]);
});
