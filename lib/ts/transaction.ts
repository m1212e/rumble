// Runs a resolver's transactions: Drizzle opens them, and the engine joins.

import type { Session, Transaction } from "#wasm";
import { RumbleError } from "./error";
import { refuseInside, runTransaction } from "./running";

type Run = {
  /**
   * The session of the tools that the transaction was started with.
   */
  session: Session;

  /**
   * Makes the tools `fn` gets, for a session and Drizzle's transaction.
   */
  requestTools: (session: Session, tx: any) => unknown;

  fn: (tools: any) => Promise<unknown>;
};

/**
 * Runs `fn` in a transaction of Drizzle that the engine joins.
 */
export async function transaction({
  drizzle,
  session,
  requestTools,
  fn,
}: Run & { drizzle: any }) {
  refuseInside(session, "transaction");

  // rules and filters that ask the database need a connection as well
  const slot = await session.slot();
  let joined: Transaction | undefined;

  try {
    return await runTransaction(session, async (inside) => {
      const result = await drizzle.transaction(async (tx: any) => {
        const client = tx.session?.client;
        if (!client?.query) {
          throw new RumbleError(
            "rumble: transactions need drizzle's node-postgres driver",
          );
        }

        const opened: Transaction = await session.join(client);
        joined = opened;
        const tools = requestTools(opened.session(), tx);
        return finishing(opened, () => inside(() => fn(tools)));
      });

      await joined?.committed();
      return result;
    });
  } finally {
    slot.free();
  }
}

/**
 * Runs `fn` in a savepoint of Drizzle's transaction `tx`. The engine stays on
 * the same connection.
 */
export function nestedTransaction({
  tx,
  session,
  requestTools,
  fn,
}: Run & { tx: any }) {
  return tx.transaction(async (inner: any) => {
    const calls = new Calls();
    try {
      return await fn(requestTools(calls.of(session), inner));
    } finally {
      await calls.end();
    }
  });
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
