// Query subscriptions against the query they repeat: once the changes are
// through, the last result a subscriber got is what the query answers now.
import { afterAll, describe, expect, test } from "bun:test";
import { defineRelations, eq, sql } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { random, SEED } from "./random";

const users = pg.pgTable("users", {
  id: pg.text().primaryKey(),
  name: pg.text().notNull(),
  admin: pg.boolean().notNull(),
});

const profiles = pg.pgTable("profiles", {
  userId: pg.text("user_id").primaryKey(),
  bio: pg.text().notNull(),
});

const posts = pg.pgTable("posts", {
  id: pg.integer().primaryKey(),
  title: pg.text(),
  rank: pg.integer().notNull(),
  published: pg.boolean().notNull(),
  ownerId: pg.text("owner_id"),
});

const comments = pg.pgTable("comments", {
  id: pg.integer().primaryKey(),
  text: pg.text().notNull(),
  postId: pg.integer("post_id"),
});

// a table without foreign keys, whose rows may name users that don't exist
const visits = pg.pgTable("visits", {
  id: pg.integer().primaryKey(),
  visitorId: pg.text("visitor_id"),
});

const tables = { users, profiles, posts, comments, visits };

const relations = defineRelations(tables, (r) => ({
  users: {
    posts: r.many.posts({ from: r.users.id, to: r.posts.ownerId }),
    profile: r.one.profiles({ from: r.users.id, to: r.profiles.userId }),
  },
  posts: {
    owner: r.one.users({ from: r.posts.ownerId, to: r.users.id }),
    comments: r.many.comments({ from: r.posts.id, to: r.comments.postId }),
  },
  comments: { post: r.one.posts({ from: r.comments.postId, to: r.posts.id }) },
  visits: {
    visitor: r.one.users({ from: r.visits.visitorId, to: r.users.id }),
  },
}));

const DDL = `
  create table users (id text primary key, name text not null, admin boolean not null);
  create table profiles (user_id text primary key, bio text not null);
  create table posts (id integer primary key, title text, rank integer not null,
    published boolean not null, owner_id text);
  create table comments (id integer primary key, text text not null,
    post_id integer references posts on delete cascade);
  create table visits (id integer primary key, visitor_id text);
  insert into users values ('ada', 'Ada', true), ('bob', 'Bob', false);
  insert into posts values (1, 'one', 1, true, 'ada'), (2, 'two', 2, true, 'bob'),
    (3, 'three', 3, false, 'ada'), (4, 'four', 4, true, 'ada'), (5, null, 5, true, null);
  insert into comments values (1, 'c1', 1), (2, 'c2', 2), (3, 'c3', 1), (4, 'c4', 1);
  insert into visits values (1, 'eve');
`;

/**
 * An answer without what differs by the text of the document: a subscription
 * has its fields at another column than the query.
 */
const answer = ({ data, errors }: any = {}) => ({
  data,
  errors: errors?.map(({ message, path, extensions }: any) => ({
    message,
    path,
    extensions,
  })),
});

type Caller = { userId?: string; adminsOnly?: boolean };

const running: AsyncIterator<unknown>[] = [];
afterAll(() => Promise.all(running.map((it) => it.return?.())));

/**
 * Callers without a user see every post, others the published ones and their own.
 */
