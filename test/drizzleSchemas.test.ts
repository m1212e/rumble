// Schemas Drizzle takes that are easy to get wrong: names every object has,
// columns with swapped names, generated values, several relations between the
// same tables, keys of every type, and names that collide.
import { describe, expect, test } from "bun:test";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { count, defineRelations, sql } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { answeredByGraphqlJs } from "./graphqlJs";
import { insideResolver } from "./insideResolver";
import { isolated } from "./isolated";

const id = () => pg.integer().primaryKey();

/**
 * An API over `tables` whose rows everybody may read, create and change.
 */
async function open(db: any, tables: string[]) {
  const r: any = await rumble({ db });
  for (const table of tables) {
    r.abilities[table].allow(["read", "create", "update"]);
    r.implementObject({ table });
    r.implementQuery({ table });
  }

  return r;
}

describe("names", () => {
  test("columns, tables and relations named like members of every object", async () => {
    const names = [
      "constructor",
      "toString",
      "valueOf",
      "hasOwnProperty",
      "toJSON",
      "then",
      "length",
      "name",
    ];

    const columns = `id integer primary key, "isPrototypeOf" integer,
      ${names.map((name) => `"${name}" text`).join(", ")}`;

    const tables: any = Object.fromEntries(
      ["constructor", "valueOf"].map((table) => [
        table,
        pg.pgTable(table, {
          id: id(),
          isPrototypeOf: pg.integer(),
          ...Object.fromEntries(names.map((name) => [name, pg.text()])),
        } as any),
      ]),
    );

    const db: any = await makeDBForTest(
      `create table "constructor" (${columns}); create table "valueOf" (${columns});`,
      defineRelations(tables, (r: any) => ({
        constructor: {
          propertyIsEnumerable: r.one.valueOf({
            from: r.constructor.isPrototypeOf,
            to: r.valueOf.id,
          }),
        },
      })) as any,
    );

    const texts = (row: string) =>
      Object.fromEntries(names.map((name) => [name, `${name} of ${row}`]));

    const r = await open(db, ["constructor", "valueOf"]);
    const inResolver = insideResolver(r);
    await inResolver(async (guarded) => {
      await guarded.valueOf.insert({ id: 7, ...texts("seven") });
      await guarded.constructor.insert([
        { id: 1, isPrototypeOf: 7, ...texts("one") },
        { id: 2, ...texts("two") },
      ]);

      await guarded.constructor.updateOne({
        where: {
          constructor: "constructor of two",
          toString: "toString of two",
        },
        set: texts("three"),
      });
    });

    expect(await db.select().from(tables.constructor).orderBy(sql`id`)).toEqual(
      [
        { id: 1, isPrototypeOf: 7, ...texts("one") },
        { id: 2, isPrototypeOf: null, ...texts("three") },
      ],
    );

    const fields = `id ${names.join(" ")}`;
    const { data, errors } = await r.execute(
      {
        query: `{
          constructors(
            where: { valueOf: { like: "valueOf%" }, propertyIsEnumerable: { then: { eq: "then of seven" } } }
            orderBy: { toString: asc }
          ) { ${fields} propertyIsEnumerable { ${fields} } }
        }`,
      },
      {},
    );

    expect(errors).toBeUndefined();
    expect(data.constructors).toEqual([
      {
        id: "1",
        ...texts("one"),
        propertyIsEnumerable: { id: "7", ...texts("seven") },
      },
    ]);
  });

  test("columns whose names in the database are swapped", async () => {
    const swaps = pg.pgTable("swaps", {
      id: pg.integer("parent_id").primaryKey(),
      parentId: pg.integer("id"),
      a: pg.text("b"),
      b: pg.text("a"),
    });

    const db = await makeDBForTest(
      "create table swaps (parent_id integer primary key, id integer, a text, b text)",
      defineRelations({ swaps }, (r) => ({
        swaps: {
          parent: r.one.swaps({ from: r.swaps.parentId, to: r.swaps.id }),
        },
      })),
    );

    const r = await open(db, ["swaps"]);
    const inResolver = insideResolver(r);
    const rows = await inResolver(async (guarded) => {
      await guarded.swaps.insert([
        { id: 1, a: "a1", b: "b1" },
        { id: 2, parentId: 1, a: "a2", b: "b2" },
      ]);

      await guarded.swaps.update({ where: { a: "a2" }, set: { a: "new" } });
      return guarded.swaps.findMany({ where: { b: "b2" } });
    });

    expect(rows).toEqual([{ id: 2, parentId: 1, a: "new", b: "b2" }]);

    const stored: any = await db.execute(
      sql`select parent_id, id, a, b from swaps order by parent_id`,
    );

    expect(stored.rows).toEqual([
      { parent_id: 1, id: null, a: "b1", b: "a1" },
      { parent_id: 2, id: 1, a: "b2", b: "new" },
    ]);

    const { data, errors } = await r.execute(
      {
        query: `{ swaps(where: { parent: { a: { eq: "a1" } } }) { id a b parent { id a b } } }`,
      },
      {},
    );

    expect(errors).toBeUndefined();
    expect(data.swaps).toEqual([
      { id: "2", a: "new", b: "b2", parent: { id: "1", a: "a1", b: "b1" } },
    ]);
  });

  test("Drizzle's snake case tables", async () => {
    const userThings = pg.snakeCase.table("user_things", {
      id: id(),
      firstName: pg.text(),
    });

    const db = await makeDBForTest(
      `create table user_things (id integer primary key, first_name text);
       insert into user_things values (1, 'Ada');`,
      defineRelations({ userThings }, () => ({})),
    );

    const r = await open(db, ["userThings"]);
    expect(
      await r.execute(
        {
          query: `{ userThings(where: { firstName: { eq: "Ada" } }) { firstName } }`,
        },
        {},
      ),
    ).toEqual({ data: { userThings: [{ firstName: "Ada" }] } });
  });

  // Both types are called `Post`: one of them replaces the other, and rows of
  // the first table come with nulls.
  test.failing("two tables whose types have one name are refused or both read", async () => {
    const post = pg.pgTable("post", {
      id: id(),
      text: pg.text(),
      title: pg.text(),
    });

    const posts = pg.pgTable("posts", { id: id(), title: pg.text() });
    const db = await makeDBForTest(
      `create table post (id integer primary key, text text, title text);
       create table posts (id integer primary key, title text);
       insert into post values (1, 'text', 'one'); insert into posts values (2, 'two');`,
      defineRelations({ post, posts }, () => ({})),
    );

    const r: any = await rumble({ db });
    const answer = await Promise.resolve()
      .then(() => {
        for (const table of ["post", "posts"]) {
          r.abilities[table].allow("read");
          r.implementObject({ table });
          r.implementQuery({
            table,
            listName: `${table}List`,
            singleName: `${table}One`,
          });
        }

        return r.execute(
          { query: "{ postList { id title } postsList { id title } }" },
          {},
        );
      })
      .catch((error: Error) => error.message);

    if (typeof answer === "string") {
      expect(answer).toContain("Post");
    } else {
      expect(answer).toEqual({
        data: {
          postList: [{ id: "1", title: "one" }],
          postsList: [{ id: "2", title: "two" }],
        },
      });
    }
  });

  // The type of the table is `Query`, which the root type takes: every field
  // of its rows is unknown.
  test.failing("a table called queries is refused or read", async () => {
    const queries = pg.pgTable("queries", { id: id(), text: pg.text() });
    const db = await makeDBForTest(
      `create table queries (id integer primary key, text text);
       insert into queries values (1, 'select');`,
      defineRelations({ queries }, () => ({})),
    );

    const answer = await open(db, ["queries"])
      .then((r) => r.execute({ query: "{ queries { id text } }" }, {}))
      .catch((error: Error) => error.message);

    if (typeof answer === "string") {
      expect(answer).toContain("Query");
    } else {
      expect(answer).toEqual({
        data: { queries: [{ id: "1", text: "select" }] },
      });
    }
  });

  // The values go into the schema as they are, which is no valid SDL, and
  // `clientCreator` fails with a syntax error.
  test.failing("enum values that are no GraphQL names", async () => {
    const state = pg.pgEnum("state", ["in-progress", "done"]);
    const tasks = pg.pgTable("tasks", { id: id(), state: state() });
    const db = await makeDBForTest(
      `create type state as enum ('in-progress', 'done');
       create table tasks (id integer primary key, state state);
       insert into tasks values (1, 'done');`,
      defineRelations({ tasks }, () => ({})),
    );

    const r = await open(db, ["tasks"]);
    const query = "{ tasks { state } }";
    const { data } = await r.execute({ query }, {});
    expect(data).toEqual({ tasks: [{ state: "done" }] });

    const outputPath = await mkdtemp(join(tmpdir(), "rumble-client-"));
    try {
      expect(answeredByGraphqlJs(r.sdl(), query, data)).toEqual({ data });
      await r.clientCreator({ outputPath, apiUrl: "http://localhost" });
    } finally {
      await rm(outputPath, { recursive: true });
    }
  });
});

