// Sends one read that crashes the engine today, then a harmless one, and
// prints what both of them got. Takes the read as its argument.
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../../lib/ts";
import { makeDBForTest } from "../db/db";

const users = pg.pgTable("users", { id: pg.text().primaryKey() });
const posts = pg.pgTable("posts", {
  id: pg.text().primaryKey(),
  authorId: pg.text("author_id").notNull(),
  tags: pg.text().array().notNull(),
  scan: pg.bytea(),
});

const db = await makeDBForTest(
  `create table users (id text primary key);
   create table posts (id text primary key, author_id text not null, tags text[] not null, scan bytea);
   insert into users values ('ada'), ('bob');
   insert into posts values ('p1', 'ada', '{a}'), ('p2', 'ada', '{}'), ('p3', 'bob', '{a,b}');`,
  defineRelations({ users, posts }, (r) => ({
    posts: { author: r.one.users({ from: r.posts.authorId, to: r.users.id }) },
    users: { posts: r.many.posts({ from: r.users.id, to: r.posts.authorId }) },
  })),
);

const r = await rumble({ db });
r.abilities.posts.allow("read");
r.abilities.users
  .allow("read")
  .when(({ context }: any) => ({ where: { id: context.userId } }));

for (const table of ["users", "posts"] as const) {
  r.implementObject({ table });
  r.implementQuery({ table });
  r.implementCount({ table });
}

const run = (query: string) =>
  r.execute({ query }, { userId: "ada" } as any).catch((error) => ({
    crashed: error.message,
  }));

const answer = await run(process.argv[2]!);
const next = await run("{ __typename }");
console.log(JSON.stringify({ answer, next }));
process.exit(0);
