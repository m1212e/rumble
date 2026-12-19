import type { SQL } from "drizzle-orm";
import type { ColumnFilter, Filter, ManyFilter } from "./filters";

type Relations<DB> = DB extends { _: { relations: infer R } } ? R : never;

export type TableKeys<DB> = Extract<keyof Relations<DB>, string>;

export type TableOf<DB, T extends string> =
  Relations<DB> extends Record<T, { table: infer Tab }> ? Tab : never;

export type RowOf<DB, T extends string> =
  TableOf<DB, T> extends { $inferSelect: infer R }
    ? R
    : Record<string, unknown>;

/** The values to insert into table `T`: columns with defaults may be left out. */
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

/** The filter builders of a table: its columns and its relations. */
export type FieldsOf<DB, T extends string> = {
  [C in keyof RowOf<DB, T>]-?: ColumnFilter<NonNullable<RowOf<DB, T>[C]>>;
} & {
  [R in keyof RelationsOf<DB, T>]: RelationFields<DB, RelationsOf<DB, T>[R]>;
};

/** The columns a rule exposes: a list, or a map like drizzle's `columns`. */
export type Columns<Row> =
  | readonly (keyof Row & string)[]
  | Partial<Record<keyof Row & string, boolean>>;

export type AbilityGrant<F, Row = Record<string, unknown>> = {
  /** The rows the rule applies to; every row when left out. */
  where?: Filter | ((fields: F) => Filter);
  /** The columns the rule exposes; every column when left out. */
  columns?: Columns<Row>;
  /** The most rows one read may return under this rule. */
  limit?: number;
};

/** What a dynamic rule answers: a grant, a filter, everything, or nothing. */
export type AbilityAnswer<F, Row = Record<string, unknown>> =
  | AbilityGrant<F, Row>
  | Filter
  | "allow"
  | undefined
  | null;

export type AbilityCondition<F, Ctx, Row = Record<string, unknown>> =
  | AbilityGrant<F, Row>
  | Filter
  | ((
      ctx: Ctx,
      fields: F,
    ) => AbilityAnswer<F, Row> | Promise<AbilityAnswer<F, Row>>);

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
  AddressInput: import("./scalars").NormalizedAddress;
};

type Scalar<S extends string> = S extends keyof Scalars ? Scalars[S] : unknown;

declare const valueType: unique symbol;

/**
 * A GraphQL type string that knows the TypeScript type of its values, as
 * `r.scalar`, `r.enumType`, `r.inputType` and `r.objectType` return it.
 */
export type TypeRef<N extends string, T> = N & { readonly [valueType]: T };

/** The TypeScript type of a GraphQL type string, e.g. `"[Int!]"` -> `number[] | null | undefined`. */
export type ArgType<S extends string> = S extends {
  readonly [valueType]: infer T;
}
  ? T
  : S extends `${infer Inner}!`
    ? NonNullable<ArgType<Inner>>
    : S extends `[${infer Inner}]`
      ? ArgType<Inner>[] | null | undefined
      : Scalar<S> | null | undefined;

export type ArgsOf<A extends Record<string, string>> = {
  [K in keyof A]: ArgType<A[K]>;
};

