// What resolvers get and return, and the configs of fields and tables.

import type { SQL } from "drizzle-orm";
import type { CountOptions, Filter, ObjectOptions, QueryOptions } from "#wasm";
import type { Caller } from "./abilities";
import type {
  ArgsOf,
  ExactDefs,
  OutputScalars,
  TypeDefs,
  TypeSpec,
  ValueOf,
} from "./graphql";
import type {
  AliasOf,
  InsertOf,
  RowOf,
  TableKeys,
  UpdateOf,
  Where,
} from "./schema";

/**
 * What a rumble instance was created with: its database, the request context
 * and the names of the ability actions.
 */
export type App = { db: any; context: any; action: string };

export type RequestTools<DB, Action extends string> = {
  /**
   * Your tables, guarded by the caller's abilities. Use it for every read and
   * write it can express, and your own Drizzle instance for the rest.
   *
   * @example
   * ```ts
   * await guarded.users.findMany({ where: { id: 1 } });
   * ```
   */
  guarded: { [T in TableKeys<DB>]: GuardedTable<DB, T, Action> };

  /**
   * Runs `fn` in one transaction. A throw rolls it back. `tx` is Drizzle's
   * transaction, for your own queries: it checks no abilities. Await a guarded
   * write before you start the next statement, else a refused write can take
   * that one back with it.
   *
   * @example
   * ```ts
   * await transaction(async ({ guarded, tx }) => {
   *   await guarded.users.update({ where: { id: 1 }, set: { name: "Ada" } });
   *   await tx.insert(auditLog).values({ userId: 1 });
   * });
   * ```
   */
  transaction<R>(
    fn: (
      tools: RequestTools<DB, Action> & {
        tx: DB extends { transaction(fn: (tx: infer Tx) => any): any }
          ? Tx
          : never;
      },
    ) => Promise<R>,
  ): Promise<R>;
};

export type GuardedTable<DB, T extends string, Action extends string> = {
  /**
   * Reads the matching rows the caller may read.
   */
  findMany(
    options?: Matching<DB, T, Action> & { limit?: number; offset?: number },
  ): Promise<RowOf<DB, T>[]>;

  /**
   * Reads the first matching row the caller may read.
   */
  findFirst(
    options?: Matching<DB, T, Action>,
  ): Promise<RowOf<DB, T> | undefined>;

  /**
   * Like `findFirst`, but throws a `NOT_FOUND` error when the caller can't read
   * a matching row.
   */
  findFirstOrThrow(options?: Matching<DB, T, Action>): Promise<RowOf<DB, T>>;

  /**
   * Counts the matching rows the caller may read.
   */
  count(options?: { where?: Where<DB, T> }): Promise<number>;

  /**
   * Inserts a row the caller may create and returns it.
   *
   * @example
   * ```ts
   * await guarded.users.insert({ name: "Ada" });
   * ```
   */
  insert(
    row: InsertOf<DB, T>,
    options?: { action?: Action },
  ): Promise<RowOf<DB, T> | undefined>;

  /**
   * Inserts rows the caller may create and returns them.
   */
  insert(
    rows: readonly InsertOf<DB, T>[],
    options?: { action?: Action },
  ): Promise<RowOf<DB, T>[]>;

  /**
   * Updates the matching rows the caller may update and returns them.
   */
  update(
    options: Writing<DB, T, Action> & { set: UpdateOf<DB, T> },
  ): Promise<RowOf<DB, T>[]>;

  /**
   * Updates the one matching row and returns it. Changes nothing and throws a
   * `NOT_FOUND` error when no row the caller may update matches, or a
   * `BAD_REQUEST` error when several do.
   *
   * @example
   * ```ts
   * const user = await guarded.users.updateOne({
   *   where: { id: 1 },
   *   set: { name: "Ada" },
   * });
   * ```
   */
  updateOne(
    options: Writing<DB, T, Action> & { set: UpdateOf<DB, T> },
  ): Promise<RowOf<DB, T>>;

  /**
   * Like `update`, but throws a `NOT_FOUND` error when no row the caller may
   * update matches.
   *
   * @example
   * ```ts
   * const hidden = await guarded.posts.updateOrThrow({
   *   where: { authorId: 1 },
   *   set: { published: false },
   * });
   * ```
   */
  updateOrThrow(
    options: Writing<DB, T, Action> & { set: UpdateOf<DB, T> },
  ): Promise<[RowOf<DB, T>, ...RowOf<DB, T>[]]>;

  /**
   * Deletes the matching rows the caller may delete and returns them.
   */
  delete(options: Writing<DB, T, Action>): Promise<RowOf<DB, T>[]>;

  /**
   * Deletes the one matching row and returns it as it was. Deletes nothing and
   * throws a `NOT_FOUND` error when no row the caller may delete matches, or a
   * `BAD_REQUEST` error when several do.
   */
  deleteOne(options: Writing<DB, T, Action>): Promise<RowOf<DB, T>>;

  /**
   * Like `delete`, but throws a `NOT_FOUND` error when no row the caller may
   * delete matches.
   */
  deleteOrThrow(
    options: Writing<DB, T, Action>,
  ): Promise<[RowOf<DB, T>, ...RowOf<DB, T>[]]>;

  /**
   * Returns the caller's ability as a filter for `where`.
   */
  filter(action: Action): Promise<Filter>;

  /**
   * Returns the caller's ability as a condition for your own Drizzle queries.
   * It limits rows only, not columns.
   *
   * @example
   * ```ts
   * const canRead = await guarded.users.sql("read");
   * await db.select().from(users).where(canRead());
   *
   * // under another name
   * const authors = alias(users, "authors");
   * await db.select().from(authors).where(canRead(authors));
   * ```
   */
  sql(action: Action): Promise<(table?: AliasOf<DB, T>) => SQL>;
};

