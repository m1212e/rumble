// Everywhere rumble takes a `where`, it takes Drizzle's relational query v2
// filter object and selects exactly the rows Drizzle selects with it. Each
// case runs through Drizzle (`db.query.<table>.findMany`) and through
// rumble (the request tools, and an ability rule read over GraphQL), and
// the ids must match. Raw SQL (`RAW`) is out of scope.
//
// Not covered: the array operators (`arrayContains`, `arrayContained`,
// `arrayOverlaps`), as the test schema has no array columns.
import { beforeAll, describe, expect, test } from "bun:test";
import { EmptyFilter, inArray } from "drizzle-orm";
import { rumble } from "../lib/ts";
import { type DB, makeSeededDBInstanceForTest } from "./db/db";
import * as schema from "./db/schema";

type Table = "users" | "posts" | "comments";

type Rows = {
  users: (typeof schema.users.$inferSelect)[];
  posts: (typeof schema.posts.$inferSelect)[];
  comments: (typeof schema.comments.$inferSelect)[];
};

/**
 * A case: a table and a Drizzle filter object, built from the seeded rows.
 */
type Case = [name: string, table: Table, where: (d: Rows) => object];

const u = (d: Rows) => d.users[0]!;
const p = (d: Rows) => d.posts.find((x) => x.ownerId !== null)!;
const c = (d: Rows) => d.comments[0]!;
const ids = <T extends { id: string }>(rows: T[], n: number) =>
  rows.slice(0, n).map((r) => r.id);

/**
 * One line per case: add an operator, add a line.
 */
