// The test schema of the TS package, on Postgres.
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

export const ddl = `
create table users_table (id text primary key, "firstName" text, "lastName" text, email text not null);
create table posts_table (id text primary key, title text, text text, "ownerId" text references users_table(id) on delete cascade);
create table comments_table (id text primary key, text text, published boolean, "someNumber" numeric default 0,
  "postId" text not null references posts_table(id) on delete cascade,
  "ownerId" text not null references users_table(id) on delete cascade);
`;