/**
 * `action` is the ability to check instead of the usual one.
 */
type Writing<DB, T extends string, Action> = {
  where: Where<DB, T>;
  action?: Action;
};

type Matching<DB, T extends string, Action> = Partial<Writing<DB, T, Action>>;

/**
 * A table's GraphQL type, from `r.implementObject`. Use it as a `type`.
 */
export type ObjectRef<T extends string> = { table: T; name: string };

export type FieldType =
  TypeSpec<"output"> | ObjectRef<any> | readonly [ObjectRef<any>];

type RowKey = string | number | bigint;

/**
 * The values of a field of type `S`. Fields of a table's type may give rows or
 * their primary keys.
 */
type FieldValue<DB, S, N> =
  | (S extends ObjectRef<infer T>
      ? RowOf<DB, T> | RowKey
      : S extends readonly [ObjectRef<infer T>]
        ? (RowOf<DB, T> | RowKey)[]
        : ValueOf<S, OutputScalars>)
  | (N extends true ? null | undefined : never);

/**
 * Results are inferred `const`, so `"HAPPY"` stays an enum value. That makes
 * them readonly; mutable values fit too.
 */
type ReadonlyDeep<T> = unknown extends T
  ? T
  : { readonly [K in keyof T]: ReadonlyDeep<T[K]> };

/**
 * What a resolver returns: the field's value, or a promise of it.
 */
export type ResolverResult<DB, S, N> =
  | ReadonlyDeep<FieldValue<DB, S, N>>
  | Promise<ReadonlyDeep<FieldValue<DB, S, N>>>;

/**
 * What a resolver gets. Destructure the parts you need.
 *
 * @example
 * ```ts
 * r.queryField("me", {
 *   type: User,
 *   resolve: ({ context, guarded }) =>
 *     guarded.users.findFirst({ where: { id: context.userId } }),
 * });
 * ```
 */
export type ResolverParams<A extends App, Args> = RequestTools<
  A["db"],
  A["action"]
> & {
  /**
   * The field's arguments, typed from `args`.
   */
  args: ArgsOf<Args>;

  /**
   * The request's context, built by the `context` option.
   */
  context: A["context"];

  /**
   * Whether an AI agent is calling: over MCP, or because the `isAI` option
   * says so.
   */
  isAI: boolean;
};

