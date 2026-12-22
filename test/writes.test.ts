import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { nanoid } from "../lib/ts/helpers";
import { makeDBForTest, makeSeededDBInstanceForTest } from "./db/db";

// A pool driver opens a transaction per write (`begin`); a driver without
// `begin` can't hold a connection, so a refused insert is deleted again and
// a refused update restored. Both must leave the same state behind.
describe.each([
  ["a pool (transactions)", false],
  ["a driver without begin (undo)", true],
] as const)("writes through abilities, on %s", async (_name, noBegin) => {
  const setup = async () => {
    const { db, data } = await makeSeededDBInstanceForTest();
    const me = data.users[0]!;
    const pool = db.$client as any;
    const begins: number[] = [];
    // the drizzle instance with another client under it: one that can't take
    // a connection of its own, or the pool, counting the connections taken
    const client = noBegin
      ? { query: (q: unknown) => pool.query(q) }
      : new Proxy(pool, {
          get: (target, key) =>
            key === "connect"
              ? (...args: unknown[]) => {
                  // pool.query connects with a callback; a transaction without
                  if (args.length === 0) {
                    begins.push(Date.now());
                  }

                  return target.connect(...args);
                }
              : Reflect.get(target, key),
        });

    const driverDb = new Proxy(db, {
      get: (target, key) =>
        key === "$client" ? client : Reflect.get(target, key),
    });

    const r = await rumble({
      db: driverDb,
      context: () => ({ userId: me.id }),
    });

    r.abilityBuilder.users.allow("read");

    r.abilityBuilder.posts
      .allow("read")
      .when({ columns: ["id", "title", "ownerId"] });

    // only posts of your own, and not their text
    r.abilityBuilder.posts.allow("create").when(({ userId }) => ({
      where: (p) => p.ownerId.eq(userId),
      columns: ["id", "title", "ownerId"],
    }));

    r.abilityBuilder.posts
      .allow("delete")
      .when(({ userId }) => ({ where: (p) => p.ownerId.eq(userId) }));

    // your own posts' titles and owners, and they must stay yours
    r.abilityBuilder.posts.allow("update").when(({ userId }) => ({
      where: (p) => p.ownerId.eq(userId),
      columns: ["id", "title", "ownerId"],
    }));

    r.implementObject({ table: "posts", refName: "Post" });
    r.implementObject({ table: "users", refName: "User" });
    r.implementQuery({ table: "posts" });

    r.mutationField("createPost", {
      type: "String",
      nullable: true,
      args: { owner: "String", text: { type: "String", nullable: true } },
      resolve: async ({ args, guarded: tools }) => {
        const values: Record<string, unknown> = {
          id: nanoid(),
          title: "new",
          ownerId: args.owner,
        };

        if (args.text) {
          values.text = args.text;
        }

        const post = await tools.posts.insert(values as any);
        return JSON.stringify(post);
      },
    });

    r.mutationField("deletePosts", {
      type: "Int",
      args: { owner: "String" },
      resolve: async ({ args, guarded: tools }) =>
        (await tools.posts.delete({ where: (p) => p.ownerId.eq(args.owner) }))
          .length,
    });

    r.mutationField("updatePost", {
      type: "String",
      nullable: true,
      args: {
        id: "String",
        title: { type: "String", nullable: true },
        text: { type: "String", nullable: true },
        owner: { type: "String", nullable: true },
      },
      resolve: async ({ args, guarded: tools }) => {
        const set: Record<string, unknown> = {};
        if (args.title) {
          set.title = args.title;
        }

        if (args.text) {
          set.text = args.text;
        }

        if (args.owner) {
          set.ownerId = args.owner;
        }

        const rows = await tools.posts.update({
          where: (p) => p.id.eq(args.id),
          set: set as any,
        });

        return JSON.stringify(rows);
      },
    });

    r.mutationField("touchEverything", {
      type: "Int",
      args: { write: "String", how: "String" },
      resolve: async ({ args, guarded: tools }) => {
        const where = {
          missing: undefined,
          null: null,
          nothing: () => undefined,
        }[args.how as "missing" | "null" | "nothing"];

        const write =
          args.write === "delete" ? tools.posts.delete : tools.posts.update;

        return (await (write as any)({ where, set: { title: "all" } })).length;
      },
    });

    const run = (query: string) =>
      r.execute({ query }, { userId: me.id }) as Promise<any>;

    return { run, me, data, db, begins };
  };

  test("inserts a row the caller may create, returning what it may read", async () => {
    const { run, me } = await setup();
    const res = await run(`mutation { createPost(owner: "${me.id}") }`);
    expect(res.errors).toBeUndefined();

    const post = JSON.parse(res.data.createPost);
    expect(post).toMatchObject({ title: "new", ownerId: me.id });
    expect(post).not.toHaveProperty("text");
  });

  test("rejects a row outside the condition and leaves nothing behind", async () => {
    const { run, data, db } = await setup();
    const other = data.users[1]!;
    const before = await db.$count((await import("./db/schema")).posts);
    const res = await run(`mutation { createPost(owner: "${other.id}") }`);
    expect(res.errors[0].message).toMatch(/Not allowed to create/);
    expect(await db.$count((await import("./db/schema")).posts)).toBe(before);
  });

  test("rejects a column the action does not grant", async () => {
    const { run, me } = await setup();
    const res = await run(
      `mutation { createPost(owner: "${me.id}", text: "hi") }`,
    );

    expect(res.errors[0].message).toMatch(/Not allowed to set `text`/);
  });

  test("deletes only rows the caller may delete", async () => {
    const { run, me, data } = await setup();
    const mine = data.posts.filter((p) => p.ownerId === me.id).length;
    const other = data.users.find((u) =>
      data.posts.some((p) => p.ownerId === u.id && u.id !== me.id),
    )!;

    expect(
      (await run(`mutation { deletePosts(owner: "${other.id}") }`)).data
        .deletePosts,
    ).toBe(0);

    expect(
      (await run(`mutation { deletePosts(owner: "${me.id}") }`)).data
        .deletePosts,
    ).toBe(mine);
  });

  test("updates only granted columns, and rows stay the caller's", async () => {
    const { run, me, data, db } = await setup();
    const { posts } = await import("./db/schema");
    const { eq } = await import("drizzle-orm");
    const post = data.posts.find((p) => p.ownerId === me.id)!;
    const other = data.users.find((u) => u.id !== me.id)!;
    const ok = await run(
      `mutation { updatePost(id: "${post.id}", title: "renamed") }`,
    );

    expect(ok.errors).toBeUndefined();
    expect(JSON.parse(ok.data.updatePost)[0].title).toBe("renamed");

    const text = await run(
      `mutation { updatePost(id: "${post.id}", text: "secret") }`,
    );

    expect(text.errors[0].message).toMatch(/Not allowed to set `text`/);

    // handing the post to someone else takes it out of the caller's rows
    const moved = await run(
      `mutation { updatePost(id: "${post.id}", owner: "${other.id}") }`,
    );

    expect(moved.errors[0].message).toMatch(/Not allowed to update/);

    const [row] = await db.select().from(posts).where(eq(posts.id, post.id));
    expect(row!.ownerId).toBe(me.id);
    expect(row!.text).toBe(post.text);
  });

  test("updates and deletes need a where", async () => {
    const { run, db } = await setup();
    const { posts } = await import("./db/schema");
    const before = await db.select().from(posts).orderBy(posts.id);
    for (const write of ["update", "delete"]) {
      for (const how of ["missing", "null", "nothing"]) {
        const res = await run(
          `mutation { touchEverything(write: "${write}", how: "${how}") }`,
        );

        expect(res.errors?.[0]?.message).toMatch(/needs `where`/);
      }
    }

    // and nothing was touched
    expect(await db.select().from(posts).orderBy(posts.id)).toEqual(before);
  });

  test("a refused write opens a transaction only where the driver can", async () => {
    const { run, data, begins } = await setup();
    const other = data.users[1]!;
    await run(`mutation { createPost(owner: "${other.id}") }`);
    expect(begins.length).toBe(noBegin ? 0 : 1);
  });

  test("a refused update leaves the row exactly as it was", async () => {
    const { run, me, data, db } = await setup();
    const { posts } = await import("./db/schema");
    const { eq } = await import("drizzle-orm");
    const post = data.posts.find((p) => p.ownerId === me.id)!;
    const other = data.users.find((u) => u.id !== me.id)!;
    // title and owner in one write: the title would stay without the undo
    const res = await run(
      `mutation { updatePost(id: "${post.id}", title: "stolen", owner: "${other.id}") }`,
    );

    expect(res.errors[0].message).toMatch(/Not allowed to update/);

    const [row] = await db.select().from(posts).where(eq(posts.id, post.id));
    expect(row).toEqual(post);
  });
});

test("several rows that set every column go in at once", async () => {
  const mood = pg.pgEnum("mood", ["good", "bad"]);
  const notes = pg.pgTable("notes", {
    id: pg.uuid().primaryKey(),
    text: pg.text().notNull(),
    mood: mood().notNull(),
    stars: pg.integer().notNull(),
    tags: pg.text().array().notNull(),
  });

  const db = await makeDBForTest(
    `create type mood as enum ('good', 'bad');
     create table notes (id uuid primary key, text text not null, mood mood not null, stars integer not null, tags text[] not null)`,
    defineRelations({ notes }, () => ({})),
  );

  const r = await rumble({ db });
  r.abilityBuilder.notes.allow(["read", "create"]);

  const rows = (["good", "bad"] as const).map((mood, i) => ({
    id: `00000000-0000-4000-8000-00000000000${i}`,
    text: `note ${i}`,
    mood,
    stars: i,
    tags: ["a", `b${i}`],
  }));

  r.queryField("insert", {
    type: "JSON",
    resolve: ({ guarded }) => guarded.notes.insert(rows) as any,
  });

  const { data, errors } = await r.execute({ query: "{ insert }" }, {});
  expect(errors).toBeUndefined();
  expect(data.insert).toEqual(rows);
});
