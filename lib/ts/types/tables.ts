// The configs of the types and queries made from a table.

import type { CountOptions, ObjectOptions, QueryOptions } from "#wasm";
import type { Caller } from "./abilities";
import type { AddField, App } from "./fields";
import type { RowOf } from "./schema";

/**
 * The options `O` as Rust reads them, with your own types for the keys of `V`.
 */
type WithTypes<O, V> = { [K in keyof O]: K extends keyof V ? V[K] : O[K] };

declare const objectField: unique symbol;

/**
 * A field made with `t.field(...)` for an object type.
 */
export type ObjectField<Row> = { readonly [objectField]: Row };

export type ObjectConfig<A extends App, T extends string> = WithTypes<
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

export type QueryConfig<A extends App, T extends string> = WithTypes<
  QueryOptions,
  { table: T; listAction?: A["action"]; readAction?: A["action"] }
>;

export type CountConfig<A extends App, T extends string> = WithTypes<
  CountOptions,
  {
    table: T;
    listAction?: A["action"];
    isAllowed?: (params: Caller<A["context"]>) => boolean | Promise<boolean>;
  }
>;
