// Drizzle relations with a `where`: only the matching rows are related,
// wherever the relation is read or filtered by.
import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

const users = pg.pgTable("users", {
  id: pg.text().primaryKey(),
  active: pg.boolean().notNull(),
});

const posts = pg.pgTable("posts", {
  id: pg.text().primaryKey(),
  authorId: pg.text("author_id").notNull(),
  published: pg.boolean().notNull(),
});

const relations = defineRelations({ users, posts }, (r) => ({
  users: {
    posts: r.many.posts({ from: r.users.id, to: r.posts.authorId }),
    published: r.many.posts({
      from: r.users.id,
      to: r.posts.authorId,
      where: { published: true },
    }),
    drafts: r.many.posts({
      from: r.users.id,
      to: r.posts.authorId,
      where: { OR: [{ published: false }, { id: { like: "draft%" } }] },
    }),
  },
  posts: {
    author: r.one.users({
      from: r.posts.authorId,
      to: r.users.id,
      optional: false,
    }),
    activeAuthor: r.one.users({
      from: r.posts.authorId,
      to: r.users.id,
      where: { active: true },
    }),
  },
}));

async function setup() {
  const db = await makeDBForTest(
    `create table users (id text primary key, active boolean not null);
     create table posts (id text primary key, author_id text not null, published boolean not null);
     insert into users values ('ada', true), ('bob', false), ('cleo', true);
     insert into posts values ('a1', 'ada', true), ('a2', 'ada', false), ('b1', 'bob', true), ('c1', 'cleo', false);`,
    relations,
  );

  const r = await rumble({ db });
  r.abilities.users.allow("read");
  r.abilities.posts.allow(["read", "update"]);

  const User = r.implementObject({ table: "users" });
  const Post = r.implementObject({ table: "posts" });
  r.implementQuery({ table: "users" });
  r.implementQuery({ table: "posts" });

  r.queryField("resolvedUsers", {
    type: [User],
    resolve: ({ guarded }) => guarded.users.findMany(),
  });

  r.queryField("resolvedPosts", {
    type: [Post],
    resolve: ({ guarded }) => guarded.posts.findMany(),
  });

  const run = async (query: string) => {
    const { data, errors } = await r.execute({ query }, {});
    expect(errors).toBeUndefined();
    return data;
  };

  return { db, r, run };
}

const byId = (rows: any[]) =>
  Object.fromEntries(
    rows.map(({ id, ...rest }) => {
      const [value] = Object.values<any>(rest);

      return [
        id,
        Array.isArray(value)
          ? value.map((v) => v.id).sort()
          : (value?.id ?? null),
      ];
    }),
  );

