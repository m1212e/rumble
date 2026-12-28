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
    // rules and filters that ask the database need a connection as well
    const slot = await session.slot();
    let joined: Transaction | undefined;

    try {
      const result = await drizzle.transaction(async (tx: any) => {
        const client = tx.session?.client;
        if (!client?.query) {
          throw new RumbleError(
            "rumble: transactions need drizzle's node-postgres driver",
          );
        }

        const opened: Transaction = await session.join(client);
        joined = opened;
        tx.session.client = takingTurns(client, opened);
        return finishing(opened, () => fn(requestTools(opened.session(), tx)));
      });

      await joined?.committed();
      return result;
    } finally {
      slot.free();
    }
  };

  /**
   * Runs `fn` in a savepoint of Drizzle's transaction `tx`. The engine stays on
   * the same connection.
   */
  const nested = (
    session: Session,
    tx: any,
    fn: (tools: any) => Promise<unknown>,
  ) =>
    tx.transaction(async (inner: any) => {
      const calls = new Calls();
      try {
        return await fn(requestTools(calls.of(session), inner));
      } finally {
        await calls.end();
      }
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
      transaction: (fn: (tools: any) => Promise<unknown>) =>
        tx ? nested(session, tx, fn) : transaction(session, fn),
    };

    if (tx) {
      tools.tx = tx;
    }

    return tools;
  };

  return requestTools;
}

/**
 * Runs `fn`, and ends the engine's part in the transaction before Drizzle
 * commits it or rolls it back: a guarded write that still runs is waited for,
 * and none starts any more.
 */
async function finishing<T>(joined: Transaction, fn: () => Promise<T>) {
  let result: T;
  try {
    result = await fn();
  } catch (error) {
    await joined.close(false);
    throw error;
  }

  await joined.close(true);
  return result;
}

/**
 * The connection for the caller's own statements: they wait while a guarded
 * write runs, as they would be undone with it when it is refused.
 */
function takingTurns(client: any, joined: Transaction) {
  const query = async (...args: unknown[]) => {
    const quiet = await joined.quiet();
    try {
      return await client.query(...args);
    } finally {
      quiet.free();
    }
  };

  return new Proxy(client, {
    get(target, key) {
      if (key === "query") {
        return query;
      }

      const value = target[key];
      return typeof value === "function" ? value.bind(target) : value;
    },
  });
}

/**
 * The guarded calls made in a nested transaction. Its savepoint ends after the
 * last one, and there are none afterwards.
 */
class Calls {
  #running = new Set<Promise<unknown>>();
  #over = false;

  of(session: Session): Session {
    return new Proxy(session, {
      get: (target, key) => {
        const value = (target as any)[key];
        return typeof value === "function"
          ? (...args: unknown[]) => this.#call(() => value.apply(target, args))
          : value;
      },
    });
  }

  async #call(call: () => Promise<unknown>) {
    if (this.#over) {
      throw new RumbleError("rumble: the transaction is over");
    }

    const running = call();
    this.#running.add(running);
    try {
      return await running;
    } finally {
      this.#running.delete(running);
    }
  }

  async end() {
    this.#over = true;
    await Promise.allSettled(this.#running);
  }
}
