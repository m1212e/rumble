// The transports' own plumbing: server-sent event streams ending and being
// aborted, and the in-process subscription iterator.
import { describe, expect, test } from "bun:test";
import { rumble } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";

/**
 * Resolves once `check` holds, failing after `ms`.
 */
async function until(check: () => boolean, ms = 3000) {
  const deadline = Date.now() + ms;
  while (!check()) {
    if (Date.now() > deadline) {
      throw new Error("condition not met in time");
    }

    await new Promise((r) => setTimeout(r, 5));
  }
}

async function setup() {
  const { db, data } = await makeSeededDBInstanceForTest();
  const me = data.users[0]!;
  const r = await rumble({
    db,
    context: (_request, { connectionParams, event }) => ({
      userId: me.id,
      token: connectionParams?.token as string | undefined,
      event,
    }),
  });

  r.abilities.comments.allow("read");
  r.implementObject({ table: "comments", refName: "Comment" });
  r.implementQuery({ table: "comments" });

  r.subscriptionField("countdown", {
    type: "Int",
    args: { from: "Int" },
    subscribe: async function* ({ args: { from } }) {
      for (let i = from; i > 0; i--) {
        yield i;
      }
    },
  });

  r.queryField("whoami", {
    type: "String",
    nullable: true,
    resolve: ({ context: ctx }) => ctx.token ?? null,
  });

  return { r, data, me };
}

const sseRequest = (query: string, init: RequestInit = {}) =>
  new Request("http://localhost/graphql", {
    method: "POST",
    headers: {
      "content-type": "application/json",
      accept: "text/event-stream",
    },
    body: JSON.stringify({ query }),
    ...init,
  });

describe("server-sent events", () => {
  test("the stream ends when the subscription does", async () => {
    const { r } = await setup();
    const res = await r.handle(
      sseRequest("subscription { countdown(from: 2) }"),
    );

    expect(res.status).toBe(200);

    // reads to the end: a stream left open would hang here
    const text = await res.text();
    const events = text
      .split("\n\n")
      .filter(Boolean)
      .map((e) => e.split("\n")[0]);

    expect(events).toEqual([
      ":", // opens the stream
      "event: next",
      "event: next",
      "event: complete",
    ]);
    expect(text).toContain(`data: {"data":{"countdown":2}}`);
    expect(text).toContain(`data: {"data":{"countdown":1}}`);
    expect(r.activeSubscriptions()).toBe(0);
  });

  test("aborting the request stops the subscription", async () => {
    const { r, data } = await setup();
    const abort = new AbortController();
    const res = await r.handle(
      sseRequest(
        `subscription { comment(id: "${data.comments[0]!.id}") { text } }`,
        { signal: abort.signal },
      ),
    );

    const reader = res.body!.getReader();
    await reader.read(); // the comment that opens the stream
    const first = new TextDecoder().decode((await reader.read()).value);
    expect(first).toStartWith("event: next\n");
    expect(r.activeSubscriptions()).toBe(1);

    abort.abort();
    await until(() => r.activeSubscriptions() === 0);
  });
});

describe("subscribe, in process", () => {
  test("is an async iterable: for await yields every result, break stops it", async () => {
    const { r, data, me } = await setup();
    const comment = data.comments[0]!;
    const sub = r.subscribe(
      { query: `subscription { comment(id: "${comment.id}") { text } }` },
      { userId: me.id } as any,
    );

    expect(sub[Symbol.asyncIterator]()).toBe(sub);

    const seen: unknown[] = [];
    for await (const result of sub) {
      seen.push(result);
      break;
    }

    expect(seen).toEqual([{ data: { comment: { text: comment.text } } }]);
    expect(r.activeSubscriptions()).toBe(0);
    expect(await sub.next()).toEqual({ value: undefined, done: true });
  });

  test("a finished subscription ends the iterator, and return() after that is harmless", async () => {
    const { r, me } = await setup();
    const sub = r.subscribe(
      {
        query: "subscription Count($n: Int!) { countdown(from: $n) }",
        variables: { n: 2 },
        operationName: "Count",
      },
      { userId: me.id } as any,
    );

    const values: number[] = [];
    for await (const result of sub) {
      values.push((result.data as any).countdown);
    }

    expect(values).toEqual([2, 1]);
    expect(await sub.return!()).toEqual({ value: undefined, done: true });
    expect(r.activeSubscriptions()).toBe(0);
  });

  test("a query yields its one result and ends", async () => {
    const { r, me } = await setup();
    const results: unknown[] = [];
    for await (const result of r.subscribe({ query: "{ whoami }" }, {
      userId: me.id,
      token: "t",
    } as any)) {
      results.push(result);
    }

    expect(results).toEqual([{ data: { whoami: "t" } }]);
  });
});
