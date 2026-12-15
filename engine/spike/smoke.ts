import pg from "pg";
import catalog from "./catalog.json" with { type: "json" };
import { pgDriver, rumble } from "./host.ts";

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL });
const { f, abilityBuilder, findMany } = await rumble<{ userId: number }>({ catalog, driver: pgDriver(pool) });

abilityBuilder.user.allow("read");
abilityBuilder.post.allow("read").when(f.post.published.eq(true));
abilityBuilder.post.allow("read").when(({ userId }) => f.post.authorId.eq(userId));
await Promise.resolve();

const ctx = { userId: 1 };
const visible = await findMany("post", { ctx });
console.log("visible posts for user 1:", visible.length);

const byAuthor = await findMany("post", {
  ctx,
  where: (f) => f.post.author.name.eq("user 2"),
  include: ["author"],
  limit: 5,
});
console.log("first post of user 2:", JSON.stringify(byAuthor[0]));

const users = await findMany("user", { ctx, where: (f) => f.user.id.eq(1), include: ["posts"] });
console.log("user 1 posts visible to user 2:", (await findMany("user", { ctx: { userId: 2 }, where: (f) => f.user.id.eq(1), include: ["posts"] }))[0].posts.length, "to user 1:", users[0].posts.length);

const withPost = await findMany("user", { ctx, where: (f) => f.user.posts.any(f.post.title.eq("post 1999")) });
console.log("users with post 1999:", withPost.map((u: any) => u.id));
await pool.end();
