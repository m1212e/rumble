// abilityBuilder: the rules of who may do what, handed to the engine.

import { EmptyFilter } from "drizzle-orm";
import { type EngineBuilder, GrantAnswer } from "#wasm";
import type { ColumnInfo } from "./catalog";
import { RumbleError } from "./error";
import { type createFields, Filter } from "./filters";
import type {
  AbilityAnswer,
  AbilityCondition,
  AppFilterBuilder,
  Columns,
  DrizzleWhere,
  FieldsOf,
  RowOf,
  TableKeys,
} from "./types";

type Fields = ReturnType<typeof createFields>;

/**
 * Defines who may do what, per table. Nothing is allowed until you allow it.
 *
 * @example
 * ```ts
 * r.abilityBuilder.users.allow("read");
 * ```
 */
export type AbilityBuilder<DB, Ctx, Action extends string> = {
  [T in TableKeys<DB>]: {
    /**
     * Allows actions on this table, on every row unless you add `.when()`.
     *
     * @example
     * ```ts
     * r.abilityBuilder.posts.allow(["read", "update"]);
     * ```
     */
    allow(action: Action | readonly Action[]): {
      /**
       * Limits the rule, usually to the rows the request context may see.
       * Return a `where` filter, and optionally `columns` or a `limit`.
       *
       * @example
       * ```ts
       * r.abilityBuilder.posts
       *   .allow("read")
       *   .when(({ userId }) => ({ where: { authorId: userId } }));
       * ```
       */
      when(
        condition: AbilityCondition<
          FieldsOf<DB, T>,
          Ctx,
          RowOf<DB, T>,
          DrizzleWhere<DB, T>
        >,
      ): void;
    };

    /**
     * Filters rows in your own code after they are read, for checks the
     * database can't do.
     *
     * @example
     * ```ts
     * r.abilityBuilder.posts
     *   .filter("read")
     *   .by(({ entities }) => entities.filter((p) => p.published));
     * ```
     */
    filter(
      action: Action | readonly Action[],
    ): AppFilterBuilder<Ctx, RowOf<DB, T>>;

    /**
     * Hides columns, or the whole table without arguments, from AI callers.
     *
     * @example
     * ```ts
     * r.abilityBuilder.users.hideFromAI(["email"]);
     * ```
     */
    hideFromAI(columns?: readonly (keyof RowOf<DB, T> & string)[]): void;
  };
};

/**
 * Turns a user's `where` (a filter, a Drizzle filter object, or a function
 * returning either) into a filter; `undefined` for none.
 */
export function toFilter(
  fields: Fields,
  table: string,
  where: unknown,
): Filter | undefined {
  if (where === undefined || where === null) {
    return undefined;
  }

  if (where instanceof Filter) {
    return where;
  }

  if (typeof where === "function") {
    return toFilter(fields, table, where(fields.of(table)));
  }

  // Drizzle's relational query filter object
  if (typeof where === "object" || where === EmptyFilter) {
    return fields.fromObject(table, where);
  }

  throw new RumbleError(
    `rumble: expected a filter for "${table}", got ${JSON.stringify(where)}`,
  );
}

/** Normalizes `{ id: false, email: true }` style column maps to the granted columns. */
function grantedColumns(
  all: string[],
  columns: Columns<any> | undefined,
): string[] | undefined {
  if (!columns) {
    return undefined;
  }

  if (Array.isArray(columns)) {
    return columns as string[];
  }

  const entries = Object.entries(columns).filter(([, v]) => v !== undefined);
  if (entries.some(([, v]) => v)) {
    return entries.filter(([, v]) => v).map(([k]) => k);
  }

  if (entries.length === 0) {
    return [];
  }

  return all.filter((c) => (columns as Record<string, boolean>)[c] !== false);
}

