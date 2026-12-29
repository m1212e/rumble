// Request benchmarks: the same GraphQL documents through the full HTTP handler,
// against Postgres at DATABASE_URL (seeded into its own schema, dropped after).
//
//   bun run bench [--filter <regex>]   (BENCH_KEEP=1 keeps the data)
import { parseArgs } from "node:util";
import { drizzle } from "drizzle-orm/node-postgres";
import { bench, do_not_optimize, group, run, summary } from "mitata";
import { Pool } from "pg";
import { relations } from "../test/db/relations";
import { comments, posts, users } from "../test/db/schema";
import { makeInstance, type Scenario } from "./instance";
import { assertOk, queries } from "./queries";

const { values } = parseArgs({
  args: process.argv.slice(2),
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

// 500 users, 4 posts each, 3 comments per post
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
  for (let i = 0; i < rows.length; i += 500) {
    await db.insert(table as any).values(rows.slice(i, i + 500) as any);
  }
}

await pool.query("analyze");

const viewer = userRows[1]!.id;

const open = await makeInstance(pool, "open");
const variables = { id: userRows[3]!.id };
// every document answers without errors before anything is measured
for (const [label, query] of Object.entries(queries)) {
  if (label === "guardedOrderBy") {
    continue;
  }

  assertOk(await open(query, variables, viewer), label);
}

summary(() => {
  for (const [label, query] of Object.entries(queries)) {
    if (label === "guardedOrderBy") {
      continue;
    }

    bench(`request: ${label}`, async () => {
      do_not_optimize(await open(query, variables, viewer));
    });
  }
});

const scenarioQueries: Record<Exclude<Scenario, "open">, string> = {
  dynamic: queries.list100,
  columnMask: /* GraphQL */ `{ users(limit: 100) { id firstName lastName email } }`,
  relational: /* GraphQL */ `{ comments(limit: 100) { id text post { id title } } }`,
};

for (const [scenario, query] of Object.entries(scenarioQueries)) {
  const exec = await makeInstance(pool, scenario as Scenario);
  group(`abilities: ${scenario}`, () => {
    bench(scenario, async () => {
      do_not_optimize(await exec(query, {}, viewer));
    });
  });
}

group("concurrency", () => {
  bench("50 nested requests at once", async () => {
    do_not_optimize(
      await Promise.all(
        Array.from({ length: 50 }, () => open(queries.nested, {}, viewer)),
      ),
    );
  });
});

await run({ filter: values.filter ? new RegExp(values.filter) : undefined });

if (!process.env.BENCH_KEEP) {
  await pool.query(`drop schema ${SCHEMA} cascade`);
}

await pool.end();
process.exit(0);
