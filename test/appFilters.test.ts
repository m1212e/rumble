// `abilities.<table>.filter(action)`: what app code drops is gone on every way
// to a row.
import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { insideResolver } from "./insideResolver";
import { isolated } from "./isolated";

const users = pg.pgTable("users", { id: pg.text().primaryKey() });
const posts = pg.pgTable("posts", {
  id: pg.integer().primaryKey(),
  title: pg.text().notNull(),
  ownerId: pg.text("owner_id").notNull(),
});

const relations = defineRelations({ users, posts }, (r) => ({
  users: { posts: r.many.posts({ from: r.users.id, to: r.posts.ownerId }) },
  posts: { owner: r.one.users({ from: r.posts.ownerId, to: r.users.id }) },
}));

/**
 * Posts 1 (open) and 2 (secret). The filter of `action` drops the secret one.
 */
async function setup(action: string | string[], listAction?: string) {
  const db = await makeDBForTest(
    `create table users (id text primary key);
     create table posts (id integer primary key, title text not null, owner_id text not null);
     insert into users values ('ada'), ('bob');
     insert into posts values (1, 'open', 'ada'), (2, 'secret', 'bob');`,
    relations,
  );

  const r: any = await rumble({
    db,
    actions: ["read", "update", "delete", "list"],
  });
  r.abilities.users.allow("read");
  r.abilities.posts.allow(["read", "update", "delete", "list"]);
  r.abilities.posts
    .filter(action)
    .by(({ entities }: any) =>
      entities.filter((post: any) => post.title !== "secret"),
    );

  r.implementObject({ table: "users" });
  r.implementObject({ table: "posts" });
  r.implementQuery({ table: "users" });
  r.implementQuery({ table: "posts", ...(listAction && { listAction }) });
  r.implementCount({ table: "users" });
  r.implementCount({
    table: "posts",
    isAllowed: ({ context }: any) => context.mayCount ?? false,
  });

  const inResolver = insideResolver(r);
  return {
    inResolver,
    ask: async (query: string) => (await r.execute({ query }, {})).data,
    count: (context: object) => r.execute({ query: "{ postsCount }" }, context),
    stored: async () =>
      (await db.select().from(posts).orderBy(posts.id)).map((p) => p.title),
  };
}

const secret = '{ title: { eq: "secret" } }';

describe("a post the read filter drops", () => {
  test("is in no list, relation or guarded read", async () => {
    const { ask, inResolver } = await setup("read");
    expect(
      await ask(
        "{ posts { title } users(orderBy: { id: asc }) { posts { title } } }",
      ),
    ).toEqual({
      posts: [{ title: "open" }],
      users: [{ posts: [{ title: "open" }] }, { posts: [] }],
    });

    const found: any = await inResolver((guarded) => guarded.posts.findMany());
    expect(found.map((post: any) => post.title)).toEqual(["open"]);
  });

  test("can't be found by a filter of its owner", async () => {
    const { ask } = await setup("read");
    expect(
      await ask(
        `{ users(where: { posts: ${secret} }) { id } usersCount(where: { posts: ${secret} }) }`,
      ),
    ).toEqual({ users: [], usersCount: 0 });
  });

  test("is not in a list with an action of its own", async () => {
    const { ask } = await setup("read", "list");
    expect(await ask("{ posts { title } }")).toEqual({
      posts: [{ title: "open" }],
    });
  });
});

describe("a filter runs once, on the page the database returned", () => {
  const page = async (args: string) => {
    const { ask } = await setup("read");
    return ask(`{ posts(orderBy: { id: desc }, ${args}) { title } }`);
  };

  test("so the page is shorter", async () => {
    expect(await page("limit: 2")).toEqual({ posts: [{ title: "open" }] });
    expect(await page("limit: 1")).toEqual({ posts: [] });
  });

  test("and an offset counts the dropped rows", async () => {
    expect(await page("limit: 1, offset: 1")).toEqual({
      posts: [{ title: "open" }],
    });
  });
});

describe("a count", () => {
  test("is up to `isAllowed`, and includes what the filter drops", async () => {
    const { count, inResolver } = await setup("read");
    const refused = await count({ mayCount: false });
    expect(refused.errors[0].extensions.code).toBe("FORBIDDEN");

    const { data } = await count({ mayCount: true });
    expect(data).toEqual({ postsCount: 2 });
    expect(await inResolver((guarded) => guarded.posts.count())).toBe(2);
  });

  test("without `isAllowed` is refused next to a filter", async () => {
    const db = await makeDBForTest(
      `create table users (id text primary key);
       create table posts (id integer primary key, title text not null, owner_id text not null);`,
      relations,
    );

    const build = async (options: object) => {
      const r: any = await rumble({ db, actions: ["read", "list"] });
      r.abilities.posts.allow(["read", "list"]);
      r.abilities.posts.filter("read").by(({ entities }: any) => entities);
      r.implementObject({ table: "posts" });
      r.implementCount({ table: "posts", ...options });
      return r.sdl();
    };

    for (const options of [{}, { listAction: "list" }]) {
      expect(build(options)).rejects.toThrow("say with `isAllowed`");
    }

    expect(await build({ isAllowed: () => true })).toContain("postsCount");
  });
});

describe("a post the filter of writes drops", () => {
  test("is not updated", async () => {
    const { inResolver, stored } = await setup("update");
    await inResolver((guarded) =>
      guarded.posts.update({ where: { id: 2 }, set: { title: "changed" } }),
    ).catch(() => {});

    expect(await stored()).toEqual(["open", "secret"]);
  });

  test("is not deleted", async () => {
    const { inResolver, stored } = await setup("delete");
    await inResolver((guarded) =>
      guarded.posts.delete({ where: { id: 2 } }),
    ).catch(() => {});

    expect(await stored()).toEqual(["open", "secret"]);
  });
});

describe("a filter through many relations", () => {
  test("is quick with a few", async () => {
    const { ms, data } = await isolated("nestedFilter", ["6"]);
    expect(data).toEqual({ usersCount: 0 });
    expect(ms).toBeLessThan(1000);
  });

  test("is quick or refused with 40", async () => {
    const { ms } = await isolated("nestedFilter", ["40"], { ms: 4000 });
    expect(ms).toBeLessThan(1000);
  });
});
