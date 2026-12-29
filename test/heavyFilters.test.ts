// Filters with an `OR` over relations, which Postgres takes for far more
// expensive than they are: rumble writes them as few subqueries as it can, and
// runs what is still heavy with settings of its own. And what still takes too
// long, which ends in Postgres as well.
import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import { drizzle } from "drizzle-orm/node-postgres";
import * as pg from "drizzle-orm/pg-core";
import { Pool } from "pg";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { recordStatements } from "./db/statements";
import { until } from "./until";

const users = pg.pgTable("users", {
  id: pg.integer().primaryKey(),
  name: pg.text().notNull(),
});

const posts = pg.pgTable("posts", {
  id: pg.integer().primaryKey(),
  title: pg.text().notNull(),
  ownerId: pg.integer("owner_id").notNull(),
});

const comments = pg.pgTable("comments", {
  id: pg.integer().primaryKey(),
  text: pg.text().notNull(),
  postId: pg.integer("post_id").notNull(),
  ownerId: pg.integer("owner_id").notNull(),
});

const relations = defineRelations({ users, posts, comments }, (r) => ({
  users: {
    posts: r.many.posts({ from: r.users.id, to: r.posts.ownerId }),
    comments: r.many.comments({ from: r.users.id, to: r.comments.ownerId }),
  },
  posts: {
    owner: r.one.users({ from: r.posts.ownerId, to: r.users.id }),
    comments: r.many.comments({ from: r.posts.id, to: r.comments.postId }),
  },
  comments: {
    post: r.one.posts({ from: r.comments.postId, to: r.posts.id }),
    owner: r.one.users({ from: r.comments.ownerId, to: r.users.id }),
  },
}));

const ROWS = 30;
const ids = Array.from({ length: ROWS }, (_, i) => i + 1);
const data = {
  users: ids.map((id) => ({ id, name: `user ${id}` })),
  posts: ids.map((id) => ({
    id,
    title: `post ${id}`,
    ownerId: 1 + ((id * 7) % 20),
  })),
  comments: ids.map((id) => ({
    id,
    text: `comment ${id}`,
    postId: 1 + ((id * 13) % ROWS),
    ownerId: 1 + ((id * 11) % 25),
  })),
};

async function setup({
  options = "",
  limits = {},
  max = 4,
  readablePosts = undefined as object | undefined,
} = {}) {
  const seeded = await makeDBForTest(
    `create table users (id int primary key, name text not null);
     create table posts (id int primary key, title text not null, owner_id int not null);
     create table comments (id int primary key, text text not null, post_id int not null, owner_id int not null);`,
    relations,
  );

  await seeded.insert(users).values(data.users);
  await seeded.insert(posts).values(data.posts);
  await seeded.insert(comments).values(data.comments);

  // the same schema through a pool that records its statements
  const { connectionString, options: path } = (seeded as any).$client.options;
  const pool = new Pool({
    connectionString,
    max,
    idleTimeoutMillis: 100,
    allowExitOnIdle: true,
    options: `${path} ${options}`,
  });

  const { statements } = recordStatements(pool);
  const db = drizzle({ client: pool, relations });
  const r: any = await rumble({
    db,
    limits,
    // tests look at every statement sent
    missingIndexWarnings: false,
  });
  for (const table of ["users", "posts", "comments"] as const) {
    const allowed = r.abilities[table].allow(["read", "update"]);
    if (table === "posts" && readablePosts) {
      allowed.when({ where: readablePosts });
    }

    r.implementObject({ table });
    r.implementQuery({ table });
    r.implementCount({ table });
  }

  let body: (tools: any) => Promise<unknown>;
  r.mutationField("run", {
    type: "JSON",
    resolve: async (tools: any) => (await body(tools)) ?? null,
  });

  /**
   * What a request answers, and the statements it sent.
   */
  const run = async (query: string, variables = {}) => {
    const before = statements.length;
    const { data, errors } = await r.execute({ query, variables }, {});
    return { data, errors, sent: statements.slice(before) };
  };

  const find = async (where: object) => {
    const answer = await run(
      "query ($where: UserWhereInputArgument) { users(where: $where, orderBy: { id: asc }) { id } }",
      { where },
    );

    expect(answer.errors).toBeUndefined();
    const found: number[] = answer.data.users.map((u: any) => Number(u.id));
    return { found, sent: answer.sent };
  };

  const inResolver = async (callback: typeof body) => {
    body = callback;
    const { data, errors } = await run("mutation { run }");
    expect(errors).toBeUndefined();
    return data.run;
  };

  return {
    r,
    pool,
    admin: (seeded as any).$client as Pool,
    statements,
    run,
    find,
    inResolver,
  };
}