async function setup() {
  const db = await makeDBForTest(DDL, relations);
  const r: any = await rumble({
    db,
    context: (): Caller => ({}),
  });

  const all = ["read", "create", "update", "delete"];
  r.abilities.users.allow(all);
  r.abilities.profiles.allow(all);
  r.abilities.comments.allow(all);
  r.abilities.visits.allow(all);
  r.abilities.posts.allow(["create", "update", "delete"]);
  r.abilities.posts
    .allow("read")
    .when(({ context: { userId, adminsOnly } }: { context: Caller }) => {
      if (adminsOnly) {
        return { where: { owner: { admin: true } } };
      }

      return userId
        ? { where: { OR: [{ published: true }, { ownerId: userId }] } }
        : "allow";
    });

  r.implementObject({ table: "profiles" });
  r.implementObject({ table: "comments" });
  r.implementObject({ table: "visits" });
  const Post = r.implementObject({ table: "posts" });
  r.implementObject({
    table: "users",
    fields: ({ field }: any) => ({
      firstPost: field({
        type: Post,
        nullable: true,
        resolve: ({ guarded }: any) =>
          guarded.posts.findFirst({ where: { id: 1 } }),
      }),
    }),
  });
  r.implementQuery({ table: "users" });
  r.implementQuery({ table: "posts" });
  r.implementQuery({ table: "comments" });
  r.implementQuery({ table: "visits" });

  let job: (guarded: any) => Promise<unknown>;
  r.mutationField("run", {
    type: "Boolean",
    resolve: async ({ guarded }: any) => {
      await job(guarded);
      return true;
    },
  });

  /**
   * Writes through `guarded`, which announces the change.
   */
  async function write(run: typeof job) {
    job = run;
    const { errors } = await r.execute({ query: "mutation { run }" }, {});
    expect(errors).toBeUndefined();
  }

  /**
   * Subscribes to a query. `settled` waits until the last result is the
   * query's current answer, at most `ms`, and returns both.
   */
  function follow(query: string, caller: Caller = {}) {
    const results: any[] = [];
    const iterator = r.subscribe({ query: `subscription ${query}` }, caller);
    running.push(iterator);
    (async () => {
      for await (const result of iterator) {
        results.push(answer(result));
      }
    })();

    return {
      results,
      settled: async (ms = 3000) => {
        const end = Date.now() + ms;
        for (;;) {
          const live = results.at(-1);
          const now = answer(await r.execute({ query }, caller));
          if (Bun.deepEquals(live, now) || Date.now() > end) {
            return { live, now };
          }

          await Bun.sleep(10);
        }
      },
    };
  }

  return { r, db, write, follow };
}

const text = (value: unknown) => JSON.stringify(value);