describe("schemas that crash the engine", () => {
  /**
   * What rumble does with a schema of the fixture: the rows, or a refusal that
   * says which name is the problem. The engine keeps working in both cases.
   */
  const expectRowsOrRefusal = async (
    schema: string,
    data: unknown,
    name: string,
  ) => {
    const { answer, error, after } = await isolated("oddSchemas", [schema]);

    if (error) {
      expect(error).toContain(name);
    } else {
      expect(answer).toEqual({ data });
    }

    expect(after).toEqual({ answer: { data: { plains: [] } } });
  };

  // `rumble()` panics: Drizzle's columns of such a key don't say `notNull`.
  test.failing("a key declared on the table, over columns without notNull", async () => {
    const { answer, error, drizzle } = await isolated("oddSchemas", [
      "keyOfTwoColumns",
    ]);

    expect(error ?? answer).toEqual({ data: drizzle });
  });

  // The first request panics: "Field `posts` already exists".
  test.failing("tables whose queries have one name", () =>
    expectRowsOrRefusal("pluralNames", { posts: [] }, "posts"));

  // The first request panics: "Field `AND` already exists".
  test.failing("a column called AND", () =>
    expectRowsOrRefusal(
      "columnNamedLikeAnOperator",
      { gates: [{ id: "1", AND: "and" }] },
      "`AND`",
    ));

  // `rumble()` panics: "handle mapping many models to one table".
  test.failing("two objects of Drizzle for one table", () =>
    expectRowsOrRefusal(
      "twoObjectsOfOneTable",
      { users: [{ id: "1", email: "a@b.de" }], people: [{ id: "1" }] },
      "users",
    ));
});

