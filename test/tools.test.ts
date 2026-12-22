// The tools resolvers get: reads through the caller's abilities, `where`
// handling, ability filters, and nested transactions.
import { describe, expect, test } from "bun:test";
import { eq } from "drizzle-orm";
import { Filter, rumble } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";
import * as schema from "./db/schema";

/** An instance with one query field running whatever the test hands it. */
async function setup() {
  const { db, data } = await makeSeededDBInstanceForTest();
  // the user with the most posts
  const owners = Map.groupBy(data.posts, (p) => p.ownerId);
  const me = data.users.reduce((a, b) =>
    (owners.get(b.id)?.length ?? 0) > (owners.get(a.id)?.length ?? 0) ? b : a,
  );
  const r = await rumble({ db });
  r.abilityBuilder.users.allow("read");
  // own posts only, for every action
  r.abilityBuilder.posts
    .allow(["read", "update", "create", "delete"])
    .when(({ userId }) => ({ where: (p) => p.ownerId.eq(userId) }));
  r.implementObject({ table: "posts" });
  r.implementQuery({ table: "posts" });
  let body: (tools: any) => Promise<unknown> = async () => null;
  r.queryField("run", {
    type: "JSON",
    nullable: true,
    resolve: async ({ ...tools }) => body(tools),
  });
  /** Runs `fn` with the request tools; resolves to its result or throws its error. */
  const run = async <T>(fn: (tools: any) => Promise<T>): Promise<T> => {
    body = fn;
    const res: any = await r.execute({ query: "{ run }" }, {
      userId: me.id,
    } as any);
    if (res.errors) throw new Error(res.errors[0].message);
    return res.data.run;
  };
  const mine = data.posts
    .filter((p) => p.ownerId === me.id)
    .sort((a, b) => a.id.localeCompare(b.id));
  return { r, db, data, me, mine, run };
}

describe("reads", () => {
  test("findFirst answers one row the caller may read, or nothing", async () => {
    const { run, mine, data, me } = await setup();
    const other = data.posts.find((p) => p.ownerId !== me.id)!;
    const first = await run(({ db }) =>
      db.posts.findFirst({ where: (p: any) => p.id.eq(mine[0]!.id) }),
    );
    expect(first).toMatchObject({ id: mine[0]!.id, title: mine[0]!.title });
    // not the caller's: none, as if it did not exist
    expect(
      await run(({ db }) =>
        db.posts.findFirst({ where: (p: any) => p.id.eq(other.id) }),
      ),
    ).toBeNull();
    // without options: some row of the caller's
    const any: any = await run(({ db }) => db.posts.findFirst());
    expect(mine.map((p) => p.id)).toContain(any.id);
  });

  test("count counts only what the caller may read", async () => {
    const { run, mine } = await setup();
    expect(await run(({ db }) => db.posts.count())).toBe(mine.length);
    expect(
      await run(({ db }) =>
        db.posts.count({ where: (p: any) => p.id.eq(mine[0]!.id) }),
      ),
    ).toBe(1);
  });

  test("findMany pages with limit and offset", async () => {
    const { run, mine } = await setup();
    expect(mine.length).toBeGreaterThan(1);
    const all: any = await run(({ db }) => db.posts.findMany());
    const page: any = await run(({ db }) =>
      db.posts.findMany({ limit: 1, offset: 1 }),
    );
    expect(all).toHaveLength(mine.length);
    expect(page).toEqual([all[1]]);
  });

  test("where takes a filter, a function of the fields or drizzle's filter object", async () => {
    const { run, mine } = await setup();
    const byFilter: any = await run(async ({ db }) =>
      db.posts.findMany({ where: Filter.always() }),
    );
    expect(byFilter).toHaveLength(mine.length);
    const byObject: any = await run(({ db }) =>
      db.posts.findMany({ where: { id: mine[0]!.id } }),
    );
    expect(byObject.map((p: any) => p.id)).toEqual([mine[0]!.id]);
    const reject = (where: unknown, message: string) =>
      expect(
        run(({ db }) => db.posts.findMany({ where } as any)),
      ).rejects.toThrow(message);
    await reject(42, 'rumble: expected a filter for "posts", got 42');
    await reject(
      { notAField: 1 },
      'rumble: unknown filter field "notAField" on "posts"',
    );
    await reject({ id: { equals: "x" } }, 'unknown filter operator "equals"');
    await reject({ id: null }, "use `{ isNull: true }`");
    await reject(
      { id: { arrayContains: ["x"] } },
      "`arrayContains` is not supported",
    );
    await reject({ RAW: () => undefined }, "`RAW` filters are not supported");
    await reject({ OR: {} }, "`OR` in a filter needs a non-empty list");
    await reject({ author: [] }, "expected a filter object, got []");
    await reject({ OR: [undefined] }, "unexpected `undefined` in a filter");
  });

  test("ability filters narrow a read to what an action allows", async () => {
    const { run, mine } = await setup();
    const ids: any = await run(async ({ db, abilities }) => {
      const canUpdate = await abilities.posts.filter("update");
      return (await db.posts.findMany({ where: canUpdate })).map(
        (p: any) => p.id,
      );
    });
    expect(ids.sort()).toEqual(mine.map((p) => p.id));
  });

  test("application filters apply to reads in resolvers too", async () => {
    const { r, run, mine } = await setup();
    const dropped = mine[0]!.id;
    r.abilityBuilder.posts
      .filter("read")
      .by(({ entities }) => entities.filter((p) => p.id !== dropped));
    const ids: any = await run(async ({ db }) =>
      (await db.posts.findMany()).map((p: any) => p.id),
    );
    expect(ids.sort()).toEqual(
      mine.filter((p) => p.id !== dropped).map((p) => p.id),
    );
  });
});

