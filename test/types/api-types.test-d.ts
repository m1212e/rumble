/**
 * Type tests of the server API, checked by `tsc --noEmit` (`bun run
 * typecheck`); nothing here runs. Resolvers take one
 * named parameter (`({ parent, args, context, guarded })`); field types are
 * built-in scalar names, type refs or object refs, required unless
 * `nullable: true`; a `where` is Drizzle's filter object (see
 * drizzle-compat.test-d.ts), a Filter, or a function of the typed fields
 * (`(c) => c.email.eq("a")`).
 *
 * Every `@ts-expect-error` must be needed: a wrong usage that compiles
 * fails the typecheck.
 */

import { expectTypeOf } from "bun:test";
import type { Tracer } from "@opentelemetry/api";
import { defineRelations, EmptyFilter, type SQL } from "drizzle-orm";
import type { NodePgDatabase } from "drizzle-orm/node-postgres";
import {
  alias,
  bigint,
  customType,
  date,
  integer,
  pgEnum,
  pgTable,
  text,
  timestamp,
  uuid,
} from "drizzle-orm/pg-core";
import type { Cluster, Redis } from "ioredis";
import {
  type Filter,
  type GraphQLResponse,
  type IncludeVariables,
  type ObjectRef,
  type OtelOptions,
  type RumbleOptions,
  redisPubSub,
  rumble,
  scalar,
  type ValueOf,
} from "../../lib/ts";
import type { Abilities } from "../../lib/ts/types/abilities";
import type { DB } from "../db/db";
import * as schema from "../db/schema";

declare const db: DB;

type UserRow = {
  id: string;
  firstName: string | null;
  lastName: string | null;
  email: string;
};

