import type {
  EmptyFilter,
  RelationsFilter,
  SQL,
  TableRelationalConfig,
  TablesRelationalConfig,
} from "drizzle-orm";
import type { ColumnFilter, Filter, ManyFilter } from "./filters";

type Relations<DB> = DB extends { _: { relations: infer R } } ? R : never;

export type TableKeys<DB> = Extract<keyof Relations<DB>, string>;

export type TableOf<DB, T extends string> =
  Relations<DB> extends Record<T, { table: infer Tab }> ? Tab : never;

export type RowOf<DB, T extends string> =
  TableOf<DB, T> extends { $inferSelect: infer R }
    ? R
    : Record<string, unknown>;

/** The values you insert into table `T`. Columns with defaults are optional. */
export type InsertOf<DB, T extends string> =
  TableOf<DB, T> extends { $inferInsert: infer R }
    ? R
    : Record<string, unknown>;

type RelationsOf<DB, T extends string> =
  Relations<DB> extends Record<T, { relations: infer R }>
    ? R
    : Record<string, never>;

type RelationFields<DB, Rel> = Rel extends {
  targetTableName: infer Target extends string;
  relationType: "many";
}
  ? ManyFilter<FieldsOf<DB, Target>>
  : Rel extends { targetTableName: infer Target extends string }
    ? FieldsOf<DB, Target>
    : any;

/** The columns and relations you can filter table `T` by. */
export type FieldsOf<DB, T extends string> = {
  [C in keyof RowOf<DB, T>]-?: ColumnFilter<NonNullable<RowOf<DB, T>[C]>>;
} & {
  [R in keyof RelationsOf<DB, T>]: RelationFields<DB, RelationsOf<DB, T>[R]>;
};

/** A Drizzle filter object for table `T`, like `{ id: 1 }`. */
export type DrizzleWhere<DB, T extends string> =
  Relations<DB> extends infer Schema extends TablesRelationalConfig
    ? Schema[T] extends infer Table extends TableRelationalConfig
      ? RelationsFilter<Table, Schema> | EmptyFilter
      : never
    : never;

/**
 * Picks rows. Pass a Drizzle filter object.
 *
 * @example
 * ```ts
 * await db.users.findMany({ where: { id: 1 } });
 * ```
 */
export type Where<DB, T extends string> =
  DrizzleWhere<DB, T> | Filter | ((fields: FieldsOf<DB, T>) => Filter);

/** Picks columns, as a list or as a map like Drizzle's `columns`. */
export type Columns<Row> =
  | readonly (keyof Row & string)[]
  | Partial<Record<keyof Row & string, boolean>>;

export type AbilityGrant<F, Row = Record<string, unknown>, W = never> = {
  /** Limits the rule to matching rows. Leave it out to match every row. */
  where?: W | Filter | ((fields: F) => Filter);
  /** Limits the columns the rule exposes. Leave it out to expose all. */
  columns?: Columns<Row>;
  /** Caps how many rows one read returns under this rule. */
  limit?: number;
};

/** What a dynamic rule returns. Return `null` to grant nothing. */
export type AbilityAnswer<F, Row = Record<string, unknown>, W = never> =
  AbilityGrant<F, Row, W> | Filter | "allow" | undefined | null;

export type AbilityCondition<F, Ctx, Row = Record<string, unknown>, W = never> =
  | AbilityGrant<F, Row, W>
  | Filter
  | ((
      ctx: Ctx,
      fields: F,
    ) => AbilityAnswer<F, Row, W> | Promise<AbilityAnswer<F, Row, W>>);

export type ObjectRef<T extends string> = { table: T; name: string };

type Scalars = {
  String: string;
  ID: string;
  Int: number;
  Float: number;
  BigInt: number;
  Boolean: boolean;
  DateTime: string;
  Date: string;
  JSON: unknown;
  EmailAddress: string;
  PhoneNumber: string;
  PersonName: string;
  Address: import("./scalars").NormalizedAddress;
  AddressInput: import("./scalars").NormalizedAddress;
};

/** The scalars every rumble schema has. */
export type BuiltinScalar = keyof Scalars;

declare const valueType: unique symbol;
declare const typeKind: unique symbol;

/** Whether a type is used for inputs or for outputs. */
export type TypeKind = "input" | "output";

/**
 * A type you defined, e.g. with `r.scalar`. Use it as a `type`.
 *
 * @example
 * ```ts
 * const Cents = r.scalar("Cents", { parse: (v) => Number(v) });
 * r.queryField("price", { type: Cents, resolve: () => 1999 });
 * ```
 */
