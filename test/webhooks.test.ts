import { afterEach, describe, expect, test } from "bun:test";
import { randomBytes } from "node:crypto";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { Webhook } from "standardwebhooks";
import { rumble, type WebhookOptions } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { serve } from "./serve";
import { until } from "./until";

// Subscriptions delivered to webhooks, as far as JS has a part in it: the
// options, `fetch`, the lookup of names and the clock. The rest is tested in
// lib/crates/rumble/tests/engine_webhooks.rs.

const book = pg.pgTable("book", {
  id: pg.text().primaryKey(),
  title: pg.text().notNull(),
});

const DDL = `
  create table book ("id" text primary key, "title" text not null);
  insert into book values ('b1', 'The Dispossessed');
`;

const cleanups: (() => unknown)[] = [];
afterEach(async () => {
  // the last first: an engine tells its targets of the end while they still listen
  for (const cleanup of cleanups.splice(0).reverse()) {
    await cleanup();
  }
});

/** Books, subscribed to through webhooks with these options. */
async function makeInstance(webhooks: WebhookOptions) {
  const relations = defineRelations({ book }, () => ({}));
  const db = await makeDBForTest(DDL, relations);
  const r = await rumble({ db, rest: { webhooks } });
  r.abilities.book.allow("read");
  r.implementObject({ table: "book" });
  r.implementQuery({ table: "book" });
  cleanups.push(r.close);

  const call = async (method: string, path: string, body?: unknown) => {
    const url = `http://localhost/api/webhook${path}`;
    const headers = { "content-type": "application/json" };
    const response = await r.handle(
      new Request(url, { method, headers, body: JSON.stringify(body) }),
    );
    return { status: response.status, body: (await response.json()) as any };
  };

  const start = (url: string, more: object = {}) =>
    call("POST", "", { subscription: "books", url, ...more });

  const rename = async (title: string) => {
    await db.update(book).set({ title });
    r.changed("book");
  };

  return { r, call, start, rename };
}

type Hit = { path: string; body: string; headers: Record<string, string> };

/** A target that keeps what it gets. */
async function target(
  answer: (request: Request) => Response | Promise<Response> = () =>
    new Response(),
) {
  const hits: Hit[] = [];
  const server = await serve(async (request) => {
    hits.push({
      path: new URL(request.url).pathname,
      headers: Object.fromEntries(request.headers),
      body: await request.clone().text(),
    });
    return answer(request);
  });
  cleanups.push(() => server.stop());

  const messages = () => hits.map((hit) => JSON.parse(hit.body));
  return { url: `${server.url}/hook`, hits, messages };
}

const newSecret = () => `whsec_${randomBytes(32).toString("base64")}`;

