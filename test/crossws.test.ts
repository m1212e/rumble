// `r.websocketHooks` behind crossws, with a real WebSocket client.
// test/pack runs the same on plain Node.
import { afterAll, describe, expect, test } from "bun:test";
import { serve } from "crossws/server";
import { rumble, WEBSOCKET_PROTOCOL } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";

async function until(check: () => boolean, ms = 3000) {
  const deadline = Date.now() + ms;
  while (!check()) {
    if (Date.now() > deadline) {
      throw new Error("condition not met in time");
    }

    await new Promise((r) => setTimeout(r, 5));
  }
}

describe("websocketHooks", async () => {
  const { db, data } = await makeSeededDBInstanceForTest();
  const comment = data.comments[0]!;
  const r = await rumble({
    db,
    context: (request, { connectionParams }) => ({
      path: new URL(request.url).pathname,
      token: String(connectionParams?.token),
    }),
  });

  r.abilities.comments.allow("read");
  r.implementObject({ table: "comments", refName: "Comment" });
  r.implementQuery({ table: "comments" });

  r.queryField("caller", {
    type: "String",
    resolve: ({ context: { path, token } }) => `${path} ${token}`,
  });

  const server = serve({
    port: 0,
    hostname: "localhost",
    silent: true,
    fetch: r.handle,
    websocket: r.websocketHooks,
  });

  await server.ready();
  afterAll(() => server.close(true));

  /**
   * Connects and collects what the server sends.
   */
  function connect(options: { headers?: Record<string, string> } = {}) {
    const url = new URL("/graphql", server.url!.replace("http", "ws"));
    const socket = new WebSocket(url, {
      protocols: [WEBSOCKET_PROTOCOL],
      ...options,
    } as any);

    const messages: any[] = [];
    const closed: number[] = [];
    socket.onmessage = (e) => messages.push(JSON.parse(String(e.data)));
    socket.onclose = (e) => closed.push(e.code);

    const send = (message: unknown) => socket.send(JSON.stringify(message));
    return { socket, messages, closed, send };
  }

  async function connected(token: string) {
    const c = connect();
    await until(() => c.socket.readyState === WebSocket.OPEN);
    c.send({ type: "connection_init", payload: { token } });
    await until(() => c.messages.length === 1);
    return c;
  }

  test("agrees on the protocol, and keeps connections apart", async () => {
    const both = await Promise.all([connected("a"), connected("b")]);
    for (const c of both) {
      expect(c.socket.protocol).toBe(WEBSOCKET_PROTOCOL);
      c.send({ type: "subscribe", id: "1", payload: { query: "{ caller }" } });
    }

    await until(() => both.every((c) => c.messages.length === 3));

    expect(both.map((c) => c.messages[1].payload.data.caller)).toEqual([
      "/graphql a",
      "/graphql b",
    ]);

    for (const c of both) {
      c.socket.close();
    }
  });

  // Bun agrees by itself, other servers go by what the hook answers
  test.each([
    [WEBSOCKET_PROTOCOL, true],
    [`graphql-ws, ${WEBSOCKET_PROTOCOL}`, true],
    ["graphql-ws", false],
    [undefined, false],
  ])("the offer %p is taken: %p", async (offer, taken) => {
    const headers: Record<string, string> = offer
      ? { "sec-websocket-protocol": offer }
      : {};

    const request = new Request("http://localhost/graphql", { headers });
    expect(r.websocketHooks.upgrade(request)).toEqual(
      taken ? { protocol: WEBSOCKET_PROTOCOL } : undefined,
    );
  });

  test("reads binary frames too", async () => {
    const c = await connected("a");
    const message = {
      type: "subscribe",
      id: "1",
      payload: { query: "{ caller }" },
    };

    c.socket.send(new TextEncoder().encode(JSON.stringify(message)));
    await until(() => c.messages.length === 3);
    expect(c.messages[1].payload.data.caller).toBe("/graphql a");
    c.socket.close();
  });

  test("a subscription stops when its client goes away", async () => {
    const c = await connected("a");
    const query = `subscription { comment(id: "${comment.id}") { text } }`;
    c.send({ type: "subscribe", id: "1", payload: { query } });
    await until(() => c.messages.length === 2);
    expect(c.messages[1].payload.data.comment.text).toBe(comment.text!);
    expect(r.activeSubscriptions()).toBe(1);
    c.socket.close();
    await until(() => r.activeSubscriptions() === 0);
  });

  test("refuses pages of other sites", async () => {
    const c = connect({ headers: { origin: "https://evil.example" } });
    await until(() => c.closed.length === 1);
    expect(c.closed).toEqual([4403]);
    expect(c.messages).toEqual([]);
  });

  test("still serves HTTP", async () => {
    const res = await fetch(new URL("/graphql", server.url), {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: '{"query":"{ __typename }"}',
    });

    expect(await res.json()).toEqual({ data: { __typename: "Query" } });
  });
});
