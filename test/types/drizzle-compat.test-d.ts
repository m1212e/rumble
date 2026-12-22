/**
 * Everywhere rumble takes a `where` (the request tools
 * `db.<table>.findMany/findFirst/count/update/delete` and ability rules
 * `.when(...)`), it takes exactly Drizzle's relational query v2 filter
 * object, typed as Drizzle types it, release after release. Checked by
 * `tsc --noEmit` (`bun run typecheck`); nothing here runs.
 *
 * The expected types come from Drizzle itself (`db.query.<table>.findMany`),
 * never from hand-written copies, so a Drizzle upgrade that changes them
 * changes this test too. `@ts-expect-error` lines are what both Drizzle
 * and rumble reject.
 */

import { expectTypeOf } from "bun:test";
import type { EmptyFilter, RelationsFilter } from "drizzle-orm";
import { type Filter, type RequestTools, rumble } from "../../lib/ts";
import type { DB } from "../db/db";

declare const db: DB;

type Table = "users" | "posts" | "comments";

/** Drizzle's `where` for a table, as its relational query takes it. */
type DrizzleWhere<T extends Table> = NonNullable<
  NonNullable<Parameters<DB["query"][T]["findMany"]>[0]>["where"]
>;

type Tools = RequestTools<DB, "read" | "update" | "delete">["guarded"];

type Opts<T extends Table, M extends keyof Tools[T]> = NonNullable<
  Parameters<Extract<Tools[T][M], (...args: any[]) => any>>[0]
>;

/** rumble's `where` for a table and tool. */
type ToolWhere<
  T extends Table,
  M extends "findMany" | "findFirst" | "count" | "update" | "delete",
> = NonNullable<Opts<T, M> extends { where?: infer W } ? W : never>;

// The derivation above is Drizzle's exported filter type of the table.
type Schema = DB["_"]["relations"];
expectTypeOf<DrizzleWhere<"posts">>().toEqualTypeOf<
  RelationsFilter<Schema["posts"], Schema> | EmptyFilter
>();

declare const usersWhere: DrizzleWhere<"users">;
declare const postsWhere: DrizzleWhere<"posts">;
declare const commentsWhere: DrizzleWhere<"comments">;

// ─── every tool takes Drizzle's filter for its table ──────────────────────

export const findMany: ToolWhere<"posts", "findMany"> = postsWhere;
export const findFirst: ToolWhere<"posts", "findFirst"> = postsWhere;
export const count: ToolWhere<"posts", "count"> = postsWhere;
export const update: ToolWhere<"posts", "update"> = postsWhere;
export const remove: ToolWhere<"posts", "delete"> = postsWhere;
export const users: ToolWhere<"users", "findMany"> = usersWhere;
export const comments: ToolWhere<"comments", "findMany"> = commentsWhere;

// assignability alone passes for a `where` that degraded to `{}` or
// `unknown`: besides Filter and field functions, each tool's `where` is
// exactly Drizzle's
type ObjectWhere<
  T extends Table,
  M extends "findMany" | "findFirst" | "count" | "update" | "delete",
> = Exclude<ToolWhere<T, M>, Filter | ((...args: never[]) => unknown)>;

expectTypeOf<ObjectWhere<"posts", "findMany">>().toEqualTypeOf<
  DrizzleWhere<"posts">
>();

expectTypeOf<ObjectWhere<"posts", "findFirst">>().toEqualTypeOf<
  DrizzleWhere<"posts">
>();

expectTypeOf<ObjectWhere<"posts", "count">>().toEqualTypeOf<
  DrizzleWhere<"posts">
>();

expectTypeOf<ObjectWhere<"posts", "update">>().toEqualTypeOf<
  DrizzleWhere<"posts">
>();

expectTypeOf<ObjectWhere<"posts", "delete">>().toEqualTypeOf<
  DrizzleWhere<"posts">
>();

expectTypeOf<ObjectWhere<"users", "findMany">>().toEqualTypeOf<
  DrizzleWhere<"users">
>();

