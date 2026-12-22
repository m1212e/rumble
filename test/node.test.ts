// The Node adapter: what the fetch handler sees of a Node request, and how
// its response gets back.
import { afterEach, describe, expect, spyOn, test } from "bun:test";
import { request as nodeRequest, type RequestListener } from "node:http";
import { json } from "node:stream/consumers";
import { rumble } from "../lib/ts";
import { toNodeHandler } from "../lib/ts/node";
import { makeSeededDBInstanceForTest } from "./db/db";
import { listen, serve } from "./serve";

const stops: (() => void)[] = [];
afterEach(() => {
  for (const stop of stops.splice(0)) stop();
});
async function started<S extends { stop: () => void }>(server: Promise<S>) {
  const s = await server;
  stops.push(s.stop);
  return s;
}

async function until(check: () => boolean, ms = 3000) {
  const deadline = Date.now() + ms;
  while (!check()) {
    if (Date.now() > deadline) throw new Error("condition not met in time");
    await new Promise((r) => setTimeout(r, 5));
  }
}

describe("requests", () => {
  test("carry method, url, headers and body", async () => {
    const { url } = await started(
      serve(async (req) =>
        Response.json({
          method: req.method,
          url: req.url,
          header: req.headers.get("x-test"),
          body: await req.text(),
        }),
      ),
    );
    const res = await fetch(`${url}/a?b=c`, {
      method: "PUT",
      headers: { "x-test": "yes" },
      body: "hällo",
    });
    expect(await res.json()).toEqual({
      method: "PUT",
      url: `${url}/a?b=c`,
      header: "yes",
      body: "hällo",
    });
  });

  test("stream large bodies completely", async () => {
    const { url } = await started(
      serve(async (req) => {
        let size = 0;
        for await (const chunk of req.body as any) {
          size += chunk.byteLength;
          await new Promise((r) => setTimeout(r, 1));
        }
        return new Response(String(size));
      }),
    );
    const size = 3_000_000;
    const res = await fetch(url, { method: "POST", body: "x".repeat(size) });
    expect(await res.text()).toBe(String(size));
  });

  test("may be answered before the body was read", async () => {
    const { url } = await started(
      serve(async (req) => {
        await req.body?.cancel();
        return new Response("too large", { status: 413 });
      }),
    );
    const res = await fetch(url, { method: "POST", body: "x".repeat(3e6) });
    expect(res.status).toBe(413);
  });

  test("keep their path and body behind Express and its body parsers", async () => {
    const handler = toNodeHandler(async (req) =>
      Response.json({
        path: new URL(req.url).pathname,
        body: await req.json(),
      }),
    );
    const express: RequestListener = async (req, res) => {
      const body = await json(req);
      Object.assign(req, { originalUrl: req.url, url: "/", body });
      await handler(req, res);
    };
    const { url } = await started(listen(express));
    const res = await fetch(`${url}/graphql`, {
      method: "POST",
      body: '{"query":"{ a }"}',
    });
    expect(await res.json()).toEqual({
      path: "/graphql",
      body: { query: "{ a }" },
    });
  });

  test("with a malformed host get a 400", async () => {
    const { port } = await started(serve(async () => new Response("ok")));
    const status = await new Promise((resolve, reject) => {
      nodeRequest({ port, headers: { host: "a b" } }, (res) => {
        res.resume();
        resolve(res.statusCode);
      })
        .on("error", reject)
        .end();
    });
    expect(status).toBe(400);
  });
});

describe("responses", () => {
  test("without a body work", async () => {
    const { url } = await started(
      serve(async () => new Response(null, { status: 204 })),
    );
    expect((await fetch(url)).status).toBe(204);
  });

  test("are a 500 when the handler throws, and the server goes on", async () => {
    const log = spyOn(console, "error").mockImplementation(() => {});
    let fail = true;
    const { url } = await started(
      serve(async () => {
        if (fail) throw new Error("secret");
        return new Response("ok");
      }),
    );
    const res = await fetch(url);
    expect(res.status).toBe(500);
    expect(await res.text()).toBe("");
    expect(log).toHaveBeenCalledTimes(1);
    log.mockRestore();
    fail = false;
    expect(await (await fetch(url)).text()).toBe("ok");
  });
});

describe("r.handleNode", () => {
  async function setup() {
    const { db, data } = await makeSeededDBInstanceForTest();
    const r = await rumble({ db });
    r.abilityBuilder.comments.allow("read");
    r.implementObject({ table: "comments", refName: "Comment" });
    r.implementQuery({ table: "comments" });
    const { url } = await started(listen(r.handleNode));
    const post = (query: string, init: RequestInit = {}) =>
      fetch(`${url}/graphql`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ query }),
        ...init,
      });
    return { r, comment: data.comments[0]!, post };
  }

  test("answers queries", async () => {
    const { comment, post } = await setup();
    const res = await post(`{ comment(id: "${comment.id}") { text } }`);
    expect(await res.json()).toEqual({
      data: { comment: { text: comment.text } },
    });
  });

  test("streams subscriptions, and stops them when the client goes away", async () => {
    const { r, comment, post } = await setup();
    const abort = new AbortController();
    const res = await post(
      `subscription { comment(id: "${comment.id}") { text } }`,
      {
        signal: abort.signal,
        headers: {
          "content-type": "application/json",
          accept: "text/event-stream",
        },
      },
    );
    const reader = res.body!.getReader();
    const first = new TextDecoder().decode((await reader.read()).value);
    expect(first).toStartWith("event: next\n");
    expect(r.activeSubscriptions()).toBe(1);

    abort.abort();
    await until(() => r.activeSubscriptions() === 0);
  });
});