export type FieldOptions<Args, S, N> = {
  /**
   * The GraphQL type of the field. Type `"` to see the available types.
   *
   * @example
   * ```ts
   * r.queryField("hello", { type: "String", resolve: () => "hi" });
   * ```
   */
  type: S;

  /**
   * Allows `null`.
   *
   * @default false
   */
  nullable?: N;

  /**
   * The field's arguments. The resolver gets them typed as `args`.
   * JSDoc on an argument shows when you hover it in the resolver.
   *
   * @example
   * ```ts
   * r.queryField("greet", {
   *   type: "String",
   *   args: { name: "String" },
   *   resolve: ({ args }) => `hi ${args.name}`,
   * });
   * ```
   */
  args?: Args & ExactDefs<Args>;

  /**
   * Describes the field in the schema, e.g. in GraphiQL.
   */
  description?: string;
};

/**
 * A function that adds a field. `Named` is what comes before the config,
 * `Extra` what else goes into it.
 */
export type AddField<
  A extends App,
  Parent,
  Named extends unknown[],
  Added,
  Extra = unknown,
> = <
  // biome-ignore lint/complexity/noBannedTypes: no args is the empty object type
  const Args extends TypeDefs<"input"> = {},
  const S extends FieldType = FieldType,
  N extends boolean = false,
  const R extends ResolverResult<
    A["db"],
    NoInfer<S>,
    NoInfer<N>
  > = ResolverResult<A["db"], S, N>,
>(
  ...args: [
    ...Named,
    config: FieldOptions<Args, S, N> &
      Extra & {
        /**
         * Returns the field's value.
         */
        resolve: (
          params: ResolverParams<A, Args> & {
            /**
             * The object the field belongs to. `null` on root fields.
             */
            parent: Parent;
          },
        ) => R;
      },
  ]
) => Added;

/**
 * A function that adds a subscription field.
 */
export type AddSubscriptionField<A extends App> = <
  // biome-ignore lint/complexity/noBannedTypes: no args is the empty object type
  const Args extends TypeDefs<"input"> = {},
  const S extends FieldType = FieldType,
  N extends boolean = false,
>(
  name: string,
  config: FieldOptions<Args, S, N> & {
    /**
     * Yields the field's events, e.g. from an async generator. Each value is
     * resolved like a resolver's result. It may be `async` itself, to connect
     * to the source of the events first.
     *
     * @example
     * ```ts
     * r.subscriptionField("tick", {
     *   type: "Int",
     *   subscribe: async function* () {
     *     yield 1;
     *   },
     * });
     * ```
     */
    subscribe: (
      params: ResolverParams<A, Args> & {
        /**
         * Aborts when the client unsubscribes.
         */
        signal: AbortSignal;
      },
    ) =>
      | AsyncIterable<ReadonlyDeep<FieldValue<A["db"], S, N>>>
      | Promise<AsyncIterable<ReadonlyDeep<FieldValue<A["db"], S, N>>>>;
  },
) => void;

/**
 * The options `O` as Rust reads them, with your own types for the keys of `V`.
 */
type Typed<O, V> = { [K in keyof O]: K extends keyof V ? V[K] : O[K] };

declare const objectField: unique symbol;

/**
 * A field made with `t.field(...)` for an object type.
 */
export type ObjectField<Row> = { readonly [objectField]: Row };

export type ObjectConfig<A extends App, T extends string> = Typed<
  ObjectOptions,
  {
    table: T;
    fields?: (t: {
      /**
       * Adds a field to the object.
       *
       * @example
       * ```ts
       * r.implementObject({
       *   table: "users",
       *   fields: (t) => ({
       *     greeting: t.field({ type: "String", resolve: () => "hi" }),
       *   }),
       * });
       * ```
       */
      field: AddField<A, RowOf<A["db"], T>, [], ObjectField<RowOf<A["db"], T>>>;
    }) => Record<string, ObjectField<RowOf<A["db"], T>>>;
    search?: false | { columns: readonly (keyof RowOf<A["db"], T> & string)[] };
  }
>;

export type QueryConfig<A extends App, T extends string> = Typed<
  QueryOptions,
  { table: T; listAction?: A["action"]; readAction?: A["action"] }
>;

export type CountConfig<A extends App, T extends string> = Typed<
  CountOptions,
  {
    table: T;
    listAction?: A["action"];
    isAllowed?: (params: Caller<A["context"]>) => boolean | Promise<boolean>;
  }
>;