expectTypeOf<ObjectWhere<"comments", "findMany">>().toEqualTypeOf<
  DrizzleWhere<"comments">
>();

// …and a filter of another table is not one of this table's
// @ts-expect-error users' where is no posts' where, today and after
export const mixed: ToolWhere<"posts", "findMany"> = usersWhere;

// ─── values, as resolvers write them ──────────────────────────────────────

export async function drizzleCompat() {
  const r = await rumble({ db, context: () => ({ userId: "u1" }) });

  // Drizzle itself: these compile, so they are what rumble must take
  await db.query.posts.findMany({ where: { id: "p" } });
  await db.query.posts.findMany({ where: { title: { like: "%a%" } } });
  await db.query.posts.findMany({ where: { author: { email: "e" } } });
  await db.query.users.findMany({ where: { posts: true } });

  await db.query.comments.findMany({
    where: { OR: [{ published: true }, { someNumber: { gt: 3 } }] },
  });

  await db.query.comments.findMany({ where: { NOT: { published: true } } });
  await db.query.users.findMany({ where: { firstName: { isNull: true } } });
  await db.query.users.findMany({ where: { id: { in: ["a", "b"] } } });

  // and what Drizzle rejects
  // @ts-expect-error drizzle: unknown column
  await db.query.posts.findMany({ where: { notAColumn: "p" } });
  // @ts-expect-error drizzle: wrong value type
  await db.query.posts.findMany({ where: { id: 1 } });
  // @ts-expect-error drizzle: wrong operator value type
  await db.query.comments.findMany({ where: { someNumber: { gt: "3" } } });
  // @ts-expect-error drizzle: unknown operator
  await db.query.posts.findMany({ where: { id: { equals: "p" } } });
  // @ts-expect-error drizzle: unknown column of a relation
  await db.query.posts.findMany({ where: { author: { notAColumn: 1 } } });

  r.queryField("run", {
    type: "JSON",
    nullable: true,
    resolve: async ({ guarded: tools }) => {
      await tools.posts.findMany({ where: { id: "p" } });
      await tools.posts.findFirst({ where: { title: { like: "%a%" } } });
      await tools.posts.count({ where: { author: { email: "e" } } });
      await tools.users.findMany({ where: { posts: true } });

      await tools.comments.findMany({
        where: { OR: [{ published: true }, { someNumber: { gt: 3 } }] },
      });

      await tools.posts.update({
        where: { id: "p" },
        set: { title: "t" },
      });

      await tools.posts.delete({ where: { id: { in: ["a"] } } });

      // what Drizzle rejects, rumble rejects: today and after
      // @ts-expect-error unknown column
      await tools.posts.findMany({ where: { notAColumn: "p" } });
      // @ts-expect-error wrong value type
      await tools.posts.findMany({ where: { id: 1 } });
      // @ts-expect-error wrong operator value type
      await tools.comments.findMany({ where: { someNumber: { gt: "3" } } });
      // @ts-expect-error unknown operator
      await tools.posts.findMany({ where: { id: { equals: "p" } } });
      // @ts-expect-error unknown column of a relation
      await tools.posts.findMany({ where: { author: { notAColumn: 1 } } });
      return null;
    },
  });

  // ─── abilities: `when` takes Drizzle's filter ──────────────────────────

  r.abilityBuilder.posts.allow("read").when({ where: postsWhere });
  r.abilityBuilder.posts.allow("read").when(() => ({ where: postsWhere }));

  r.abilityBuilder.posts
    .allow("update")
    .when((ctx) => ({ where: { ownerId: ctx.userId } }));

  r.abilityBuilder.users
    .allow("read")
    .when(() => ({ where: { posts: { title: { ilike: "%a%" } } } }));

  // @ts-expect-error unknown column, today and after
  r.abilityBuilder.posts.allow("read").when({ where: { notAColumn: 1 } });

  r.abilityBuilder.posts
    .allow("read")
    // @ts-expect-error wrong value type, today and after
    .when(() => ({ where: { id: 1 } }));
}
