// The tools resolvers get. Reads and writes happen in Rust (`tools.rs` in
// rumble-wasm); this file names them per table and adds what needs Drizzle:
// transactions and conditions for your own queries.

import { sql } from "drizzle-orm";
import type { Session, Transaction } from "#wasm";
import { RumbleError } from "./error";
import type { RequestTools } from "./types/fields";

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
    findMany: (opts?: any) => session.findMany(table, opts),
    findFirst: (opts?: any) => session.findFirst(table, opts),
    findFirstOrThrow: (opts?: any) => session.findFirstOrThrow(table, opts),
    count: (opts?: any) => session.count(table, opts),
    update: (opts: any) => session.update(table, opts),
    updateOne: (opts: any) => session.updateOne(table, opts),
    updateOrThrow: (opts: any) => session.updateOrThrow(table, opts),
    insert: (values: any, opts?: any) => session.insert(table, values, opts),
    delete: (opts: any) => session.delete(table, opts),
    deleteOne: (opts: any) => session.deleteOne(table, opts),
    deleteOrThrow: (opts: any) => session.deleteOrThrow(table, opts),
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
   * Runs `fn` in a transaction of Drizzle that the engine joins.
   */
  const transaction = async (
    session: Session,
    fn: (tools: any) => Promise<unknown>,
  ) => {
    let joined: Transaction | undefined;
    const result = await drizzle.transaction(async (tx: any) => {
      const client = tx.session?.client;
      if (!client?.query) {
        throw new RumbleError(
          "rumble: transactions need drizzle's node-postgres driver",
        );
      }

      joined = (await session.join(client)) as Transaction;
      return fn(requestTools(joined.session(), tx));
    });

    await joined?.committed();
    return result;
  };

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
      transaction: (fn: (tools: any) => Promise<unknown>) =>
        tx
          ? // nested: a savepoint, the engine stays on the same connection
            tx.transaction((inner: any) => fn(requestTools(session, inner)))
          : transaction(session, fn),
    };

    if (tx) {
      tools.tx = tx;
    }

    return tools;
  };

  return requestTools;
}