describe("views", () => {
  const items = pg.pgTable("items", { id: id(), kind: pg.text() });
  const ddl = `
    create table items (id integer primary key, kind text);
    insert into items values (1, 'a'), (2, 'a');
    create view kinds as select kind, count(*) as amount from items group by kind;`;

  const read = async (db: any) =>
    (await open(db, ["items"])).execute({ query: "{ items { id } }" }, {});

  const data = { items: [{ id: "1" }, { id: "2" }] };

  test("a view with plain columns stays out of the way", async () => {
    const kinds = pg
      .pgView("kinds", { kind: pg.text(), amount: pg.integer() })
      .existing();

    const db = await makeDBForTest(
      ddl,
      defineRelations({ items, kinds }, () => ({})),
    );

    expect(await read(db)).toEqual({ data });
  });

  // `rumble()` throws "undefined is not an object".
  test.failing("a view with a computed column", async () => {
    const kinds = pg.pgView("kinds").as((qb) =>
      qb
        .select({ kind: items.kind, amount: count().as("amount") })
        .from(items)
        .groupBy(items.kind),
    );

    const db = await makeDBForTest(
      ddl,
      defineRelations({ items, kinds }, () => ({})),
    );

    expect(await db.query.kinds.findMany()).toEqual([{ kind: "a", amount: 2 }]);
    expect(await read(db)).toEqual({ data });
  });

  // `rumble()` throws "undefined is not an object".
  test.failing("a relation to a view", async () => {
    const kinds = pg
      .pgView("kinds", { kind: pg.text(), amount: pg.integer() })
      .existing();

    const db = await makeDBForTest(
      ddl,
      defineRelations({ items, kinds }, (r) => ({
        items: { stats: r.one.kinds({ from: r.items.kind, to: r.kinds.kind }) },
      })),
    );

    expect(
      (await db.query.items.findFirst({ with: { stats: true } }))?.stats,
    ).toEqual({ kind: "a", amount: 2 } as any);

    expect(await read(db)).toEqual({ data });
  });
});

describe("values the database makes", () => {
  test("identity and generated columns come back from writes", async () => {
    const orders = pg.pgTable("orders", {
      id: pg
        .bigint({ mode: "bigint" })
        .primaryKey()
        .generatedAlwaysAsIdentity({ startWith: "9007199254740993" }),
      position: pg.integer().generatedByDefaultAsIdentity({ startWith: 10 }),
      price: pg.integer(),
      double: pg.integer().generatedAlwaysAs(sql`price * 2`),
      state: pg.text().default("it's new"),
    });

    const db = await makeDBForTest(
      `create table orders (
         id bigint primary key generated always as identity (start 9007199254740993),
         position integer generated by default as identity (start 10),
         price integer, double integer generated always as (price * 2) stored,
         state text default 'it''s new')`,
      defineRelations({ orders }, () => ({})),
    );

    const r = await open(db, ["orders"]);
    const written = await insideResolver(r)(async (guarded) => {
      const inserted = await guarded.orders.insert([
        { price: 3 },
        { price: 4, position: 1, state: null },
      ]);

      const updated = await guarded.orders.updateOne({
        where: { id: 9007199254740994n },
        set: { price: 5 },
      });

      return { inserted, updated };
    });

    const first = {
      id: 9007199254740993n,
      position: 10,
      price: 3,
      double: 6,
      state: "it's new",
    };

    const second = { id: 9007199254740994n, position: 1, state: null };
    expect(written).toEqual({
      inserted: [first, { ...second, price: 4, double: 8 }],
      updated: { ...second, price: 5, double: 10 },
    });

    // ids stay exact, they are texts
    expect(
      await r.execute(
        { query: `{ order(id: "9007199254740994") { id double } }` },
        {},
      ),
    ).toEqual({ data: { order: { id: "9007199254740994", double: 10 } } });
  });
});

