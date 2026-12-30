import { describe, expect, test } from "bun:test";
import { defineRelations, eq, sql } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { alias } from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest, makeSeededDBInstanceForTest } from "./db/db";
import * as schema from "./db/schema";
import { insideResolver } from "./insideResolver";
import { nanoid } from "./nanoid";
import { until } from "./until";

// A lost connection emits `error`, and Node ends the process when nobody listens.
test("somebody listens for errors of the connection a guarded write holds", async () => {
  const jobs = pg.pgTable("jobs", {
    id: pg.integer().primaryKey(),
    note: pg.text(),
  });

  const db = await makeDBForTest(
    "create table jobs (id int primary key, note text); insert into jobs values (1, 'a');",
    defineRelations({ jobs }, () => ({})),
  );

  let connection: any;
  (db.$client as any).on("acquire", (client: any) => {
    connection = client;
  });

  const listeners = () => connection.listenerCount("error");
  let during: number | undefined;
  const r: any = await rumble({ db });
  r.abilities.jobs.allow(["read", "update"]);
  r.abilities.jobs.filter("update").by(({ entities }: any) => {
    during = listeners();
    return entities;
  });

  r.implementObject({ table: "jobs" });
  r.implementQuery({ table: "jobs" });
  await insideResolver(r)((guarded) =>
    guarded.jobs.updateOne({ where: { id: 1 }, set: { note: "b" } }),
  );

  expect(during).toBe(1);
  // the pool's own
  expect(listeners()).toBe(1);
});

describe("the config of a transaction", () => {
  const counters = pg.pgTable("counters", {
    id: pg.integer().primaryKey(),
    value: pg.integer().notNull(),
  });

  const setup = async () => {
    const db = await makeDBForTest(
      "create table counters (id int primary key, value int not null); insert into counters values (1, 0);",
      defineRelations({ counters }, () => ({})),
    );

    const r = await rumble({ db });
    r.abilities.counters.allow(["read", "update"]);
    r.implementObject({ table: "counters" });
    return { db, r };
  };

  test("sets the isolation level", async () => {
    const { r } = await setup();
    r.queryField("level", {
      type: "String",
      resolve: ({ transaction }) =>
        transaction(
          async ({ tx }) => {
            const level = sql<string>`current_setting('transaction_isolation')`;
            const [row] = await tx.select({ level }).from(counters);
            return row!.level;
          },
          { isolationLevel: "serializable" },
        ),
    });

    expect(await r.execute({ query: "{ level }" }, {})).toEqual({
      data: { level: "serializable" },
    });
  });

  test("a row that others changed meanwhile is a CONFLICT", async () => {
    const { db, r } = await setup();
    r.implementQuery({ table: "counters" });
    r.mutationField("increase", {
      type: "Boolean",
      resolve: ({ transaction }) =>
        transaction(
          async ({ guarded }) => {
            const [counter] = await guarded.counters.findMany();
            await db.update(counters).set({ value: 5 });
            await guarded.counters.update({
              where: { id: 1 },
              set: { value: counter!.value + 1 },
            });

            return true;
          },
          { isolationLevel: "repeatable read" },
        ),
    });

    const { errors } = await r.execute({ query: "mutation { increase }" }, {});
    expect(errors?.[0]?.extensions?.code).toBe("CONFLICT");
    expect(await db.select().from(counters)).toEqual([{ id: 1, value: 5 }]);
  });

  test("so is one that only shows at the commit", async () => {
    const { db, r } = await setup();
    r.implementQuery({ table: "counters" });
    r.mutationField("skewed", {
      type: "Boolean",
      resolve: ({ transaction }) => {
        // each reads what the other writes
        const both = [1, 2].map(async (id, _, { length }) => {
          await transaction(
            async ({ tx }) => {
              await tx.select().from(counters);
              arrived += 1;
              await until(() => arrived === length);
              await tx.insert(counters).values({ id: id + 10, value: 0 });
            },
            { isolationLevel: "serializable" },
          );
        });

        return Promise.all(both).then(() => true);
      },
    });

    let arrived = 0;
    const { errors } = await r.execute({ query: "mutation { skewed }" }, {});
    expect(errors?.[0]?.extensions?.code).toBe("CONFLICT");
    expect(await db.select().from(counters)).toHaveLength(2);
  });

  test("is refused inside of another", async () => {
    const { r } = await setup();
    r.queryField("nested", {
      type: "Boolean",
      resolve: ({ transaction }) =>
        transaction(({ transaction: inner }) =>
          inner(async () => true, { isolationLevel: "serializable" }),
        ),
    });

    const { errors } = await r.execute({ query: "{ nested }" }, {});
    expect(errors?.[0]?.message).toContain("takes no config");
  });
});

