// abilityBuilder: the rules of who may do what, handed to the engine.

import { type EngineBuilder, GrantAnswer } from "#wasm";
import type { ColumnInfo } from "./catalog";
import { RumbleError } from "./error";
import { type createFields, Filter } from "./filters";
import type {
  AbilityAnswer,
  AbilityCondition,
  AppFilterBuilder,
  Columns,
  FieldsOf,
  RowOf,
  TableKeys,
} from "./types";

type Fields = ReturnType<typeof createFields>;

/** The per-table ability builders, `abilityBuilder.<table>`. */
export type AbilityBuilder<DB, Ctx, Action extends string> = {
  [T in TableKeys<DB>]: {
    allow(action: Action | readonly Action[]): {
      when(
        condition: AbilityCondition<FieldsOf<DB, T>, Ctx, RowOf<DB, T>>,
      ): void;
    };
    filter(
      action: Action | readonly Action[],
    ): AppFilterBuilder<Ctx, RowOf<DB, T>>;
    /** Hides these columns (or, without any, the whole table) from AI callers. */
    hideFromAI(columns?: readonly (keyof RowOf<DB, T> & string)[]): void;
  };
};

/**
 * A filter from what users pass as `where`: a filter, or a function of
 * the table's fields returning one. `undefined` for none.
 */
export function toFilter(
  fields: Fields,
  table: string,
  where: unknown,
): Filter | undefined {
  if (where === undefined || where === null) return undefined;
  if (where instanceof Filter) return where;
  if (typeof where === "function")
    return toFilter(fields, table, where(fields.of(table)));
  throw new RumbleError(
    `rumble: expected a filter for "${table}", got ${JSON.stringify(where)}`,
  );
}

/** Normalizes `{ id: false, email: true }` style column maps to the granted columns. */
function grantedColumns(
  all: string[],
  columns: Columns<any> | undefined,
): string[] | undefined {
  if (!columns) return undefined;
  if (Array.isArray(columns)) return columns as string[];
  const entries = Object.entries(columns).filter(([, v]) => v !== undefined);
  if (entries.some(([, v]) => v))
    return entries.filter(([, v]) => v).map(([k]) => k);
  if (entries.length === 0) return [];
  return all.filter((c) => (columns as Record<string, boolean>)[c] !== false);
}
export function createAbilityBuilder<DB, Ctx, Action extends string>(
  builder: EngineBuilder,
  columns: ColumnInfo,
  fields: Fields,
  ensureNotBuilt: (what: string) => void,
): AbilityBuilder<DB, Ctx, Action> {
  const grant = (table: string, result: AbilityAnswer<any>): GrantAnswer => {
    if (result === "allow") return GrantAnswer.allow();
    if (result === undefined || result === null) return GrantAnswer.deny();
    if (result instanceof Filter)
      return GrantAnswer.grant(result.clone(), undefined, undefined);
    const r = result as Exclude<typeof result, Filter | "allow">;
    return GrantAnswer.grant(
      toFilter(fields, table, r.where)?.clone(),
      grantedColumns(columns[table].columns, r.columns),
      r.limit ?? undefined,
    );
  };

  const tableBuilder = (table: string) => ({
    /**
     * Registers an application level filter: after a read, `by` gets the
     * returned rows and answers with the ones to keep. `prefetch` runs first
     * with the context only, e.g. to load permissions from another service.
     */
    filter(action: Action | readonly Action[]) {
      ensureNotBuilt("filter()");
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
    /**
     * Hides columns from AI callers on every row, whatever their rules
     * grant; without columns the whole table. MCP offers no tools or fields
     * for what is hidden.
     */
    hideFromAI(hidden?: readonly string[]) {
      ensureNotBuilt("hideFromAI()");
      builder.hideFromAI(table, hidden ? [...hidden] : undefined);
    },
    allow(action: Action | readonly Action[]) {
      ensureNotBuilt("allow()");
      const actions = (Array.isArray(action) ? action : [action]) as string[];
      const rule = builder.allow(table, actions);
      return {
        /**
         * Restricts the rule. Pass the condition (`{ where, columns, limit }`)
         * or a function of the request context and the table's fields that
         * returns one, a filter, `"allow"` or nothing (grants nothing).
         */
        when(condition: AbilityCondition<any, Ctx>) {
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
        if (typeof table !== "string" || table in builders)
          return builders[table as string];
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
      if (prefetch)
        await Promise.resolve(prefetch({ context })).catch(() => {});
      return [];
    }
    const prefetched = prefetch ? await prefetch({ context }) : undefined;
    const kept = await by({ context, entities, prefetched });
    const index = new Map(entities.map((e, i) => [e, i]));
    return kept.map((e) => index.get(e)).filter((i) => i !== undefined);
  };
}
