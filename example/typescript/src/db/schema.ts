import { emailAddress, personName, scalar } from "@m1212e/rumble";
import {
  boolean,
  index,
  integer,
  pgEnum,
  pgTable,
  serial,
  text,
} from "drizzle-orm/pg-core";

export const moodEnum = pgEnum("mood_native", ["sad", "ok", "happy"] as const);

// a scalar of our own, see ../types.ts
export const Slug = scalar("Slug", {
  description: "A lowercase name for URLs",
  parse: (value) => String(value).trim().toLowerCase().replaceAll(" ", "-"),
});

export const users = pgTable("users_table", {
  id: serial().primaryKey().notNull(),
  // these two check their values, in the api as well as in your own drizzle queries
  name: personName().notNull(),
  email: emailAddress().unique(),
  moodcol: moodEnum().default("ok"),
});

// postgres does not create an index for foreign keys by itself. Add one, so loading the
// related rows stays fast
export const posts = pgTable(
  "posts_table",
  {
    id: serial().primaryKey().notNull(),
    title: text().notNull(),
    slug: Slug.column(),
    published: boolean().notNull().default(true),
    authorId: integer().references(() => users.id, {
      onDelete: "cascade",
    }),
  },
  (table) => [index().on(table.authorId)],
);

export const comments = pgTable(
  "comments_table",
  {
    id: serial().primaryKey().notNull(),
    text: text().notNull(),
    postId: integer().references(() => posts.id, {
      onDelete: "cascade",
    }),
    ownerId: integer().references(() => users.id, {
      onDelete: "cascade",
    }),
  },
  (table) => [index().on(table.postId), index().on(table.ownerId)],
);
