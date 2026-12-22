// The tools resolvers get: reads and writes through the caller's abilities.

import { getColumns, is, SQL } from "drizzle-orm";
import type { Session, Transaction } from "#wasm";
import { toFilter } from "./abilities";
import { pgDriver } from "./driver";
import { drizzleSql } from "./drizzleSql";
import { RumbleError } from "./error";
import type { createFields } from "./filters";
import type { RequestTools } from "./types";

type Fields = ReturnType<typeof createFields>;

/** The function drizzle fills a missing `column` with on this write. */
function defaultFnOf(column: any, write: "insert" | "update") {
  if (write === "update") {
    return column.onUpdateFn;
  }

  // like drizzle: `$onUpdate` also fills inserts that have no other default
  return column.defaultFn ?? (column.default ? undefined : column.onUpdateFn);
}

/** What drizzle's `$defaultFn` and `$onUpdate` add to a write of `row`. */
function defaultsOf(table: any, write: "insert" | "update", row: any) {
  const out: Record<string, unknown> = {};
  for (const [name, column] of Object.entries<any>(getColumns(table))) {
    const make = defaultFnOf(column, write);
    if (!make || row?.[name] !== undefined) {
      continue;
    }

    out[name] = make();

    if (is(out[name], SQL)) {
      throw new RumbleError(
        `rumble: the default of "${name}" is SQL, which \`guarded\` can't write: return a value`,
      );
    }
  }

  return out;
}

/**
 * Builds `requestTools(session)`: `guarded.<table>` reads, writes and ability
 * conditions, and `transaction`.
 */
export function createRequestTools<DB, Action extends string>(
  drizzle: any,
  relations: Record<string, any>,
  fields: Fields,
) {
  const filterOf = (table: string, where: unknown) =>
    toFilter(fields, table, where)?.clone();

  /**
   * The filter of a write. `where` is required so a forgotten one can't
   * change every row; `Filter.always()` opts into that explicitly.
   */
  const whereOf = (table: string, write: string, opts: any) => {
    // null, or a function answering nothing, counts as missing too
    const filter = toFilter(fields, table, opts?.where);
    if (filter === undefined) {
      throw new RumbleError(
        `${write} on \`${table}\` needs \`where\` (\`where: Filter.always()\` for every row the caller may ${write})`,
        { code: "BAD_REQUEST" },
      );
    }

    return filter;
  };

  const tableTools = (session: Session, table: string) => {
    const find = async (opts: any = {}) =>
      JSON.parse(
        await session.find(
          table,
          filterOf(table, opts.where),
          opts.limit ?? undefined,
          opts.offset ?? undefined,
          opts.action ?? "read",
        ),
      );

    return {
      findMany: find,
      findFirst: async (opts: any = {}) =>
        (await find({ ...opts, limit: 1 }))[0],
      count: async (opts: any = {}) =>
        session.count(table, filterOf(table, opts.where)),
      update: async (opts: any) =>
        JSON.parse(
          await session.update(
            table,
            whereOf(table, "update", opts),
            JSON.stringify(opts.set),
            JSON.stringify(
              defaultsOf(relations[table].table, "update", opts.set),
            ),
            opts.action ?? "update",
          ),
        ),
      insert: async (values: any, opts: any = {}) => {
        const many = Array.isArray(values);
        const list: any[] = many ? values : [values];
        const { table: columns } = relations[table];
        const rows = JSON.parse(
          await session.insert(
            table,
            JSON.stringify(list),
            JSON.stringify(list.map((v) => defaultsOf(columns, "insert", v))),
            opts.action ?? "create",
          ),
        );

        return many ? rows : rows[0];
      },
      delete: async (opts: any) =>
        JSON.parse(
          await session.delete(
            table,
            whereOf(table, "delete", opts),
            opts.action ?? "delete",
          ),
        ),
    };
  };

  /** `tools` plus the `…OrThrow` variants of its reads and writes. */
  const withOrThrow = (table: string, tools: any) => {
    const notFound = (what: string) => {
      throw new RumbleError(`No matching \`${table}\` row to ${what}.`, {
        code: "NOT_FOUND",
      });
    };

    const nonEmpty = (what: string) => (rows: any[]) =>
      rows.length > 0 ? rows : notFound(what);

    return {
      ...tools,
      findFirstOrThrow: async (opts?: any) =>
        (await tools.findFirst(opts)) ?? notFound("read"),
      updateOrThrow: async (opts: any) =>
        nonEmpty("update")(await tools.update(opts)),
      deleteOrThrow: async (opts: any) =>
        nonEmpty("delete")(await tools.delete(opts)),
    };
  };

  const abilityTools = (session: Session, table: string) => ({
    filter: (action: string) => session.filter(table, action),
    sql: async (action: string) => {
      const { sql, params } = await session.abilitySql(table, action);

      return (t?: unknown) =>
        drizzleSql(sql, params, t ?? relations[table].table);
    },
  });

  /** Proxies `<table>` to `make(table)`. */
  const perTable = (make: (table: string) => unknown) =>
    new Proxy({} as any, {
      get: (_, table) => (typeof table === "string" ? make(table) : undefined),
    });

  const requestTools = (
    session: Session,
    drizzleTx?: any,
  ): RequestTools<DB, Action> => {
    const transaction = async (fn: (tools: any) => Promise<unknown>) => {
      if (drizzleTx) {
        // nested: a savepoint, the engine stays on the same connection
        return drizzleTx.transaction((inner: unknown) =>
          fn({ ...tools, tx: inner }),
        );
      }

      let tx: Transaction | undefined;
      const result = await drizzle.transaction(async (d: any) => {
        const client = d.session?.client;
        if (!client?.query) {
          throw new RumbleError(
            "rumble: transactions need drizzle's node-postgres driver",
          );
        }

        const joined: Transaction = await session.join(pgDriver(client));
        tx = joined;
        return fn(requestTools(joined.session(), d));
      });

      await tx?.committed();
      return result;
    };

    const tools: any = {
      guarded: perTable((table) => ({
        ...withOrThrow(table, tableTools(session, table)),
        ...abilityTools(session, table),
      })),
      transaction,
    };

    if (drizzleTx) {
      tools.tx = drizzleTx;
    }

    return tools;
  };

  return requestTools;
}
