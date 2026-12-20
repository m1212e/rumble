import { describe, expect, test } from "bun:test";
import { eq } from "drizzle-orm";
import { rumble } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";
import * as schema from "./db/schema";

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
    r.abilityBuilder.users.allow("read");
    r.abilityBuilder.posts
      .allow(["read", "update"])
      .when(({ userId }) => ({ where: (p) => p.ownerId.eq(userId) }));
    r.abilityBuilder.comments
      .allow("read")
      .when(({ userId }) => ({ where: (c) => c.post.ownerId.eq(userId) }));
    r.implementObject({ table: "posts" });
    r.implementObject({ table: "users" });
    r.implementObject({ table: "comments" });
    r.implementQuery({ table: "posts" });
    return { r, db, me, data };
  };

  test("ability filters are Drizzle conditions", async () => {
    const { r, db, me, data } = await setup();
    r.queryField("check", {
      type: "String!",
      resolve: async (_root, _args, _ctx, { abilities }) => {
        const canRead = await abilities.posts.sql("read");
        const selected = await db.select().from(schema.posts).where(canRead());
        const related = await db.query.posts.findMany({
          where: { RAW: canRead },
          with: { comments: true },
        });
        const comments = await db.query.comments.findMany({
          where: { RAW: await abilities.comments.sql("read") },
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
      type: "Boolean!",
      args: { fail: "Boolean!" },
      resolve: (_root, args, _ctx, { transaction }) =>
        transaction(async ({ db: tools, drizzle }) => {
          await tools.posts.update({
            where: (p) => p.id.eq(post.id),
            set: { title: "inside" },
          });
          await drizzle
            .update(schema.users)
            .set({ firstName: "Tx" })
            .where(eq(schema.users.id, me.id));
          // the engine reads its own uncommitted write
          const [seen] = await tools.posts.findMany({
            where: (p) => p.id.eq(post.id),
          });
          expect(seen?.title).toBe("inside");
          expect(published).toEqual([]);
          if (args.fail) throw new Error("undo");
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
      type: "Int!",
      resolve: (_root, _args, _ctx, { transaction }) =>
        transaction(
          async ({ db: tools }) =>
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
            if (sql.startsWith("BEGIN"))
              result.then(() => busy.push(pool.query("select pg_sleep(0.1)")));
            return result;
          };
        }
        return client;
      };
      const cb = args[0];
      if (typeof cb === "function")
        return connect((e: any, c: any, done: any) => cb(e, c && tag(c), done));
      return connect().then(tag);
    };
    r.abilityBuilder.posts.allow("delete");
    r.mutationField("clear", {
      type: "Int!",
      resolve: async (_root, _args, _ctx, { db: tools }) =>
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