/**
 * The relations of each table by where they lead and which rows belong together.
 */
const related: Record<
  string,
  [string, string, (row: any, other: any) => boolean][]
> = {
  users: [
    ["posts", "posts", (u, p) => p.ownerId === u.id],
    ["comments", "comments", (u, c) => c.ownerId === u.id],
  ],
  posts: [
    ["owner", "users", (p, u) => p.ownerId === u.id],
    ["comments", "comments", (p, c) => c.postId === p.id],
  ],
  comments: [
    ["post", "posts", (c, p) => c.postId === p.id],
    ["owner", "users", (c, u) => c.ownerId === u.id],
  ],
};

type Filter = { where: any; matches: (row: any) => boolean };

/**
 * A filter with an `OR` over both relations of a table, `depth` levels deep, and
 * the same in JavaScript.
 */
function alternating(table: string, depth: number, seed = 1): Filter {
  if (depth === 0) {
    const id = 1 + ((seed * 17) % ROWS);
    return { where: { id }, matches: (row) => row.id === id };
  }

  const branches = related[table]!.map(([name, target, belongs], i) => {
    const inner = alternating(target, depth - 1, seed * 2 + i);
    const rows: any[] = (data as any)[target];
    return {
      where: { [name]: inner.where },
      matches: (row: any) =>
        rows.some((other) => belongs(row, other) && inner.matches(other)),
    };
  });

  return {
    where: { OR: branches.map((b) => b.where) },
    matches: (row) => branches.some((b) => b.matches(row)),
  };
}

const expected = (filter: Filter) =>
  data.users.filter(filter.matches).map((u) => u.id);

const heavy = alternating("users", 4);
const subqueries = (sql: string) => sql.split("EXISTS (").length - 1;
const readsOf = (sent: string[]) => sent.filter((s) => s.includes("EXISTS ("));
const withoutJit = (sent: string[]) =>
  sent.filter((s) => s.includes("set_config('jit'"));

describe("branches over the same relation", async () => {
  const { find } = await setup();

  test("become one subquery with the same rows", async () => {
    const { found, sent } = await find({
      OR: [
        { posts: { id: 3 } },
        { id: 30 },
        { posts: { title: "post 5" } },
        {
          OR: [
            { posts: { id: { in: [28, 29, 30] } } },
            { comments: { id: 4 } },
          ],
        },
      ],
    });

    const owns = (table: "posts" | "comments", ids: number[]) =>
      data[table].filter((row) => ids.includes(row.id)).map((r) => r.ownerId);

    const owners = [
      ...owns("posts", [3, 5, 28, 29, 30]),
      ...owns("comments", [4]),
      30,
    ];
    expect(found).toEqual([...new Set(owners)].sort((a, b) => a - b));
    expect(sent).toHaveLength(1);
    expect(subqueries(sent[0]!)).toBe(2);
  });

  test("stay apart in an AND, which other rows may meet", async () => {
    const { found, sent } = await find({
      AND: [{ posts: { id: 3 } }, { posts: { id: 23 } }],
    });

    expect(data.posts[2]!.ownerId).toBe(data.posts[22]!.ownerId);
    expect(found).toEqual([data.posts[2]!.ownerId]);
    expect(subqueries(sent[0]!)).toBe(2);
  });

  test("a NOT around them counts for all", async () => {
    const some = { OR: [{ posts: { id: 3 } }, { posts: { id: 4 } }] };
    const { found: with_ } = await find(some);
    const { found: without } = await find({ NOT: some });
    expect([...with_, ...without].sort((a, b) => a - b)).toEqual(ids);
  });

  test("nested in each other need no settings", async () => {
    const nest = (depth: number, id: number): object =>
      depth === 0
        ? { id }
        : {
            OR: [0, 1].map((i) => ({
              [["owner", "comments", "posts"][depth % 3]!]: nest(
                depth - 1,
                id * 2 + i,
              ),
            })),
          };

    const { sent } = await find(nest(5, 1));
    expect(sent).toHaveLength(1);
    expect(subqueries(sent[0]!)).toBe(5);
  });

  test("ask for the caller's rights to the related rows once", async () => {
    const own = await setup({
      readablePosts: { comments: { text: { ne: "comment 2" } } },
    });
    const { found, sent } = await own.find({
      OR: [{ posts: { id: 3 } }, { posts: { id: { in: [28, 29, 30] } } }],
    });

    const readable = data.posts.filter(
      (p) =>
        (p.id === 3 || p.id >= 28) &&
        data.comments.some((c) => c.postId === p.id && c.id !== 2),
    );

    const owners = new Set(readable.map((p) => p.ownerId));
    expect(found).toEqual([...owners].sort((a, b) => a - b));
    expect(subqueries(sent[0]!)).toBe(2);
  });
});

