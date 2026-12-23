// Filters are Toasty expressions held by the engine. These helpers give
// them a typed, chainable surface: `users.firstName.eq("Ada")`,
// `posts.author.email.ilike("%@x")`, `users.posts.some((p) => p.published.eq(true))`.

import { type EngineBuilder, type FieldPath, Filter } from "#wasm";

export { Filter };

/**
 * Compares a column in a filter.
 *
 * @example
 * ```ts
 * where: (p) => p.title.ilike("%rumble%"),
 * ```
 */
export type ColumnFilter<T> = {
  eq(value: T): Filter;
  ne(value: T): Filter;
  gt(value: T): Filter;
  gte(value: T): Filter;
  lt(value: T): Filter;
  lte(value: T): Filter;
  in(values: readonly T[]): Filter;
  notIn(values: readonly T[]): Filter;
  isNull(): Filter;
  isNotNull(): Filter;
  like(pattern: string): Filter;
  ilike(pattern: string): Filter;
};

/**
 * Filters by a to-many relation.
 *
 * @example
 * ```ts
 * where: (u) => u.posts.some((p) => p.published.eq(true)),
 * ```
 */
export type ManyFilter<F> = {
  /** Matches when some related row matches (or exists, without a filter). */
  some(filter?: (fields: F) => Filter): Filter;

  /** No related row matches. */
  none(filter: (fields: F) => Filter): Filter;

  /** Every related row matches. */
  every(filter: (fields: F) => Filter): Filter;
};

/** What users write filters with: `p` in `where: (p) => p.title.eq("a")`. */
export function createFields(builder: EngineBuilder) {
  /** The fields of `table`, reached from `root` over the relations `names`. */
  const fieldsOf = (root: string, names: string[], table: string): any =>
    new Proxy(
      {},
      {
        get(_, name) {
          if (typeof name !== "string") {
            return undefined;
          }

          const next = [...names, name];
          const path = builder.path(root, next);
          if (!path) {
            throw new Error(`rumble: "${table}" has no field "${name}"`);
          }

          if (path.isColumn) {
            return path;
          }

          return path.isMany
            ? manyFilter(path)
            : fieldsOf(root, next, path.table);
        },
      },
    );

  const manyFilter = (path: FieldPath): ManyFilter<any> => {
    const matching = (filter?: (fields: any) => Filter) =>
      filter ? filter(fieldsOf(path.table, [], path.table)) : Filter.always();

    return {
      some: (filter) => path.some(matching(filter)),
      none: (filter) => path.none(matching(filter)),
      every: (filter) => path.every(matching(filter)),
    };
  };

  return {
    of: (table: string) => fieldsOf(table, [], table),

    /** Reads one of Drizzle's filter objects; `undefined` for no condition. */
    fromObject: (table: string, where: unknown) =>
      builder.filterFromObject(table, where),
  };
}
