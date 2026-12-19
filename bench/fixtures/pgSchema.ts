// The test schema on Postgres with the root drizzle copy, for the old library in
// bench/engine-compare.ts (engine/ts/test/db has the same for the engine).
import { defineRelations } from "drizzle-orm";
import * as t from "drizzle-orm/pg-core";
import { pgTable as table } from "drizzle-orm/pg-core";

export const users = table("users_table", {
  id: t.text().primaryKey(),
  firstName: t.text(),
  lastName: t.text(),
  email: t.text().notNull(),
});

export const posts = table("posts_table", {
  id: t.text().primaryKey(),
  title: t.text(),
  text: t.text(),
  ownerId: t.text().references(() => users.id, { onDelete: "cascade" }),
});

export const comments = table("comments_table", {
  id: t.text().primaryKey(),
  text: t.text(),
  published: t.boolean(),
  someNumber: t.numeric({ mode: "number" }).default(0),
  postId: t
    .text()
    .notNull()
    .references(() => posts.id, { onDelete: "cascade" }),
  ownerId: t
    .text()
    .notNull()
    .references(() => users.id, { onDelete: "cascade" }),
});

export const relations = defineRelations({ users, posts, comments }, (r) => ({
  users: {
    posts: r.many.posts({
      from: r.users.id,
      to: r.posts.ownerId,
    }),
    comments: r.many.comments({
      from: r.users.id,
      to: r.comments.ownerId,
    }),
  },
  posts: {
    comments: r.many.comments({
      from: r.posts.id,
      to: r.comments.postId,
    }),
    author: r.one.users({
      from: r.posts.ownerId,
      to: r.users.id,
      optional: true,
    }),
  },
  comments: {
    author: r.one.users({
      from: r.comments.ownerId,
      to: r.users.id,
      optional: false,
    }),
    post: r.one.posts({
      from: r.comments.postId,
      to: r.posts.id,
      optional: false,
    }),
  },
}));