describe("an AND over many relations", async () => {
  const { find } = await setup();
  const apart = (sql: string) => sql.split(" IS TRUE)").length - 1;

  /**
   * Every branch asks for a row of its own, which other rows may meet.
   */
  const many = (count: number, branch: (i: number) => Filter): Filter => {
    const branches = Array.from({ length: count }, (_, i) => branch(i));
    return {
      where: { AND: branches.map((b) => b.where) },
      matches: (row) => branches.every((b) => b.matches(row)),
    };
  };

  const hasOther = (i: number): Filter => {
    const [name, target, belongs] = related.users![i % 2]!;
    const id = 1 + (i % ROWS);
    const rows: any[] = (data as any)[target];
    return {
      where: { [name]: { id: { ne: id } } },
      matches: (row) => rows.some((r) => belongs(row, r) && r.id !== id),
    };
  };

  const not = ({ where, matches }: Filter): Filter => ({
    where: { NOT: where },
    matches: (row) => !matches(row),
  });

  const hasNone = (i: number) => {
    const [name, target, belongs] = related.users![i % 2]!;
    const id = 1 + (i % 5);
    const rows: any[] = (data as any)[target];
    return not({
      where: { [name]: { id } },
      matches: (row) => rows.some((r) => belongs(row, r) && r.id === id),
    });
  };

  test("joins ten of them at most", async () => {
    for (const branch of [hasOther, hasNone]) {
      const ten = await find(many(10, branch).where);
      expect(apart(ten.sent[0]!)).toBe(0);

      const twelve = await find(many(12, branch).where);
      expect(apart(twelve.sent[0]!)).toBe(2);
    }
  });

  test("or another number", async () => {
    for (const [maxFilterJoins, left] of [
      [3, 9],
      [0, 12],
      [null, 0],
    ] as const) {
      const api = await setup({ limits: { maxFilterJoins } });
      const filter = many(12, hasOther);
      const { found, sent } = await api.find(filter.where);
      expect(apart(sent[0]!)).toBe(left);
      expect(found).toEqual(expected(filter));
    }
  });

  test("joins the relations of rules before those of clients", async () => {
    const { run } = await setup({
      readablePosts: { owner: { name: { ne: "nobody" } } },
      limits: { maxFilterJoins: 1 },
    });

    const comments = "comments: { id: { ne: 0 } }";
    const one = `{ posts(where: { ${comments} }) { id } }`;
    const nested = `{ users { posts(where: { ${comments} }) { id } } }`;
    for (const query of [one, nested]) {
      const { errors, sent } = await run(query);
      expect(errors).toBeUndefined();

      const last = sent[0]!.split("EXISTS (SELECT 1 FROM ").at(-1);
      expect(last).toStartWith('"comments"');
      expect(last).toContain(" IS TRUE)");
      expect(apart(sent[0]!)).toBe(1);
    }
  });

  test("a NOT around one that is left of an OR counts, too", async () => {
    const either = { OR: [{ posts: { id: 3 } }, { posts: { id: 4 } }] };
    const { sent } = await find({
      AND: Array.from({ length: 12 }, () => ({ NOT: either })),
    });

    expect(apart(sent[0]!)).toBe(2);
  });

  // on larger tables, Postgres would look for the best order of the joins for minutes
  test.each([12, 100, 300])("finds the right rows of %d", async (count) => {
    for (const branch of [hasOther, hasNone]) {
      const filter = many(count, branch);
      const { found, sent } = await find(filter.where);
      expect(found).toEqual(expected(filter));
      expect(found.length).toBeGreaterThan(0);
      expect(subqueries(readsOf(sent)[0]!)).toBe(count);
    }
  });

  test("each level has joins of its own", async () => {
    const nest = (table: string, depth: number): Filter => {
      if (depth === 0) {
        return { where: { id: { ne: 3 } }, matches: (row) => row.id !== 3 };
      }

      return many(3, (i) => {
        const [name, target, belongs] = related[table]![i % 2]!;
        const inner = nest(target, depth - 1);
        const rows: any[] = (data as any)[target];
        return {
          where: { [name]: inner.where },
          matches: (row) =>
            rows.some((r) => belongs(row, r) && inner.matches(r)),
        };
      });
    };

    const filter = nest("users", 4);
    expect((await find(filter.where)).found).toEqual(expected(filter));
  });
});

