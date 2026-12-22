// The transports' own plumbing: server-sent event streams ending and being
// aborted, the in-process subscription iterator, and standard WebSockets.
import { describe, expect, test } from "bun:test";
import { rumble } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";

/** Resolves once `check` holds, failing after `ms`. */
async function until(check: () => boolean, ms = 3000) {
  const deadline = Date.now() + ms;
  while (!check()) {
    if (Date.now() > deadline) throw new Error("condition not met in time");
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
  r.abilityBuilder.comments.allow("read");
  r.implementObject({ table: "comments", refName: "Comment" });
  r.implementQuery({ table: "comments" });
  r.subscriptionField("countdown", {
    type: "Int",
    args: { from: "Int" },
    subscribe: async function* ({ args: { from } }) {
      for (let i = from; i > 0; i--) yield i;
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
    expect(events).toEqual(["event: next", "event: next", "event: complete"]);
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
    for await (const result of sub) values.push((result.data as any).countdown);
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
    } as any))
      results.push(result);
    expect(results).toEqual([{ data: { whoami: "t" } }]);
  });
});

describe("handleWebSocket", () => {
  /** A standard WebSocket: the server side as Deno or `ws` give it. */
  function standardSocket() {
    const listeners: Record<string, ((event: any) => void)[]> = {};
    const sent: any[] = [];
    const closed: [number?, string?][] = [];
    return {
      sent,
      closed,
      socket: {
        send: (data: string) => sent.push(JSON.parse(data)),
        close: (code?: number, reason?: string) => closed.push([code, reason]),
        addEventListener: (type: string, listener: (event: any) => void) => {
          listeners[type] ??= [];
          listeners[type].push(listener);
        },
      },
      emit: (type: string, event?: unknown) => {
        for (const l of listeners[type] ?? []) l(event);
      },
    };
  }

  test("wires message and close events, text and binary frames alike", async () => {
    const { r, data } = await setup();
    const ws = standardSocket();
    r.handleWebSocket(ws.socket as any);
    const encode = (m: unknown) => new TextEncoder().encode(JSON.stringify(m));

    // connection params reach the context
    ws.emit("message", {
      data: JSON.stringify({
        type: "connection_init",
        payload: { token: "abc" },
      }),
    });
    await until(() => ws.sent.length === 1);
    expect(ws.sent[0]).toEqual({ type: "connection_ack" });

    // a Uint8Array frame
    ws.emit("message", {
      data: encode({
        type: "subscribe",
        id: "q",
        payload: { query: "{ whoami }" },
      }),
    });
    await until(() => ws.sent.some((m) => m.type === "complete"));
    expect(ws.sent.slice(1)).toEqual([
      { type: "next", id: "q", payload: { data: { whoami: "abc" } } },
      { type: "complete", id: "q" },
    ]);

    // an ArrayBuffer frame
    const comment = data.comments[0]!;
    ws.emit("message", {
      data: encode({
        type: "subscribe",
        id: "s",
        payload: {
          query: `subscription { comment(id: "${comment.id}") { text } }`,
        },
      }).buffer,
    });
    await until(() => ws.sent.some((m) => m.id === "s"));
    expect(ws.sent.find((m) => m.id === "s")).toEqual({
      type: "next",
      id: "s",
      payload: { data: { comment: { text: comment.text } } },
    });
    expect(r.activeSubscriptions()).toBe(1);

    // the socket closing stops what runs on it
    ws.emit("close");
    await until(() => r.activeSubscriptions() === 0);
    expect(ws.closed).toEqual([]);
  });

  test("refuses a page of another site", async () => {
    const { r } = await setup();
    const ws = standardSocket();
    r.handleWebSocket(
      ws.socket as any,
      new Request("http://api/graphql", {
        headers: { origin: "https://evil.example", host: "api" },
      }),
    );
    expect(ws.closed).toEqual([[4403, "Forbidden"]]);
    // its events do nothing
    ws.emit("message", {
      data: JSON.stringify({ type: "connection_init" }),
    });
    ws.emit("close");
    await new Promise((r) => setTimeout(r, 20));
    expect(ws.sent).toEqual([]);
  });
});
