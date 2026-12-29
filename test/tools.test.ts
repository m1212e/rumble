// The tools resolvers get: reads through the caller's abilities, `where`
// handling, ability filters, and nested transactions.
import { describe, expect, test } from "bun:test";
import { defineRelations, EmptyFilter, eq } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { and, Filter, not, or, RumbleError, rumble } from "../lib/ts";
import { makeDBForTest, makeSeededDBInstanceForTest } from "./db/db";
import * as schema from "./db/schema";

const jobs = pg.pgTable("jobs", {
  id: pg.integer().primaryKey(),
  note: pg.text().notNull(),
});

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

  const r = await rumble({ db, defaultLimit: null });
  r.abilities.users.allow("read");

  // own posts only, for every action
  r.abilities.posts
    .allow(["read", "update", "create", "delete"])
    .when(({ context: { userId } }) => ({
      where: (p) => p.ownerId.eq(userId),
    }));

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

  test("count takes limit, offset and action like findMany", async () => {
    const { run, mine } = await setup();
    const count = (options: any) =>
      run(({ guarded }) => guarded.posts.count(options));

    expect(mine.length).toBeGreaterThan(1);
    expect(await count({ limit: 1 })).toBe(1);
    expect(await count({ limit: mine.length + 1 })).toBe(mine.length);
    expect(await count({ offset: 1 })).toBe(mine.length - 1);
    expect(await count({ limit: mine.length, offset: 1 })).toBe(
      mine.length - 1,
    );
    expect(await count({ offset: mine.length + 1 })).toBe(0);
    // nobody has a rule for it
    expect(await count({ action: "publish" })).toBe(0);
  });

  test("reads sort by columns, the first one first", async () => {
    const { run, me, data } = await setup();
    const by = (a: any, b: any) => (a < b ? -1 : a > b ? 1 : 0);
    const mine = data.posts
      .filter((p) => p.ownerId === me.id)
      .sort((a, b) => by(a.ownerId, b.ownerId) || -by(a.id, b.id));

    const orderBy = { ownerId: "asc", title: undefined, id: "desc" };
    const [rows, second, first]: any = await run(({ guarded: { posts } }) =>
      Promise.all([
        posts.findMany({ orderBy }),
        posts.findMany({ orderBy, limit: 1, offset: 1 }),
        posts.findFirst({ orderBy }),
      ]),
    );

    expect(rows.map((p: any) => p.id)).toEqual(mine.map((p) => p.id));
    expect(second[0].id).toBe(mine[1]!.id);
    expect(first.id).toBe(mine[0]!.id);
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
    const { r, run, me, data } = await setup();
    r.abilities.users
      .allow("update")
      .when(({ context: { userId } }) => ({ where: (u) => u.id.eq(userId) }));

    const ids: any = await run(async ({ guarded }) => {
      const canUpdate = await guarded.users.filter("update");
      const idsOf = async (options?: any) =>
        (await guarded.users.findMany(options)).map((u: any) => u.id).sort();

      return {
        all: await idsOf(),
        updatable: await idsOf({ where: canUpdate }),
      };
    });

    expect(ids).toEqual({
      all: data.users.map((u) => u.id).sort(),
      updatable: [me.id],
    });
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

  test("a write to rows the caller can't read changes nothing", async () => {
    const db = await makeDBForTest(
      `create table jobs (id integer primary key, note text not null);
       insert into jobs values (1, 'a');`,
      defineRelations({ jobs }, () => ({})),
    );

    const r: any = await rumble({ db });
    r.abilities.jobs.allow(["update", "delete"]);
    r.queryField("ok", { type: "Boolean", resolve: () => true });
    const where = { id: 1 };
    const writes = {
      update: (guarded: any) =>
        guarded.jobs.updateOrThrow({ where, set: { note: "b" } }),
      delete: (guarded: any) => guarded.jobs.deleteOrThrow({ where }),
    };

    for (const [name, write] of Object.entries(writes)) {
      r.mutationField(name, {
        type: "Boolean",
        resolve: async ({ guarded }: any) => !!(await write(guarded)),
      });
    }

    for (const name of Object.keys(writes)) {
      const { errors } = await r.execute({ query: `mutation { ${name} }` }, {});
      expect(errors).toMatchObject([
        {
          message: `No matching \`jobs\` row to ${name}.`,
          extensions: { code: "NOT_FOUND" },
        },
      ]);
    }

    expect(await db.select().from(jobs)).toEqual([{ id: 1, note: "a" }]);
  });
});