export type TypeRef<N extends string, T, K extends TypeKind = TypeKind> = N & {
  readonly [valueType]: T;
  // a parameter, so a ref fits where each kind it has is asked for
  readonly [typeKind]: (kind: K) => void;
};

/** A type ref usable as `K` (`never`: any ref). */
type RefFor<K extends TypeKind> = string & {
  readonly [valueType]: unknown;
  readonly [typeKind]: (kind: K) => void;
};

/**
 * A GraphQL type. Type `"` to see the available types.
 *
 * @example
 * ```ts
 * r.queryField("tags", { type: ["String"], resolve: () => ["a"] });
 * ```
 */
export type TypeSpec<K extends TypeKind = never> =
  BuiltinScalar | RefFor<K> | readonly [TypeDef<K>];

/** A type, or a type with options like `{ type: "Int", nullable: true }`. */
export type TypeDef<K extends TypeKind = never> =
  | TypeSpec<K>
  | {
      /**
       * The GraphQL type. Type `"` to see the available types.
       *
       * @example
       * ```ts
       * r.queryField("hello", { type: "String", resolve: () => "hi" });
       * ```
       */
      type: TypeSpec<K>;
      /**
       * Allows `null`. A nullable argument or input field may be left out.
       *
       * @default false
       */
      nullable?: boolean;
      /** Describes it in the schema, e.g. in GraphiQL. */
      description?: string;
    };

/** The arguments of a field, or the fields of an input or object type. */
export type TypeDefs<K extends TypeKind = never> = Record<string, TypeDef<K>>;

/** Arguments and input type fields: no object types. */
export type InputDefs = TypeDefs<"input">;

/** Object type fields: no input types. */
export type OutputDefs = TypeDefs<"output">;

/** The args of a field without `args`. */
// biome-ignore lint/complexity/noBannedTypes: no args is the empty object type
export type NoArgs = {};

type DefOptions = "type" | "nullable" | "description";

/** A spec as written, with list items checked too. */
type ExactSpec<S> = S extends readonly [infer D] ? readonly [ExactDef<D>] : S;

/**
 * A type definition that rejects unknown options like `nullabe`. Inferred
 * generics accept any key, so this lists the allowed ones.
 */
export type ExactDef<D> = D extends { type: infer S }
  ? {
      /**
       * The GraphQL type. Type `"` to see the available types.
       *
       * @example
       * ```ts
       * r.queryField("hello", { type: "String", resolve: () => "hi" });
       * ```
       */
      type: ExactSpec<S>;
      /**
       * Allows `null`. A nullable argument or input field may be left out.
       *
       * @default false
       */
      nullable?: boolean;
      /** Describes it in the schema, e.g. in GraphiQL. */
      description?: string;
    } & { [K in Exclude<keyof D, DefOptions>]: never }
  : ExactSpec<D>;

/** Args or fields as written, each checked with `ExactDef`. */
export type ExactDefs<A> = { [K in keyof A]: ExactDef<A[K]> };

type AnyValue =
  string | number | boolean | bigint | symbol | object | null | undefined;

/** The TypeScript type of a type's values, e.g. `["Int"]` -> `number[]`. */
export type ValueOf<S> = S extends {
  // the constraint keeps literal returns (`"HAPPY"`) from widening to `string`
  readonly [valueType]: infer T extends AnyValue;
}
  ? T
  : S extends BuiltinScalar
    ? Scalars[S]
    : S extends readonly [infer D]
      ? ValueOfDef<D>[]
      : unknown;

/** The TypeScript type of a type definition's values, nullable included. */
export type ValueOfDef<D> = D extends { type: infer S; nullable: true }
  ? ValueOf<S> | null | undefined
  : D extends { type: infer S }
    ? ValueOf<S>
    : ValueOf<D>;

type NullableKeys<A> = {
  [K in keyof A]: A[K] extends { nullable: true } ? K : never;
}[keyof A];

type Simplify<T> = { [K in keyof T]: T[K] } & {};

/** The values of a field's arguments, or of an input type's fields. */
export type ArgsOf<A extends TypeDefs> = Simplify<
  {
    readonly [K in keyof A as K extends NullableKeys<A>
      ? never
      : K]: ValueOfDef<A[K]>;
  } & {
    readonly [K in keyof A as K extends NullableKeys<A>
      ? K
      : never]?: ValueOfDef<A[K]>;
  }
