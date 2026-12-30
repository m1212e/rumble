import { heapStats } from "bun:jsc";
import { describe, expect, test } from "bun:test";
import { rumble } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";
import { openSocket } from "./openSocket";

const tick = (ms = 50) => new Promise((resolve) => setTimeout(resolve, ms));

async function setup(
  options: { maxSubscriptionLifetimeSeconds?: number } = {},
) {
  const { db, data } = await makeSeededDBInstanceForTest();
  const r = await rumble({ db, ...options });
  r.abilities.comments.allow("read");
  r.implementObject({ table: "comments", refName: "Comment" });
  r.implementQuery({ table: "comments" });

  let stopped = 0;
  r.subscriptionField("waiting", {
    type: "Int",
    // waits for an event that never comes, until the client stops
    subscribe: async function* ({ signal }) {
      try {
        yield 1;

        await new Promise((resolve) =>
          signal.addEventListener("abort", resolve),
        );
      } finally {
        stopped++;
      }
    },
  });

  return { r, data, stopped: () => stopped };
}

describe("subscriptions leave nothing behind", () => {
  test("stopped subscriptions are gone, on every transport", async () => {
    const { r, data } = await setup();
    const query = `subscription { comment(id: "${data.comments[0]!.id}") { text } }`;

    const direct = Array.from({ length: 20 }, () => r.subscribe({ query }, {}));
    await Promise.all(direct.map((s) => s.next()));

    const sse = await r.handle(
      new Request("http://localhost/graphql", {
        method: "POST",
        headers: {
          "content-type": "application/json",
          accept: "text/event-stream",
        },
        body: JSON.stringify({ query }),
      }),
    );

    const reader = sse.body!.getReader();
    await reader.read(); // the comment that opens the stream
    await reader.read();

    const sent: string[] = [];
    const ws = openSocket(r, {
      send: (d) => sent.push(d),
      close: () => {},
    });

    ws.message(JSON.stringify({ type: "connection_init" }));

    ws.message(
      JSON.stringify({ type: "subscribe", id: "1", payload: { query } }),
    );

    while (sent.length < 2) {
      await tick(10);
    }

    expect(r.activeSubscriptions()).toBe(22);
    await Promise.all(direct.map((s) => s.return!()));
    await reader.cancel();
    ws.close();
    await tick();
    expect(r.activeSubscriptions()).toBe(0);
  });

  test("a subscription field waiting forever stops with the client", async () => {
    const { r, stopped } = await setup();
    const sub = r.subscribe({ query: "subscription { waiting }" }, {});
    await sub.next();
    expect(r.activeSubscriptions()).toBe(1);
    await sub.return!();
    await tick();
    expect(stopped()).toBe(1);
    expect(r.activeSubscriptions()).toBe(0);
  });

  test("an iterator nobody reads any more is collected, and its subscription stops", async () => {
    const { r, data } = await setup();
    await (async () => {
      const sub = r.subscribe(
        {
          query: `subscription { comment(id: "${data.comments[0]!.id}") { text } }`,
        },
        {},
      );

      await sub.next();
    })();

    expect(r.activeSubscriptions()).toBe(1);

    for (let i = 0; i < 100 && r.activeSubscriptions() > 0; i++) {
      Bun.gc(true);
      await tick(20);
    }

    expect(r.activeSubscriptions()).toBe(0);
  });

  test("subscriptions end after the max lifetime, asking to resubscribe", async () => {
    const { r, data } = await setup({ maxSubscriptionLifetimeSeconds: 0.2 });
    const sub = r.subscribe(
      {
        query: `subscription { comment(id: "${data.comments[0]!.id}") { text } }`,
      },
      {},
    );

    const first = await sub.next();
    expect((first.value as any).errors).toBeUndefined();

    const last = await sub.next();
    expect((last.value as any).errors[0].extensions.code).toBe(
      "SUBSCRIPTION_EXPIRED",
    );

    expect((await sub.next()).done).toBe(true);
    await tick();
    expect(r.activeSubscriptions()).toBe(0);
  });
});

/**
 * How many functions are alive, once the garbage is gone.
 */
async function functions() {
  for (let i = 0; i < 3; i++) {
    Bun.gc(true);
    await tick(20);
  }

  return heapStats().objectTypeCounts.Function ?? 0;
}

// every read starts timers for its timeout. The callbacks of those that never
// fired stayed forever, about 3 KB for each request
test("queries that are done leave nothing behind", async () => {
  const { r } = await setup();
  const run = async (times: number) => {
    for (let i = 0; i < times; i++) {
      const { errors } = await r.execute(
        { query: "{ comments(limit: 1) { id } }" },
        {},
      );

      expect(errors).toBeUndefined();
    }
  };

  await run(50);
  const before = await functions();
  await run(300);
  expect((await functions()) - before).toBeLessThan(150);
});

// each held its peer, and with it the request, for as long as the process ran
test("a closed WebSocket is collected", async () => {
  const { r } = await setup();
  const peers = Array.from({ length: 50 }, () => {
    const peer = { send: () => {}, close: () => {} };
    openSocket(r, peer).close();
    return new WeakRef(peer);
  });

  const left = () => peers.filter((peer) => peer.deref()).length;

  for (let i = 0; i < 100 && left() > 5; i++) {
    Bun.gc(true);
    await tick(20);
  }

  // the collector may take one on the stack for a live one
  expect(left()).toBeLessThanOrEqual(5);
});
