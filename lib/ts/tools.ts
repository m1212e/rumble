// The tools resolvers get. Reads and writes happen in Rust (`tools.rs` in
// rumble-wasm); this file names them per table.

import { sql } from "drizzle-orm";
import type { PgTransactionConfig } from "drizzle-orm/pg-core";
import type { Session } from "#wasm";
import { refuseInside } from "./running";
import { nestedTransaction, transaction } from "./transaction";
import type { RequestTools } from "./types/guarded";

/**
 * Builds `requestTools(session)`: `guarded.<table>` and `transaction`.
 */
export function createRequestTools<DB, Action extends string>(
  drizzle: any,
  relations: Record<string, any>,
) {
  /**
   * Functions of their own, so `const { findMany } = guarded.posts` works.
   */
  const tableTools = (session: Session, table: string) => ({
    ...reads(session, table),
    ...writes(session, table),
  });

  const writes = (session: Session, table: string) => {
    const write =
      <Args extends unknown[], T>(call: (...args: Args) => Promise<T>) =>
      async (...args: Args) => {
        refuseInside(session, "guarded");
        return call(...args);
      };

    return {
      update: write((opts: any) => session.update(table, opts)),
      updateOne: write((opts: any) => session.updateOne(table, opts)),
      updateOrThrow: write((opts: any) => session.updateOrThrow(table, opts)),
      insert: write((values: any, opts?: any) =>
        session.insert(table, values, opts),
      ),
      delete: write((opts: any) => session.delete(table, opts)),
      deleteOne: write((opts: any) => session.deleteOne(table, opts)),
      deleteOrThrow: write((opts: any) => session.deleteOrThrow(table, opts)),
    };
  };

  const reads = (session: Session, table: string) => ({
    findMany: (opts?: any) => session.findMany(table, opts),
    findFirst: (opts?: any) => session.findFirst(table, opts),
    findFirstOrThrow: (opts?: any) => session.findFirstOrThrow(table, opts),
    count: (opts?: any) => session.count(table, opts),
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
   * `tx` is Drizzle's transaction when the session is in one.
   */
  const requestTools = (
    session: Session,
    tx?: any,
  ): RequestTools<DB, Action> => {
    const tools: any = {
      guarded: new Proxy({} as any, {
        get: (_, table) =>
          typeof table === "string" ? tableTools(session, table) : undefined,
      }),
      transaction: (
        fn: (tools: any) => Promise<unknown>,
        config?: PgTransactionConfig,
      ) =>
        tx
          ? nestedTransaction({ tx, session, requestTools, fn, config })
          : transaction({ drizzle, session, requestTools, fn, config }),
    };

    if (tx) {
      tools.tx = tx;
    }

    return tools;
  };

  return requestTools;
}