>;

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
  guarded: {
    [T in TableKeys<DB>]: {
      /** Reads the matching rows the caller may read. */
      findMany(opts?: {
        where?: Where<DB, T>;
        limit?: number;
        offset?: number;
        action?: Action;
      }): Promise<RowOf<DB, T>[]>;
      /** Reads the first matching row the caller may read. */
      findFirst(opts?: {
        where?: Where<DB, T>;
        action?: Action;
      }): Promise<RowOf<DB, T> | undefined>;
      /**
       * Like `findFirst`, but throws a `NOT_FOUND` error when the caller
       * can't read a matching row.
       *
       * @example
       * ```ts
       * const user = await guarded.users.findFirstOrThrow({ where: { id: 1 } });
       * ```
       */
      findFirstOrThrow(opts?: {
        where?: Where<DB, T>;
        action?: Action;
      }): Promise<RowOf<DB, T>>;
      /** Counts the matching rows the caller may read. */
      count(opts?: { where?: Where<DB, T> }): Promise<number>;
      /** Updates the matching rows the caller may update and returns them. */
      update(opts: {
        where: Where<DB, T>;
        set: Partial<RowOf<DB, T>>;
        action?: Action;
      }): Promise<RowOf<DB, T>[]>;
      /**
       * Like `update`, but throws a `NOT_FOUND` error when no row the caller
       * may update matches.
       *
       * @example
       * ```ts
       * const [user] = await guarded.users.updateOrThrow({
       *   where: { id: 1 },
       *   set: { name: "Ada" },
       * });
       * ```
       */
      updateOrThrow(opts: {
        where: Where<DB, T>;
        set: Partial<RowOf<DB, T>>;
        action?: Action;
      }): Promise<[RowOf<DB, T>, ...RowOf<DB, T>[]]>;
      /**
       * Inserts one or more rows the caller may create and returns them.
       *
       * @example
       * ```ts
       * await guarded.users.insert({ name: "Ada" });
       * ```
       */
      insert<V extends InsertOf<DB, T> | InsertOf<DB, T>[]>(
        values: V,
        opts?: { action?: Action },
      ): Promise<
        V extends unknown[] ? RowOf<DB, T>[] : RowOf<DB, T> | undefined
      >;
      /** Deletes the matching rows the caller may delete and returns them. */
      delete(opts: {
        where: Where<DB, T>;
        action?: Action;
      }): Promise<RowOf<DB, T>[]>;
      /**
       * Like `delete`, but throws a `NOT_FOUND` error when no row the caller
       * may delete matches.
       */
      deleteOrThrow(opts: {
        where: Where<DB, T>;
        action?: Action;
      }): Promise<[RowOf<DB, T>, ...RowOf<DB, T>[]]>;
      /** Returns the caller's ability as a filter for `where`. */
      filter(action: Action): Promise<Filter>;
      /**
       * Returns the caller's ability as a condition for your own Drizzle
       * queries. It limits rows only, not columns.
       *
       * @example
       * ```ts
       * const canRead = await guarded.users.sql("read");
       * await db.select().from(users).where(canRead());
       * ```
       */
      sql(action: Action): Promise<(table?: TableOf<DB, T>) => SQL>;
    };
  };
  /**
   * Runs `fn` in one transaction. A throw rolls it back. `tx` is Drizzle's
   * transaction, for your own queries: it checks no abilities.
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
    fn: (tools: RequestTools<DB, Action> & { tx: DrizzleTx<DB> }) => Promise<R>,
  ): Promise<R>;
};

/** The transaction handle Drizzle passes to `db.transaction(...)`. */
export type DrizzleTx<DB> = DB extends {
  transaction(fn: (tx: infer Tx) => any, ...rest: any[]): any;
}
  ? Tx
  : never;

/** What a field's `type` can be. */
export type FieldType =
  TypeSpec<"output"> | ObjectRef<any> | readonly [ObjectRef<any>];

/**
 * What a field of type `S` resolves to. Object type fields may return rows
 * or their keys.
 */
export type FieldValue<DB, S> =
  S extends ObjectRef<infer T>
    ? RowOf<DB, T> | RowKey
    : S extends readonly [ObjectRef<infer T>]
      ? (RowOf<DB, T> | RowKey)[]
      : ValueOf<S>;

/** A row's primary key value. */
export type RowKey = string | number | bigint;

/** What a resolver returns: the field's value, or a promise of it. */
export type ResolverResult<DB, S, N> =
  | ReadonlyDeep<FieldOutput<DB, S, N>>
  | Promise<ReadonlyDeep<FieldOutput<DB, S, N>>>;

