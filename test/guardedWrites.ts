// Helpers for tests of guarded writes: calls as any caller, what they came to
// and what other instances heard of them.

type Tools = Record<string, any>;

/**
 * Adds a mutation to `r` and returns `as(context, body)`: it calls the mutation
 * with this context, runs `body` with the tools of its resolver and resolves to
 * what `body` returned, or throws what it threw. Calls may overlap.
 */
export function callers<Context extends object>(r: any) {
  r.mutationField("run", {
    type: "Boolean",
    resolve: async (tools: Tools) => {
      await tools.context.run(tools);
      return true;
    },
  });

  return async <T>(
    context: Context,
    body: (tools: any) => Promise<T>,
  ): Promise<T> => {
    const { promise, resolve, reject } = Promise.withResolvers<T>();
    const run = (tools: Tools) => body(tools).then(resolve, reject);

    const [{ errors }] = await Promise.all([
      r.execute({ query: "mutation { run }" }, { ...context, run }),
      promise,
    ]);

    if (errors) {
      throw new Error(`the mutation failed: ${JSON.stringify(errors)}`);
    }

    return promise;
  };
}

/**
 * What a call came to: its value, or the code and the message of its error.
 */
export type Outcome<T> =
  { value: T } | { code: string | undefined; message: string };

export const outcomeOf = <T>(call: Promise<T>): Promise<Outcome<T>> =>
  call.then(
    (value) => ({ value }),
    (error: any) => ({ code: error?.code, message: String(error?.message) }),
  );

/**
 * A pubsub that keeps what `rumble` publishes. `announced()` returns the
 * changes since its last call, such as `tasks;update;["1","2"]`.
 */
export function listener() {
  let messages: string[] = [];
  return {
    pubsub: {
      publish: (message: string) => void messages.push(message),
      subscribe: () => {},
    },

    announced: () => {
      // a message starts with the instance it comes from
      const lines = messages.flatMap((message) =>
        message.slice(message.indexOf(":") + 1).split("\n"),
      );

      messages = [];
      return lines;
    },
  };
}

/**
 * `db` with a client that can't hold a connection, so rumble undoes refused
 * writes with writes of its own.
 */
export function withoutTransactions<DB extends { $client: any }>(db: DB): DB {
  const { $client } = db;
  const client = { query: (query: unknown) => $client.query(query) };
  return Object.create(db, { $client: { value: client } });
}
