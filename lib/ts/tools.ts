// The tools resolvers get: reads and writes through the caller's abilities.

import { getColumns, is, SQL, sql } from "drizzle-orm";
import type { Session, Setup, Transaction } from "#wasm";
import { RumbleError } from "./error";
import type { RequestTools } from "./types";

/**
 * The function drizzle fills a missing `column` with on this write.
 */
function defaultFnOf(column: any, write: "insert" | "update") {
  if (write === "update") {
    return column.onUpdateFn;
  }

  // like drizzle: `$onUpdate` also fills inserts that have no other default
  return column.defaultFn ?? (column.default ? undefined : column.onUpdateFn);
}

/**
 * What drizzle's `$defaultFn` and `$onUpdate` add to a write of `row`.
 */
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
  setup: Setup,
) {
  const tableTools = (session: Session, table: string) => {
    const find = async (opts: any = {}) =>
      JSON.parse(
        await session.find(
          table,
          setup.readFilter(table, opts.where),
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
        session.count(table, setup.readFilter(table, opts.where)),
      update: async (opts: any) =>
        JSON.parse(
          await session.update(
            table,
            setup.readFilter(table, opts?.where),
            JSON.stringify(opts?.set ?? {}),
            JSON.stringify(
              defaultsOf(relations[table].table, "update", opts?.set),
            ),
            opts?.action ?? "update",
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
            setup.readFilter(table, opts?.where),
            opts?.action ?? "delete",
          ),
        ),
    };
  };

  /**
   * `tools` plus the `…OrThrow` variants of its reads and writes.
   */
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
      const { strings, values } = await session.abilitySql(table, action);

      // `sql.param` keeps a list one value, which `sql` would spread
      return (t: unknown = relations[table].table) =>
        sql(
          strings as unknown as TemplateStringsArray,
          ...values.map((v) => (v === undefined ? t : sql.param(v))),
        );
    },
  });

  /**
   * Proxies `<table>` to `make(table)`.
   */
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

        const joined: Transaction = await session.join(client);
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