const cases: Case[] = [
  // column values and operators
  ["only EmptyFilter", "users", () => ({ id: EmptyFilter })],
  ["column value", "users", (d) => ({ id: u(d).id })],
  ["boolean value", "comments", () => ({ published: true })],
  ["eq", "users", (d) => ({ id: { eq: u(d).id } })],
  ["ne", "users", (d) => ({ id: { ne: u(d).id } })],
  ["gt (text)", "users", (d) => ({ email: { gt: u(d).email } })],
  ["gte (text)", "users", (d) => ({ email: { gte: u(d).email } })],
  ["lt (text)", "users", (d) => ({ email: { lt: u(d).email } })],
  ["lte (text)", "users", (d) => ({ email: { lte: u(d).email } })],
  [
    "gt (numeric)",
    "comments",
    (d) => ({ someNumber: { gt: c(d).someNumber } }),
  ],
  [
    "lte (numeric)",
    "comments",
    (d) => ({ someNumber: { lte: c(d).someNumber } }),
  ],
  ["in", "users", (d) => ({ id: { in: ids(d.users, 5) } })],
  ["in, empty", "users", () => ({ id: { in: [] } })],
  ["notIn", "users", (d) => ({ id: { notIn: ids(d.users, 5) } })],
  ["notIn, empty", "users", () => ({ id: { notIn: [] } })],
  ["like", "users", () => ({ email: { like: "%a%" } })],
  ["like, case", "users", () => ({ email: { like: "%A%" } })],
  ["ilike", "users", () => ({ email: { ilike: "%A%" } })],
  ["notLike", "users", () => ({ email: { notLike: "%a%" } })],
  ["notIlike", "users", () => ({ email: { notIlike: "%A%" } })],
  [
    "several operators on a column",
    "comments",
    () => ({ someNumber: { gt: 10, lt: 1000 } }),
  ],
  [
    "several columns",
    "comments",
    () => ({ published: true, someNumber: { gt: 10 } }),
  ],
  [
    "EmptyFilter value is skipped",
    "users",
    (d) => ({ id: EmptyFilter, email: u(d).email }),
  ],
  [
    "EmptyFilter in OR is skipped",
    "users",
    (d) => ({ OR: [EmptyFilter, { id: u(d).id }] }),
  ],
  // null handling
  ["isNull", "users", () => ({ firstName: { isNull: true } })],
  ["isNotNull", "users", () => ({ firstName: { isNotNull: true } })],
  ["isNull on a boolean", "comments", () => ({ published: { isNull: true } })],
  ["ne leaves out nulls", "comments", () => ({ published: { ne: true } })],
  [
    "notIn leaves out nulls",
    "users",
    (d) => ({ firstName: { notIn: [u(d).firstName ?? "x"] } }),
  ],
  // AND / OR / NOT, at the top and on a column
  [
    "OR",
    "users",
    (d) => ({ OR: [{ id: d.users[0]!.id }, { id: d.users[1]!.id }] }),
  ],
  [
    "AND",
    "comments",
    () => ({ AND: [{ published: true }, { someNumber: { gt: 10 } }] }),
  ],
  ["NOT", "comments", () => ({ NOT: { published: true } })],
  [
    "NOT of OR",
    "users",
    (d) => ({
      NOT: { OR: [{ id: d.users[0]!.id }, { firstName: { isNull: true } }] },
    }),
  ],
  [
    "OR of AND",
    "comments",
    () => ({
      OR: [
        { AND: [{ published: true }, { someNumber: { lt: 100 } }] },
        { published: { isNull: true } },
      ],
    }),
  ],
  [
    "column OR",
    "users",
    () => ({ email: { OR: [{ like: "a%" }, { like: "b%" }] } }),
  ],
  [
    "column AND",
    "users",
    () => ({ email: { AND: [{ like: "%a%" }, { like: "%e%" }] } }),
  ],
  ["column NOT", "users", () => ({ email: { NOT: { like: "%a%" } } })],
  [
    "columns next to OR",
    "comments",
    () => ({
      published: true,
      OR: [{ someNumber: { lt: 100 } }, { someNumber: { gt: 1000 } }],
    }),
  ],
  // relations: one
  ["one relation", "posts", (d) => ({ author: { id: u(d).id } })],
  [
    "one relation, operator",
    "posts",
    () => ({ author: { email: { like: "%a%" } } }),
  ],
  ["one relation, true", "posts", () => ({ author: true })],
  ["one relation, false", "posts", () => ({ author: false })],
  [
    "one relation, NOT",
    "posts",
    () => ({ author: { NOT: { email: { like: "%a%" } } } }),
  ],
  [
    "one relation, nested",
    "comments",
    () => ({ post: { author: { email: { like: "%a%" } } } }),
  ],
  [
    "one relation and a column",
    "comments",
    (d) => ({ published: true, post: { id: p(d).id } }),
  ],
  // relations: many
  ["many relation, true", "users", () => ({ posts: true })],
  ["many relation, false", "users", () => ({ posts: false })],
  [
    "many relation, column",
    "users",
    () => ({ posts: { title: { ilike: "%a%" } } }),
  ],
  [
    "many relation, nested",
    "users",
    () => ({ posts: { comments: { published: true } } }),
  ],
  [
    "many relation, NOT inside",
    "users",
    () => ({ comments: { NOT: { published: true } } }),
  ],
  [
    "NOT of a many relation",
    "users",
    () => ({ NOT: { posts: { title: { ilike: "%a%" } } } }),
  ],
  [
    "OR of relations",
    "posts",
    () => ({
      OR: [
        { author: { email: { like: "a%" } } },
        { comments: { published: false } },
      ],
    }),
  ],
];

/**
 * Filters Drizzle throws on, and rumble has to reject too. Drizzle wants
 * `EmptyFilter` where one might write `undefined` or an empty list.
 */
const rejected: Case[] = [
  ["undefined column value", "users", () => ({ id: undefined })],
  ["empty OR", "users", () => ({ OR: [] })],
  ["empty AND", "users", () => ({ AND: [] })],
  ["unknown column", "users", () => ({ notAColumn: 1 })],
  ["unknown operator", "users", () => ({ id: { equals: "x" } })],
];

/**
 * The cases update and delete run (each on a fresh database).
 */
const writeCases = new Set([
  "column value",
  "in",
  "like",
  "isNull",
  "OR",
  "NOT of OR",
  "one relation, operator",
  "many relation, nested",
]);

/**
 * A change to a column no write case filters on.
 */
const untouched = {
  users: { lastName: "x" },
  posts: { text: "x" },
  comments: { text: "x" },
};

/**
 * The seeded database, with some nulls: null handling needs them.
 */
