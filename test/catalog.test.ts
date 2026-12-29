// The catalog read off a drizzle schema and its relations (what the engine
// makes of it is tested in Rust, tests/catalog.rs); and the schema checks
// rumble() makes at setup.
import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { RumbleError, rumble } from "../lib/ts";
import { catalogFromDrizzle } from "../lib/ts/catalog";
import { makeDBForTest, makeSeededDBInstanceForTest } from "./db/db";

const model = (catalog: any, name: string) =>
  catalog.models.find((m: any) => m.name === name);

const field = (catalog: any, m: string, f: string) =>
  model(catalog, m).fields.find((x: any) => x.name === f);

describe("columns", () => {
  const mood = pg.pgEnum("mood", ["sad", "happy"]);
  const app = pg.pgSchema("app");
  const level = app.enum("level", ["low", "high"]);
  const things = pg.pgTable("things_table", {
    id: pg.serial().primaryKey(),
    big: pg.bigserial({ mode: "number" }),
    displayName: pg.varchar("display_name", { length: 40 }).notNull(),
    flag: pg.boolean(),
    small: pg.smallint(),
    smallAuto: pg.smallserial(),
    legacy: pg.customType<{ data: string }>({
      dataType: () => "Character Varying(20)",
    })(),
    ratio: pg.real(),
    precise: pg.doublePrecision(),
    code: pg.char({ length: 3 }),
    price: pg.numeric({ precision: 10, scale: 2 }),
    at: pg.timestamp({ withTimezone: true }),
    localAt: pg.timestamp(),
    tags: pg.text().array(),
    mood: mood(),
    moods: mood().array(),
    level: level(),
  });

  const catalog = catalogFromDrizzle(defineRelations({ things }, () => ({})));

  test("a model per table, named by its key", () => {
    expect(catalog.models.map((m) => [m.name, m.table, m.schema])).toEqual([
      ["things", "things_table", undefined],
    ]);
  });

  test("SQL types come in lower case, without their parameters", () => {
    const types = Object.fromEntries(
      model(catalog, "things").fields.map((f: any) => [f.name, f.type]),
    );

    expect(types).toEqual({
      id: "serial",
      big: "bigserial",
      displayName: "varchar",
      flag: "boolean",
      small: "smallint",
      smallAuto: "smallserial",
      legacy: "character varying",
      ratio: "real",
      precise: "double precision",
      code: "char",
      price: "numeric",
      at: "timestamp with time zone",
      localAt: "timestamp",
      tags: "text[]",
      mood: "mood",
      moods: "mood[]",
      level: "app.level",
    });
  });

  test("keys, nullability, generated keys and renamed columns", () => {
    expect(field(catalog, "things", "id")).toMatchObject({
      primaryKey: true,
      nullable: false,
      auto: true,
      column: undefined,
    });

    expect(field(catalog, "things", "displayName")).toMatchObject({
      column: "display_name",
      nullable: false,
      primaryKey: false,
      auto: undefined,
    });

    expect(field(catalog, "things", "flag").nullable).toBe(true);
  });

  test("enums carry their values", () => {
    const values = (f: string) => field(catalog, "things", f).enum.values;
    expect(values("mood")).toEqual(["sad", "happy"]);
    expect(values("moods")).toEqual(["sad", "happy"]);
    expect(values("level")).toEqual(["low", "high"]);
    expect(field(catalog, "things", "flag").enum).toBeUndefined();
  });

  test("a table in a pgSchema names its schema", () => {
    const scoped = app.table("scoped", { id: pg.text().primaryKey() });
    const out = catalogFromDrizzle(defineRelations({ scoped }, () => ({})));
    expect(out.models[0]).toMatchObject({
      table: "scoped",
      schema: "app",
    });
  });

  test("a composite primary key marks every one of its columns", () => {
    const pairs = pg.pgTable(
      "pairs",
      { a: pg.text().notNull(), b: pg.text().notNull(), note: pg.text() },
      (t) => [pg.primaryKey({ columns: [t.a, t.b] })],
    );

    const out = catalogFromDrizzle(defineRelations({ pairs }, () => ({})));
    expect(field(out, "pairs", "a").primaryKey).toBe(true);
    expect(field(out, "pairs", "b").primaryKey).toBe(true);
    expect(field(out, "pairs", "note").primaryKey).toBe(false);
  });

  test("views are left out", () => {
    const view = pg
      .pgView("things_view")
      .as((qb) => qb.select({ id: things.id }).from(things));

    const out = catalogFromDrizzle(
      defineRelations({ things, view }, () => ({})),
    );

    expect(out.models.map((m) => m.name)).toEqual(["things"]);
  });
});