// a function nobody calls: rumble() is async
export async function apiTypes() {
  const r = await rumble({
    db,
    context: (_request, { mcp }) => {
      expectTypeOf(mcp).toEqualTypeOf<boolean | undefined>();
      return { userId: "u1" };
    },
  });

  // ─── rumble() ─────────────────────────────────────────────────────────────

  expectTypeOf<keyof typeof r>().toEqualTypeOf<
    | "abilities"
    | "fields"
    | "implementObject"
    | "implementQuery"
    | "implementCount"
    | "queryField"
    | "mutationField"
    | "subscriptionField"
    | "enumType"
    | "inputType"
    | "objectType"
    | "build"
    | "execute"
    | "handle"
    | "clientCreator"
    | "subscribe"
    | "websocketHooks"
    | "changed"
    | "updated"
    | "activeSubscriptions"
    | "sharedSubscriptionGroups"
    | "inserted"
    | "deleted"
    | "sdl"
    | "openapi"
    | "close"
  >();

  // @ts-expect-error a drizzle instance without relations
  await rumble({ db: {} });

  // ─── abilities: one entry per table ──────────────────────────────────

  expectTypeOf<keyof typeof r.abilities>().toEqualTypeOf<
    "users" | "posts" | "comments"
  >();

  // @ts-expect-error tables that don't exist
  r.abilities.notATable;

  // the default actions
  r.abilities.users.allow("read");
  r.abilities.users.allow("create");
  r.abilities.users.allow("update");
  r.abilities.users.allow("delete");
  r.abilities.users.allow(["read", "update"]);
  // @ts-expect-error an action that doesn't exist
  r.abilities.users.allow("definitelyNotAnAction");
  // @ts-expect-error an action that doesn't exist, in a list
  r.abilities.users.allow(["read", "publish"]);
  // @ts-expect-error an action that doesn't exist, on filter()
  r.abilities.users.filter("definitelyNotAnAction");

  // static conditions: filters of the table's fields, its columns, a limit
  r.abilities.users.allow("read").when({
    where: (u) => u.email.eq("a"),
    columns: ["id", "email"],
    limit: 3,
  });

  r.abilities.users.allow("read").when({ columns: { email: false } });

  r.abilities.users
    .allow("read")
    .when({ where: (u) => u.posts.some((p) => p.title.eq("t")) });

  r.abilities.comments
    .allow("read")
    .when({ where: (c) => c.post.author.email.ilike("%@x") });

  // @ts-expect-error unknown column in where
  r.abilities.users.allow("read").when({ where: (u) => u.notAColumn });
  // @ts-expect-error wrong value type in where
  r.abilities.users.allow("read").when({ where: (u) => u.email.eq(1) });
  // @ts-expect-error unknown column in columns
  r.abilities.users.allow("read").when({ columns: ["notAColumn"] });
  // @ts-expect-error unknown column in a columns map
  r.abilities.users.allow("read").when({ columns: { notAColumn: true } });
  // @ts-expect-error a limit is a number
  r.abilities.users.allow("read").when({ limit: "3" });

  // dynamic conditions see the context and the table's fields
  r.abilities.users.allow("read").when(({ context: ctx, fields: u }) => {
    expectTypeOf(ctx).toEqualTypeOf<{ userId: string }>();
    expectTypeOf(u.id.eq).parameter(0).toEqualTypeOf<string>();
    return u.id.eq(ctx.userId);
  });

  r.abilities.users.allow("read").when(() => "allow");
  r.abilities.users.allow("read").when(() => undefined);
  r.abilities.users.allow("read").when(() => null);

  r.abilities.users.allow("read").when(async ({ context: ctx }) => ({
    where: (u) => u.id.eq(ctx.userId),
    limit: 1,
  }));

  r.abilities.users.allow("read").when(() => ({ columns: ["id"] }));
  r.abilities.users.allow("read").when({ limit: null });
  // @ts-expect-error an empty rule may have lost its condition
  r.abilities.users.allow("read").when({});
  // @ts-expect-error so may an empty answer
  r.abilities.users.allow("read").when(({ isAI }) => (isAI ? {} : "allow"));
  // @ts-expect-error also a promised one
  r.abilities.users.allow("read").when(async () => ({}));

  type Visitor = { userId?: string; admin: boolean; raw: any };
  const own = {} as Abilities<DB, Visitor, "read">["posts"];
  const read = own.allow("read");
  read.when(({ context: c }) => (c.admin ? "allow" : { where: { text: "x" } }));
  read.when(({ context: c }) =>
    c.userId ? { where: { ownerId: c.userId } } : undefined,
  );
  read.when(({ context: c, isAI }) => ({
    where: { ownerId: c.userId ?? EmptyFilter, ...(isAI && { text: "x" }) },
  }));
  read.when(({ context: c }) => ({ where: { ownerId: c.raw } }));
  read.when(({ context: c }) => ({
    where: { OR: [{ text: "x" }, { author: { id: c.userId ?? "" } }] },
    columns: ["id", "text"],
  }));

  // @ts-expect-error the id may be undefined
  read.when(({ context: c }) => ({ where: { ownerId: c.userId } }));
  // @ts-expect-error the id may be undefined
  read.when(({ context: c }) => ({ where: { ownerId: { eq: c.userId } } }));
  // @ts-expect-error the id may be undefined, further inside
  read.when(({ context: c }) => ({
    where: { OR: [{ text: "x" }, { ownerId: c.userId }] },
  }));
  // @ts-expect-error the id may be undefined, in a promise
  read.when(async ({ context: c }) => ({ where: { ownerId: c.userId } }));
  // @ts-expect-error the condition may be empty
  read.when(({ context: c }) => ({
    where: c.userId ? { ownerId: c.userId } : {},
  }));
  // @ts-expect-error the columns may be undefined
  read.when(({ context: c }) => ({
    where: { text: "x" },
    columns: c.admin ? undefined : ["id"],
  }));
  // @ts-expect-error a misspelled column next to a right one
  read.when(() => ({ where: { text: "x", ownerID: "a" } }));
  // @ts-expect-error a misspelled part in one of the answers
  read.when(({ context: c }) => {
    return c.admin ? "allow" : { where: { text: "x" }, colums: ["id"] };
  });
  // @ts-expect-error only "allow" is a valid string answer
  r.abilities.users.allow("read").when(() => "deny");
  // @ts-expect-error the context has no such field
  r.abilities.users.allow("read").when(({ context: ctx }) => ctx.orgId);

  r.abilities.users.allow("read").when(({ context: ctx, fields, isAI }) => {
    expectTypeOf(isAI).toEqualTypeOf<boolean>();
    return isAI ? null : fields.id.eq(ctx.userId);
  });

  // application filters: prefetch() is an optional step before by()
  r.abilities.users.filter("read").by(({ context, entities, prefetched }) => {
    expectTypeOf(context).toEqualTypeOf<{ userId: string }>();
    expectTypeOf(entities).toEqualTypeOf<UserRow[]>();
    expectTypeOf(prefetched).toBeUndefined();
    return entities;
  });

  r.abilities.users
    .filter("read")
    .by(({ entities, isAI }) => (isAI ? entities.slice(0, 1) : entities));

  r.abilities.users
    .filter(["read", "update"])
    .prefetch(async ({ context }) => new Set([context.userId]))
    .by(({ entities, prefetched }) => {
      expectTypeOf(prefetched).toEqualTypeOf<Set<string>>();
      return entities.filter((e) => prefetched.has(e.id));
    });

  r.abilities.users
    .filter("read")
    // @ts-expect-error filters return rows of the table
    .by(() => [{ notAUser: true }]);

  // @ts-expect-error strings are no rows
  r.abilities.users.filter("read").by(() => ["u1"]);

  r.abilities.users
    .filter("read")
    // @ts-expect-error neither are ids picked from the rows
    .by(({ entities }) => entities.map((e) => e.id));

  r.abilities.users
    .filter("read")
    .prefetch(() => ["u1"])
    // @ts-expect-error what `prefetch` loaded is no row either
    .by(({ prefetched }) => prefetched);

  r.abilities.users.hideFromAI(["email"]);
  r.abilities.users.hideFromAI();
  // @ts-expect-error unknown column
  r.abilities.users.hideFromAI(["notAColumn"]);

  // ─── fields: typed filter builders ────────────────────────────────────────

  expectTypeOf(r.fields.users.email.eq("a")).toEqualTypeOf<Filter>();

  expectTypeOf(r.fields.comments.someNumber.gt)
    .parameter(0)
    .toEqualTypeOf<number>();

  expectTypeOf(r.fields.comments.published.eq)
    .parameter(0)
    .toEqualTypeOf<boolean>();

  r.fields.users.posts.none((p) => p.title.isNull());
  r.fields.posts.author.email.in(["a", "b"]);
  // @ts-expect-error wrong value type
  r.fields.users.email.eq(1);
  // @ts-expect-error a list relation is filtered with some/none/every
  r.fields.users.posts.title;
  // @ts-expect-error unknown table
  r.fields.notATable;

  // ─── objects and queries ──────────────────────────────────────────────────

  const User = r.implementObject({ table: "users", refName: "User" });
  expectTypeOf(User).toEqualTypeOf<ObjectRef<"users">>();

  r.implementObject({
    table: "users",
    search: { columns: ["email", "firstName"] },
    fields: (t) => ({
      fullName: t.field({
        type: "String",
        nullable: true,
        resolve: ({ parent, context: ctx }) => {
          expectTypeOf(parent).toEqualTypeOf<UserRow>();
          expectTypeOf(ctx).toEqualTypeOf<{ userId: string }>();
          return `${parent.firstName} ${parent.lastName}`;
        },
      }),
    }),
  });

  r.implementQuery({ table: "posts", listAction: "read" });
  r.implementCount({
    table: "posts",
    isAllowed: ({ context: ctx }) => !!ctx.userId,
  });

  r.implementCount({
    table: "posts",
    isAllowed: ({ context: ctx, isAI }) => !!ctx.userId && !isAI,
  });
  // @ts-expect-error nonexistent table
  r.implementObject({ table: "notATable" });
  // @ts-expect-error nonexistent table
  r.implementQuery({ table: "notATable" });
  // @ts-expect-error an action that doesn't exist
  r.implementQuery({ table: "posts", readAction: "publish" });
  // @ts-expect-error search only over the table's columns
  r.implementObject({ table: "users", search: { columns: ["title"] } });

  // ─── fields with arguments: types from the GraphQL type strings ──────────

  r.queryField("search", {
    type: [User],
    args: {
      q: "String",
      limit: { type: "Int", nullable: true },
      ids: { type: ["ID"], nullable: true },
      at: { type: "DateTime", nullable: true },
    },
    resolve: async ({ args, context: ctx, guarded }) => {
      expectTypeOf(args).toEqualTypeOf<
        Readonly<{
          q: string;
          limit?: number | null | undefined;
          ids?: string[] | null | undefined;
          at?: string | null | undefined;
        }>
      >();

      expectTypeOf(ctx).toEqualTypeOf<{ userId: string }>();

      expectTypeOf(
        guarded.users.findMany({ where: (u) => u.email.ilike(args.q) }),
      ).toEqualTypeOf<Promise<UserRow[]>>();

      expectTypeOf(guarded.users.findFirst()).toEqualTypeOf<
        Promise<UserRow | undefined>
      >();

      expectTypeOf(guarded.users.count()).toEqualTypeOf<Promise<number>>();
      guarded.users.count({ limit: 1, offset: 1, action: "read" });

      // one row in, one row out; a list in, a list out
      expectTypeOf(guarded.users.insert({ id: "u", email: "e" })).toEqualTypeOf<
        Promise<UserRow | undefined>
      >();

      expectTypeOf(
        guarded.users.insert([{ id: "u", email: "e" }]),
      ).toEqualTypeOf<Promise<UserRow[]>>();

      // @ts-expect-error email is required
      guarded.users.insert({ id: "u" });
      // @ts-expect-error update sets columns of the table
      guarded.users.update({ where: (u) => u.id.eq("u"), set: { title: "x" } });
      // @ts-expect-error an action that doesn't exist
      guarded.users.findMany({ action: "publish" });

      expectTypeOf(guarded.users.filter("read")).toEqualTypeOf<
        Promise<Filter>
      >();

      const canRead = await guarded.users.sql("read");
      expectTypeOf(canRead()).toEqualTypeOf<SQL>();
      canRead(schema.users);
      canRead(alias(schema.users, "authors"));
      // @ts-expect-error another table
      canRead(schema.posts);
      // @ts-expect-error an alias of another table
      canRead(alias(schema.posts, "authors"));
      return guarded.users.findMany();
    },
  });

  r.mutationField("rename", {
    type: "Int",
    args: { id: "ID", name: "String" },
    mcp: true,
    resolve: ({ args }) => {
      expectTypeOf(args).toEqualTypeOf<
        Readonly<{ id: string; name: string }>
      >();

      return 1;
    },
  });

  r.subscriptionField("ticks", {
    type: "Int",
    args: { every: "Int" },
    subscribe: async function* ({ args, signal }) {
      expectTypeOf(args.every).toEqualTypeOf<number>();
      expectTypeOf(signal).toEqualTypeOf<AbortSignal>();
      yield 1;
    },
  });

  // the events are typed from type and nullable, like a resolver's result
  r.subscriptionField("textTicks", {
    type: "Int",
    // @ts-expect-error a String event for an Int field
    subscribe: async function* () {
      yield "1";
    },
  });

  // resolvers take one named parameter, the positional (parent, args) is gone
  r.queryField("positional", {
    type: "Int",
    // @ts-expect-error two parameters where one is passed
    resolve: (_parent: null, _args: Record<string, never>) => 1,
  });

  r.queryField("bad", {
    type: "Int",
    nullable: true,
    args: { n: "Int" },
    resolve: ({ args }) => {
      // @ts-expect-error a required Int is a number
      args.n satisfies string;
      return args.n;
    },
  });

  // ─── custom types know their values ───────────────────────────────────────

  const Mood = r.enumType("Mood", { values: ["sad", "ok", "happy"] });
  const Point = r.inputType("Point", { fields: { x: "Int", y: "Int" } });
  const Checked = r.inputType("Checked", {
    fields: { n: "Int" },
    validate: (value) => {
      // a required Int field is there and a number: no `?? 0` needed
      expectTypeOf(value).toEqualTypeOf<{ readonly n: number }>();
      return { doubled: value.n * 2 };
    },
  });

  const Money = scalar("Money", {
    parse: (v) => BigInt(v as string),
    serialize: (v) => v.toString(),
  });

  // @ts-expect-error a bigint is no JSON value: serialize is required
  scalar("BadMoney", { parse: (v) => BigInt(v as string) });
  // @ts-expect-error nor is a Date
  scalar("When", { parse: (v) => new Date(v as string) });
  // JSON values need no serialize
  scalar("Count", { parse: (v) => Number(v) });
  scalar("Pair", { parse: (v) => v as { a: string; b: number[] } });
  // @ts-expect-error a scalar without parse has no type
  scalar("Untyped", {});
  // @ts-expect-error nor without a config
  scalar("Untyped");

  r.queryField("custom", {
    type: "String",
    nullable: true,
    args: {
      mood: Mood,
      moods: { type: [Mood], nullable: true },
      at: { type: Point, nullable: true },
      checked: Checked,
      price: { type: Money, nullable: true },
    },
    resolve: ({ args }) => {
      expectTypeOf(args.mood).toEqualTypeOf<"sad" | "ok" | "happy">();

      expectTypeOf(args.moods).toEqualTypeOf<
        ("sad" | "ok" | "happy")[] | null | undefined
      >();

      expectTypeOf(args.at).toEqualTypeOf<
        Readonly<{ x: number; y: number }> | null | undefined
      >();

      expectTypeOf(args.checked).toEqualTypeOf<{ doubled: number }>();
      expectTypeOf(args.price).toEqualTypeOf<bigint | null | undefined>();
      // @ts-expect-error not a value of the enum
      args.mood === "angry";
      return null;
    },
  });

  // a typo in an option is an error, not an extra key
  r.queryField("typo", {
    type: "Int",
    // @ts-expect-error nullabe is no option
    args: { n: { type: "Int", nullabe: true } },
    resolve: () => 1,
  });

  r.queryField("typoInList", {
    type: "Int",
    // @ts-expect-error nor in a list item
    args: { n: [{ type: "Int", nulable: true }] },
    resolve: () => 1,
  });

  // @ts-expect-error nor in an input type's fields
  r.inputType("Typo", { fields: { a: { type: "Int", nullabe: true } } });

  // results are typed from type and nullable
  r.queryField("count", {
    type: "Int",
    // @ts-expect-error a required Int can't be null
    resolve: () => null,
  });

  r.queryField("maybeCount", {
    type: "Int",
    nullable: true,
    resolve: () => null,
  });

  r.queryField("asText", {
    type: "Int",
    // @ts-expect-error not an Int
    resolve: () => "1",
  });

  r.queryField("me", {
    type: User,
    // rows or their keys
    resolve: ({ context }) => context.userId,
  });

  r.queryField("notMe", {
    type: User,
    // @ts-expect-error neither a row nor a key
    resolve: () => ({ notAUser: true }),
  });

  r.queryField("users", {
    type: [User],
    // @ts-expect-error a list field answers a list
    resolve: ({ guarded }) => guarded.users.findFirst(),
  });

  // enum results take the enum's values
  r.queryField("mood", { type: Mood, resolve: () => "ok" });

  r.queryField("badMood", {
    type: Mood,
    // @ts-expect-error not a value of the enum
    resolve: () => "angry",
  });

  // enum values stay literal in lists and async resolvers
  r.queryField("moods", { type: [Mood], resolve: () => ["ok", "sad"] });
  r.queryField("asyncMood", { type: Mood, resolve: async () => "ok" });

  r.queryField("badMoods", {
    type: [Mood],
    // @ts-expect-error not a value of the enum, in a list
    resolve: () => ["ok", "angry"],
  });

  // known limit: a subscription's yields widen to string (TypeScript does
  // not keep literals in generator yields), so enum events need `as const`
  r.subscriptionField("moodTicks", {
    type: Mood,
    subscribe: async function* () {
      yield "ok" as const;
    },
  });

  // object types: results are typed from their fields
  const Summary = r.objectType("Summary", {
    fields: { total: "Int", label: { type: "String", nullable: true } },
  });

  r.queryField("summary", { type: Summary, resolve: () => ({ total: 1 }) });

  r.queryField("badSummary", {
    type: Summary,
    // @ts-expect-error total is an Int
    resolve: () => ({ total: "1" }),
  });

  // an object type is an output type: GraphQL refuses it as an argument
  r.queryField("byObject", {
    type: "Int",
    // @ts-expect-error an object type is no input type
    args: { s: Summary },
    resolve: () => 1,
  });

  r.implementObject({
    table: "posts",
    fields: (t) => ({
      blurb: t.field({
        type: "String",
        args: { max: "Int", suffix: { type: "String", nullable: true } },
        resolve: ({ parent, args }) => {
          expectTypeOf(args).toEqualTypeOf<
            Readonly<{ max: number; suffix?: string | null | undefined }>
          >();

          return (parent.title ?? "").slice(0, args.max) + (args.suffix ?? "");
        },
      }),
      broken: t.field({
        type: "String",
        // @ts-expect-error a body without return gives undefined, not a String
        resolve: ({ parent }) => {
          `${parent.title}`;
        },
      }),
    }),
  });

  expectTypeOf<ValueOf<["Int"]>>().toEqualTypeOf<number[]>();

  expectTypeOf<ValueOf<{ type: "Boolean"; nullable: true }>>().toEqualTypeOf<
    boolean | null | undefined
  >();

  expectTypeOf<ValueOf<[{ type: "Int"; nullable: true }]>>().toEqualTypeOf<
    (number | null | undefined)[]
  >();

  r.queryField("typed", {
    // @ts-expect-error a type rumble does not know is refused
    type: "Strin",
    resolve: () => null,
  });

  r.queryField("typedArg", {
    type: "Int",
    // @ts-expect-error GraphQL's `!` is gone: required is the default
    args: { n: "Int!" },
    resolve: () => 1,
  });

  // ─── transports ───────────────────────────────────────────────────────────

  expectTypeOf(r.execute).parameter(1).toEqualTypeOf<{ userId: string }>();

  expectTypeOf(r.execute({ query: "{ a }" }, { userId: "u" })).toEqualTypeOf<
    Promise<GraphQLResponse>
  >();

  // @ts-expect-error the context of the request is the app's context
  r.execute({ query: "{ a }" }, { orgId: "o" });

  expectTypeOf(
    r.subscribe({ query: "subscription { a }" }, { userId: "u" }),
  ).toEqualTypeOf<AsyncIterableIterator<GraphQLResponse>>();

  expectTypeOf(r.handle(new Request("http://x"))).toEqualTypeOf<
    Promise<Response>
  >();

  r.changed("users");
  r.updated("users", ["u1"]);
  // @ts-expect-error unknown table
  r.changed("notATable");
  // @ts-expect-error unknown table
  r.deleted("notATable", ["x"]);
}