async function seededWithNulls() {
  const s = await makeSeededDBInstanceForTest();
  const { db, data } = s;
  await db
    .update(schema.users)
    .set({ firstName: null })
    .where(inArray(schema.users.id, ids(data.users.slice(10), 20)));

  await db
    .update(schema.posts)
    .set({ ownerId: null })
    .where(inArray(schema.posts.id, ids(data.posts.slice(10), 20)));

  await db
    .update(schema.comments)
    .set({ published: null })
    .where(inArray(schema.comments.id, ids(data.comments.slice(10), 20)));

  const rows: Rows = {
    users: await db.query.users.findMany({ orderBy: { id: "asc" } }),
    posts: await db.query.posts.findMany({ orderBy: { id: "asc" } }),
    comments: await db.query.comments.findMany({ orderBy: { id: "asc" } }),
  };

  return { db, rows };
}

/**
 * The ids Drizzle selects with `where`, sorted.
 */
async function drizzleIds(db: DB, table: Table, where: object) {
  const rows = await (db.query[table] as any).findMany({
    where,
    columns: { id: true },
    orderBy: { id: "asc" },
  });

  return rows.map((r: { id: string }) => r.id).sort() as string[];
}

const sorted = (rows: { id: string }[]) => rows.map((r) => r.id).sort();

/**
 * Rumble on `db`: `tools(fn)` runs `fn` with the request tools (every
 * action allowed on every row), `ability(table, where)` reads the table
 * over GraphQL under a read rule `when(() => ({ where }))`.
 */
async function rumbleOn(db: DB) {
  const all = await rumble({ db, defaultLimit: null });
  const actions = ["read", "update", "delete", "create"] as const;
  for (const t of ["users", "posts", "comments"] as const) {
    all.abilities[t].allow([...actions]);
    all.implementObject({ table: t });
  }

  let body: (tools: any) => Promise<unknown> = async () => null;
  all.queryField("run", {
    type: "JSON",
    nullable: true,
    resolve: ({ ...tools }) => body(tools),
  });

  const tools = async <T>(fn: (tools: any) => Promise<T>): Promise<T> => {
    body = fn;

    const res: any = await all.execute({ query: "{ run }" }, {} as any);
    if (res.errors) {
      throw new Error(res.errors[0].message);
    }

    return res.data.run;
  };

  const ruled = await rumble({ db, defaultLimit: null });
  let current: object = {};
  for (const t of ["users", "posts", "comments"] as const) {
    (ruled as any).abilities[t].allow("read").when(() => ({ where: current }));

    ruled.implementObject({ table: t });
    ruled.implementQuery({ table: t });
  }

  const ability = async (table: Table, where: object) => {
    current = where;

    const res: any = await ruled.execute(
      { query: `{ ${table} { id } }` },
      {} as any,
    );

    if (res.errors) {
      throw new Error(res.errors[0].message);
    }

    return sorted(res.data[table]);
  };

  return { tools, ability };
}

let db: DB;
let rows: Rows;
let r: Awaited<ReturnType<typeof rumbleOn>>;
beforeAll(async () => {
  ({ db, rows } = await seededWithNulls());
  r = await rumbleOn(db);
});

describe("drizzle itself", () => {
  // guards the cases: a case Drizzle rejects (or whose operator a Drizzle
  // release drops) fails here, not silently as an expected failure below
  test.each(cases)("%s (%s)", async (_name, table, where) => {
    const expected = await drizzleIds(db, table, where(rows));
    expect(Array.isArray(expected)).toBe(true);
  });

  test("the cases tell rows apart", async () => {
    // most cases select some rows but not all, so a rumble that ignores
    // the filter, or answers nothing, does not pass them by chance
    let partial = 0;
    for (const [, table, where] of cases) {
      const n = (await drizzleIds(db, table, where(rows))).length;
      if (n > 0 && n < rows[table].length) {
        partial++;
      }
    }

    expect(partial).toBeGreaterThan(cases.length * 0.7);
  });
});

describe("what drizzle rejects, rumble rejects", () => {
  test.each(rejected)("drizzle: %s (%s)", async (_n, table, where) => {
    await expect(drizzleIds(db, table, where(rows))).rejects.toThrow();
  });

  // passes today too, as rumble rejects every object
  test.each(rejected)("tools: %s (%s)", async (_n, table, where) => {
    const w = where(rows);
    await expect(
      r.tools(({ guarded }) => guarded[table].findMany({ where: w })),
    ).rejects.toThrow();
  });

  test.each(rejected)("abilities: %s (%s)", async (_n, table, where) => {
    await expect(r.ability(table, where(rows))).rejects.toThrow();
  });
});