describe("…OrThrow", () => {
  test("they answer like their plain twins, or throw NOT_FOUND", async () => {
    const { run, mine, data, me } = await setup();
    const other = data.posts.find((p) => p.ownerId !== me.id)!;
    const where = (id: string) => ({ where: (p: any) => p.id.eq(id) });
    expect(
      await run(({ db }) => db.posts.findFirstOrThrow(where(mine[0]!.id))),
    ).toMatchObject({ id: mine[0]!.id });
    // a row the caller can't see counts as missing
    for (const call of [
      (db: any) => db.posts.findFirstOrThrow(where(other.id)),
      (db: any) =>
        db.posts.updateOrThrow({ ...where(other.id), set: { title: "x" } }),
      (db: any) => db.posts.deleteOrThrow(where(other.id)),
    ]) {
      await expect(run(({ db }) => call(db))).rejects.toThrow(
        "No matching `posts` row",
      );
    }
    const [updated]: any = await run(({ db }) =>
      db.posts.updateOrThrow({ ...where(mine[0]!.id), set: { title: "new" } }),
    );
    expect(updated).toMatchObject({ id: mine[0]!.id, title: "new" });
    const deleted: any = await run(({ db }) =>
      db.posts.deleteOrThrow(where(mine[0]!.id)),
    );
    expect(deleted.map((p: any) => p.id)).toEqual([mine[0]!.id]);
  });
});

describe("writes", () => {
  test("insert takes one row or many and answers in kind", async () => {
    const { run, me, db } = await setup();
    const one: any = await run(({ db }) =>
      db.posts.insert({ id: "new-1", title: "one", ownerId: me.id }),
    );
    expect(one).toMatchObject({ id: "new-1", title: "one" });
    const many: any = await run(({ db }) =>
      db.posts.insert([
        { id: "new-2", title: "two", ownerId: me.id },
        { id: "new-3", title: "three", ownerId: me.id },
      ]),
    );
    expect(many.map((p: any) => p.id)).toEqual(["new-2", "new-3"]);
    const stored = await db
      .select({ id: schema.posts.id })
      .from(schema.posts)
      .where(eq(schema.posts.ownerId, me.id));
    expect(stored.map((p) => p.id)).toEqual(
      expect.arrayContaining(["new-1", "new-2", "new-3"]),
    );
  });
});

describe("transactions", () => {
  test("a nested transaction is a savepoint: its failure undoes only itself", async () => {
    const { run, mine, db } = await setup();
    const [a, b] = mine;
    const outcome = await run(({ transaction }) =>
      transaction(async (outer: any) => {
        await outer.db.posts.update({
          where: (p: any) => p.id.eq(a!.id),
          set: { title: "outer" },
        });
        const inner = await outer
          .transaction(async (nested: any) => {
            // the nested tools run on the outer transaction's drizzle
            expect(nested.drizzle).not.toBe(outer.drizzle);
            await nested.db.posts.update({
              where: (p: any) => p.id.eq(b!.id),
              set: { title: "inner" },
            });
            throw new Error("undo inner");
          })
          .catch((e: Error) => e.message);
        return inner;
      }),
    );
    expect(outcome).toBe("undo inner");
    const titles = Object.fromEntries(
      (
        await db
          .select({ id: schema.posts.id, title: schema.posts.title })
          .from(schema.posts)
      ).map((p) => [p.id, p.title]),
    );
    expect(titles[a!.id]).toBe("outer");
    expect(titles[b!.id]).toBe(b!.title);
  });

  test("a nested transaction that succeeds commits with its outer one", async () => {
    const { run, mine, db } = await setup();
    await run(({ transaction }) =>
      transaction((outer: any) =>
        outer.transaction((nested: any) =>
          nested.db.posts.update({
            where: (p: any) => p.id.eq(mine[0]!.id),
            set: { title: "nested commit" },
          }),
        ),
      ),
    );
    const [row] = await db
      .select({ title: schema.posts.title })
      .from(schema.posts)
      .where(eq(schema.posts.id, mine[0]!.id));
    expect(row!.title).toBe("nested commit");
  });

  test("transactions need drizzle's node-postgres driver", async () => {
    const { db, data } = await makeSeededDBInstanceForTest();
    // a drizzle whose transactions hand out no pg client, like other drivers
    const other: typeof db = Object.create(db, {
      transaction: { value: (fn: (tx: unknown) => unknown) => fn({}) },
    });
    const r = await rumble({ db: other });
    r.abilityBuilder.posts.allow("read");
    r.implementObject({ table: "posts" });
    r.implementQuery({ table: "posts" });
    r.queryField("tx", {
      type: "String",
      nullable: true,
      resolve: ({ transaction }) => transaction(async () => "ran"),
    });
    const res: any = await r.execute({ query: "{ tx }" }, {} as any);
    expect(res.errors?.[0]?.message).toBe(
      "rumble: transactions need drizzle's node-postgres driver",
    );
    // reads outside a transaction still work
    const posts: any = await r.execute(
      { query: "{ posts { id } }" },
      {} as any,
    );
    expect(posts.data.posts).toHaveLength(data.posts.length);
  });
});
