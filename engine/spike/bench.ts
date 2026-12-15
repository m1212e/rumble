// Latency of the same reads through drizzle (today's rumble query path)
// and through the wasm engine (Toasty in wasm, pg in JS).
// Run with: DATABASE_URL=... node --experimental-strip-types bench.ts

import pg from "pg";
import { bigint, bigserial, boolean, pgTable, text } from "drizzle-orm/pg-core";
import { defineRelations } from "drizzle-orm";
import { drizzle } from "drizzle-orm/node-postgres";
import catalog from "./catalog.json" with { type: "json" };
import { pgDriver, rumble } from "./host.ts";

const users = pgTable("users", { id: bigserial({ mode: "number" }).primaryKey(), name: text().notNull(), email: text().notNull() });
const posts = pgTable("posts", {
  id: bigserial({ mode: "number" }).primaryKey(),
  title: text().notNull(),
  published: boolean().notNull(),
  authorId: bigint("author_id", { mode: "number" }).notNull(),
});
const relations = defineRelations({ users, posts }, (r) => ({
  users: { posts: r.many.posts() },
  posts: { author: r.one.users({ from: r.posts.authorId, to: r.users.id }) },
}));

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 1 });
const db = drizzle({ client: pool, relations });

const { f, abilityBuilder, findMany } = await rumble<{ userId: number }>({ catalog, driver: pgDriver(pool) });
abilityBuilder.user.allow("read");
abilityBuilder.post.allow("read").when(f.post.published.eq(true));
abilityBuilder.post.allow("read").when(({ userId }) => f.post.authorId.eq(userId));
await Promise.resolve();
const ctx = { userId: 1 };
const visible = { OR: [{ published: true }, { authorId: 1 }] };

const cases: [string, () => Promise<unknown[]>, () => Promise<unknown[]>][] = [
  [
    "one post by id",
    () => db.query.posts.findMany({ where: { AND: [visible, { id: 7 }] } }),
    () => findMany("post", { ctx, where: (f) => f.post.id.eq(7) }),
  ],
  [
    "5 posts of a user, author included",
    () => db.query.posts.findMany({ where: { AND: [visible, { author: { name: "user 2" } }] }, with: { author: true }, limit: 5 }),
    () => findMany("post", { ctx, where: (f) => f.post.author.name.eq("user 2"), include: ["author"], limit: 5 }),
  ],
  [
    "a user with readable posts included (20)",
    () => db.query.users.findMany({ where: { id: 1 }, with: { posts: { where: visible } } }),
    () => findMany("user", { ctx, where: (f) => f.user.id.eq(1), include: ["posts"] }),
  ],
  [
    "all readable posts (1,340 rows)",
    () => db.query.posts.findMany({ where: visible }),
    () => findMany("post", { ctx }),
  ],
];

async function time(fn: () => Promise<unknown[]>, n: number) {
  for (let i = 0; i < 30; i++) await fn();
  const t: number[] = [];
  for (let i = 0; i < n; i++) {
    const s = performance.now();
    await fn();
    t.push(performance.now() - s);
  }
  t.sort((a, b) => a - b);
  return { p50: t[Math.floor(n / 2)], mean: t.reduce((a, b) => a + b, 0) / n };
}

const N = Number(process.env.N ?? 300);
console.log(`| Query | drizzle p50 (ms) | wasm engine p50 (ms) | rows |`);
console.log(`| --- | --- | --- | --- |`);
for (const [name, viaDrizzle, viaEngine] of cases) {
  const a = await viaDrizzle();
  const b = await viaEngine();
  const d = await time(viaDrizzle, N);
  const e = await time(viaEngine, N);
  console.log(`| ${name} | ${d.p50.toFixed(2)} | ${e.p50.toFixed(2)} | ${a.length}/${b.length} |`);
}
await pool.end();