describe("harness", () => {
  // the rumble sides below with rumble's own filters, passing today: an
  // expected failure further down fails for want of the feature, not of
  // the harness
  const one = (d: Rows) => d.posts.slice(0, 3).map((x) => x.id);
  const own = (f: any) => f.id.in(one(rows));

  test("tools read and count", async () => {
    expect(
      await r.tools(async ({ guarded }) =>
        sorted(await guarded.posts.findMany({ where: own })),
      ),
    ).toEqual(one(rows).sort());

    expect(
      await r.tools(({ guarded }) => guarded.posts.count({ where: own })),
    ).toBe(3);
  });

  test("abilities read", async () => {
    expect(await r.ability("posts", own as any)).toEqual(one(rows).sort());
  });

  test("update and delete", async () => {
    const fresh = await seededWithNulls();
    const { tools } = await rumbleOn(fresh.db);
    const want = one(fresh.rows).sort();
    const w = (f: any) => f.id.in(want);
    expect(
      await tools(async ({ guarded }) =>
        sorted(await guarded.posts.update({ where: w, set: untouched.posts })),
      ),
    ).toEqual(want);

    expect(
      await tools(async ({ guarded }) =>
        sorted(await guarded.posts.delete({ where: w })),
      ),
    ).toEqual(want);

    expect(await drizzleIds(fresh.db, "posts", { id: { in: want } })).toEqual(
      [],
    );
  });
});

describe("tools: findMany, findFirst, count take drizzle's where", () => {
  test.each(cases)("findMany: %s (%s)", async (_n, table, where) => {
    const w = where(rows);
    const expected = await drizzleIds(db, table, w);
    const got = await r.tools(async ({ guarded }) =>
      sorted(await guarded[table].findMany({ where: w })),
    );

    expect(got).toEqual(expected);
  });

  test.each(cases)("count: %s (%s)", async (_n, table, where) => {
    const w = where(rows);
    const expected = await drizzleIds(db, table, w);
    const got = await r.tools(({ guarded }) =>
      guarded[table].count({ where: w }),
    );

    expect(got).toBe(expected.length);
  });

  test.each(cases)("findFirst: %s (%s)", async (_n, table, where) => {
    const w = where(rows);
    const expected = await drizzleIds(db, table, w);
    const got: any = await r.tools(({ guarded }) =>
      guarded[table].findFirst({ where: w }),
    );

    if (expected.length === 0) {
      expect(got ?? null).toBeNull();
    } else {
      expect(expected).toContain(got?.id);
    }
  });
});

describe("abilities: when(() => ({ where })) takes drizzle's where", () => {
  // a rule without any condition is refused, see ruleMistakes.test.ts
  const conditions = cases.filter(([name]) => name !== "only EmptyFilter");

  test.each(conditions)("%s (%s)", async (_n, table, where) => {
    const w = where(rows);
    const expected = await drizzleIds(db, table, w);
    expect(await r.ability(table, w)).toEqual(expected);
  });
});

describe("writes: update and delete change exactly drizzle's rows", () => {
  const writes = cases.filter(([name]) => writeCases.has(name));

  test.each(writes)("update: %s (%s)", async (_n, table, where) => {
    const fresh = await seededWithNulls();
    const w = where(fresh.rows);
    const expected = await drizzleIds(fresh.db, table, w);
    const { tools } = await rumbleOn(fresh.db);
    const updated = await tools(async ({ guarded }) =>
      sorted(await guarded[table].update({ where: w, set: untouched[table] })),
    );

    expect(updated).toEqual(expected);
  });

  test.each(writes)("delete: %s (%s)", async (_n, table, where) => {
    const fresh = await seededWithNulls();
    const w = where(fresh.rows);
    const expected = await drizzleIds(fresh.db, table, w);
    const before = sorted(fresh.rows[table]);
    const { tools } = await rumbleOn(fresh.db);
    const deleted = await tools(async ({ guarded }) =>
      sorted(await guarded[table].delete({ where: w })),
    );

    expect(deleted).toEqual(expected);

    // and nothing else: what is left is what drizzle leaves
    const left = await drizzleIds(fresh.db, table, {});
    expect(left).toEqual(before.filter((id) => !expected.includes(id)));
  });
});
