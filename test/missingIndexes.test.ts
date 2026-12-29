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

const AUTHOR = "no index of the table `posts` starts with `author_id`";
const LIKED = "no index of the table `likes` starts with `post_id`";

describe("a missing index", () => {
  test("is told for each table and column a relation is found by", async () => {
    const warned = await warnings();
    expect(warned).toHaveLength(2);
    // the primary key of `likes` starts with the user
    expect(warned.join("\n")).toContain(AUTHOR);
    expect(warned.join("\n")).toContain(LIKED);
    expect(warned.join("\n")).toContain("`users.posts`");
    expect(warned.join("\n")).not.toContain("`users.liked`");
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
    expect(await warnings(index)).toHaveLength(left);
  });

  test("concerns only relations of the API", async () => {
    expect(await warnings("", { objects: ["users"] })).toEqual([]);
  });

  test("can be ignored", async () => {
    expect(await warnings("", { missingIndexWarnings: false })).toEqual([]);
  });
});