describe("relations", () => {
  test("a tree, and two relations between the same tables", async () => {
    const people = pg.pgTable("people", { id: id(), bossId: pg.integer() });
    const letters = pg.pgTable("letters", {
      id: id(),
      from: pg.integer(),
      to: pg.integer(),
    });

    const db = await makeDBForTest(
      `create table people (id integer primary key, "bossId" integer);
       create table letters (id integer primary key, "from" integer, "to" integer);
       insert into people values (1, null), (2, 1), (3, 1), (4, 2);
       insert into letters values (1, 1, 2), (2, 2, 1), (3, 1, 2), (4, 3, 3);`,
      defineRelations({ people, letters }, (r) => ({
        people: {
          boss: r.one.people({
            from: r.people.bossId,
            to: r.people.id,
            alias: "boss",
          }),
          team: r.many.people({ alias: "boss" }),
          sent: r.many.letters({ alias: "sender" }),
          received: r.many.letters({ alias: "receiver" }),
        },
        letters: {
          sender: r.one.people({
            from: r.letters.from,
            to: r.people.id,
            alias: "sender",
          }),
          receiver: r.one.people({
            from: r.letters.to,
            to: r.people.id,
            alias: "receiver",
          }),
        },
      })),
    );

    const r = await open(db, ["people", "letters"]);
    const { data, errors } = await r.execute(
      {
        query: `{
          people(where: { sent: { receiver: { id: { eq: 2 } } } }) {
            id
            boss { id }
            team(orderBy: { id: asc }) { id boss { id } team { id } }
            sent(orderBy: { id: asc }) { id receiver { id } }
            received { id sender { id } }
          }
          coworkers: people(where: { boss: { team: { id: { eq: 3 } } } }, orderBy: { id: asc }) { id }
        }`,
      },
      {},
    );

    expect(errors).toBeUndefined();
    expect(data).toEqual({
      people: [
        {
          id: "1",
          boss: null,
          team: [
            { id: "2", boss: { id: "1" }, team: [{ id: "4" }] },
            { id: "3", boss: { id: "1" }, team: [] },
          ],
          sent: [
            { id: "1", receiver: { id: "2" } },
            { id: "3", receiver: { id: "2" } },
          ],
          received: [{ id: "2", sender: { id: "2" } }],
        },
      ],
      coworkers: [{ id: "2" }, { id: "3" }],
    });
  });

  test("a relation over two columns, one of them null", async () => {
    const rooms = pg.pgTable(
      "rooms",
      {
        house: pg.integer().notNull(),
        name: pg.text().notNull(),
        beds: pg.integer(),
      },
      (t) => [pg.primaryKey({ columns: [t.house, t.name] })],
    );

    const guests = pg.pgTable("guests", {
      id: id(),
      house: pg.integer(),
      room: pg.text(),
    });

    const db = await makeDBForTest(
      `create table rooms (house integer, name text, beds integer, primary key (house, name));
       create table guests (id integer primary key, house integer, room text);
       insert into rooms values (1, 'a', 1), (1, 'b', 2), (2, 'a', 3);
       insert into guests values (1, 1, 'b'), (2, 2, 'a'), (3, 1, null), (4, null, 'a'), (5, 3, 'a');`,
      defineRelations({ rooms, guests }, (r) => ({
        guests: {
          place: r.one.rooms({
            from: [r.guests.house, r.guests.room],
            to: [r.rooms.house, r.rooms.name],
          }),
        },
        rooms: {
          guests: r.many.guests({
            from: [r.rooms.house, r.rooms.name],
            to: [r.guests.house, r.guests.room],
          }),
        },
      })),
    );

    const r = await open(db, ["rooms", "guests"]);
    expect(
      await r.execute(
        {
          query: `{
            guests(orderBy: { id: asc }) { id place { beds } }
            rooms(orderBy: { beds: asc }) { beds guests { id } }
            none: guests(where: { NOT: { place: { beds: { gt: 0 } } } }, orderBy: { id: asc }) { id }
          }`,
        },
        {},
      ),
    ).toEqual({
      data: {
        guests: [
          { id: "1", place: { beds: 2 } },
          { id: "2", place: { beds: 3 } },
          { id: "3", place: null },
          { id: "4", place: null },
          { id: "5", place: null },
        ],
        rooms: [
          { beds: 1, guests: [] },
          { beds: 2, guests: [{ id: "1" }] },
          { beds: 3, guests: [{ id: "2" }] },
        ],
        none: [{ id: "3" }, { id: "4" }, { id: "5" }],
      },
    });
  });

  // The type says `author: User!` as the key is not null, although Drizzle's
  // relation is optional: one hidden author makes the whole answer null.
  test.failing("a related row the caller may not read is null", async () => {
    const users = pg.pgTable("users", { id: id() });
    const notes = pg.pgTable("notes", {
      id: id(),
      authorId: pg.integer().notNull(),
    });

    const db = await makeDBForTest(
      `create table users (id integer primary key);
       create table notes (id integer primary key, "authorId" integer not null);
       insert into users values (1), (2);
       insert into notes values (1, 1), (2, 2);`,
      defineRelations({ users, notes }, (r) => ({
        notes: {
          author: r.one.users({ from: r.notes.authorId, to: r.users.id }),
        },
      })),
    );

    const r: any = await rumble({ db });
    r.abilities.users.allow("read").when({ where: { id: 1 } });
    r.abilities.notes.allow("read");
    r.implementObject({ table: "users" });
    r.implementObject({ table: "notes" });
    r.implementQuery({ table: "notes" });

    const { data } = await r.execute(
      { query: "{ notes(orderBy: { id: asc }) { id author { id } } }" },
      {},
    );

    expect(data).toEqual({
      notes: [
        { id: "1", author: { id: "1" } },
        { id: "2", author: null },
      ],
    });
  });
});

