// What you write to add a field: its options and its resolver.

import type { Caller } from "./abilities";
import type {
  ArgsOf,
  ExactDefs,
  ResultOf,
  TypeDefs,
  TypeSpec,
} from "./graphql";
import type { RequestTools } from "./guarded";
import type { RowOf } from "./schema";

/**
 * What a rumble instance was created with: its database, the request context
 * and the names of the ability actions.
 */
export type App = { db: any; context: any; action: string };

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
        : ResultOf<S>)
  | (N extends true ? null | undefined : never);

/**
 * Results are inferred `const`, so `"HAPPY"` stays an enum value. That makes
 * them readonly; mutable values fit too.
 */
type ReadonlyDeep<T> = unknown extends T
  ? T
  : T extends () => infer R
    ? () => ReadonlyResult<Awaited<R>>
    : { readonly [K in keyof T]: ReadonlyDeep<T[K]> };

type ReadonlyResult<T> = ReadonlyDeep<T> | Promise<ReadonlyDeep<T>>;

/**
 * What a resolver returns: the field's value, or a promise of it.
 */
export type ResolverResult<DB, S, N> = ReadonlyResult<FieldValue<DB, S, N>>;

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
> &
  Caller<A["context"]> & {
    /**
     * The field's arguments, typed from `args`.
     */
    args: ArgsOf<Args>;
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
     * `guarded` and `transaction` go by the rights the caller has at the time
     * of each call. `context` stays the one the subscription started with.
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
