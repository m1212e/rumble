/**
 * Regression tests of the schema builder's types: what `type`, `nullable`
 * and `args` accept, what resolvers get and have to return, `t.field` in
 * `implementObject`, and custom scalars. Checked by `tsc --noEmit` (`bun
 * run typecheck`); nothing here runs.
 *
 * Rules under test:
 * - Types are built-in scalar names, refs rumble returned, object refs, or
 *   one-element lists of them; no GraphQL `!` strings, no unknown names.
 * - Everything is required (non-null) unless `nullable: true`: field
 *   results, args, input and object type fields, list items.
 * - Resolvers get one named parameter; args are typed from `args`.
 * - Results are checked against `type` and `nullable`.
 * - Unknown options in a type definition (`nullabe`) are errors.
 *
 * Every assertion compares exact types (`toEqualTypeOf`), and values that
 * could silently be `any` are checked with `.not.toBeAny()` first. Every
 * `@ts-expect-error` sits on the one line that has to fail.
 */

import { expectTypeOf } from "bun:test";
import { pgTable } from "drizzle-orm/pg-core";
import {
  type ArgsOf,
  emailAddress,
  type NormalizedAddress,
  rumble,
  scalar,
  type ValueOf,
} from "../../lib/ts";
import type { DB } from "../db/db";

declare const db: DB;

// biome-ignore lint/complexity/noBannedTypes: no args is the empty object type
type NoArgs = {};

type UserRow = {
  id: string;
  firstName: string | null;
  lastName: string | null;
  email: string;
};

type PostRow = {
  id: string;
  title: string | null;
  text: string | null;
  ownerId: string | null;
};

// ─── the type-level helpers ──────────────────────────────────────────────

// built-in scalars
expectTypeOf<ValueOf<"String">>().toEqualTypeOf<string>();
expectTypeOf<ValueOf<"ID">>().toEqualTypeOf<string>();
expectTypeOf<ValueOf<"Int">>().toEqualTypeOf<number>();
expectTypeOf<ValueOf<"Float">>().toEqualTypeOf<number>();
expectTypeOf<ValueOf<"Boolean">>().toEqualTypeOf<boolean>();
expectTypeOf<ValueOf<"DateTime">>().toEqualTypeOf<string>();
expectTypeOf<ValueOf<"JSON">>().toEqualTypeOf<unknown>();
expectTypeOf<ValueOf<"Address">>().toEqualTypeOf<NormalizedAddress>();
expectTypeOf<ValueOf<"AddressInput">>().toEqualTypeOf<NormalizedAddress>();

// required unless nullable, at every level
expectTypeOf<ValueOf<"Int">>().toEqualTypeOf<number>();
expectTypeOf<ValueOf<{ type: "Int" }>>().toEqualTypeOf<number>();

expectTypeOf<
  ValueOf<{ type: "Int"; nullable: false }>
>().toEqualTypeOf<number>();

expectTypeOf<ValueOf<{ type: "Int"; nullable: true }>>().toEqualTypeOf<
  number | null | undefined
>();

expectTypeOf<ValueOf<["Int"]>>().toEqualTypeOf<number[]>();

expectTypeOf<ValueOf<{ type: ["Int"]; nullable: true }>>().toEqualTypeOf<
  number[] | null | undefined
>();

expectTypeOf<ValueOf<[{ type: "Int"; nullable: true }]>>().toEqualTypeOf<
  (number | null | undefined)[]
>();

expectTypeOf<ValueOf<[["String"]]>>().toEqualTypeOf<string[][]>();

// args: required ones are required keys, nullable ones optional; readonly
expectTypeOf<
  ArgsOf<{
    id: "ID";
    limit: { type: "Int"; nullable: true };
    tags: ["String"];
    maybeTags: { type: ["String"]; nullable: true };
  }>
>().toEqualTypeOf<{
  readonly id: string;
  readonly limit?: number | null | undefined;
  readonly tags: string[];
  readonly maybeTags?: string[] | null | undefined;
}>();

expectTypeOf<ArgsOf<NoArgs>>().toEqualTypeOf<NoArgs>();