describe("keys", () => {
  /**
   * The id of the only row of a table with a key of this type, as the API
   * answers it, and what a query by that id says.
   */
  const lookup = async (column: any, type: string, value: unknown) => {
    const keyed = pg.pgTable("keyed", {
      id: column.primaryKey(),
      n: pg.text(),
    });
    const db: any = await makeDBForTest(
      `create table keyed (id ${type} primary key, n text)`,
      defineRelations({ keyed }, () => ({})),
    );

    await db.insert(keyed).values({ id: value, n: "found" });
    const r = await open(db, ["keyed"]);
    const list = await r.execute({ query: "{ keyeds { id } }" }, {});
    const { id } = list.data.keyeds[0];
    const { data, errors } = await r.execute(
      { query: "query ($id: ID!) { keyed(id: $id) { n } }", variables: { id } },
      {},
    );

    return { id, row: data?.keyed ?? errors[0].message };
  };

  test("the id of a row finds it, whatever its type", async () => {
    const at = new Date("2024-05-01T10:00:00.120Z");
    const uuid = "A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11";
    const text = "a/b ?&=%\"'ö\\";

    for (const [column, type, value, id] of [
      [pg.integer(), "integer", -5, "-5"],
      [
        pg.bigint({ mode: "bigint" }),
        "bigint",
        2n ** 62n + 1n,
        "4611686018427387905",
      ],
      [pg.uuid(), "uuid", uuid, uuid.toLowerCase()],
      [pg.text(), "text", text, text],
      [pg.char({ length: 4 }), "char(4)", "ab", "ab  "],
      [pg.date(), "date", "2024-02-29", "2024-02-29"],
      [pg.timestamp(), "timestamp", at, "2024-05-01T10:00:00.120Z"],
      [
        pg.timestamp({ withTimezone: true }),
        "timestamptz",
        at,
        "2024-05-01T10:00:00.120Z",
      ],
      [pg.inet(), "inet", "10.0.0.1", "10.0.0.1"],
    ] as const) {
      expect({ type, ...(await lookup(column, type, value)) }).toEqual({
        type,
        id,
        row: { n: "found" },
      });
    }
  });

  // The `ID` comes as the JSON number 1.5 or as `true`, which no `ID!`
  // argument takes back.
  test.failing("the id of a row finds it if the key is a numeric", async () => {
    expect(await lookup(pg.numeric(), "numeric", "1.5")).toEqual({
      id: "1.5",
      row: { n: "found" },
    });
  });
});
