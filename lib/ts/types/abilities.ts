// The types of `r.abilities`.

import type { Filter } from "#wasm";
import type { FieldsOf, RowOf, TableKeys, Where } from "./schema";

/**
 * What a rule grants on table `T`.
 */
export type AbilityGrant<DB, T extends string> = {
  /**
   * Limits the rule to matching rows. Leave it out to match every row.
   */
  where?: Where<DB, T>;

  /**
   * Limits the columns the rule exposes, as a list or as a map like Drizzle's
   * `columns`. Leave it out to expose all.
   */
  columns?:
    | readonly (keyof RowOf<DB, T> & string)[]
    | Partial<Record<keyof RowOf<DB, T> & string, boolean>>;

  /**
   * Caps how many rows one read returns under this rule.
   */
  limit?: number;
};

type RowFilter<Ctx, Row, Prefetched = undefined> = {
  /**
   * Keeps only the rows the function returns.
   */
  by(
    filter: (params: {
      context: Ctx;
      entities: Row[];
      prefetched: Prefetched;
    }) => Row[] | Promise<Row[]>,
  ): void;
};

/**
 * Defines who may do what, per table. Nothing is allowed until you allow it.
 *
 * @example
 * ```ts
 * r.abilities.users.allow("read");
 * ```
 */
export type Abilities<DB, Ctx, Action extends string> = {
  [T in TableKeys<DB>]: {
    /**
     * Allows actions on this table, on every row unless you add `.when()`.
     *
     * @example
     * ```ts
     * r.abilities.posts.allow(["read", "update"]);
     * ```
     */
    allow(action: Action | readonly Action[]): {
      /**
       * Limits the rule, usually to the rows the request context may see.
       * Return a `where` filter, and optionally `columns` or a `limit`;
       * `"allow"` for every row, or `null` to grant nothing.
       *
       * @example
       * ```ts
       * r.abilities.posts
       *   .allow("read")
       *   .when(({ userId }) => ({ where: { authorId: userId } }));
       * ```
       */
      when(
        condition:
          | AbilityGrant<DB, T>
          | Filter
          | ((
              ctx: Ctx,
              fields: FieldsOf<DB, T>,
            ) => AbilityAnswer<DB, T> | Promise<AbilityAnswer<DB, T>>),
      ): void;
    };

    /**
     * Filters rows in your own code after they are read, for checks the
     * database can't do. A page is read until enough rows are kept, and a
     * count reads every row, so prefer `allow` for tables with many rows.
     *
     * @example
     * ```ts
     * r.abilities.posts
     *   .filter("read")
     *   .by(({ entities }) => entities.filter((p) => p.published));
     * ```
     */
    filter(action: Action | readonly Action[]): RowFilter<Ctx, RowOf<DB, T>> & {
      /**
       * Loads data for the filter before it runs; `by` gets it as `prefetched`.
       */
      prefetch<P>(
        prefetch: (params: { context: Ctx }) => P | Promise<P>,
      ): RowFilter<Ctx, RowOf<DB, T>, Awaited<P>>;
    };

    /**
     * Hides columns, or the whole table without arguments, from AI callers.
     *
     * @example
     * ```ts
     * r.abilities.users.hideFromAI(["email"]);
     * ```
     */
    hideFromAI(columns?: readonly (keyof RowOf<DB, T> & string)[]): void;
  };
};

type AbilityAnswer<DB, T extends string> =
  AbilityGrant<DB, T> | Filter | "allow" | undefined | null;