// a function nobody calls: rumble() is async
export async function builderApi() {
  const r = await rumble({
    db,
    context: () => ({ userId: "u1" }),
  });

  const User = r.implementObject({ table: "users", refName: "User" });
  const Post = r.implementObject({ table: "posts" });

  // ─── what `type` accepts ─────────────────────────────────────────────────

  r.queryField("builtin", { type: "String", resolve: () => "a" });
  r.queryField("list", { type: ["String"], resolve: () => ["a"] });
  r.queryField("objectRef", { type: User, resolve: () => "u1" });
  r.queryField("objectList", { type: [User], resolve: () => [] });

  r.queryField("unknownName", {
    // @ts-expect-error a name rumble does not know
    type: "Strin",
    resolve: () => "a",
  });

  r.queryField("bang", {
    // @ts-expect-error GraphQL's `!` is gone: required is the default
    type: "String!",
    resolve: () => "a",
  });

  r.queryField("bracketString", {
    // @ts-expect-error lists are arrays, not "[String]"
    type: "[String]",
    resolve: () => ["a"],
  });

  r.queryField("plainCustomName", {
    // @ts-expect-error a custom type is used by its ref, not its name
    type: "Mood",
    resolve: () => "a",
  });

  // ─── resolver params ─────────────────────────────────────────────────────

  r.queryField("params", {
    type: "Int",
    args: { n: "Int" },
    resolve: (params) => {
      expectTypeOf(params.parent).toEqualTypeOf<null>();
      expectTypeOf(params.args).not.toBeAny();
      expectTypeOf(params.args).toEqualTypeOf<{ readonly n: number }>();
      expectTypeOf(params.context).toEqualTypeOf<{ userId: string }>();
      expectTypeOf(params.isAI).toEqualTypeOf<boolean>();

      expectTypeOf(params.guarded.users.findMany).returns.toEqualTypeOf<
        Promise<UserRow[]>
      >();

      expectTypeOf(params.guarded.users.filter).toBeFunction();
      expectTypeOf(params.transaction).toBeFunction();
      // the unguarded drizzle is only there in a transaction, as `tx`
      expectTypeOf(params).not.toHaveProperty("db");
      expectTypeOf(params).not.toHaveProperty("tx");

      params.transaction(async ({ guarded, tx }) => {
        expectTypeOf(guarded).toEqualTypeOf<typeof params.guarded>();
        expectTypeOf(tx.query.users.findMany).toBeFunction();
      });

      params.transaction(async () => 1, { isolationLevel: "serializable" });
      // @ts-expect-error: no such level
      params.transaction(async () => 1, { isolationLevel: "strict" });

      return params.args.n;
    },
  });

  r.mutationField("mutationParams", {
    type: "Boolean",
    resolve: ({ parent, args }) => {
      expectTypeOf(parent).toEqualTypeOf<null>();
      expectTypeOf(args).toEqualTypeOf<NoArgs>();
      return true;
    },
  });

  r.queryField("noPositional", {
    type: "Int",
    args: { n: "Int" },
    // @ts-expect-error the old positional signature is gone
    resolve: (_parent: null, args: { n: number }) => args.n,
  });

  // ─── args: required by default, nullable ones optional ───────────────────

  r.queryField("args", {
    type: "Int",
    args: {
      id: "ID",
      count: "Int",
      ratio: "Float",
      flag: "Boolean",
      at: "DateTime",
      limit: { type: "Int", nullable: true },
      tags: ["String"],
      maybeTags: { type: ["String"], nullable: true },
      holes: [{ type: "Int", nullable: true }],
      described: { type: "String", description: "shown in the schema" },
    },
    resolve: ({ args }) => {
      expectTypeOf(args).not.toBeAny();

      expectTypeOf(args).toEqualTypeOf<{
        readonly id: string;
        readonly count: number;
        readonly ratio: number;
        readonly flag: boolean;
        readonly at: string;
        readonly limit?: number | null | undefined;
        readonly tags: string[];
        readonly maybeTags?: string[] | null | undefined;
        readonly holes: (number | null | undefined)[];
        readonly described: string;
      }>();

      // @ts-expect-error args are readonly
      args.count = 2;

      // @ts-expect-error a nullable arg may be missing
      const limit: number = args.limit;
      return args.count + (limit ?? 0);
    },
  });

  r.queryField("argTypo", {
    type: "Int",
    // @ts-expect-error `nullabe` is no option
    args: { n: { type: "Int", nullabe: true } },
    resolve: () => 1,
  });

  r.queryField("argTypoInList", {
    type: "Int",
    // @ts-expect-error nor in a list item
    args: { n: [{ type: "Int", nulable: true }] },
    resolve: () => 1,
  });

  r.queryField("argBadName", {
    type: "Int",
    // @ts-expect-error an unknown type name in an arg
    args: { n: "Integer" },
    resolve: () => 1,
  });

  r.queryField("argBang", {
    type: "Int",
    // @ts-expect-error nor a `!` string
    args: { n: "Int!" },
    resolve: () => 1,
  });

  r.queryField("argObjectRef", {
    type: "Int",
    // @ts-expect-error object types are no inputs
    args: { u: User },
    resolve: () => 1,
  });

  // ─── results follow `type` and `nullable` ────────────────────────────────

  r.queryField("requiredInt", { type: "Int", resolve: () => 1 });
  r.queryField("asyncInt", { type: "Int", resolve: async () => 1 });

  r.queryField("requiredNull", {
    type: "Int",
    // @ts-expect-error a required Int can't be null
    resolve: () => null,
  });

  r.queryField("requiredUndefined", {
    type: "Int",
    // @ts-expect-error nor undefined (a block body without `return`)
    resolve: () => {},
  });

  r.queryField("wrongScalar", {
    type: "Int",
    // @ts-expect-error not an Int
    resolve: () => "1",
  });

  r.queryField("wrongAsync", {
    type: "Int",
    // @ts-expect-error a promise of the wrong type neither
    resolve: async () => "1",
  });

  r.queryField("nullableNull", {
    type: "Int",
    nullable: true,
    resolve: () => null,
  });

  r.queryField("nullableUndefined", {
    type: "Int",
    nullable: true,
    resolve: () => undefined,
  });

  r.queryField("nullableFalse", {
    type: "Int",
    nullable: false,
    // @ts-expect-error `nullable: false` is required
    resolve: () => null,
  });

  r.queryField("listItems", {
    type: ["Int"],
    // @ts-expect-error list items are required too
    resolve: () => [1, null],
  });

  r.queryField("listItemsNullable", {
    type: [{ type: "Int", nullable: true }],
    resolve: () => [1, null],
  });

  r.queryField("listItself", {
    type: ["Int"],
    // @ts-expect-error a required list can't be null
    resolve: () => null,
  });

  r.queryField("textOfObject", {
    type: "String",
    // @ts-expect-error an object is no String: `=> { … }` is a body, `=> ({ … })` an object
    resolve: () => ({ text: "a" }),
  });

  // object refs: rows of the table or their keys
  r.queryField("userRow", {
    type: User,
    resolve: async ({ guarded }) => (await guarded.users.findMany())[0]!,
  });

  r.queryField("userKey", {
    type: User,
    resolve: ({ context }) => context.userId,
  });

  r.queryField("userBigKey", { type: User, resolve: () => 1n });

  r.queryField("userList", {
    type: [User],
    resolve: ({ guarded }) => guarded.users.findMany(),
  });

  r.queryField("userKeys", { type: [User], resolve: () => ["u1", "u2"] });

  r.queryField("wrongRow", {
    type: User,
    // @ts-expect-error a post is no user
    resolve: async ({ guarded }) => (await guarded.posts.findMany())[0]!,
  });

  r.queryField("partialRow", {
    type: User,
    // @ts-expect-error a row needs its columns
    resolve: () => ({ id: "u1" }),
  });

  r.queryField("userNull", {
    type: User,
    // @ts-expect-error required unless nullable
    resolve: () => null,
  });

  r.queryField("userMaybe", {
    type: User,
    nullable: true,
    resolve: () => null,
  });

  // ─── implementObject: t.field ────────────────────────────────────────────

  r.implementObject({
    table: "posts",
    refName: "PostWithFields",
    fields: (t) => ({
      blurb: t.field({
        type: "String",
        args: { max: "Int", suffix: { type: "String", nullable: true } },
        resolve: ({ parent, args, context }) => {
          expectTypeOf(parent).toEqualTypeOf<PostRow>();
          expectTypeOf(args).not.toBeAny();

          expectTypeOf(args).toEqualTypeOf<{
            readonly max: number;
            readonly suffix?: string | null | undefined;
          }>();

          expectTypeOf(context).toEqualTypeOf<{ userId: string }>();
          return (parent.title ?? "").slice(0, args.max) + (args.suffix ?? "");
        },
      }),
      // each field is typed on its own
      words: t.field({
        type: ["String"],
        resolve: ({ parent, args }) => {
          expectTypeOf(args).toEqualTypeOf<NoArgs>();
          return (parent.text ?? "").split(" ");
        },
      }),
      owner: t.field({
        type: User,
        nullable: true,
        resolve: ({ parent }) => parent.ownerId,
      }),
      body: t.field({
        type: "String",
        // @ts-expect-error a block body without return
        resolve: ({ parent }) => {
          `${parent.title}`;
        },
      }),
      ownerRequired: t.field({
        type: User,
        // @ts-expect-error ownerId may be null, the field is required
        resolve: ({ parent }) => parent.ownerId,
      }),
      typo: t.field({
        type: "Int",
        // @ts-expect-error `nullabe` is no option
        args: { n: { type: "Int", nullabe: true } },
        resolve: () => 1,
      }),
      badType: t.field({
        // @ts-expect-error an unknown type name
        type: "Str",
        resolve: () => "a",
      }),
    }),
  });

  r.implementObject({
    table: "users",
    refName: "UserWithFields",
    fields: (t) => ({
      fullName: t.field({
        type: "String",
        resolve: ({ parent }) => {
          expectTypeOf(parent).toEqualTypeOf<UserRow>();
          return `${parent.firstName} ${parent.lastName}`;
        },
      }),
    }),
  });

  r.implementObject({
    table: "users",
    refName: "UserPlainField",
    // @ts-expect-error fields are made with t.field
    fields: () => ({
      plain: { type: "String", resolve: () => "a" },
    }),
  });

  // ─── subscriptions ───────────────────────────────────────────────────────

  r.subscriptionField("ticks", {
    type: "Int",
    args: { from: "Int" },
    subscribe: async function* ({ args, context, signal, guarded }) {
      expectTypeOf(args).toEqualTypeOf<{ readonly from: number }>();
      expectTypeOf(context).toEqualTypeOf<{ userId: string }>();
      expectTypeOf(signal).toEqualTypeOf<AbortSignal>();
      expectTypeOf(guarded.users.findMany).toBeFunction();
      yield args.from;
    },
  });

  r.subscriptionField("wrongTicks", {
    type: "Int",
    // @ts-expect-error yields strings for an Int
    subscribe: async function* () {
      yield "1";
    },
  });

  r.subscriptionField("postEvents", {
    type: Post,
    subscribe: async function* () {
      yield "p1";
    },
  });

  // ─── custom types ────────────────────────────────────────────────────────

  const Mood = r.enumType("Mood", { values: ["HAPPY", "SAD"] });
  expectTypeOf<ValueOf<typeof Mood>>().toEqualTypeOf<"HAPPY" | "SAD">();
  r.queryField("mood", { type: Mood, resolve: () => "HAPPY" });

  r.queryField("badMood", {
    type: Mood,
    // @ts-expect-error not a value of the enum
    resolve: () => "ANGRY",
  });

  r.queryField("moodArg", {
    type: Mood,
    args: { m: Mood, maybe: { type: Mood, nullable: true }, all: [Mood] },
    resolve: ({ args }) => {
      expectTypeOf(args).toEqualTypeOf<{
        readonly m: "HAPPY" | "SAD";
        readonly maybe?: "HAPPY" | "SAD" | null | undefined;
        readonly all: ("HAPPY" | "SAD")[];
      }>();

      return args.m;
    },
  });

  // a generator's yields widen: `yield "HAPPY"` needs `as const` (resolver
  // results don't, they are inferred const)
  r.subscriptionField("moodEvents", {
    type: Mood,
    subscribe: async function* () {
      yield "HAPPY" as const;
    },
  });

  r.subscriptionField("moodEventsWrong", {
    type: Mood,
    // @ts-expect-error ANGRY is no Mood
    subscribe: async function* () {
      yield "ANGRY";
    },
  });

  // results are inferred const: enum values stay enum values in lists
  // and objects too, without `as const`
  r.queryField("moods", { type: [Mood], resolve: () => ["HAPPY", "SAD"] });

  r.queryField("moodsAsync", {
    type: [Mood],
    resolve: async ({ args: _ }) => ["HAPPY"],
  });

  r.queryField("moodsWrong", {
    type: [Mood],
    // @ts-expect-error ANGRY is no Mood, in a list neither
    resolve: () => ["HAPPY", "ANGRY"],
  });

  // a mutable value fits the readonly result too
  const moodList: ("HAPPY" | "SAD")[] = ["SAD"];
  r.queryField("moodsMutable", { type: [Mood], resolve: () => moodList });

  // scalars: parse gives the type, serialize is needed for non-JSON
  const Cents = scalar("Cents", { parse: (v) => Number(v) });
  expectTypeOf<ValueOf<typeof Cents>>().toEqualTypeOf<number>();

  const Money = scalar("Money", {
    parse: (v) => BigInt(v as string),
    serialize: (v) => {
      expectTypeOf(v).toEqualTypeOf<bigint>();
      return v.toString();
    },
  });

  expectTypeOf<ValueOf<typeof Money>>().toEqualTypeOf<bigint>();
  // @ts-expect-error parse is required
  scalar("NoParse", {});
  scalar("Even", {
    parse: Number,
    jsonSchema: { type: "integer", multipleOf: 2 },
  });
  // @ts-expect-error no type of JSON
  scalar("NoType", { parse: Number, jsonSchema: { type: "int" } });
  // @ts-expect-error a config is required
  scalar("NoConfig");
  // @ts-expect-error a bigint is no JSON value: serialize is required
  scalar("BigNoSerialize", { parse: (v) => BigInt(v as string) });
  // @ts-expect-error a Date neither
  scalar("DateNoSerialize", { parse: (v) => new Date(v as string) });

  scalar("DateSerialized", {
    parse: (v) => new Date(v as string),
    serialize: (v) => v.toISOString(),
  });

  // @ts-expect-error a class instance with methods neither
  scalar("MapNoSerialize", { parse: () => new Map<string, number>() });
  const Pair = scalar("Json", {
    parse: (v) => v as { a: string; b: number[] },
  });

  // columns: of text unless told otherwise, numbers have to say which type
  const Slug = scalar("Slug", { parse: (v) => String(v) as `/${string}` });
  const table = pgTable("table", {
    slug: Slug.column().notNull(),
    short: Slug.column("short_slug", { sqlType: "varchar(9)" }),
    price: Cents.column({ sqlType: "integer" }).notNull(),
    email: emailAddress().notNull(),
  });

  expectTypeOf<typeof table.$inferSelect>().toEqualTypeOf<{
    slug: `/${string}`;
    short: `/${string}` | null;
    price: number;
    email: string;
  }>();

  // @ts-expect-error numbers need their SQL type
  Cents.column();
  // @ts-expect-error text can't be an integer
  Slug.column({ sqlType: "integer" });
  // @ts-expect-error objects have no column
  Pair.column();

  r.queryField("cents", {
    type: Cents,
    args: { c: Cents, m: { type: Money, nullable: true } },
    resolve: ({ args }) => {
      expectTypeOf(args).toEqualTypeOf<{
        readonly c: number;
        readonly m?: bigint | null | undefined;
      }>();

      return args.c;
    },
  });

  r.queryField("centsWrong", {
    type: Cents,
    // @ts-expect-error Cents are numbers
    resolve: () => "1",
  });

  // input types: fields required unless nullable, validate shapes the value
  const PointInput = r.inputType("PointInput", {
    fields: {
      x: "Float",
      y: "Float",
      label: { type: "String", nullable: true },
    },
  });

  expectTypeOf<ValueOf<typeof PointInput>>().toEqualTypeOf<{
    readonly x: number;
    readonly y: number;
    readonly label?: string | null | undefined;
  }>();

  const Checked = r.inputType("Checked", {
    fields: { n: "Int" },
    validate: (v) => {
      expectTypeOf(v).toEqualTypeOf<{ readonly n: number }>();
      return { doubled: v.n * 2 };
    },
  });

  expectTypeOf<ValueOf<typeof Checked>>().toEqualTypeOf<{ doubled: number }>();
  // @ts-expect-error an unknown option in an input field
  r.inputType("InputTypo", { fields: { a: { type: "Int", nullabe: true } } });
  // @ts-expect-error an unknown type name in an input field
  r.inputType("InputBadName", { fields: { a: "Integer" } });

  // ─── input and output types go where GraphQL allows them ─────────────────

  // scalars and enums go both ways
  r.queryField("bothWays", {
    type: Cents,
    args: { c: Cents, m: Mood },
    resolve: ({ args }) => args.c,
  });

  r.queryField("inputAsResult", {
    // @ts-expect-error an input type is no field result
    type: PointInput,
    resolve: () => ({ x: 1, y: 2 }),
  });

  r.queryField("inputListAsResult", {
    // @ts-expect-error nor in a list
    type: [PointInput],
    resolve: () => [],
  });

  r.inputType("Nested", {
    // input types nest in input types
    fields: { at: PointInput, all: [PointInput] },
  });

  const Summary = r.objectType("Summary", { fields: { total: "Int" } });
  r.queryField("objectAsArg", {
    type: "Int",
    // @ts-expect-error an object type is no argument
    args: { s: Summary },
    resolve: () => 1,
  });

  r.queryField("objectListAsArg", {
    type: "Int",
    // @ts-expect-error nor in a list
    args: { s: [Summary] },
    resolve: () => 1,
  });

  // @ts-expect-error an object type is no input field
  r.inputType("WithObject", { fields: { s: Summary } });
  // @ts-expect-error an input type is no object type field
  r.objectType("WithInput", { fields: { p: PointInput } });
  // object types nest in object types
  r.objectType("Report", { fields: { summary: Summary, all: [Summary] } });

  // object types: their value is what resolvers return
  const Point = r.objectType("Point", {
    fields: { x: "Float", y: "Float", mood: { type: Mood, nullable: true } },
  });

  expectTypeOf<ValueOf<typeof Point>>().toEqualTypeOf<{
    readonly x: number;
    readonly y: number;
    readonly mood?: "HAPPY" | "SAD" | null | undefined;
  }>();

  r.queryField("point", {
    type: Point,
    args: { at: PointInput },
    resolve: ({ args: { at } }) => ({ x: at.x, y: at.y }),
  });

  r.queryField("pointWithMood", {
    type: Point,
    resolve: () => ({ x: 1, y: 2, mood: "HAPPY" }),
  });

  r.queryField("pointBadMood", {
    type: Point,
    // @ts-expect-error ANGRY is no Mood, inside an object neither
    resolve: () => ({ x: 1, y: 2, mood: "ANGRY" }),
  });

  r.queryField("pointMissing", {
    type: Point,
    // @ts-expect-error y is required
    resolve: () => ({ x: 1 }),
  });

  // a field may be a function, also in nested objects and lists. TypeScript
  // does not keep literals in most of these functions, so enum values need
  // `as const`
  r.queryField("pointLater", {
    type: Point,
    resolve: () => ({
      x: () => 1,
      y: async () => 2,
      mood: () => "HAPPY" as const,
    }),
  });

  r.queryField("pointLaterWithParams", {
    type: Point,
    resolve: ({ args: _ }) => ({ x: 1, y: 2, mood: () => "HAPPY" }),
  });

  const Line = r.objectType("Line", {
    fields: { points: [Point], end: { type: Point, nullable: true } },
  });

  r.queryField("lineLater", {
    type: Line,
    resolve: async () => ({
      points: async () => [{ x: 1, y: () => 2 }],
      end: { x: () => 1, y: 2, mood: () => undefined },
    }),
  });

  r.queryField("pointBadFunction", {
    type: Point,
    // @ts-expect-error the function gives no number
    resolve: () => ({ x: 1, y: () => "2" }),
  });

  r.queryField("pointBadMoodLater", {
    type: Point,
    // @ts-expect-error ANGRY is no Mood
    resolve: () => ({ x: 1, y: 2, mood: async () => "ANGRY" as const }),
  });

  r.queryField("lineBadNested", {
    type: Line,
    // @ts-expect-error y is missing in what the function gives
    resolve: () => ({ points: () => [{ x: 1 }] }),
  });

  r.queryField("functionAsValue", {
    type: "Int",
    // @ts-expect-error only fields of object types may be functions
    resolve: () => () => 1,
  });

  r.queryField("functionAsItem", {
    type: ["Int"],
    // @ts-expect-error nor may items of a list
    resolve: () => [() => 1],
  });

  // @ts-expect-error an unknown option in an object type field
  r.objectType("ObjectTypo", { fields: { a: { type: "Int", nulable: true } } });

  // ─── mcp only on mutations ─────────────────────────────────────────────────

  r.mutationField("mcpTool", {
    type: "Boolean",
    mcp: true,
    resolve: () => true,
  });

  r.mutationField("mcpOldShape", {
    type: "Boolean",
    // @ts-expect-error `mcp` is a boolean
    mcp: "confirm",
    resolve: () => true,
  });

  r.queryField("mcpQuery", {
    type: "Boolean",
    // @ts-expect-error queries are MCP tools anyway; mcp does nothing here
    mcp: true,
    resolve: () => true,
  });

  r.implementObject({
    table: "users",
    fields: (t) => ({
      x: t.field({
        type: "Boolean",
        // @ts-expect-error object fields are no MCP tools
        mcp: true,
        resolve: () => true,
      }),
    }),
  });

  // ─── …OrThrow variants answer rows that are there ─────────────────────────

  r.queryField("orThrow", {
    type: "String",
    resolve: async ({ guarded }) => {
      const user = await guarded.users.findFirstOrThrow({
        where: { id: "u1" },
      });

      expectTypeOf(user).not.toBeUndefined();
      expectTypeOf(user.id).toEqualTypeOf<string>();

      const [first] = await guarded.users.updateOrThrow({
        where: { id: "u1" },
        set: { firstName: "Ada" },
      });

      expectTypeOf(first.id).toEqualTypeOf<string>();

      const one = await guarded.users.updateOne({
        where: { id: "u1" },
        set: { firstName: "Ada" },
      });

      expectTypeOf(one).toEqualTypeOf(first);
      const removed = await guarded.users.deleteOne({ where: { id: "u1" } });
      expectTypeOf(removed).toEqualTypeOf(first);

      const [gone] = await guarded.users.deleteOrThrow({ where: { id: "u1" } });
      return gone.id;
    },
  });

  // ─── argument doc comments reach the resolver ──────────────────────────────

  // ArgsOf keeps each key's declaration (a homomorphic mapped type), so a doc
  // comment on an argument shows when hovering `args.amount` in the resolver.
  // Only checkable by hand in an editor; this pins the types it relies on.
  r.queryField("documentedArg", {
    type: "String",
    args: {
      /**
       * How many.
       */
      amount: { type: "Int", nullable: true },
    },
    resolve: ({ args }) => {
      expectTypeOf(args).toEqualTypeOf<{
        readonly amount?: number | null | undefined;
      }>();

      return "";
    },
  });
}