/**
 * `T`, deeply readonly. Results are inferred `const` (so `"HAPPY"` stays an
 * enum value), which makes them readonly; mutable values fit too.
 */
export type ReadonlyDeep<T> = T extends (...args: any[]) => any
  ? T
  : T extends readonly (infer E)[]
    ? readonly ReadonlyDeep<E>[]
    : T extends object
      ? { readonly [K in keyof T]: ReadonlyDeep<T[K]> }
      : T;

type FieldOutput<DB, S, N> =
  FieldValue<DB, S> | (N extends true ? null | undefined : never);

export type FieldConfig<
  Parent,
  A extends InputDefs,
  S extends FieldType,
  Ctx,
  DB = any,
  Action extends string = string,
  N extends boolean = false,
  R = ResolverResult<DB, S, N>,
> = {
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
  args?: A & ExactDefs<A>;
  /** Describes the field in the schema, e.g. in GraphiQL. */
  description?: string;
  /** Returns the field's value. */
  resolve: (params: ResolverParams<Parent, A, Ctx, DB, Action>) => R;
};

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
export type ResolverParams<
  Parent,
  A extends InputDefs,
  Ctx,
  DB = any,
  Action extends string = string,
> = RequestTools<DB, Action> & {
  /** The object the field belongs to. `null` on root fields. */
  parent: Parent;
  /** The field's arguments, typed from `args`. */
  args: ArgsOf<A>;
  /** The request's context, built by the `context` option. */
  context: Ctx;
};

/** What `subscribe` gets: a resolver's params plus `signal`. */
export type SubscribeParams<
  A extends InputDefs,
  Ctx,
  DB = any,
  Action extends string = string,
> = Omit<ResolverParams<null, A, Ctx, DB, Action>, "parent"> & {
  /** Aborts when the client unsubscribes. */
  signal: AbortSignal;
};

declare const objectField: unique symbol;

/** A field made with `t.field(...)` for an object type. */
export type ObjectField<Row> = { readonly [objectField]: Row };

/** The `t` of `implementObject({ fields: (t) => ... })`. */
export type ObjectFieldBuilder<Row, Ctx, DB, Action extends string> = {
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
  field<
    const A extends InputDefs = NoArgs,
    const S extends FieldType = FieldType,
    N extends boolean = false,
    const R extends ResolverResult<DB, NoInfer<S>, NoInfer<N>> = ResolverResult<
      DB,
      S,
      N
    >,
  >(config: FieldConfig<Row, A, S, Ctx, DB, Action, N, R>): ObjectField<Row>;
};

/** What `subscribe` returns: the field's values, one per event. */
export type SubscriptionEvents<DB, S, N> = AsyncIterable<
  ReadonlyDeep<FieldOutput<DB, S, N>>
>;

/** A mutation field's config: a field that AI agents can also call. */
export type MutationFieldConfig<
  A extends InputDefs,
  S extends FieldType,
  Ctx,
  DB,
  Action extends string,
  N extends boolean = false,
  R = ResolverResult<DB, S, N>,
> = FieldConfig<null, A, S, Ctx, DB, Action, N, R> & {
  /**
   * Offers this mutation to AI agents as an MCP tool. With `"confirm"` the
   * agent first gets a preview to show the user and runs it on a second call.
   *
   * @example
   * ```ts
   * r.mutationField("deletePost", { mcp: "confirm", ... });
   * ```
   */
  mcp?: "allow" | "confirm";
};

export type SubscriptionFieldConfig<
  A extends InputDefs,
  S extends FieldType,
  Ctx,
  DB = any,
  Action extends string = string,
  N extends boolean = false,
> = Omit<FieldConfig<null, A, S, Ctx, DB, Action, N>, "resolve"> & {
  /**
   * Yields the field's events, e.g. from an async generator. Each value is
   * resolved like a resolver's result.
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
    params: SubscribeParams<A, Ctx, DB, Action>,
  ) => SubscriptionEvents<DB, S, N>;
};

export type AppFilterFn<Ctx, Row, Prefetched> = (p: {
  context: Ctx;
  entities: Row[];
  prefetched: Prefetched;
}) => Row[] | Promise<Row[]>;

export type AppFilterBuilder<Ctx, Row> = {
  /** Keeps only the rows the function returns. */
  by(filter: AppFilterFn<Ctx, Row, undefined>): void;
  /** Loads data for the filter before it runs; `by` gets it as `prefetched`. */
  prefetch<P>(prefetch: (p: { context: Ctx }) => P | Promise<P>): {
    by(filter: AppFilterFn<Ctx, Row, Awaited<P>>): void;
  };
};