describe("updateOne and deleteOne", () => {
  test("they answer the row, or change nothing", async () => {
    const { run, mine, data, me, db } = await setup();
    const other = data.posts.find((p) => p.ownerId !== me.id)!;
    const [first, second] = mine as any[];
    const where = (id: string) => ({ where: { id } });
    const own = { where: { ownerId: me.id } };
    const set = { title: "new" };
    expect(mine.length).toBeGreaterThan(1);

    const refused: [(guarded: any) => Promise<unknown>, string, string][] = [
      [
        (g) => g.posts.updateOne({ ...where(other.id), set }),
        "NOT_FOUND",
        "No matching `posts` row to update.",
      ],
      [
        (g) => g.posts.deleteOne(where(other.id)),
        "NOT_FOUND",
        "No matching `posts` row to delete.",
      ],
      [
        (g) => g.posts.updateOne({ ...own, set }),
        "BAD_REQUEST",
        `${mine.length} \`posts\` rows match, one was expected.`,
      ],
      [
        (g) => g.posts.deleteOne(own),
        "BAD_REQUEST",
        `${mine.length} \`posts\` rows match, one was expected.`,
      ],
      // a forgotten filter is refused like in `update` and `delete`
      [(g) => g.posts.updateOne({ set }), "BAD_REQUEST", "needs `where`"],
      [(g) => g.posts.deleteOne({}), "BAD_REQUEST", "needs `where`"],
      ...[
        {},
        { AND: [{}] },
        { ownerId: {} },
        { ownerId: undefined },
        { title: { isNull: false } },
        EmptyFilter,
        { ownerId: EmptyFilter },
        and(),
        and(undefined),
        not(or(undefined)),
        (p: any) => and(p.ownerId.eq(me.id), undefined),
      ].flatMap((where) =>
        ["update", "updateOne", "updateOrThrow", "delete", "deleteOne"].map(
          (write): (typeof refused)[number] => [
            (g) =>
              g.posts[write](
                write.startsWith("update") ? { where, set } : { where },
              ),
            "BAD_REQUEST",
            "rumble: ",
          ],
        ),
      ),
    ];

    const stored = () => db.query.posts.findMany({ orderBy: { id: "asc" } });
    const before = await stored();
    for (const [call, code, message] of refused) {
      // caught in the resolver: `run` hands on the message only
      const error = await run(({ guarded }) =>
        call(guarded).then(
          () => null,
          (e: any) => ({ code: e.code, message: e.message }),
        ),
      );

      expect(error).toEqual({
        code,
        message: expect.stringContaining(message),
      });
    }

    expect(await stored()).toEqual(before);

    expect(
      await run(({ guarded }) =>
        guarded.posts.updateOne({ ...where(first.id), set }),
      ),
    ).toMatchObject({ id: first.id, title: "new" });

    expect(
      await run(({ guarded }) => guarded.posts.deleteOne(where(second.id))),
    ).toMatchObject({ id: second.id, title: second.title });

    expect(await stored()).toHaveLength(before.length - 1);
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

describe("options", () => {
  test("a table's tools work on their own", async () => {
    const { run, mine } = await setup();
    const [n, rows] = await run(async ({ guarded }) => {
      const { count, findMany } = guarded.posts;
      return Promise.all([count(), findMany({ limit: 1 })]);
    });

    expect(n).toBe(mine.length);
    expect(rows.length).toBe(1);
  });

  test("they are read right away, not when the statement runs", async () => {
    const { run, mine } = await setup();
    const row: any = await run(({ guarded }) => {
      const opts: any = { where: { id: mine[0]!.id } };
      const found = guarded.posts.findFirst(opts);
      opts.where = { id: mine[1]!.id };
      return found;
    });

    expect(row.id).toBe(mine[0]!.id);
  });

  test("wrong ones reject, they don't throw or go unnoticed", async () => {
    const { run } = await setup();
    const messages = await run(async ({ guarded: { posts } }) => {
      const calls = [
        posts.findMany({ limit: "5" }),
        posts.findMany({ where: { nope: 1 } }),
        posts.update({ set: { title: "x" } }),
        posts.insert("x"),
        posts.findMany({ orderby: { id: "asc" } }),
        posts.findMany({ orderBy: { nope: "asc" } }),
        posts.findMany({ orderBy: { id: "up" } }),
        posts.findFirst({ were: { id: "1" } }),
        posts.insert({ title: "x" }, { where: {} }),
        posts.delete({ where: { id: "1" }, limit: 1 }),
      ];

      return Promise.all(calls.map((c) => c.catch((e: Error) => e.message)));
    });

    expect(messages).toEqual([
      'rumble: `limit` on "posts" is a number, got "5"',
      'rumble: unknown filter field "nope" on "posts"',
      expect.stringContaining("update on `posts` needs `where`"),
      'rumble: expected the values of a `posts` row, got "x"',
      "rumble: a read of `posts` has no option `orderby`, only `action`, `limit`, `offset`, `orderBy`, `where`",
      'rumble: `orderBy`: "posts" has no column `nope`',
      'rumble: `orderBy` sorts `id` by "asc" or "desc", got "up"',
      expect.stringContaining("a read of `posts` has no option `were`"),
      expect.stringContaining("insert into `posts` has no option `where`"),
      expect.stringContaining("delete on `posts` has no option `limit`"),
    ]);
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

  test("each level of nested transactions undoes its own work", async () => {
    const { run, mine, db } = await setup();
    const retitle = (tools: any, index: number, title: string) =>
      tools.guarded.posts.update({
        where: (p: any) => p.id.eq(mine[index]!.id),
        set: { title },
      });

    await run(({ transaction }) =>
      transaction(async (first: any) => {
        await retitle(first, 0, "first");

        await first
          .transaction(async (second: any) => {
            await retitle(second, 1, "second");

            await second
              .transaction(async (third: any) => {
                await retitle(third, 2, "third");
                throw new Error("undo third");
              })
              .catch(() => {});

            throw new Error("undo second");
          })
          .catch(() => {});
      }),
    );

    const rows = await db.select().from(schema.posts);
    const titles = mine.slice(0, 3).map(({ id }) => {
      return rows.find((p) => p.id === id)!.title;
    });

    expect(titles).toEqual(["first", mine[1]!.title, mine[2]!.title]);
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

    const r = await rumble({ db: other, defaultLimit: null });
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

test("bigints are values like any other", async () => {
  const accounts = pg.pgTable("accounts", {
    id: pg.text().primaryKey(),
    cents: pg.bigint({ mode: "bigint" }).notNull(),
    parts: pg.bigint({ mode: "bigint" }).array(),
    limit: pg.bigint({ mode: "bigint" }).$defaultFn(() => 2n ** 53n + 1n),
  });

  const db = await makeDBForTest(
    `create table accounts (id text primary key, cents bigint not null, parts bigint[], "limit" bigint);`,
    defineRelations({ accounts }, () => ({})),
  );

  const r = await rumble({ db });
  r.abilities.accounts.allow(["read", "create", "update"]);
  const Account = r.implementObject({ table: "accounts" });
  const big = 2n ** 53n + 3n;

  r.queryField("go", {
    type: "Int",
    resolve: async ({ guarded: { accounts } }) => {
      await accounts.insert([
        { id: "a", cents: big, parts: [1n, big] },
        { id: "b", cents: 5n },
      ]);

      await accounts.update({ where: { id: "b" }, set: { cents: 6n } });

      return (
        (await accounts.count({ where: { cents: big } })) +
        (await accounts.count({ where: (a) => a.cents.in([6n, 7n]) }))
      );
    },
  });

  // rows of a Drizzle query hold bigints
  r.queryField("rows", {
    type: [Account],
    resolve: () => db.select().from(accounts).orderBy(accounts.id),
  });

  expect(await r.execute({ query: "{ go }" }, {})).toEqual({ data: { go: 2 } });

  expect(await db.select().from(accounts).orderBy(accounts.id)).toEqual([
    { id: "a", cents: big, parts: [1n, big], limit: 2n ** 53n + 1n },
    { id: "b", cents: 6n, parts: null, limit: 2n ** 53n + 1n },
  ]);

  const { data, errors } = await r.execute({ query: "{ rows { id } }" }, {});
  expect(errors).toBeUndefined();
  expect(data.rows).toEqual([{ id: "a" }, { id: "b" }]);
});

describe("deleting a row with related rows", () => {
  const folders = pg.pgTable("folders", {
    id: pg.integer().primaryKey(),
    parentId: pg.integer(),
  });

  const files = pg.pgTable("files", {
    id: pg.integer().primaryKey(),
    folderId: pg.integer().notNull(),
  });

  const relations = defineRelations({ folders, files }, (r) => ({
    folders: {
      children: r.many.folders({ from: r.folders.id, to: r.folders.parentId }),
      files: r.many.files({ from: r.folders.id, to: r.files.folderId }),
    },
  }));

  /**
   * Deletes folder 1, which only `folders` allows; resolves to what is left.
   */
  const deleteFolder = async (parentId: string, folderId: string) => {
    const db = await makeDBForTest(
      `create table folders (id integer primary key, "parentId" integer ${parentId});
      create table files (id integer primary key, "folderId" integer not null ${folderId});
      insert into folders values (1, null), (2, 1), (3, 2);
      insert into files values (1, 1), (2, 3);`,
      relations,
    );

    const r = await rumble({ db });
    r.abilities.folders.allow(["read", "delete"]);
    r.queryField("run", {
      type: "Int",
      resolve: async ({ guarded }) =>
        (await guarded.folders.delete({ where: { id: 1 } })).length,
    });

    const { data, errors } = await r.execute({ query: "{ run }" }, {});
    return {
      deleted: data?.run,
      failed: errors !== undefined,
      folders: await db.select().from(folders).orderBy(folders.id),
      files: await db.select().from(files).orderBy(files.id),
    };
  };

  test("leaves them alone without a foreign key", async () => {
    expect(await deleteFolder("", "")).toEqual({
      deleted: 1,
      failed: false,
      folders: [
        { id: 2, parentId: 1 },
        { id: 3, parentId: 2 },
      ],
      files: [
        { id: 1, folderId: 1 },
        { id: 2, folderId: 3 },
      ],
    });
  });

  test("does what the foreign keys say", async () => {
    const cascade = "references folders on delete cascade";
    const setNull = "references folders on delete set null";
    expect(await deleteFolder(setNull, cascade)).toEqual({
      deleted: 1,
      failed: false,
      folders: [
        { id: 2, parentId: null },
        { id: 3, parentId: 2 },
      ],
      files: [{ id: 2, folderId: 3 }],
    });
  });

  test("fails when a foreign key forbids it", async () => {
    const left = await deleteFolder("", "references folders");
    expect(left.failed).toBe(true);
    expect(left.folders).toHaveLength(3);
    expect(left.files).toHaveLength(2);
  });
});