describe(`after random writes (seed ${SEED})`, () => {
  const { int, pick, chance } = random(SEED);

  /**
   * Conditions on the columns of a post. Filters through relations are among
   * the known cases below.
   */
  function condition(depth = 0): string {
    if (depth < 2 && chance(0.4)) {
      const inner = () => `{ ${condition(depth + 1)} }`;
      return pick([
        () => `NOT: ${inner()}`,
        () => `OR: [${inner()}, ${inner()}]`,
        () => `AND: [${inner()}, ${inner()}]`,
      ])();
    }

    return pick([
      `rank: { ${pick(["gt", "gte", "lt", "lte", "eq", "ne"])}: ${int(1, 6)} }`,
      `rank: { in: [${int(1, 6)}, ${int(1, 6)}] }`,
      `title: { ${pick(["like", "ilike", "notLike"])}: "${pick(["t%", "%E", "%o%"])}" }`,
      `title: { isNull: ${chance(0.5)} }`,
      `published: { eq: ${chance(0.5)} }`,
      `ownerId: { ${pick(["eq", "ne"])}: "${pick(["ada", "bob"])}" }`,
    ]);
  }

  function query() {
    const order = `orderBy: { rank: ${pick(["asc", "desc"])}, id: asc }`;
    const limit = chance(0.5) ? `, limit: ${int(1, 4)}` : "";
    return pick([
      () =>
        `{ posts(where: { ${condition()} }, ${order}${limit}) { id title rank owner { name } } }`,
      () =>
        `{ users(orderBy: { id: asc }) { name posts(where: { ${condition()} }, ${order}${limit}) { id title } } }`,
      () =>
        `{ post(id: ${int(1, 8)}) { title published owner { name posts(${order}) { id } } } }`,
    ])();
  }

  const values = () => ({
    title: pick(["one", "two", "toe", null]),
    rank: int(1, 6),
    published: chance(0.6),
    ownerId: pick(["ada", "bob", null]),
  });

  const writes = () =>
    pick<(guarded: any) => Promise<unknown>>([
      (guarded) => {
        const id = int(1, 8);
        return guarded.posts
          .delete({ where: { id } })
          .then(() => guarded.posts.insert({ id, ...values() }));
      },
      (guarded) =>
        guarded.posts.update({
          where: { id: { in: [int(1, 8), int(1, 8)] } },
          set: values(),
        }),
      (guarded) => guarded.posts.delete({ where: { id: int(1, 8) } }),
      (guarded) =>
        guarded.users.update({
          where: { id: pick(["ada", "bob"]) },
          set: { name: pick(["Ada", "Bob", "Cy"]) },
        }),
    ]);

  test("every subscriber has what the query answers", async () => {
    const { write, follow } = await setup();
    const callers: Caller[] = [{}, { userId: "ada" }, { userId: "bob" }];
    const open = Array.from({ length: 12 }, query).flatMap((q) =>
      callers.map((caller) => ({ q, caller, ...follow(q, caller) })),
    );

    for (let round = 0; round < 15; round++) {
      for (let i = int(1, 3); i > 0; i--) {
        await write(writes());
      }

      for (const { q, caller, settled } of open) {
        const { live, now } = await settled();
        expect({ round, q, caller, live }).toEqual({
          round,
          q,
          caller,
          live: now,
        });
      }
    }

    // the writes did reach them, so the comparison means something
    const changed = open.filter(({ results }) => results.length > 2);
    expect(changed.length).toBeGreaterThan(open.length / 2);
  }, 60_000);

  test("no subscriber ever gets a post hidden from it", async () => {
    const { write, follow, db } = await setup();
    const list = "{ posts(orderBy: { id: asc }) { id published ownerId } }";
    const bob = follow(list, { userId: "bob" });
    follow(list);
    follow(list, { userId: "ada" });

    for (let i = 0; i < 30; i++) {
      await write(writes());
    }

    // one post that is sure to be hidden, whatever came before
    await write((guarded) =>
      guarded.posts.update({
        where: { id: { in: [1, 2, 3, 4, 5, 6, 7, 8] } },
        set: { published: false, ownerId: "ada" },
      }),
    );
    await write((guarded) => guarded.posts.delete({ where: { id: 1 } }));
    await write((guarded) =>
      guarded.posts.insert({
        id: 1,
        rank: 1,
        published: false,
        ownerId: "ada",
      }),
    );

    const { live } = await bob.settled();
    expect(live).toEqual({ data: { posts: [] } });
    const stored: any = await db.execute(sql`select id from posts`);
    expect(stored.rows.length).toBeGreaterThan(0);

    const hidden = bob.results
      .flatMap(({ data }) => data.posts)
      .filter((post) => !post.published && post.ownerId !== "bob");
    expect(hidden).toEqual([]);
  });
});