describe("relations with a `where`", async () => {
  const { db, r, run } = await setup();

  // `users` is read with one statement, `resolvedUsers` level by level
  test.each(["users", "resolvedUsers"])(
    "list only matching rows (%s)",
    async (root) => {
      const data = await run(
        `{ all: ${root} { id posts { id } } published: ${root} { id published { id } } drafts: ${root} { id drafts { id } } }`,
      );

      expect(byId(data.all)).toEqual({
        ada: ["a1", "a2"],
        bob: ["b1"],
        cleo: ["c1"],
      });

      expect(byId(data.published)).toEqual({
        ada: ["a1"],
        bob: ["b1"],
        cleo: [],
      });

      expect(byId(data.drafts)).toEqual({ ada: ["a2"], bob: [], cleo: ["c1"] });
    },
  );

  test("give what drizzle gives", async () => {
    const data = await run(
      "{ users(orderBy: { id: asc }) { id published(orderBy: { id: asc }) { id } drafts(orderBy: { id: asc }) { id } } }",
    );

    const columns = { id: true } as const;
    const list = { columns, orderBy: { id: "asc" } } as const;
    expect(data.users).toEqual(
      await db.query.users.findMany({
        ...list,
        with: { published: list, drafts: list },
      }),
    );
  });

  test.each(["posts", "resolvedPosts"])(
    "a `one` is null when its row doesn't match (%s)",
    async (root) => {
      const data = await run(`{ rows: ${root} { id activeAuthor { id } } }`);
      expect(byId(data.rows)).toEqual({
        a1: "ada",
        a2: "ada",
        b1: null,
        c1: "cleo",
      });

      expect(r.sdl()).toMatch(/\tactiveAuthor\(.*\): User\n/);
      expect(r.sdl()).toMatch(/\tauthor\(.*\): User!\n/);
    },
  );

  test("clients filter by matching rows", async () => {
    const data = await run(
      `{ some: users(where: { published: {} }) { id }
         author: posts(where: { activeAuthor: { id: { eq: "bob" } } }) { id } }`,
    );

    expect(data.some.map((u: any) => u.id).sort()).toEqual(["ada", "bob"]);
    expect(data.author).toEqual([]);
  });

  test("filters in code match by matching rows", async () => {
    let probe: [table: "users" | "posts", where: any];
    const own = await rumble({ db });
    own.abilities.users.allow("read");
    own.abilities.posts.allow("read");

    own.queryField("probe", {
      type: ["String"],
      resolve: async ({ guarded }) => {
        const [table, where] = probe;
        const rows: any[] = await (guarded as any)[table].findMany({ where });
        return rows.map((row) => row.id).sort();
      },
    });

    const found = async (...next: typeof probe) => {
      probe = next;

      const { data, errors } = await own.execute({ query: "{ probe }" }, {});
      expect(errors).toBeUndefined();
      return data.probe;
    };

    expect(await found("users", { published: true })).toEqual(["ada", "bob"]);

    expect(await found("users", (u: any) => u.published.some())).toEqual([
      "ada",
      "bob",
    ]);

    // a2 is no published post, so it can't break `every` or count for `none`
    const isA2 = (p: any) => p.id.eq("a2");
    expect(await found("users", (u: any) => u.published.some(isA2))).toEqual(
      [],
    );

    expect(await found("users", (u: any) => u.published.none(isA2))).toEqual([
      "ada",
      "bob",
      "cleo",
    ]);

    const published = (p: any) => p.published.eq(true);
    expect(
      await found("users", (u: any) => u.published.every(published)),
    ).toEqual(["ada", "bob", "cleo"]);

    expect(await found("users", (u: any) => u.posts.every(published))).toEqual([
      "bob",
    ]);

    // through a `one`, bob is not there
    expect(
      await found("posts", (p: any) => p.activeAuthor.id.eq("bob")),
    ).toEqual([]);

    expect(await found("posts", (p: any) => p.author.id.eq("bob"))).toEqual([
      "b1",
    ]);

    expect(
      await found("posts", (p: any) => p.activeAuthor.active.isNull()),
    ).toEqual(["b1"]);

    expect(
      await found("posts", (p: any) => p.activeAuthor.active.isNotNull()),
    ).toEqual(["a1", "a2", "c1"]);

    expect(await found("posts", (p: any) => p.author.active.isNull())).toEqual(
      [],
    );

    expect(
      await found("posts", (p: any) => p.author.active.isNotNull()),
    ).toEqual(["a1", "a2", "b1", "c1"]);

    expect(
      await found("posts", (p: any) => p.activeAuthor.active.eq(true).not()),
    ).toEqual(["b1"]);

    expect(
      await found("posts", (p: any) => p.activeAuthor.published.some()),
    ).toEqual(["a1", "a2"]);
  });

  test("a row that starts to match reaches subscriptions", async () => {
    const live = await setup();
    const next = async (sub: any) => {
      const { value } = await sub.next();
      return value.data;
    };

    const author = live.r.subscribe(
      { query: 'subscription { post(id: "b1") { activeAuthor { id } } }' },
      {},
    );

    expect(await next(author)).toEqual({ post: { activeAuthor: null } });
    await live.db.update(users).set({ active: true });
    live.r.updated("users", ["bob"]);

    expect(await next(author)).toEqual({
      post: { activeAuthor: { id: "bob" } },
    });

    await author.return!();
  });
});

test("a one-to-one over a shared primary key works both ways", async () => {
  const people = pg.pgTable("people", { id: pg.text().primaryKey() });
  const profiles = pg.pgTable("profiles", { id: pg.text().primaryKey() });
  const db = await makeDBForTest(
    `create table people (id text primary key); create table profiles (id text primary key);
     insert into people values ('ada'), ('bob'); insert into profiles values ('ada');`,
    defineRelations({ people, profiles }, (r) => ({
      people: {
        profile: r.one.profiles({ from: r.people.id, to: r.profiles.id }),
      },
      profiles: {
        person: r.one.people({ from: r.profiles.id, to: r.people.id }),
      },
    })),
  );

  const r = await rumble({ db });
  for (const table of ["people", "profiles"] as const) {
    r.abilities[table].allow("read");
    r.implementObject({ table });
    r.implementQuery({ table });
  }

  const { data, errors } = await r.execute(
    {
      query:
        "{ people(orderBy: { id: asc }) { id profile { id } } profiles { person { id } } }",
    },
    {},
  );

  expect(errors).toBeUndefined();

  expect(data).toEqual({
    people: [
      { id: "ada", profile: { id: "ada" } },
      { id: "bob", profile: null },
    ],
    profiles: [{ person: { id: "ada" } }],
  });
});

test("a view may have a relation with a `where`", async () => {
  const author = pg.pgTable("author", {
    id: pg.text().primaryKey(),
    active: pg.boolean().notNull(),
  });

  const stats = pg
    .pgView("stats", { authorId: pg.text().notNull() })
    .existing();
  const db = await makeDBForTest(
    `create table author ("id" text primary key, "active" boolean not null);
     create view stats as select id as "authorId" from author;`,
    defineRelations({ author, stats }, (r) => ({
      stats: {
        author: r.one.author({
          from: r.stats.authorId,
          to: r.author.id,
          where: { active: true },
        }),
      },
    })),
  );

  // views are not exposed, the rest works
  const r = await rumble({ db });
  expect(Object.keys(r.abilities)).toEqual(["author"]);
});