describe("relations", () => {
  const users = pg.pgTable("users", { id: pg.text().primaryKey() });
  const profiles = pg.pgTable("profiles", {
    id: pg.text().primaryKey(),
    userId: pg.text("user_id").notNull(),
  });

  const posts = pg.pgTable("posts", {
    id: pg.text().primaryKey(),
    authorId: pg.text(),
  });

  const notes = pg.pgTable("notes", {
    id: pg.text().primaryKey(),
    userId: pg.text(),
  });

  test("relations carry the columns they join, by their drizzle keys", () => {
    const catalog = catalogFromDrizzle(
      defineRelations({ users, profiles, posts }, (r) => ({
        users: {
          posts: r.many.posts({ from: r.users.id, to: r.posts.authorId }),
          profile: r.one.profiles({ from: r.users.id, to: r.profiles.userId }),
        },
        posts: {
          author: r.one.users({ from: r.posts.authorId, to: r.users.id }),
        },
      })),
    );

    expect(model(catalog, "users").relations).toEqual([
      {
        name: "posts",
        target: "posts",
        many: true,
        optional: true,
        from: ["id"],
        to: ["authorId"],
      },
      {
        name: "profile",
        target: "profiles",
        many: false,
        optional: true,
        from: ["id"],
        to: ["userId"],
      },
    ]);

    expect(model(catalog, "posts").relations).toEqual([
      {
        name: "author",
        target: "users",
        many: false,
        optional: true,
        from: ["authorId"],
        to: ["id"],
      },
    ]);

    expect(model(catalog, "profiles").relations).toEqual([]);
  });

  test("a relation defined on one side only takes its columns from the other", () => {
    const catalog = catalogFromDrizzle(
      defineRelations({ users, posts }, (r) => ({
        users: { posts: r.many.posts() },
        posts: {
          author: r.one.users({ from: r.posts.authorId, to: r.users.id }),
        },
      })),
    );

    expect(model(catalog, "users").relations).toEqual([
      {
        name: "posts",
        target: "posts",
        many: true,
        optional: true,
        from: ["id"],
        to: ["authorId"],
      },
    ]);
  });

  test("`through` names the table between", () => {
    const links = pg.pgTable("links", {
      id: pg.text().primaryKey(),
      userId: pg.text(),
      noteId: pg.text(),
    });

    const relations = defineRelations({ users, notes, links }, (r) => ({
      users: {
        linked: r.many.notes({
          from: r.users.id.through(r.links.userId),
          to: r.notes.id.through(r.links.noteId),
        }),
      },
    }));

    const linked = catalogFromDrizzle(relations).models.flatMap(
      (model) => model.relations,
    );

    expect(linked).toMatchObject([
      {
        name: "linked",
        from: ["id"],
        to: ["id"],
        through: { model: "links", from: ["userId"], to: ["noteId"] },
      },
    ]);
  });

  test("a `where` taken over from the other side is refused", () => {
    expect(() =>
      catalogFromDrizzle(
        defineRelations({ users, posts }, (r) => ({
          users: { posts: r.many.posts() },
          posts: {
            author: r.one.users({
              from: r.posts.authorId,
              to: r.users.id,
              where: { id: { eq: "ada" } },
            }),
          },
        })),
      ),
    ).toThrow("relation users.posts takes over the `where` of its other side");
  });
});

describe("hidden back relations", () => {
  test("a relation without a `one` back keeps its target's type valid", async () => {
    const people = pg.pgTable("people", { id: pg.text().primaryKey() });
    const notes = pg.pgTable("notes", {
      id: pg.text().primaryKey(),
      personId: pg.text("person_id"),
    });

    const db = await makeDBForTest(
      `create table people (id text primary key);
       create table notes (id text primary key, person_id text);
       insert into people values ('ada'); insert into notes values ('n1', 'ada');`,
      defineRelations({ people, notes }, (r) => ({
        people: {
          notes: r.many.notes({ from: r.people.id, to: r.notes.personId }),
        },
      })),
    );

    const r = await rumble({ db });
    r.abilities.people.allow("read");
    r.abilities.notes.allow("read");

    const Person = r.implementObject({ table: "people", refName: "Person" });
    r.implementObject({ table: "notes" });

    r.queryField("everyone", {
      type: [Person],
      resolve: async ({ guarded: tools }) => tools.people.findMany(),
    });

    const res: any = await r.execute(
      { query: "{ everyone { id notes { id } } }" },
      {},
    );

    expect(res).toEqual({
      data: { everyone: [{ id: "ada", notes: [{ id: "n1" }] }] },
    });

    expect(r.sdl()).not.toContain("__people_notes");
  });
});