describe("heavy filters", async () => {
  const { find, run, pool, inResolver, statements } = await setup();

  const settings = async (db: { query: Pool["query"] } = pool) => {
    const { rows } = await db.query(
      "select current_setting('jit') as jit, current_setting('statement_timeout') as timeout",
    );

    return rows[0];
  };

  test.each([1, 2, 3, 4, 5])(
    "find the right rows, %d levels deep",
    async (depth) => {
      for (const seed of [1, 2, 3]) {
        const filter = alternating("users", depth, seed);
        expect((await find(filter.where)).found).toEqual(expected(filter));
      }
    },
  );

  test("are those above `maxJitSubqueries`", async () => {
    const either = { OR: [{ posts: { id: 3 } }, { comments: { id: 4 } }] };
    const isHeavy = async (maxJitSubqueries: number | null, where: object) => {
      const api = await setup({ limits: { maxJitSubqueries } });
      return withoutJit((await api.find(where)).sent).length > 0;
    };

    // two subqueries, which count 2 each
    expect(await isHeavy(4, either)).toBe(false);
    expect(await isHeavy(3, either)).toBe(true);
    expect(await isHeavy(0, { id: 1 })).toBe(false);
    // Postgres compiles this one, which takes seconds on a busy machine
    expect(await isHeavy(null, heavy.where)).toBe(false);
  }, 20_000);

  test("run without JIT and with a timeout, only for themselves", async () => {
    const { sent } = await find(heavy.where);
    expect(sent).toHaveLength(4);
    expect(sent[0]).toMatch(/^BEGIN/i);
    expect(sent[1]).toContain("set_config('jit', 'off', true)");
    expect(sent[1]).toContain("set_config('statement_timeout'");
    expect(sent[2]).toContain("EXISTS (");
    expect(sent[3]).toMatch(/^COMMIT/i);

    // on every connection of the pool
    const all = await Promise.all([1, 2, 3, 4].map(() => settings()));
    expect(all).toEqual(all.map(() => ({ jit: "on", timeout: "0" })));
  });

  test("light ones stay a single statement", async () => {
    const { sent } = await find(alternating("users", 2).where);
    expect(sent).toHaveLength(1);
  });

  test("counts", async () => {
    const { data, sent } = await run(
      "query ($where: UserWhereInputArgument) { usersCount(where: $where) }",
      { where: heavy.where },
    );

    expect(data.usersCount).toBe(expected(heavy).length);
    expect(withoutJit(sent)).toHaveLength(1);
  });

  test("of one request share a statement", async () => {
    const other = alternating("users", 4, 5);
    const { data, sent } = await run(
      `query ($one: UserWhereInputArgument, $two: UserWhereInputArgument) {
        one: users(where: $one) { id }
        two: users(where: $two) { id }
      }`,
      { one: heavy.where, two: other.where },
    );

    const ids = (users: any[]) =>
      users.map((u) => Number(u.id)).sort((a, b) => a - b);

    expect(ids(data.one)).toEqual(expected(heavy));
    expect(ids(data.two)).toEqual(expected(other));
    expect(readsOf(sent)).toHaveLength(1);
    expect(withoutJit(sent)).toHaveLength(1);
  });

  test("in guarded reads and writes", async () => {
    const before = statements.length;
    const read = await inResolver(({ guarded }) =>
      guarded.users.findMany({ where: heavy.where }),
    );

    expect(
      read.map((u: any) => u.id).sort((a: number, b: number) => a - b),
    ).toEqual(expected(heavy));

    const written = await inResolver(({ guarded }) =>
      guarded.users.update({ where: heavy.where, set: { name: "found" } }),
    );

    expect(written).toHaveLength(expected(heavy).length);
    expect(withoutJit(statements.slice(before)).length).toBeGreaterThanOrEqual(
      2,
    );
    expect(await settings()).toEqual({ jit: "on", timeout: "0" });
  });

  test("in a transaction leave the host's timeout alone", async () => {
    const inside = await inResolver(({ transaction }) =>
      transaction(async ({ tx, guarded }: any) => {
        await guarded.users.findMany({ where: heavy.where });
        const { rows } = await tx.execute(
          "select current_setting('statement_timeout') as timeout",
        );

        return rows[0].timeout;
      }),
    );

    expect(inside).toBe("0");
    expect(await settings()).toEqual({ jit: "on", timeout: "0" });
  });
});

