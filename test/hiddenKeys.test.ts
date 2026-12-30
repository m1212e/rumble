// A relation shows nothing where the caller may not read the column it joins
// on. The log says so, as nothing in the answer does.
import { expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

const users = pg.pgTable("users", { id: pg.integer().primaryKey() });
const posts = pg.pgTable("posts", {
  id: pg.integer().primaryKey(),
  title: pg.text(),
  authorId: pg.integer("author_id"),
});

const likes = pg.pgTable("likes", {
  id: pg.integer().primaryKey(),
  userId: pg.integer("user_id"),
  postId: pg.integer("post_id"),
});

const relations = defineRelations({ users, posts, likes }, (r) => ({
  users: {
    posts: r.many.posts({ from: r.users.id, to: r.posts.authorId }),
    liked: r.many.posts({
      from: r.users.id.through(r.likes.userId),
      to: r.posts.id.through(r.likes.postId),
    }),
  },
  posts: { author: r.one.users({ from: r.posts.authorId, to: r.users.id }) },
}));

/**
 * An API whose callers may only read these columns, where some are named.
 */
async function instance({
  posts: postColumns = ["id", "title", "authorId"],
  likes: likeColumns = ["id", "userId", "postId"],
}: {
  posts?: ("id" | "title" | "authorId")[];
  likes?: ("id" | "userId" | "postId")[];
}) {
  const db = await makeDBForTest(
    `create table users (id int primary key);
     create table posts (id int primary key, title text, author_id int);
     create table likes (id int primary key, user_id int, post_id int);
     insert into users values (1); insert into posts values (1, 'a', 1);
     insert into likes values (1, 1, 1);`,
    relations,
  );

  const warned: string[] = [];
  const warn = (_: unknown, message: string) => warned.push(message);
  const r = await rumble({
    db,
    missingIndexWarnings: false,
    logger: { logger: { ...console, info() {}, warn } },
    isAI: (context: { ai?: boolean }) => Boolean(context.ai),
    context: (): { ai?: boolean } => ({}),
  });

  r.abilities.users.allow("read");
  r.abilities.posts.allow("read").when({ columns: postColumns });
  r.abilities.likes.allow("read").when({ columns: likeColumns });

  r.implementObject({ table: "users" });
  const Post = r.implementObject({ table: "posts" });
  r.implementQuery({ table: "users" });
  r.implementQuery({ table: "posts" });
  r.queryField("own", {
    type: [Post],
    resolve: ({ guarded }) => guarded.posts.findMany(),
  });

  const run = (query: string, context = {}) => r.execute({ query }, context);
  return { r, run, warned };
}

test("tells once which ability hides the column, and nothing to the client", async () => {
  const { run, warned } = await instance({ posts: ["id", "title"] });
  const query = "{ posts { id author { id } } }";
  const empty = { data: { posts: [{ id: "1", author: null }] } };
  expect(await run(query)).toEqual(empty);
  expect(await run(query)).toEqual(empty);

  expect(warned).toEqual([
    expect.stringMatching(
      /^`posts\.author` stays empty where the caller may not read `authorId` of `posts`, .*Add `authorId` to the `columns` of the ability at .*hiddenKeys\.test\.ts:\d+/,
    ),
  ]);
});

test("also from the other side, where the list is empty", async () => {
  const { run, warned } = await instance({ posts: ["id", "title"] });
  expect(await run("{ users { posts { id } } }")).toEqual({
    data: { users: [{ posts: [] }] },
  });

  expect(warned).toEqual([
    expect.stringMatching(/^`users\.posts` stays empty/),
  ]);
});

test("also for the rows of a resolver", async () => {
  const { run, warned } = await instance({ posts: ["id", "title"] });
  await run("{ own { author { id } } }");
  expect(warned).toEqual([
    expect.stringMatching(/^`posts\.author` stays empty/),
  ]);
});

test("also for the table between two others", async () => {
  const { run, warned } = await instance({ likes: ["id", "userId"] });
  expect(await run("{ users { liked { id } } }")).toEqual({
    data: { users: [{ liked: [] }] },
  });

  expect(warned).toEqual([
    expect.stringMatching(/^`users\.liked` .* `postId` of `likes`/),
  ]);
});

test("says nothing of what is hidden from AI", async () => {
  const { r, run, warned } = await instance({});
  r.abilities.posts.hideFromAI(["authorId"]);
  expect(await run("{ posts { author { id } } }", { ai: true })).toEqual({
    data: { posts: [{ author: null }] },
  });

  expect(warned).toEqual([]);
});

test("says nothing where the relation has its rows, or nobody asked for it", async () => {
  const readable = await instance({ posts: ["id", "authorId"] });
  expect(await readable.run("{ posts { author { id } } }")).toEqual({
    data: { posts: [{ author: { id: "1" } }] },
  });

  const hidden = await instance({ posts: ["id", "title"] });
  await hidden.run("{ posts { id title } }");
  expect([...readable.warned, ...hidden.warned]).toEqual([]);
});
