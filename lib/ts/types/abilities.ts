// The types of `r.abilities`.

import type { Filter } from "#wasm";
import type { NoMistake } from "./ruleMistakes";
import type { FieldsOf, RowOf, TableKeys, Where } from "./schema";

/**
 * What a rule grants on table `T`: at least one of its parts, as an empty rule
 * may have lost its condition. `"allow"` grants every row.
 */
export type AbilityGrant<DB, T extends string> = GrantParts<DB, T> &
  {
    [Part in keyof GrantParts<DB, T>]-?: Required<
      Pick<GrantParts<DB, T>, Part>
    >;
  }[keyof GrantParts<DB, T>];

type GrantParts<DB, T extends string> = {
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
   * The most rows one read returns, in place of `defaultLimit`; `null` for all
   * of them. With several rules the largest limit counts, and a rule without
   * one has `defaultLimit`.
   */
  limit?: number | null;
};

/**
 * What rules, filters and `isAllowed` get about the caller.
 */
export type Caller<Ctx> = {
  /**
   * The request context.
   */
  context: Ctx;

  /**
   * Whether an AI agent is calling: over MCP, or because the `isAI` option
   * says so.
   */
  isAI: boolean;
};

type RowFilter<Ctx, Row, Prefetched = undefined> = {
  /**
   * Keeps only the rows the function returns.
   */
  by(
    filter: (
      params: Caller<Ctx> & { entities: Row[]; prefetched: Prefetched },
    ) => Row[] | Promise<Row[]>,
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
     * Several rules with `.when()` add up. Next to a rule without it for the
     * same action they are an error, as they would have no effect.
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
       * `"allow"` for every row, or `null` to grant nothing. A value that
       * may be undefined and an empty object are errors, as the condition may
       * have been lost: use `EmptyFilter` to skip a part on purpose.
       *
       * @example
       * ```ts
       * r.abilities.posts
       *   .allow("read")
       *   .when(({ context }) => ({ where: { authorId: context.userId } }));
       *
       * // agents delete drafts only
       * r.abilities.posts.allow("delete").when(({ context, isAI }) => ({
       *   where: { authorId: context.userId, ...(isAI && { published: false }) },
       * }));
       * ```
       */
      when<const Answer extends PromisedOr<AbilityAnswer<DB, T>>>(
        condition: (
          params: Caller<Ctx> & { fields: FieldsOf<DB, T> },
        ) => Answer,
        ...mistake: NoMistake<DB, T, Answer, PromisedOr<AbilityAnswer<DB, T>>>
      ): void;
      when<const Answer extends AbilityGrant<DB, T> | Filter>(
        condition: Answer,
        ...mistake: NoMistake<DB, T, Answer, AbilityGrant<DB, T> | Filter>
      ): void;
    };

    /**
     * Filters rows in your own code after they are read, for checks the
     * database can't do. A page is read until enough rows are kept, and a
     * count reads every row, so prefer `allow` for tables with many rows. With
     * several filters, a row has to pass all of them.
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

type PromisedOr<T> = T | Promise<T>;

type AbilityAnswer<DB, T extends string> =
  AbilityGrant<DB, T> | Filter | "allow" | undefined | null;
