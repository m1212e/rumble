// The catalog the engine builds its models from, read off a drizzle schema
// and its relations; and the schema checks rumble() makes at setup.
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

  const { catalog, columns } = catalogFromDrizzle(
    defineRelations({ things }, () => ({})),
  );

  test("a model per table, named by its key", () => {
    expect(catalog.models.map((m) => [m.name, m.table, m.schema])).toEqual([
      ["things", "things_table", undefined],
    ]);

    expect(columns.things!.primaryKey).toEqual(["id"]);
    expect(columns.things!.columns).toContain("displayName");
  });

  test("SQL types map to the engine's, unknown ones pass as they are", () => {
    const types = Object.fromEntries(
      model(catalog, "things").fields.map((f: any) => [f.name, f.type]),
    );

    expect(types).toEqual({
      id: "i32",
      big: "i64",
      displayName: "string",
      flag: "bool",
      small: "i16",
      smallAuto: "i16",
      legacy: "string",
      ratio: "f32",
      precise: "f64",
      code: "string",
      price: "numeric",
      at: "timestamptz",
      localAt: "timestamp",
      tags: "string[]",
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

  test("enums carry a GraphQL name and their values", () => {
    expect(field(catalog, "things", "mood").enum).toEqual({
      name: "MoodEnum",
      values: ["sad", "happy"],
    });

    expect(field(catalog, "things", "moods").enum).toEqual({
      name: "MoodEnum",
      values: ["sad", "happy"],
    });

    expect(field(catalog, "things", "level").enum).toEqual({
      name: "LevelEnum",
      values: ["low", "high"],
    });
  });

  test("enums of the same name in different schemas get names of their own", () => {
    const other = pg.pgEnum("level", ["on", "off"]);
    const both = pg.pgTable("both", {
      id: pg.text().primaryKey(),
      plain: other(),
      scoped: level(),
      list: level().array(),
      mood: mood(),
    });

    const { catalog } = catalogFromDrizzle(
      defineRelations({ both }, () => ({})),
    );

    const names = ["plain", "scoped", "list", "mood"].map(
      (f) => field(catalog, "both", f).enum.name,
    );

    expect(names).toEqual([
      "LevelEnum",
      "AppLevelEnum",
      "AppLevelEnum",
      "MoodEnum",
    ]);
  });

  test("enums that can't get names of their own are refused", () => {
    const one = pg.pgEnum("same_name", ["a"]);
    const two = pg.pgEnum("sameName", ["b"]);
    const t = pg.pgTable("t", {
      id: pg.text().primaryKey(),
      a: one(),
      b: two(),
    });

    expect(() =>
      catalogFromDrizzle(defineRelations({ t }, () => ({}))),
    ).toThrow('"same_name" and "sameName" would share the GraphQL name');
  });

  test("a table in a pgSchema names its schema", () => {
    const scoped = app.table("scoped", { id: pg.text().primaryKey() });
    const out = catalogFromDrizzle(defineRelations({ scoped }, () => ({})));
    expect(out.catalog.models[0]).toMatchObject({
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
    expect(out.columns.pairs!.primaryKey).toEqual(["a", "b"]);
    expect(field(out.catalog, "pairs", "note").primaryKey).toBe(false);
  });

  test("a table without a primary key is refused", () => {
    const loose = pg.pgTable("loose", { name: pg.text() });
    expect(() =>
      catalogFromDrizzle(defineRelations({ loose }, () => ({}))),
    ).toThrow(new RumbleError('table "loose" has no primary key'));
  });

  test("arrays of more than one dimension are refused", () => {
    const grid = pg.pgTable("grid", {
      id: pg.text().primaryKey(),
      cells: pg.integer().array("[][]"),
    });

    expect(() =>
      catalogFromDrizzle(defineRelations({ grid }, () => ({}))),
    ).toThrow("has 2 dimensions; only one is supported");
  });

  test("views are left out", () => {
    const view = pg
      .pgView("things_view")
      .as((qb) => qb.select({ id: things.id }).from(things));

    const out = catalogFromDrizzle(
      defineRelations({ things, view }, () => ({})),
    );

    expect(out.catalog.models.map((m) => m.name)).toEqual(["things"]);
    expect(Object.keys(out.columns)).toEqual(["things"]);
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

  const { catalog } = catalogFromDrizzle(
    defineRelations({ users, profiles, posts, notes }, (r) => ({
      users: {
        posts: r.many.posts({ from: r.users.id, to: r.posts.authorId }),
        // from the key to a non key: a has-one
        profile: r.one.profiles({ from: r.users.id, to: r.profiles.userId }),
        // no `one` back from notes
        notes: r.many.notes({ from: r.users.id, to: r.notes.userId }),
      },
      posts: {
        author: r.one.users({ from: r.posts.authorId, to: r.users.id }),
      },
    })),
  );

  test("a `one` over a foreign key belongs to its target", () => {
    expect(field(catalog, "posts", "author")).toEqual({
      name: "author",
      belongsTo: { target: "users", key: "authorId", references: "id" },
    });
  });

  test("a `many` pairs with the `one` pointing back", () => {
    expect(field(catalog, "users", "posts")).toEqual({
      name: "posts",
      hasMany: { target: "posts", pair: "author" },
    });
  });

  test("a `many` without a `one` back gets a hidden one on its target", () => {
    expect(field(catalog, "users", "notes")).toEqual({
      name: "notes",
      hasMany: { target: "notes", pair: "__users_notes" },
    });

    expect(field(catalog, "notes", "__users_notes")).toEqual({
      name: "__users_notes",
      belongsTo: { target: "users", key: "userId", references: "id" },
    });
  });

  test("a `one` from a primary key to a non key is a has-one", () => {
    expect(field(catalog, "users", "profile")).toEqual({
      name: "profile",
      hasOne: { target: "profiles", pair: "__users_profile" },
    });

    expect(field(catalog, "profiles", "__users_profile")).toEqual({
      name: "__users_profile",
      belongsTo: { target: "users", key: "userId", references: "id" },
    });
  });

  test("a relation pairs with the one over the same columns, not a similar one", () => {
    const orgs = pg.pgTable("orgs", { id: pg.text().primaryKey() });
    const people = pg.pgTable("people", {
      id: pg.text().primaryKey(),
      slug: pg.text().notNull(),
      bossId: pg.text(),
    });

    const docs = pg.pgTable("docs", {
      id: pg.text().primaryKey(),
      authorId: pg.text(),
      editorId: pg.text(),
      ownerRef: pg.text(),
    });

    const { catalog } = catalogFromDrizzle(
      defineRelations({ orgs, people, docs }, (r) => ({
        docs: {
          author: r.one.people({ from: r.docs.authorId, to: r.people.id }),
          editor: r.one.people({ from: r.docs.editorId, to: r.people.id }),
          // the same column, to another table and to another column
          org: r.one.orgs({ from: r.docs.ownerRef, to: r.orgs.id }),
          bySlug: r.one.people({ from: r.docs.ownerRef, to: r.people.slug }),
        },
        people: {
          boss: r.one.people({ from: r.people.bossId, to: r.people.id }),
          team: r.many.people({ from: r.people.id, to: r.people.bossId }),
          edited: r.many.docs({ from: r.people.id, to: r.docs.editorId }),
          written: r.many.docs({ from: r.people.id, to: r.docs.authorId }),
          owned: r.many.docs({ from: r.people.id, to: r.docs.ownerRef }),
        },
      })),
    );

    const pair = (name: string) => field(catalog, "people", name).hasMany.pair;
    expect(pair("team")).toBe("boss");
    expect(pair("edited")).toBe("editor");
    expect(pair("written")).toBe("author");
    expect(pair("owned")).toBe("__people_owned");
  });

  test("a `one` between two primary keys may find no row", () => {
    const { catalog } = catalogFromDrizzle(
      defineRelations({ users, notes }, (r) => ({
        users: { note: r.one.notes({ from: r.users.id, to: r.notes.id }) },
      })),
    );

    expect(field(catalog, "users", "note")).toEqual({
      name: "note",
      nullable: true,
      belongsTo: { target: "notes", key: "id", references: "id" },
    });
  });

  test("part of a composite key is no key of its own", () => {
    const members = pg.pgTable(
      "members",
      { userId: pg.text().notNull(), team: pg.text().notNull() },
      (t) => [pg.primaryKey({ columns: [t.userId, t.team] })],
    );

    const { catalog } = catalogFromDrizzle(
      defineRelations({ users, members }, (r) => ({
        users: {
          member: r.one.members({ from: r.users.id, to: r.members.userId }),
        },
        members: {
          user: r.one.users({ from: r.members.userId, to: r.users.id }),
        },
      })),
    );

    expect(field(catalog, "users", "member").hasOne.pair).toBe("user");
    expect(field(catalog, "members", "user").nullable).toBeUndefined();
  });

  test("`through` is refused", () => {
    const links = pg.pgTable("links", {
      id: pg.text().primaryKey(),
      userId: pg.text(),
      noteId: pg.text(),
    });

    expect(() =>
      catalogFromDrizzle(
        defineRelations({ users, notes, links }, (r) => ({
          users: {
            linked: r.many.notes({
              from: r.users.id.through(r.links.userId),
              to: r.notes.id.through(r.links.noteId),
            }),
          },
        })),
      ),
    ).toThrow("relation users.linked: `through` is not supported yet");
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

  test("relations over composite keys are refused", () => {
    const parents = pg.pgTable(
      "parents",
      { a: pg.text().notNull(), b: pg.text().notNull() },
      (t) => [pg.primaryKey({ columns: [t.a, t.b] })],
    );

    const children = pg.pgTable("children", {
      id: pg.text().primaryKey(),
      pa: pg.text(),
      pb: pg.text(),
    });

    expect(() =>
      catalogFromDrizzle(
        defineRelations({ parents, children }, (r) => ({
          children: {
            parent: r.one.parents({
              from: [r.children.pa, r.children.pb],
              to: [r.parents.a, r.parents.b],
            }),
          },
        })),
      ),
    ).toThrow("relation children.parent: composite keys are not supported yet");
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
    r.abilityBuilder.people.allow("read");
    r.abilityBuilder.notes.allow("read");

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
      "rumble: create your drizzle instance with `relations` (drizzle(..., { relations }))",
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
    const db = await makeDBForTest(
      "create table categories (id text primary key); create table posts (id text primary key); create table staff (id text primary key);",
      defineRelations({ categories, posts, staff }, () => ({})),
    );

    const r = await rumble({ db });
    r.implementObject({ table: "categories" });
    r.implementObject({ table: "posts" });
    r.implementObject({ table: "staff" });
    r.implementQuery({ table: "categories" });

    const types = [...r.sdl().matchAll(/^type (\w+) \{/gm)].map((m) => m[1]);
    expect(types).toEqual(
      expect.arrayContaining(["Category", "Post", "Staff"]),
    );
  });
});