export type RequestTools<DB, Action extends string> = {
  /** Reads and writes through the caller's abilities. */
  db: {
    [T in TableKeys<DB>]: {
      findMany(opts?: {
        where?: Filter | ((fields: FieldsOf<DB, T>) => Filter);
        limit?: number;
        offset?: number;
        action?: Action;
      }): Promise<RowOf<DB, T>[]>;
      findFirst(opts?: {
        where?: Filter | ((fields: FieldsOf<DB, T>) => Filter);
        action?: Action;
      }): Promise<RowOf<DB, T> | undefined>;
      count(opts?: {
        where?: Filter | ((fields: FieldsOf<DB, T>) => Filter);
      }): Promise<number>;
      update(opts: {
        where: Filter | ((fields: FieldsOf<DB, T>) => Filter);
        set: Partial<RowOf<DB, T>>;
        action?: Action;
      }): Promise<RowOf<DB, T>[]>;
      /**
       * Inserts a row (or rows) the caller may `create`: each must match the
       * action's condition and set only columns it grants. Resolves to the
       * rows as the caller may read them.
       */
      insert<V extends InsertOf<DB, T> | InsertOf<DB, T>[]>(
        values: V,
        opts?: { action?: Action },
      ): Promise<
        V extends unknown[] ? RowOf<DB, T>[] : RowOf<DB, T> | undefined
      >;
      /** Deletes the matching rows the caller may `delete`; resolves to them as they were. */
      delete(opts: {
        where: Filter | ((fields: FieldsOf<DB, T>) => Filter);
        action?: Action;
      }): Promise<RowOf<DB, T>[]>;
    };
  };
  abilities: {
    [T in TableKeys<DB>]: {
      /** The caller's ability as a filter for `db`. */
      filter(action: Action): Promise<Filter>;
      /**
       * The caller's ability as a Drizzle condition on the table (or the
       * table you pass, e.g. an alias): `where: { RAW: canRead }` in
       * relational queries, `.where(canRead())` in selects. Rows only:
       * column masks and application filters are not part of it.
       */
      sql(action: Action): Promise<(table?: TableOf<DB, T>) => SQL>;
    };
  };
  /**
   * Runs `fn` in one transaction: the engine's reads and writes through
   * the caller's abilities and your own Drizzle queries (`drizzle`) share
   * it. A throw rolls back. Live queries hear of the writes after commit.
   */
  transaction<R>(
    fn: (
      tools: RequestTools<DB, Action> & { drizzle: DrizzleTx<DB> },
    ) => Promise<R>,
  ): Promise<R>;
};

/** The transaction handle Drizzle passes to `db.transaction(...)`. */
export type DrizzleTx<DB> = DB extends {
  transaction(fn: (tx: infer Tx) => any, ...rest: any[]): any;
}
  ? Tx
  : never;

export type FieldConfig<
  Parent,
  A extends Record<string, string>,
  _Out,
  Ctx,
  DB = any,
  Action extends string = string,
> = {
  /** A GraphQL type like `"String!"`, an object ref, or `[ref]` for a list. */
  type: string | ObjectRef<any> | [ObjectRef<any>];
  /** For object types: whether the field may be null. */
  nullable?: boolean;
  args?: A;
  description?: string;
  /**
   * Mutations only: offers this mutation to AI agents as an MCP tool,
   * without turning on every mutation (`mcp: { mutations: true }`). With
   * `confirm`, the first call answers with a preview and the agent has to
   * call again with `confirm: true`: for changes that reach people or can't
   * be undone.
   */
  mcp?: boolean | { confirm?: boolean };
  resolve: (
    parent: Parent,
    args: ArgsOf<A>,
    ctx: Ctx,
    tools: RequestTools<DB, Action>,
  ) => unknown;
};

export type SubscriptionFieldConfig<
  A extends Record<string, string>,
  Ctx,
  DB = any,
  Action extends string = string,
> = Omit<FieldConfig<null, A, unknown, Ctx, DB, Action>, "resolve"> & {
  /**
   * The field's events, e.g. an async generator. Each value is read like a
   * resolver's result: rows of an object type through the caller's
   * abilities, resolved again for every event. Ends when the client stops
   * (then `signal` aborts, so a pending `await` can give up, and the
   * generator returns); a thrown error ends it with that error.
   */
  subscribe: (
    args: ArgsOf<A>,
    ctx: Ctx,
    tools: RequestTools<DB, Action>,
    signal: AbortSignal,
  ) => AsyncIterable<unknown>;
};

export type AppFilterFn<Ctx, Row, Prefetched> = (p: {
  context: Ctx;
  entities: Row[];
  prefetched: Prefetched;
}) => Row[] | Promise<Row[]>;

export type AppFilterBuilder<Ctx, Row> = {
  /** Keeps the returned rows `by` answers with. */
  by(filter: AppFilterFn<Ctx, Row, undefined>): void;
  /** Loads data for the filter from the context, before the rows arrive. */
  prefetch<P>(prefetch: (p: { context: Ctx }) => P | Promise<P>): {
    by(filter: AppFilterFn<Ctx, Row, Awaited<P>>): void;
  };
};
