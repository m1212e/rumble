// What happens between the fetch or iterator API and the engine: clients that
// leave early, reads that overlap, and values JSON has no form for.

import { describe, expect, test } from "bun:test";
import { rumble } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";

const tick = (ms = 50) => new Promise((resolve) => setTimeout(resolve, ms));

/**
 * `ticks` yields 1, 2 and 3, then waits until the client stops.
 */
async function setup(context?: () => Promise<object>) {
  const { db } = await makeSeededDBInstanceForTest();
  const r = await rumble({ db, context });
  let stopped = 0;

  r.subscriptionField("ticks", {
    type: "Int",
    subscribe: async function* ({ signal }) {
      try {
        yield 1;
        yield 2;
        yield 3;

        await new Promise((resolve) =>
          signal.addEventListener("abort", resolve),
        );
      } finally {
        stopped++;
      }
    },
  });

  r.subscriptionField("same", {
    type: "BigInt",
    args: { n: "BigInt" },
    subscribe: async function* ({ args }) {
      yield args.n;
    },
  });

  r.queryField("same", {
    type: "BigInt",
    args: { n: "BigInt" },
    resolve: ({ args }) => args.n,
  });

  return { r, stopped: () => stopped };
}

const ticksOverHttp = (signal?: AbortSignal) =>
  new Request("http://localhost/graphql", {
    method: "POST",
    signal,
    headers: {
      "content-type": "application/json",
      accept: "text/event-stream",
    },
    body: JSON.stringify({ query: "subscription { ticks }" }),
  });

describe("a client of server-sent events that leaves", () => {
  test("before the answer is ready leaves no subscription", async () => {
    const left = new AbortController();
    const { r } = await setup(async () => {
      left.abort();
      return {};
    });

    const res = await r.handle(ticksOverHttp(left.signal));
    await tick();
    expect(r.activeSubscriptions()).toBe(0);

    // whoever still reads gets an end
    await res.text();
  });

  test("while it reads stops the subscription", async () => {
    const left = new AbortController();
    const { r, stopped } = await setup();
    const res = await r.handle(ticksOverHttp(left.signal));
    const reader = res.body!.getReader();
    await reader.read(); // the comment that opens the stream
    const { value } = await reader.read();
    expect(new TextDecoder().decode(value)).toContain('{"ticks":1}');
    expect(r.activeSubscriptions()).toBe(1);

    left.abort();
    await tick();
    expect(stopped()).toBe(1);
    expect(r.activeSubscriptions()).toBe(0);
  });

  test("by cancelling the body stops the subscription", async () => {
    const { r, stopped } = await setup();
    const res = await r.handle(ticksOverHttp());
    await res.body!.cancel();
    await tick();
    expect(stopped()).toBe(1);
    expect(r.activeSubscriptions()).toBe(0);
  });
});

describe("reads of a subscription that overlap", () => {
  test("get one response each, in order", async () => {
    const { r } = await setup();
    const sub = r.subscribe({ query: "subscription { ticks }" }, {});
    const reads = await Promise.all([sub.next(), sub.next(), sub.next()]);
    expect(reads.map((read) => read.value.data.ticks)).toEqual([1, 2, 3]);
    await sub.return!();
  });

  test("end when the subscription is stopped", async () => {
    const { r } = await setup();
    const sub = r.subscribe({ query: "subscription { ticks }" }, {});
    await Promise.all([sub.next(), sub.next(), sub.next()]);

    const waiting = [sub.next(), sub.next()];
    await sub.return!();
    const end = { value: undefined, done: true } as const;
    expect(await Promise.all(waiting)).toEqual([end, end]);
    expect(await sub.next()).toEqual(end);
  });
});

test("variables may hold bigints and dates", async () => {
  const { r } = await setup();
  const variables = { n: 9007199254740991n, unused: new Date(0) };

  const result = await r.execute(
    { query: "query ($n: BigInt!) { text: same(n: $n) }", variables },
    {},
  );
  expect(result.errors).toBeUndefined();
  expect(result.data.text).toBe(Number.MAX_SAFE_INTEGER);

  const sub = r.subscribe(
    { query: "subscription ($n: BigInt!) { same(n: $n) }", variables },
    {},
  );
  const { value } = await sub.next();
  expect(value.data.same).toBe(Number.MAX_SAFE_INTEGER);
});

describe("a BigInt argument", () => {
  const same = async (n: unknown) => {
    const { r } = await setup();
    let received: unknown;
    r.queryField("received", {
      type: "Boolean",
      args: { list: ["BigInt"] },
      resolve: ({ args }) => {
        received = args.list;
        return true;
      },
    });

    const { errors } = await r.execute(
      {
        query: "query ($n: BigInt!) { received(list: [$n]) }",
        variables: { n },
      },
      {},
    );

    return { received, error: errors?.[0]?.message };
  };

  test("reaches the resolver as a number, also when sent as text", async () => {
    for (const sent of [12, "12", 12n]) {
      expect(await same(sent)).toEqual({ received: [12], error: undefined });
    }

    const { received } = await same(String(Number.MIN_SAFE_INTEGER));
    expect(received).toEqual([Number.MIN_SAFE_INTEGER]);
  });

  test("is refused when it is no integer, or a number would round it", async () => {
    for (const [sent, error] of [
      ["hello", "Not a 64 bit integer: hello"],
      [1.5, "Not a 64 bit integer: 1.5"],
      [2n ** 53n, "Too large for this argument: 9007199254740992"],
      [String(2n ** 63n), "Not a 64 bit integer: 9223372036854775808"],
    ] as const) {
      expect(await same(sent)).toEqual({ received: undefined, error });
    }
  });
});

test("a request without a query is refused", async () => {
  const { r } = await setup();
  await expect(r.execute({} as any, {})).rejects.toThrow(
    "`query` must be a string",
  );
});