// ─── custom actions ─────────────────────────────────────────────────────────

export async function customActions() {
  const r = await rumble({ db, actions: ["read", "publish"] as const });
  r.abilities.posts.allow("publish");
  r.abilities.posts.allow(["read", "publish"]);
  r.implementQuery({ table: "posts", listAction: "publish" });
  // @ts-expect-error "delete" is not one of the actions
  r.abilities.posts.allow("delete");

  // without context the context is empty
  r.abilities.posts.allow("read").when(({ context: ctx }) => {
    expectTypeOf(ctx).toEqualTypeOf<Record<string, never>>();
    return "allow";
  });
}

// ─── options ────────────────────────────────────────────────────────────────

type Options = RumbleOptions<DB, { userId: string }, "read">;

expectTypeOf<IncludeVariables>().toEqualTypeOf<
  | boolean
  | ((
      variables: Record<string, unknown>,
    ) => Record<string, unknown> | undefined)
>();

expectTypeOf<Options["otel"]>().toEqualTypeOf<OtelOptions | undefined>();
expectTypeOf<OtelOptions["tracer"]>().toEqualTypeOf<Tracer | undefined>();

const logger = { info: () => {}, warn: () => {}, error: () => {} };
({
  db,
  otel: {
    includeDocument: false,
    includeVariables: ({ password: _, ...rest }) => rest,
  },
  logger: { logger, injectTraceId: false, includeVariables: false },
  onError: (message, info) => {
    expectTypeOf(message).toEqualTypeOf<string>();
    expectTypeOf(info.traceId).toEqualTypeOf<string | undefined>();
  },
  onMcpCall: (call, ctx) => {
    expectTypeOf(call.outcome).toEqualTypeOf<"done" | "failed">();
    expectTypeOf(ctx).toEqualTypeOf<{ userId: string }>();
  },
  isAI: (ctx) => ctx.userId === "agent",
  rest: {
    webhooks: {
      maxSubscriptionWebhookLifetimeSeconds: 60,
      retryWaitsSeconds: [1, 10],
      send: (url, body, headers) => {
        expectTypeOf(body).toEqualTypeOf<string>();
        return fetch(url, { method: "POST", body, headers });
      },
    },
  },
}) satisfies Options;