describe("rumble() setup checks", () => {
  test("a drizzle instance without relations is refused", async () => {
    const { db } = await makeSeededDBInstanceForTest();
    const bare = { ...db, _: { ...db._, relations: undefined } };
    await expect(rumble({ db: bare as any })).rejects.toThrow(
      "rumble: `db` has to be a drizzle instance with `relations` (drizzle(..., { relations }))",
    );
  });

  test("a schema the engine can't serve is refused", async () => {
    const setup = async (tables: Record<string, any>) =>
      rumble({
        db: await makeDBForTest(
          "select 1",
          defineRelations(tables, () => ({})),
        ),
      });

    const loose = pg.pgTable("loose", { name: pg.text() });
    await expect(setup({ loose })).rejects.toThrow(
      new RumbleError('table "loose" has no primary key'),
    );

    const grid = pg.pgTable("grid", {
      id: pg.text().primaryKey(),
      cells: pg.integer().array("[][]"),
    });

    await expect(setup({ grid })).rejects.toThrow(
      new RumbleError('column "cells" has 2 dimensions; only one is supported'),
    );
  });

  test("types are required unless nullable, lists and their items too", async () => {
    const { db } = await makeSeededDBInstanceForTest();
    const r = await rumble({ db });
    r.queryField("typed", {
      type: ["Int"],
      args: {
        a: "String",
        b: { type: "String", nullable: true },
        c: ["ID"],
        d: { type: [{ type: "Int", nullable: true }], nullable: true },
      },
      resolve: () => [1],
    });

    r.queryField("maybe", {
      type: "Boolean",
      nullable: true,
      resolve: () => null,
    });

    expect(() =>
      r.queryField("bad", {
        type: "Int",
        args: { n: "Int!" as any },
        resolve: () => 1,
      }),
    ).toThrow('argument of field "bad": "n" has an invalid type "Int!"');

    const sdl = r.sdl();
    expect(sdl).toContain(
      "typed(a: String!, b: String, c: [ID!]!, d: [Int]): [Int!]!",
    );

    expect(sdl).toContain("maybe: Boolean\n");
  });

  test("a field type that is neither a GraphQL type nor an object ref is refused", async () => {
    const { db } = await makeSeededDBInstanceForTest();
    const r = await rumble({ db });
    expect(() =>
      r.queryField("broken", {
        type: { nope: true } as any,
        resolve: () => null,
      }),
    ).toThrow(
      new RumbleError(
        'rumble: field "broken" has an invalid type {"nope":true}: use a scalar name like "String", a type rumble returned, or [type] for a list',
      ),
    );

    expect(() =>
      r.queryField("brokenList", {
        type: [] as any,
        resolve: () => null,
      }),
    ).toThrow('rumble: field "brokenList" has an invalid type []');
  });

  test("object types are named after their table, in the singular", async () => {
    const categories = pg.pgTable("categories", {
      id: pg.text().primaryKey(),
    });

    const posts = pg.pgTable("posts", { id: pg.text().primaryKey() });
    const staff = pg.pgTable("staff", { id: pg.text().primaryKey() });
    const people = pg.pgTable("people", { id: pg.text().primaryKey() });
    const orderStatus = pg.pgTable("order_status", {
      id: pg.text().primaryKey(),
    });

    const db = await makeDBForTest(
      "create table categories (id text primary key); create table posts (id text primary key); create table staff (id text primary key); create table people (id text primary key); create table order_status (id text primary key);",
      defineRelations(
        { categories, posts, staff, people, orderStatus },
        () => ({}),
      ),
    );

    const r = await rumble({ db });
    r.implementObject({ table: "categories" });
    r.implementObject({ table: "posts" });
    r.implementObject({ table: "staff" });
    r.implementObject({ table: "people" });

    expect(r.implementObject({ table: "orderStatus" }).name).toBe(
      "OrderStatus",
    );

    r.implementQuery({ table: "categories" });

    const types = [...r.sdl().matchAll(/^type (\w+) \{/gm)].map((m) => m[1]);
    expect(types).toEqual(
      expect.arrayContaining([
        "Category",
        "Post",
        "Staff",
        "Person",
        "OrderStatus",
      ]),
    );
  });
});