describe("webhooks", () => {
  test("bring signed results until they are stopped", async () => {
    const { url, hits, messages } = await target();
    const { call, start, rename } = await makeInstance({
      allowAnyTarget: true,
    });

    const started = await start(url);
    expect(started.status).toBe(200);
    const { id, secret } = started.body;
    await until(() => hits.length === 1);
    await rename("Changed");
    await until(() => hits.length === 2);

    const result = (title: string) => ({
      kind: "subscription",
      action: "next",
      id,
      payload: { data: { books: [{ id: "b1", title }] } },
    });
    expect(messages()).toEqual([result("The Dispossessed"), result("Changed")]);

    expect(await call("DELETE", `/${id}`)).toEqual({
      status: 200,
      body: { id },
    });
    await until(() => hits.length === 3);
    expect(messages()[2]).toEqual({
      kind: "subscription",
      action: "complete",
      id,
    });

    const receiver = new Webhook(secret);
    for (const { body, headers } of hits) {
      expect(receiver.verify(body, headers)).toEqual(JSON.parse(body));
      expect(headers["subscription-protocol"]).toBe("callback/1.0");
    }

    expect((await call("DELETE", `/${id}`)).status).toBe(200);
  });

  test("go to public https addresses alone by default", async () => {
    const { start } = await makeInstance({});
    for (const [url, message] of [
      ["http://example.org", "`url` must be an https address"],
      ["https://localhost", "`url` must lead to a public address"],
      ["https://2130706433", "`url` must lead to a public address"],
      ["https://[::1]", "`url` must lead to a public address"],
    ]) {
      const { status, body } = await start(url!);
      expect([url, status, body.errors[0].message]).toEqual([
        url,
        400,
        message,
      ]);
    }

    const unknown = await start("https://nowhere.invalid");
    expect(unknown.status).toBe(400);
  });

  test("are tried again, also after a redirect", async () => {
    let status = 307;
    const { url, hits, messages } = await target(
      () => new Response(null, { status, headers: { location: "/internal" } }),
    );
    const { start } = await makeInstance({
      allowAnyTarget: true,
      retryWaitsSeconds: [0.1, 0],
    });

    await start(url);
    await until(() => hits.length === 4);
    expect(new Set(hits.map(({ path }) => path))).toEqual(new Set(["/hook"]));
    expect(messages().map(({ action }) => action)).toEqual([
      "next",
      "next",
      "next",
      "complete",
    ]);
    expect(messages()[3].errors[0].extensions.code).toBe("DELIVERY_FAILED");

    status = 410;
    await start(url);
    await until(() => hits.length === 5);
    await Bun.sleep(200);
    expect(hits).toHaveLength(5);
  });

  test("stop without waiting for a target that hangs", async () => {
    let release = () => {};
    const hanging = new Promise<void>((resolve) => {
      release = resolve;
    });
    const { url, hits } = await target(async () => {
      await hanging;
      return new Response();
    });
    const { call, start } = await makeInstance({ allowAnyTarget: true });
    const { id } = (await start(url)).body;
    await until(() => hits.length === 1);

    const late = Bun.sleep(2000).then(() => "late");
    const answer = await Promise.race([call("DELETE", `/${id}`), late]);
    release();
    expect(answer).toHaveProperty("status", 200);
  });

  test("end after their lifetime, and with the server", async () => {
    const { url, hits, messages } = await target();
    const code = (index: number) =>
      messages()[index].errors[0].extensions.code as string;

    const short = await makeInstance({
      allowAnyTarget: true,
      maxSubscriptionWebhookLifetimeSeconds: 0.3,
    });
    await short.start(url);
    await until(() => hits.length === 2);
    expect(code(1)).toBe("MAX_LIFETIME_REACHED");

    const { r, start } = await makeInstance({ allowAnyTarget: true });
    await start(url);
    await until(() => hits.length === 3);
    await r.close();
    expect(code(3)).toBe("SERVER_SHUTDOWN");
    expect((await start(url)).status).toBe(503);
  });

  test("limits how many run at once", async () => {
    const { url } = await target();
    const { call, start } = await makeInstance({
      allowAnyTarget: true,
      maxActive: 1,
    });

    const first = await start(url);
    expect(first.status).toBe(200);
    expect((await start(url)).status).toBe(429);

    await call("DELETE", `/${first.body.id}`);
    await Bun.sleep(200);
    expect((await start(url)).status).toBe(200);
  });

  test("ask the target first", async () => {
    const secret = newSecret();
    const { url, messages } = await target(async (request) => {
      const challenge = request.headers.get("webhook-challenge");
      const headers: Record<string, string> = {};
      if (challenge) {
        headers["webhook-challenge-response"] = new Webhook(
          secret,
        ).endpointVerificationResponse(challenge);
      }

      return new Response(null, { headers });
    });

    const { start } = await makeInstance({
      allowAnyTarget: true,
      verifyTargets: true,
    });
    expect((await start(url)).status).toBe(400);
    expect((await start(url, { secret: newSecret() })).status).toBe(400);
    expect((await start(url, { secret, verifier: "v" })).status).toBe(200);
    await until(() => messages().length === 3);
    expect(messages().map((m) => [m.action, m.verifier])).toEqual([
      ["check", undefined],
      ["check", "v"],
      ["next", "v"],
    ]);
  });

  test("go through `send`, with the exact text that is signed", async () => {
    const sent: [string, string, Record<string, string>][] = [];
    const answers = [
      () => {
        throw new Error("no line");
      },
      () => new Response(null, { status: 500 }),
      () => undefined,
    ];
    const { start } = await makeInstance({
      allowAnyTarget: true,
      retryWaitsSeconds: [0, 0],
      send: async (...message) => {
        sent.push(message);
        return answers[sent.length - 1]?.();
      },
    });

    const secret = newSecret();
    await start("https://hook.example/x", { secret });
    await until(() => sent.length === 3);
    await Bun.sleep(100);
    expect(sent).toHaveLength(3);

    const ids = sent.map(([url, body, headers]) => {
      expect(url).toBe("https://hook.example/x");
      new Webhook(secret).verify(body, headers);
      return headers["webhook-id"];
    });
    expect(new Set(ids).size).toBe(1);
  });
});