describe("a read that takes too long", () => {
  /**
   * Runs `request` while its table is locked, and waits until Postgres works on
   * nothing of the pool any more, with the lock still held.
   */
  async function whileLocked(
    { admin, pool }: Awaited<ReturnType<typeof setup>>,
    request: () => Promise<any>,
  ) {
    const lock = await admin.connect();
    try {
      await lock.query("begin; lock table comments in access exclusive mode");
      const answer = await request();
      await until(async () => {
        const { rows } = await lock.query(
          "select 1 from pg_locks where relation = 'comments'::regclass and not granted",
        );

        return rows.length === 0;
      });

      // its connection is back
      await pool.query("select 1");
      return answer;
    } finally {
      await lock.query("rollback");
      lock.release();
    }
  }

  const query =
    "query ($where: UserWhereInputArgument) { users(where: $where) { id } }";

  const light = { comments: { text: { like: "comment%" } } };

  test.each([
    ["heavy", heavy.where],
    ["light", light],
  ])(
    "ends in Postgres, too, and gives its connection back: %s",
    async (_, where) => {
      const own = await setup({ limits: { queryTimeoutMs: 200 }, max: 1 });
      const before = (await own.find(where)).found;
      const { errors } = await whileLocked(own, () =>
        own.run(query, { where }),
      );

      expect(errors[0].extensions.code).toBe("TIMEOUT");
      expect((await own.find(where)).found).toEqual(before);
    },
  );

  test("ends when more wait than the pool has connections", async () => {
    const own = await setup({ limits: { queryTimeoutMs: 200 }, max: 2 });
    const answers = await whileLocked(own, () =>
      Promise.all(
        Array.from({ length: 10 }, () => own.run(query, { where: light })),
      ),
    );

    for (const { errors } of answers) {
      expect(errors[0].extensions.code).toBe("TIMEOUT");
    }

    expect((await own.find(light)).found).not.toHaveLength(0);
  });

  test("ends in a mutation, which has no timeout itself", async () => {
    const own = await setup({ limits: { queryTimeoutMs: 200 } });
    const code = await whileLocked(own, () =>
      own.inResolver(({ guarded }: any) =>
        guarded.comments.findMany().catch((e: any) => e.code),
      ),
    );

    expect(code).toBe("TIMEOUT");
  });

  test("only ends the reads of rumble that are overdue", async () => {
    const own = await setup({ limits: { queryTimeoutMs: 200 } });
    const patient = await setup({ limits: { queryTimeoutMs: 60_000 } });
    const slow = own.pool.query("select pg_sleep(1)");
    await whileLocked(own, () => own.run(query, { where: light }));
    await slow;

    const lock = await patient.admin.connect();
    await lock.query("begin; lock table comments in access exclusive mode");
    const waiting = patient.run(query, { where: light });
    await whileLocked(own, () => own.run(query, { where: light }));
    await lock.query("rollback");
    lock.release();
    expect((await waiting).errors).toBeUndefined();
  });

  test("may take its time without a timeout", async () => {
    const own = await setup({ limits: { queryTimeoutMs: null } });
    const { errors, sent } = await own.run(query, { where: light });
    expect(errors).toBeUndefined();
    expect(sent[0]).toStartWith("SELECT");
  });

  test("keeps a shorter timeout of the pool", async () => {
    const own = await setup({ options: "-c statement_timeout=150" });
    const started = performance.now();
    const { errors } = await whileLocked(own, () =>
      own.run(query, { where: heavy.where }),
    );

    expect(errors).toHaveLength(1);
    expect(performance.now() - started).toBeLessThan(10_000);
  });
});