// The README promises the result again whenever it may have changed, so also
// when the change is not in a row of the result.
describe("a subscriber hears of", () => {
  type Case = {
    query: string;
    caller?: Caller;
    write: (guarded: any) => Promise<unknown>;
    before: unknown;
    after: unknown;
  };

  async function check(
    { query, caller, write, before, after }: Case,
    ms = 700,
  ) {
    const api = await setup();
    const { settled } = api.follow(query, caller);
    expect((await settled()).live).toEqual({ data: before });
    await api.write(write);
    const { live, now } = await settled(ms);
    return { live, now, expected: { data: after } };
  }

  const page = "{ posts(orderBy: { rank: asc }, offset: 1, limit: 2) { id } }";
  const ids = (...list: number[]) => ({
    posts: list.map((id) => ({ id: `${id}` })),
  });

  const cases: Record<string, Case> = {
    "a deleted row before its page": {
      query: page,
      write: (guarded) => guarded.posts.delete({ where: { id: 1 } }),
      before: ids(2, 3),
      after: ids(3, 4),
    },
    "a row before its page that leaves the filter": {
      query:
        "{ posts(where: { title: { isNotNull: true } }, orderBy: { rank: asc }, offset: 1, limit: 2) { id } }",
      write: (guarded) =>
        guarded.posts.update({ where: { id: 1 }, set: { title: null } }),
      before: ids(2, 3),
      after: ids(3, 4),
    },
    "a related row its filter reads": {
      query:
        '{ posts(where: { owner: { name: { eq: "Ada" } } }, orderBy: { id: asc }) { id } }',
      write: (guarded) =>
        guarded.users.update({ where: { id: "bob" }, set: { name: "Ada" } }),
      before: ids(1, 3, 4),
      after: ids(1, 2, 3, 4),
    },
    "a related row its rule reads": {
      query: "{ posts(orderBy: { id: asc }) { id } }",
      caller: { adminsOnly: true },
      write: (guarded) =>
        guarded.users.update({ where: { id: "ada" }, set: { admin: false } }),
      before: ids(1, 3, 4),
      after: ids(),
    },
    "a new row related by its primary key": {
      query: '{ user(id: "ada") { profile { bio } } }',
      write: (guarded) => guarded.profiles.insert({ userId: "ada", bio: "hi" }),
      before: { user: { profile: null } },
      after: { user: { profile: { bio: "hi" } } },
    },
    "a deleted row before a page of related rows": {
      query:
        "{ post(id: 1) { comments(orderBy: { id: asc }, offset: 1) { id } } }",
      write: (guarded) => guarded.comments.delete({ where: { id: 1 } }),
      before: { post: { comments: [{ id: "3" }, { id: "4" }] } },
      after: { post: { comments: [{ id: "4" }] } },
    },
    "rows a foreign key deleted along with another": {
      query: "{ comments(orderBy: { id: asc }) { id } }",
      write: (guarded) => guarded.posts.delete({ where: { id: 1 } }),
      before: { comments: ["1", "2", "3", "4"].map((id) => ({ id })) },
      after: { comments: [{ id: "2" }] },
    },
    "the row it points at, once it exists": {
      query: "{ visits { visitor { name } } }",
      write: (guarded) =>
        guarded.users.insert({ id: "eve", name: "Eve", admin: false }),
      before: { visits: [{ visitor: null }] },
      after: { visits: [{ visitor: { name: "Eve" } }] },
    },
    "a related row that the filter of a relation reads": {
      query:
        '{ user(id: "ada") { posts(where: { comments: { text: { eq: "new" } } }) { id } } }',
      write: (guarded) =>
        guarded.comments.update({ where: { id: 3 }, set: { text: "new" } }),
      before: { user: { posts: [] } },
      after: { user: { posts: [{ id: "1" }] } },
    },
    "a changed row of a custom field": {
      query: '{ user(id: "ada") { firstPost { title } } }',
      write: (guarded) =>
        guarded.posts.update({ where: { id: 1 }, set: { title: "new" } }),
      before: { user: { firstPost: { title: "one" } } },
      after: { user: { firstPost: { title: "new" } } },
    },
  };

  test("rows deleted along with one the app deleted itself", async () => {
    const { r, db, follow } = await setup();
    const { settled } = follow("{ comments(orderBy: { id: asc }) { id } }");
    await settled();
    await db.delete(posts).where(eq(posts.id, 1));
    r.deleted("posts", [1]);
    const { live } = await settled(700);
    expect(live).toEqual({ data: { comments: [{ id: "2" }] } });
  });

  for (const [name, given] of Object.entries(cases)) {
    // the query itself answers right, so only the news is missing
    test(`${name}, and so does the query`, async () => {
      const { now, expected } = await check(given, 0);
      expect<unknown>(now).toEqual(expected);
    });

    test(name, async () => {
      const { live, expected } = await check(given);
      expect(text(live)).toBe(text(expected));
    });
  }
});