export function createAbilityBuilder<DB, Ctx, Action extends string>(
  builder: EngineBuilder,
  columns: ColumnInfo,
  fields: Fields,
  ensureNotBuilt: (call: string) => void,
): AbilityBuilder<DB, Ctx, Action> {
  const grant = (
    table: string,
    result: AbilityAnswer<any, any, unknown>,
  ): GrantAnswer => {
    if (result === "allow") {
      return GrantAnswer.allow();
    }

    if (result === undefined || result === null) {
      return GrantAnswer.deny();
    }

    if (result instanceof Filter) {
      return GrantAnswer.grant(result.clone(), undefined, undefined);
    }

    const r = result as Exclude<typeof result, Filter | "allow">;

    return GrantAnswer.grant(
      toFilter(fields, table, r.where)?.clone(),
      grantedColumns(columns[table].columns, r.columns),
      r.limit ?? undefined,
    );
  };

  const tableBuilder = (table: string) => ({
    /** Registers an application filter (documented on `AbilityBuilder`). */
    filter(action: Action | readonly Action[]) {
      ensureNotBuilt(`abilityBuilder.${table}.filter()`);

      const actions = (Array.isArray(action) ? action : [action]) as string[];
      const register = (prefetch?: (p: { context: Ctx }) => unknown) => ({
        by(
          by: (p: {
            context: Ctx;
            entities: any[];
            prefetched: any;
          }) => any[] | Promise<any[]>,
        ) {
          builder.appFilter(table, actions, appFilter(prefetch, by));
        },
      });

      return {
        prefetch: (prefetch: (p: { context: Ctx }) => unknown) =>
          register(prefetch),
        ...register(),
      };
    },

    /** Hides columns or the table from AI callers (see `AbilityBuilder`). */
    hideFromAI(hidden?: readonly string[]) {
      ensureNotBuilt(`abilityBuilder.${table}.hideFromAI()`);
      builder.hideFromAI(table, hidden ? [...hidden] : undefined);
    },
    allow(action: Action | readonly Action[]) {
      ensureNotBuilt(`abilityBuilder.${table}.allow()`);

      const actions = (Array.isArray(action) ? action : [action]) as string[];
      const rule = builder.allow(table, actions);

      return {
        /** Restricts the rule (documented on `AbilityBuilder`). */
        when(condition: AbilityCondition<any, Ctx, any, unknown>) {
          if (typeof condition === "function") {
            builder.ruleDynamic(rule, async (ctx: Ctx) =>
              grant(table, await (condition as any)(ctx, fields.of(table))),
            );
          } else if (condition instanceof Filter) {
            builder.ruleStatic(rule, condition.clone(), undefined, undefined);
          } else {
            builder.ruleStatic(
              rule,
              toFilter(fields, table, condition.where)?.clone(),
              grantedColumns(columns[table].columns, condition.columns),
              condition.limit ?? undefined,
            );
          }
        },
      };
    },
  });

  return new Proxy(
    Object.fromEntries(Object.keys(columns).map((t) => [t, tableBuilder(t)])),
    {
      get(builders, table) {
        if (typeof table !== "string" || table in builders) {
          return builders[table as string];
        }

        throw new RumbleError(`rumble: unknown table "${table}"`);
      },
    },
  ) as AbilityBuilder<DB, Ctx, Action>;
}

/** The engine's side of an application filter: the indexes of the rows to keep. */
function appFilter<Ctx>(
  prefetch: ((p: { context: Ctx }) => unknown) | undefined,
  by: (p: {
    context: Ctx;
    entities: any[];
    prefetched: any;
  }) => any[] | Promise<any[]>,
) {
  return async (context: Ctx, entities: any[]) => {
    if (entities.length === 0) {
      // nothing to filter: a failing prefetch does not matter
      if (prefetch) {
        await Promise.resolve(prefetch({ context })).catch(() => {});
      }

      return [];
    }

    const prefetched = prefetch ? await prefetch({ context }) : undefined;
    const kept = await by({ context, entities, prefetched });
    const index = new Map(entities.map((e, i) => [e, i]));
    return kept.map((e) => index.get(e)).filter((i) => i !== undefined);
  };
}
