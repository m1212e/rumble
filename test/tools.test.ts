// The tools resolvers get: reads through the caller's abilities, `where`
// handling, ability filters, and nested transactions.
import { describe, expect, test } from "bun:test";
import { eq } from "drizzle-orm";
import { Filter, RumbleError, rumble } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";
import * as schema from "./db/schema";

/**
 * An instance with one query field running whatever the test hands it.
 */
async function setup() {
  const { db, data } = await makeSeededDBInstanceForTest();
  // the user with the most posts
  const owners = Map.groupBy(data.posts, (p) => p.ownerId);
  const me = data.users.reduce((a, b) =>
    (owners.get(b.id)?.length ?? 0) > (owners.get(a.id)?.length ?? 0) ? b : a,
  );

  const r = await rumble({ db });
  r.abilities.users.allow("read");

  // own posts only, for every action
  r.abilities.posts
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

  /**
   * Runs `fn` with the request tools; resolves to its result or throws its error.
   */
  const run = async <T>(fn: (tools: any) => Promise<T>): Promise<T> => {
    body = fn;

    const res: any = await r.execute({ query: "{ run }" }, {
      userId: me.id,
    } as any);

    if (res.errors) {
      throw new Error(res.errors[0].message);
    }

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
    const first = await run(({ guarded }) =>
      guarded.posts.findFirst({ where: (p: any) => p.id.eq(mine[0]!.id) }),
    );

    expect(first).toMatchObject({ id: mine[0]!.id, title: mine[0]!.title });

    // not the caller's: none, as if it did not exist
    expect(
      await run(({ guarded }) =>
        guarded.posts.findFirst({ where: (p: any) => p.id.eq(other.id) }),
      ),
    ).toBeNull();

    // without options: some row of the caller's
    const any: any = await run(({ guarded }) => guarded.posts.findFirst());
    expect(mine.map((p) => p.id)).toContain(any.id);
  });

  test("count counts only what the caller may read", async () => {
    const { run, mine } = await setup();
    expect(await run(({ guarded }) => guarded.posts.count())).toBe(mine.length);

    expect(
      await run(({ guarded }) =>
        guarded.posts.count({ where: (p: any) => p.id.eq(mine[0]!.id) }),
      ),
    ).toBe(1);
  });

  test("findMany pages with limit and offset", async () => {
    const { run, mine } = await setup();
    expect(mine.length).toBeGreaterThan(1);

    const all: any = await run(({ guarded }) => guarded.posts.findMany());
    const page: any = await run(({ guarded }) =>
      guarded.posts.findMany({ limit: 1, offset: 1 }),
    );

    expect(all).toHaveLength(mine.length);
    expect(page).toEqual([all[1]]);
  });

  test("where takes a filter, a function of the fields or drizzle's filter object", async () => {
    const { run, mine } = await setup();
    const byFilter: any = await run(async ({ guarded }) =>
      guarded.posts.findMany({ where: Filter.always() }),
    );

    expect(byFilter).toHaveLength(mine.length);

    const byObject: any = await run(({ guarded }) =>
      guarded.posts.findMany({ where: { id: mine[0]!.id } }),
    );

    expect(byObject.map((p: any) => p.id)).toEqual([mine[0]!.id]);

    const reject = (where: unknown, message: string) =>
      expect(
        run(({ guarded }) => guarded.posts.findMany({ where } as any)),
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

    await reject({ id: { in: "x" } }, '`in` on "posts.id" needs a list');
    await reject({ id: { like: 1 } }, "needs a string pattern, got 1");
    await reject({ RAW: () => undefined }, "`RAW` filters are not supported");
    await reject({ OR: {} }, "`OR` in a filter needs a non-empty list");
    await reject({ author: [] }, "expected a filter object, got []");
    await reject({ OR: [undefined] }, "unexpected `undefined` in a filter");
  });

  test("ability filters narrow a read to what an action allows", async () => {
    const { run, mine } = await setup();
    const ids: any = await run(async ({ guarded }) => {
      const canUpdate = await guarded.posts.filter("update");

      return (await guarded.posts.findMany({ where: canUpdate })).map(
        (p: any) => p.id,
      );
    });

    expect(ids.sort()).toEqual(mine.map((p) => p.id));
  });

  test("application filters apply to reads in resolvers too", async () => {
    const { r, run, mine } = await setup();
    const dropped = mine[0]!.id;
    r.abilities.posts
      .filter("read")
      .by(({ entities }) => entities.filter((p) => p.id !== dropped));

    const ids: any = await run(async ({ guarded }) =>
      (await guarded.posts.findMany()).map((p: any) => p.id),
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
      await run(({ guarded }) =>
        guarded.posts.findFirstOrThrow(where(mine[0]!.id)),
      ),
    ).toMatchObject({ id: mine[0]!.id });

    // a row the caller can't see counts as missing
    for (const call of [
      (guarded: any) => guarded.posts.findFirstOrThrow(where(other.id)),
      (guarded: any) =>
        guarded.posts.updateOrThrow({
          ...where(other.id),
          set: { title: "x" },
        }),
      (guarded: any) => guarded.posts.deleteOrThrow(where(other.id)),
    ]) {
      await expect(run(({ guarded }) => call(guarded))).rejects.toThrow(
        "No matching `posts` row",
      );
    }

    const [updated]: any = await run(({ guarded }) =>
      guarded.posts.updateOrThrow({
        ...where(mine[0]!.id),
        set: { title: "new" },
      }),
    );

    expect(updated).toMatchObject({ id: mine[0]!.id, title: "new" });

    const deleted: any = await run(({ guarded }) =>
      guarded.posts.deleteOrThrow(where(mine[0]!.id)),
    );

    expect(deleted.map((p: any) => p.id)).toEqual([mine[0]!.id]);
  });
});

