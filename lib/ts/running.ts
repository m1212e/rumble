// The transactions that run, as far as the code called in them can tell.

import type { AsyncLocalStorage } from "node:async_hooks";
import type { Session } from "#wasm";
import { RumbleError } from "./error";

type Transaction = {
  /**
   * The one of the resolver that opened it, not the one inside.
   */
  session: Session;

  /**
   * What was announced in it.
   */
  announced: (() => void)[];
};

const storage = createStorage();

/**
 * In runtimes that have an `AsyncLocalStorage`.
 */
function createStorage(): AsyncLocalStorage<Transaction> | undefined {
  const Storage =
    (globalThis as any).AsyncLocalStorage ??
    (globalThis as any).process?.getBuiltinModule?.("node:async_hooks")
      ?.AsyncLocalStorage;

  return Storage && new Storage();
}

/**
 * Runs `transaction` for `session`. What `body` announces is announced again
 * after the commit: before, subscriptions read the old rows.
 */
export async function runTransaction<T>(
  session: Session,
  transaction: (inside: <R>(body: () => R) => R) => Promise<T>,
): Promise<T> {
  const own: Transaction = { session, announced: [] };
  const result = await transaction((body) =>
    storage ? storage.run(own, body) : body(),
  );

  for (const change of own.announced) {
    change();
  }

  return result;
}

/**
 * Announces a change made outside rumble.
 */
export function announce(change: () => void) {
  change();
  storage?.getStore()?.announced.push(change);
}

/**
 * Refuses a write or transaction of the resolver's own tools inside of its
 * `transaction`: each waits for a connection that the other holds.
 */
export function refuseInside(session: Session, call: string) {
  if (storage?.getStore()?.session === session) {
    throw new RumbleError(
      `rumble: \`${call}\` of the resolver can't run inside of its \`transaction\`. Use the one the callback gets, or call it after the transaction.`,
    );
  }
}
