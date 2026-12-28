// Counts users with a filter that goes back and forth between users and posts,
// as many times as the first argument says. Prints how long it took.
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../../lib/ts";
import { makeDBForTest } from "../db/db";

const users = pg.pgTable("users", { id: pg.text().primaryKey() });
const posts = pg.pgTable("posts", {
  id: pg.text().primaryKey(),
  ownerId: pg.text("owner_id"),
});

const relations = defineRelations({ users, posts }, (r) => ({
  users: { posts: r.many.posts({ from: r.users.id, to: r.posts.ownerId }) },
  posts: { owner: r.one.users({ from: r.posts.ownerId, to: r.users.id }) },
}));

const db = await makeDBForTest(
  `create table users (id text primary key);
   create table posts (id text primary key, owner_id text);`,
  relations,
);

const r = await rumble({ db });
r.abilities.users.allow("read");
r.abilities.posts.allow("read");
r.implementObject({ table: "users" });
r.implementObject({ table: "posts" });
r.implementCount({ table: "users" });

let where = '{ id: { eq: "a" } }';
for (let hop = Number(process.argv[2]); hop > 0; hop--) {
  where = `{ ${hop % 2 ? "posts" : "owner"}: ${where} }`;
}

const start = performance.now();
const { data, errors } = await r.execute(
  { query: `{ usersCount(where: ${where}) }` },
  {},
);

console.log(
  JSON.stringify({ data, errors, ms: Math.round(performance.now() - start) }),
);

process.exit(0);