// @ts-expect-error a logger needs info and error
({ db, logger: { logger: { info: () => {} } } }) satisfies Options;
// @ts-expect-error a redactor answers variables
({ db, otel: { includeVariables: () => "redacted" } }) satisfies Options;
// @ts-expect-error actions the instance doesn't know
({ db, actions: ["read", "write"] }) satisfies Options;
// @ts-expect-error the context answers the app's context
({ db, context: () => ({ orgId: 1 }) }) satisfies Options;

const events = pgTable("events", {
  id: bigint({ mode: "bigint" }).primaryKey(),
  at: timestamp().notNull(),
  day: date({ mode: "date" }).notNull(),
});

declare const eventsDB: NodePgDatabase<ReturnType<typeof defineEventRelations>>;

const defineEventRelations = () => defineRelations({ events }, () => ({}));

// the values of rows can be returned as the scalars their columns have
export async function rowValues() {
  const r = await rumble({ db: eventsDB });
  const Slot = r.objectType("Slot", {
    fields: { at: "DateTime", ids: ["BigInt"] },
  });

  r.implementObject({
    table: "events",
    fields: (t) => ({
      key: t.field({ type: "ID", resolve: ({ parent }) => parent.id }),
      number: t.field({ type: "BigInt", resolve: ({ parent }) => parent.id }),
      start: t.field({ type: "DateTime", resolve: ({ parent }) => parent.at }),
      date: t.field({ type: "Date", resolve: ({ parent }) => parent.day }),
      slot: t.field({
        type: Slot,
        resolve: ({ parent }) => ({ at: parent.at, ids: [parent.id] }),
      }),
      // @ts-expect-error: a date is no text
      text: t.field({ type: "String", resolve: ({ parent }) => parent.at }),
    }),
  });

  r.queryField("since", {
    type: "DateTime",
    args: { at: "DateTime" },
    resolve: ({ args }) => {
      // arguments arrive as text
      expectTypeOf(args.at).toEqualTypeOf<string>();
      return args.at;
    },
  });
}