test("ability SQL keeps lists one value and takes an alias", async () => {
  const items = pg.pgTable("items", {
    id: pg.integer().primaryKey(),
    name: pg.text().notNull(),
    tags: pg.text().array().notNull(),
  });

  const db = await makeDBForTest(
    `create table items (id int primary key, name text not null, tags text[] not null);
     insert into items values (1, 'a', '{x,y}'), (2, 'b', '{x,y}'), (3, 'a', '{x}');`,
    defineRelations({ items }, () => ({})),
  );

  const r = await rumble({ db });
  r.abilities.items
    .allow("read")
    .when({ where: { tags: { eq: ["x", "y"] }, name: { in: ["a", "c"] } } });

  r.implementObject({ table: "items" });
  r.queryField("ids", {
    type: ["Int"],
    resolve: async ({ guarded }) => {
      const canRead = await guarded.items.sql("read");
      const other = alias(items, "other");
      const own = await db.select().from(items).where(canRead());
      const aliased = await db.select().from(other).where(canRead(other));
      return [...own, ...aliased].map((item) => item.id);
    },
  });

  expect(await r.execute({ query: "{ ids }" }, {})).toEqual({
    data: { ids: [1, 1] },
  });
});

describe("drizzle in custom resolvers", async () => {
  const setup = async (published: string[] = []) => {
    const { db, data } = await makeSeededDBInstanceForTest();
    const me = data.users[0]!;
    const r = await rumble({
      db,
      context: () => ({ userId: me.id }),
      pubsub: { publish: (m) => void published.push(m), subscribe: () => {} },
      subscriptionDebounceMs: 0,
    });

    r.abilities.users.allow("read");

    r.abilities.posts
      .allow(["read", "update"])
      .when(({ context: { userId } }) => ({
        where: (p) => p.ownerId.eq(userId),
      }));

    r.abilities.comments.allow("read").when(({ context: { userId } }) => ({
      where: (c) => c.post.ownerId.eq(userId),
    }));

    r.implementObject({ table: "posts" });
    r.implementObject({ table: "users" });
    r.implementObject({ table: "comments" });
    r.implementQuery({ table: "posts" });
    return { r, db, me, data };
  };

  test("ability filters are Drizzle conditions", async () => {
    const { r, db, me, data } = await setup();
    r.queryField("check", {
      type: "String",
      resolve: async ({ guarded }) => {
        const canRead = await guarded.posts.sql("read");
        const selected = await db.select().from(schema.posts).where(canRead());
        const related = await db.query.posts.findMany({
          where: { RAW: canRead },
          with: { comments: true },
        });

        const comments = await db.query.comments.findMany({
          where: { RAW: await guarded.comments.sql("read") },
        });

        return JSON.stringify({ selected, related, comments });
      },
    });

    const res: any = await r.execute({ query: "{ check }" }, { userId: me.id });
    expect(res.errors).toBeUndefined();

    const { selected, related, comments } = JSON.parse(res.data.check);
    const mine = data.posts.filter((p) => p.ownerId === me.id);
    expect(mine.length).toBeGreaterThan(0);

    expect(selected.map((p: any) => p.id).sort()).toEqual(
      mine.map((p) => p.id).sort(),
    );

    expect(related.length).toBe(mine.length);

    const ids = new Set(mine.map((p) => p.id));
    const expected = data.comments.filter((c) => ids.has(c.postId));
    expect(comments.length).toBe(expected.length);
  });

  test("engine and drizzle share one transaction", async () => {
    const published: string[] = [];
    const { r, db, me, data } = await setup(published);
    const post = data.posts.find((p) => p.ownerId === me.id)!;
    r.mutationField("retitle", {
      type: "Boolean",
      args: { fail: "Boolean" },
      resolve: ({ args, transaction }) =>
        transaction(async ({ guarded: tools, tx }) => {
          await tools.posts.update({
            where: (p) => p.id.eq(post.id),
            set: { title: "inside" },
          });

          await tx
            .update(schema.users)
            .set({ firstName: "Tx" })
            .where(eq(schema.users.id, me.id));

          // the engine reads its own uncommitted write
          const [seen] = await tools.posts.findMany({
            where: (p) => p.id.eq(post.id),
          });

          expect(seen?.title).toBe("inside");
          expect(published).toEqual([]);

          if (args.fail) {
            throw new Error("undo");
          }

          return true;
        }),
    });

    const run = (fail: boolean) =>
      r.execute(
        { query: `mutation { retitle(fail: ${fail}) }` },
        { userId: me.id },
      ) as Promise<any>;

    const state = async () => ({
      title: (await db.query.posts.findFirst({ where: { id: post.id } }))
        ?.title,
      name: (await db.query.users.findFirst({ where: { id: me.id } }))
        ?.firstName,
    });

    const failed = await run(true);
    expect(failed.errors?.[0]).toBeDefined();
    expect(await state()).toEqual({ title: post.title, name: me.firstName });
    expect(published).toEqual([]);

    const ok = await run(false);
    expect(ok.errors).toBeUndefined();
    expect(await state()).toEqual({ title: "inside", name: "Tx" });
    expect(published.join("\n")).toContain("posts;update");
  });

  test("abilities still hold inside a transaction", async () => {
    const { r, me, data } = await setup();
    const other = data.posts.find((p) => p.ownerId !== me.id)!;
    r.mutationField("steal", {
      type: "Int",
      resolve: ({ transaction }) =>
        transaction(
          async ({ guarded: tools }) =>
            (
              await tools.posts.update({
                where: (p) => p.id.eq(other.id),
                set: { title: "x" },
              })
            ).length,
        ),
    });

    const res: any = await r.execute(
      { query: "mutation { steal }" },
      { userId: me.id },
    );

    expect(res.data?.steal ?? 0).toBe(0);
  });

  test("the engine's own transactions stay on one connection", async () => {
    const { r, db, me } = await setup();
    // tag the pool's connections to see which one ran each statement
    const pool = db.$client as any;
    const busy: Promise<unknown>[] = [];
    const log: [number, string][] = [];
    const connect = pool.connect.bind(pool);
    let next = 0;
    pool.connect = (...args: any[]) => {
      const tag = (client: any) => {
        client.tag ??= ++next;

        if (!client.logged) {
          client.logged = true;

          const query = client.query.bind(client);
          client.query = (q: any, ...rest: any[]) => {
            const sql = String(q?.text ?? q);
            log.push([client.tag, sql]);

            const result = query(q, ...rest);
            // right after BEGIN, other work wants a connection too
            if (sql.startsWith("BEGIN")) {
              result.then(() => busy.push(pool.query("select pg_sleep(0.1)")));
            }

            return result;
          };
        }

        return client;
      };

      const cb = args[0];
      if (typeof cb === "function") {
        return connect((e: any, c: any, done: any) => cb(e, c && tag(c), done));
      }

      return connect().then(tag);
    };

    r.abilities.posts.allow("delete");

    r.mutationField("clear", {
      type: "Int",
      resolve: async ({ guarded: tools }) =>
        // deleting posts deletes their comments first, in a transaction
        (await tools.posts.delete({ where: (p) => p.ownerId.eq(me.id) }))
          .length,
    });

    const res: any = await r.execute(
      { query: "mutation { clear }" },
      { userId: me.id },
    );

    await Promise.all(busy);
    expect(res.data.clear).toBeGreaterThan(0);

    const begin = log.findIndex(([, sql]) => sql.startsWith("BEGIN"));
    const commit = log.findIndex(([, sql]) => sql.startsWith("COMMIT"));
    expect(begin).toBeGreaterThanOrEqual(0);

    const inside = log
      .slice(begin, commit + 1)
      .filter(([, sql]) => !sql.includes("pg_sleep"));

    expect(new Set(inside.map(([tag]) => tag)).size).toBe(1);
  });

  test("concurrent requests run their statements at once", async () => {
    const { r, db, me } = await setup();
    const pool = db.$client as any;
    const query = pool.query.bind(pool);
    let running = 0;
    let most = 0;
    pool.query = async (...args: any[]) => {
      running++;
      most = Math.max(most, running);

      try {
        await new Promise((done) => setTimeout(done, 20));
        return await query(...args);
      } finally {
        running--;
      }
    };

    await Promise.all(
      Array.from({ length: 6 }, () =>
        r.execute({ query: "{ posts { id } }" }, { userId: me.id }),
      ),
    );

    expect(most).toBeGreaterThan(1);
  });
});