describe("writes", () => {
  test("insert takes one row or many and answers in kind", async () => {
    const { run, me, db } = await setup();
    const one: any = await run(({ guarded }) =>
      guarded.posts.insert({ id: "new-1", title: "one", ownerId: me.id }),
    );

    expect(one).toMatchObject({ id: "new-1", title: "one" });

    const many: any = await run(({ guarded }) =>
      guarded.posts.insert([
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
        await outer.guarded.posts.update({
          where: (p: any) => p.id.eq(a!.id),
          set: { title: "outer" },
        });

        const inner = await outer
          .transaction(async (nested: any) => {
            // the nested tools run on the outer transaction's drizzle
            expect(nested.tx).not.toBe(outer.tx);

            await nested.guarded.posts.update({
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
          nested.guarded.posts.update({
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
    r.abilities.posts.allow("read");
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

describe("what resolvers return", () => {
  test("a value, a promise or a Drizzle query", async () => {
    const { r, db, me } = await setup();
    r.queryField("value", { type: "String", resolve: () => "now" });
    r.queryField("promise", { type: "String", resolve: async () => "later" });
    r.queryField("query", {
      type: "JSON",
      resolve: () =>
        db
          .select({ id: schema.users.id })
          .from(schema.users)
          .where(eq(schema.users.id, me.id)),
    });

    expect(
      await r.execute({ query: "{ value promise query }" }, {} as any),
    ).toEqual({
      data: { value: "now", promise: "later", query: [{ id: me.id }] },
    });
  });

  test("an error thrown without a promise", async () => {
    const { r } = await setup();
    r.queryField("fails", {
      type: "String",
      resolve: () => {
        throw new RumbleError("no", { code: "FORBIDDEN" });
      },
    });

    const { errors } = await r.execute({ query: "{ fails }" }, {} as any);
    expect(errors).toMatchObject([
      { message: "no", extensions: { code: "FORBIDDEN" } },
    ]);
  });
});