const citext = customType<{ data: string }>({ dataType: () => "citext" });
const mood = pgEnum("mood", ["HAPPY", "SAD"]);

const note = pgTable("note", {
  id: uuid().primaryKey(),
  row: integer().generatedAlwaysAsIdentity(),
  title: text().notNull(),
  mood: mood(),
  tag: citext(),
  day: date({ mode: "string" }),
});

declare const notesDB: NodePgDatabase<
  ReturnType<typeof defineRelations<{ notes: typeof note }>>
>;

/**
 * Mistakes that would only fail in the database.
 */
export async function notes() {
  const r = await rumble({ db: notesDB });

  r.queryField("notes", {
    type: "Boolean",
    resolve: async ({ guarded: { notes } }) => {
      const row = { id: "1", title: "a" };
      type Note = typeof note.$inferSelect;

      expectTypeOf(await notes.insert(row)).toEqualTypeOf<Note | undefined>();
      expectTypeOf(await notes.insert([row])).toEqualTypeOf<Note[]>();

      // @ts-expect-error: no such column
      await notes.insert({ id: "1", title: "a", titel: "b" });
      // @ts-expect-error: no such column
      await notes.insert([{ id: "1", title: "a", titel: "b" }]);
      // @ts-expect-error: `title` is missing
      await notes.insert({ id: "1" });

      const where = { id: "1" };
      await notes.update({ where, set: { title: "b", day: null } });
      // @ts-expect-error: Postgres generates it
      await notes.update({ where, set: { row: 1 } });
      // @ts-expect-error: no such column
      await notes.update({ where, set: { titel: "b" } });
      return true;
    },
  });

  const { notes } = r.fields;
  notes.title.like("a%").and(notes.tag.ilike("a%")).and(notes.mood.like("H%"));
  notes.day.gt("2026-01-01").and(notes.id.isNotNull());

  // @ts-expect-error: a uuid is no text for Postgres
  notes.id.like("a%");
  // @ts-expect-error: neither is a date
  notes.day.ilike("2026%");
  // @ts-expect-error: nor a number
  notes.row.like("1%");
}

/**
 * `redisPubSub` takes the clients of ioredis as they are.
 */
export function pubsubOfIoredis(publisher: Redis, cluster: Cluster) {
  redisPubSub({ publisher, subscriber: publisher.duplicate() });
  redisPubSub({ publisher: cluster, subscriber: cluster });
  // @ts-expect-error: no client of Redis
  redisPubSub({ publisher, subscriber: { publish: () => {} } });
}