describe("the transactions rumble opens for writes", async () => {
  /**
   * rumble over the seeded pool, seeing the connections it takes for transactions.
   */
  const setup = async (wrap?: (connection: any) => any) => {
    const { db, data } = await makeSeededDBInstanceForTest();
    const me = data.users[0]!;
    const pool = db.$client as any;
    let held = 0;
    let most = 0;
    const released: (boolean | undefined)[] = [];
    const client = new Proxy(pool, {
      get: (target, key) =>
        key === "connect"
          ? async (...args: unknown[]) => {
              // pool.query connects with a callback; a transaction without
              if (args.length) {
                return target.connect(...args);
              }

              const connection = await target.connect();
              held++;
              most = Math.max(most, held);

              const release = connection.release.bind(connection);
              connection.release = (failed?: boolean) => {
                held--;
                released.push(failed);
                return release(failed);
              };

              return wrap ? wrap(connection) : connection;
            }
          : Reflect.get(target, key),
    });

    const r = await rumble({
      db: new Proxy(db, {
        get: (target, key) =>
          key === "$client" ? client : Reflect.get(target, key),
      }),
      context: () => ({ userId: me.id }),
    });

    r.abilities.posts.allow("read");

    r.abilities.posts.allow("create").when(({ context: { userId } }) => ({
      where: (p) => p.ownerId.eq(userId),
    }));

    r.implementObject({ table: "posts" });
    r.implementQuery({ table: "posts" });

    r.mutationField("createPost", {
      type: "Boolean",
      args: { id: "String", owner: "String" },
      resolve: async ({ args, guarded: tools }) => {
        await tools.posts.insert({
          id: args.id,
          title: "t",
          text: "x",
          ownerId: args.owner,
        } as any);

        return true;
      },
    });

    const count = async (ids: string[]) =>
      (await db.query.posts.findMany({ where: { id: { in: ids } } })).map(
        (p) => p.id,
      );

    return {
      r,
      me,
      data,
      count,
      max: pool.options.max as number,
      stats: () => ({ most, held, released }),
    };
  };

  test("no more at once than the pool has connections", async () => {
    const { r, me, count, max, stats } = await setup();
    const ids = Array.from({ length: max * 4 }, () => nanoid());
    const results: any[] = await Promise.all(
      ids.map((id) =>
        r.execute(
          { query: `mutation { createPost(id: "${id}", owner: "${me.id}") }` },
          { userId: me.id },
        ),
      ),
    );

    expect(results.every((res) => res.errors === undefined)).toBe(true);
    expect((await count(ids)).sort()).toEqual(ids.sort());
    expect(stats().most).toBeGreaterThan(0);
    expect(stats().most).toBeLessThanOrEqual(max);
    expect(stats().held).toBe(0);
  });

  test("a connection that breaks mid-way is released as broken", async () => {
    // from the insert on, the connection is gone: the rollback fails too
    const { r, me, count, stats } = await setup((connection) => {
      const query = connection.query.bind(connection);
      let dead = false;
      connection.query = (q: any, ...rest: unknown[]) => {
        if (/^\s*insert/i.test(String(q?.text ?? q))) {
          dead = true;
        }

        return dead
          ? Promise.reject(new Error("Connection terminated unexpectedly"))
          : query(q, ...rest);
      };

      return connection;
    });

    const id = nanoid();
    const res: any = await r.execute(
      { query: `mutation { createPost(id: "${id}", owner: "${me.id}") }` },
      { userId: me.id },
    );

    expect(res.errors?.[0]).toBeDefined();
    expect(await count([id])).toEqual([]);
    expect(stats().held).toBe(0);
    expect(stats().released).toEqual([true]);
  });

  test("a failed write on a working connection hands it back as fine", async () => {
    const { r, me, data, stats } = await setup();
    const other = data.users.find((u) => u.id !== me.id)!;
    const res: any = await r.execute(
      {
        query: `mutation { createPost(id: "${nanoid()}", owner: "${other.id}") }`,
      },
      { userId: me.id },
    );

    expect(res.errors?.[0]?.message).toMatch(/Not allowed to create/);
    // rolled back, not closed
    expect(stats().released).toEqual([false]);
  });

  test("writes inside one transaction take turns: a refused one undoes only itself", async () => {
    const { r, me, data, count } = await setup();
    const other = data.users.find((u) => u.id !== me.id)!;
    const ok = nanoid();
    const refused = nanoid();
    r.mutationField("both", {
      type: "String",
      resolve: ({ transaction }) =>
        transaction(async ({ guarded: tools }) => {
          const results = await Promise.allSettled(
            [
              [ok, me.id],
              [refused, other.id],
            ].map(([id, ownerId]) =>
              tools.posts.insert({ id, title: "t", text: "x", ownerId } as any),
            ),
          );

          return results.map((r) => r.status).join(",");
        }),
    });

    const res: any = await r.execute(
      { query: "mutation { both }" },
      { userId: me.id },
    );

    expect(res.errors).toBeUndefined();
    expect(res.data.both).toBe("fulfilled,rejected");
    expect(await count([ok, refused])).toEqual([ok]);
  });
});
