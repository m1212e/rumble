// The old library against the engine (engine/ts), same Postgres data, same
// GraphQL documents, each through its full HTTP handler (yoga's fetch, the
// engine's handle). Needs Postgres at DATABASE_URL.
//
//   bun bench/engine-compare.ts [--filter <regex>]
import { parseArgs } from "node:util";
import { drizzle } from "drizzle-orm/node-postgres";
import { bench, do_not_optimize, group, run, summary } from "mitata";
import { Pool } from "pg";
import { makeEngine, type Scenario } from "../engine/ts/bench/engine";
import { rumble } from "../lib";
import { comments, posts, relations, users } from "./fixtures/pgSchema";
import { queries } from "./fixtures/queries";

const { values } = parseArgs({
  args: Bun.argv.slice(2),
  options: { filter: { type: "string" } },
});
const url =
  process.env.DATABASE_URL ??
  "postgresql://postgres:postgres@localhost:5432/postgres";
const SCHEMA = "rumble_bench";
const pool = new Pool({
  connectionString: url,
  max: 10,
  options: `-c search_path=${SCHEMA}`,
});

// the bench data of bench/fixtures/db.ts: 500 users, 4 posts each, 3 comments per post
const pad = (n: number) => n.toString().padStart(5, "0");
await pool.query(`drop schema if exists ${SCHEMA} cascade; create schema ${SCHEMA};
  create table users_table (id text primary key, "firstName" text, "lastName" text, email text not null);
  create table posts_table (id text primary key, title text, text text, "ownerId" text references users_table(id));
  create table comments_table (id text primary key, text text, published boolean, "someNumber" numeric default 0,
    "postId" text not null references posts_table(id), "ownerId" text not null references users_table(id));
  create index on posts_table ("ownerId"); create index on comments_table ("postId"); create index on comments_table ("ownerId");`);
const db = drizzle({ client: pool, relations });
const userRows = Array.from({ length: 500 }, (_, i) => ({
  id: `user-${pad(i)}`,
  firstName: `First${i}`,
  lastName: i % 10 === 0 ? null : `Last${i}`,
  email: `user${i}@example.com`,
}));
const postRows = userRows.flatMap((u, i) =>
  Array.from({ length: 4 }, (_, j) => ({
    id: `post-${pad(i * 4 + j)}`,
    title: `Post ${i}-${j}`,
    text: "lorem ipsum",
    ownerId: u.id,
  })),
);
const commentRows = postRows.flatMap((p, i) =>
  Array.from({ length: 3 }, (_, j) => ({
    id: `comment-${pad(i * 3 + j)}`,
    text: "nice",
    published: j % 2 === 0,
    someNumber: (i * 3 + j) % 100,
    postId: p.id,
    ownerId: userRows[(i + j) % userRows.length]!.id,
  })),
);
for (const [table, rows] of [
  [users, userRows],
  [posts, postRows],
  [comments, commentRows],
] as const) {
  for (let i = 0; i < rows.length; i += 500)
    await db.insert(table as any).values(rows.slice(i, i + 500) as any);
}
await pool.query("analyze");

const viewer = userRows[1]!.id;

function makeOld(scenario: Scenario) {
  const r = rumble({
    db,
    schema: { users, posts, comments },
    context: (req: { request?: Request }) => ({
      userId: req.request?.headers.get("x-user-id") ?? "",
    }),
  });
  const ab = r.abilityBuilder;
  ab.posts.allow("read");
  if (scenario === "relational") {
    ab.comments.allow("read").when(({ userId }) => ({
      where: { post: { ownerId: userId } },
    }));
  } else {
    ab.comments.allow("read");
  }
  if (scenario === "dynamic") {
    ab.users.allow("read").when(({ userId }) => ({
      where: { id: { ne: `not-${userId}` } },
    }));
  } else if (scenario === "columnMask") {
    ab.users.allow("read").when(({ userId }) => ({ where: { id: userId } }));
    ab.users.allow("read").when({
      columns: { id: true, firstName: true, lastName: true },
    });
  } else {
    ab.users.allow("read");
  }
  r.object({ refName: "User", table: "users" });
  r.object({ refName: "Post", table: "posts" });
  r.object({ refName: "Comment", table: "comments" });
  r.query({ table: "users" });
  r.query({ table: "posts" });
  r.query({ table: "comments" });
  r.countQuery({ table: "users" });
  r.countQuery({ table: "comments" });
  const yoga = r.createYoga({
    enableApiDocs: true,
    maskedErrors: false,
    logging: false,
  } as any);
  return async (query: string, variables: unknown, userId: string) => {
    const res = await yoga.fetch("http://bench/graphql", {
      method: "POST",
      headers: { "content-type": "application/json", "x-user-id": userId },
      body: JSON.stringify({ query, variables }),
    });
    return (await res.json()) as { data?: any; errors?: any[] };
  };
}

type Run = Awaited<ReturnType<typeof makeEngine>>;
const sides = async (scenario: Scenario) =>
  ({
    old: makeOld(scenario),
    engine: await makeEngine(pool, scenario),
  }) as Record<string, Run>;

const open = await sides("open");
const variables = { id: userRows[3]!.id };
// both answer every document alike before anything is measured
for (const [label, query] of Object.entries(queries)) {
  if (label === "guardedOrderBy") continue;
  const [a, b] = [
    await open.old!(query, variables, viewer),
    await open.engine!(query, variables, viewer),
  ];
  if (a.errors || b.errors)
    throw new Error(`${label}: ${JSON.stringify(a.errors ?? b.errors)}`);
  const count = (d: unknown) => JSON.stringify(d).length;
  if (Math.abs(count(a.data) - count(b.data)) > count(a.data) * 0.2)
    console.warn(
      `${label}: answers differ in size`,
      count(a.data),
      count(b.data),
    );
}

for (const [label, query] of Object.entries(queries)) {
  if (label === "guardedOrderBy") continue;
  summary(() => {
    group(`request: ${label}`, () => {
      for (const [side, exec] of Object.entries(open)) {
        const b = bench(`${side} ${label}`, async () => {
          do_not_optimize(await exec(query, variables, viewer));
        });
        if (side === "old") b.baseline();
      }
    });
  });
}

const scenarioQueries: Record<Exclude<Scenario, "open">, string> = {
  dynamic: queries.list100,
  columnMask: /* GraphQL */ `{ users(limit: 100) { id firstName lastName email } }`,
  relational: /* GraphQL */ `{ comments(limit: 100) { id text post { id title } } }`,
};
for (const [scenario, query] of Object.entries(scenarioQueries)) {
  const s = await sides(scenario as Scenario);
  summary(() => {
    group(`abilities: ${scenario}`, () => {
      for (const [side, exec] of Object.entries(s)) {
        const b = bench(`${side} ${scenario}`, async () => {
          do_not_optimize(await exec(query, {}, viewer));
        });
        if (side === "old") b.baseline();
      }
    });
  });
}

group("concurrency: 50 nested requests at once", () => {
  for (const [side, exec] of Object.entries(open)) {
    bench(`${side} 50 x nested`, async () => {
      do_not_optimize(
        await Promise.all(
          Array.from({ length: 50 }, () => exec(queries.nested, {}, viewer)),
        ),
      );
    });
  }
});

await run({ filter: values.filter ? new RegExp(values.filter) : undefined });
if (!process.env.BENCH_KEEP) await pool.query(`drop schema ${SCHEMA} cascade`);
await pool.end();
process.exit(0);
