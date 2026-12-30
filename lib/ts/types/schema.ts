// What a Drizzle schema says about its tables, and the filters on them. `DB` is
// the type of the Drizzle instance.

import type {
  EmptyFilter,
  RelationsFilter,
  Table,
  TableRelationalConfig,
  TablesRelationalConfig,
} from "drizzle-orm";
import type { FieldPath, Filter, RelatedRows } from "#wasm";

type Relations<DB> = DB extends {
  _: { relations: infer R extends Record<string, any> };
}
  ? R
  : never;

export type TableKeys<DB> = Extract<keyof Relations<DB>, string>;

export type TableOf<DB, T extends string> = Relations<DB>[T]["table"];

type ColumnsOf<DB, T extends string> = TableOf<DB, T>["_"]["columns"];

/**
 * A row of table `T`, as Drizzle types it.
 */
export type RowOf<DB, T extends string> = TableOf<DB, T>["$inferSelect"];

/**
 * The values you insert into table `T`. Columns with defaults are optional.
 */
export type InsertOf<DB, T extends string> = TableOf<DB, T>["$inferInsert"];

/**
 * The values you change in table `T`. Generated columns are left out; changing
 * a primary key fails when it runs, as Drizzle's types don't tell which it is.
 */
export type UpdateOf<DB, T extends string> = Partial<InsertOf<DB, T>>;

/**
 * Compares a column in a filter. Only text columns have `like` and `ilike`.
 */
type ColumnFilter<T, Column> = Record<
  "eq" | "ne" | "gt" | "gte" | "lt" | "lte",
  (value: T) => Filter
> &
  Record<"in" | "notIn", (values: readonly T[]) => Filter> &
  Pick<
    FieldPath,
    | "isNull"
    | "isNotNull"
    | ([T, Column] extends [
        string,
        { _: { dataType: "string" | "string enum" | "custom" } },
      ]
        ? "like" | "ilike"
        : never)
  >;

type ManyFilter<Fields> = {
  [K in keyof Pick<RelatedRows, "some" | "none" | "every">]: K extends "some"
    ? (filter?: (fields: Fields) => Filter) => Filter
    : (filter: (fields: Fields) => Filter) => Filter;
};

/**
 * The columns and relations you can filter table `T` by.
 *
 * @example
 * ```ts
 * where: (u) => u.name.ilike("%ada%").and(u.posts.some((p) => p.published.eq(true))),
 * ```
 */
export type FieldsOf<DB, T extends string> = {
  [C in keyof RowOf<DB, T>]-?: ColumnFilter<
    NonNullable<RowOf<DB, T>[C]>,
    ColumnsOf<DB, T>[C]
  >;
} & {
  [R in keyof Relations<DB>[T]["relations"]]: Relations<DB>[T]["relations"][R] extends {
    targetTableName: infer Target extends string;
    relationType: infer Kind;
  }
    ? Kind extends "many"
      ? ManyFilter<FieldsOf<DB, Target>>
      : FieldsOf<DB, Target>
    : never;
};

/**
 * Picks rows of table `T`: a Drizzle filter object, or a filter built from the
 * table's fields. The object has Drizzle's own type, which also offers `RAW`:
 * rumble refuses that when it runs.
 *
 * @example
 * ```ts
 * await guarded.users.findMany({ where: { id: 1 } });
 * await guarded.users.findMany({ where: (u) => u.id.eq(1) });
 * ```
 */
export type Where<DB, T extends string> =
  | (Relations<DB> extends infer Schema extends TablesRelationalConfig
      ? Schema[T] extends infer Config extends TableRelationalConfig
        ? RelationsFilter<Config, Schema> | EmptyFilter
        : never
      : never)
  | Filter
  | ((fields: FieldsOf<DB, T>) => Filter);

/**
 * Table `T`, or an alias of it.
 */
export type AliasOf<DB, T extends string> =
  TableOf<DB, T> | (Table & { readonly $inferSelect: RowOf<DB, T> });
