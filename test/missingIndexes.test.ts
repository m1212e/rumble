// A warning for relations whose tables Postgres reads as a whole for each row.
import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

const users = pg.pgTable("users", { id: pg.text().primaryKey() });
const posts = pg.pgTable("posts", {
  id: pg.text().primaryKey(),
  authorId: pg.text("author_id").notNull(),
});
const likes = pg.pgTable("likes", {
  userId: pg.text("user_id").primaryKey(),
  postId: pg.text("post_id"),
});

const relations = defineRelations({ users, posts, likes }, (r) => ({
  users: {
    posts: r.many.posts({ from: r.users.id, to: r.posts.authorId }),
    liked: r.many.posts({
      from: r.users.id.through(r.likes.userId),
      to: r.posts.id.through(r.likes.postId),
    }),
  },
  posts: {
    author: r.one.users({ from: r.posts.authorId, to: r.users.id }),
    likedBy: r.many.users({
      from: r.posts.id.through(r.likes.postId),
      to: r.users.id.through(r.likes.userId),
    }),
  },
}));

const TABLES = `create table users (id text primary key);
  create table posts (id text primary key, author_id text not null);
  create table likes (user_id text, post_id text, primary key (user_id, post_id));`;

/**
 * The warnings of an API over a database with these `indexes`.
 */
async function warnings(
  indexes = "",
  { objects = ["users", "posts"], ...options }: Record<string, any> = {},
) {
  const db = await makeDBForTest(`${TABLES} ${indexes}`, relations);
  const warned: string[] = [];
  const warn = (_: unknown, message: string) => warned.push(message);
  const logger = { logger: { ...console, info() {}, warn } };
  const r: any = await rumble({ db, logger, ...options });
  for (const table of ["users", "posts", "likes"]) {
    r.abilities[table].allow("read");
  }

  for (const table of objects) {
    r.implementObject({ table });
  }

  r.implementQuery({ table: "users" });
  await r.execute({ query: "{ users { id } }" }, {});
  await Bun.sleep(300);
  return warned;
}

const AUTHOR = "`posts`: `author_id`, for `users.posts`";
const LIKED = "`likes`: `post_id`, for `posts.likedBy`";

/**
 * The lines of the one warning that name a missing index.
 */
const missing = (warned: string[]) => {
  expect(warned.length).toBeLessThan(2);
  return (warned[0] ?? "")
    .split("\n")
    .slice(1, -1)
    .map((line) => line.trim());
};

describe("a missing index", () => {
  test("is told once, with each table and column a relation is found by", async () => {
    // the primary key of `likes` starts with the user
    expect(missing(await warnings())).toEqual([LIKED, AUTHOR]);
  });

  test.each<[string, string, number]>([
    ["an index", "create index on posts (author_id)", 1],
    ["one that starts with it", "create index on posts (author_id, id)", 1],
    ["a unique one", "create unique index on posts (author_id)", 1],
    ["a hash index", "create index on posts using hash (author_id)", 1],
    ["not one that ends with it", "create index on posts (id, author_id)", 2],
    [
      "not one over some rows",
      "create index on posts (author_id) where id > 'x'",
      2,
    ],
    ["not one on an expression", "create index on posts (lower(author_id))", 2],
  ])("is not missing with %s", async (_, index, left) => {
    expect(missing(await warnings(index))).toHaveLength(left);
  });

  test("concerns only relations of the API", async () => {
    expect(await warnings("", { objects: ["users"] })).toEqual([]);
  });

  test("can be ignored", async () => {
    expect(await warnings("", { missingIndexWarnings: false })).toEqual([]);
  });
});
