import { describe, expect, test } from "bun:test";
import { defineRelations, eq } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

// The API as MCP tools for AI agents, and what is hidden from AI callers.

const person = pg.pgTable("person", {
  id: pg.text().primaryKey(),
  name: pg.text().notNull(),
  iban: pg.text(),
});

const note = pg.pgTable("note", {
  id: pg.text().primaryKey(),
  text: pg.text().notNull(),
  personId: pg.text().notNull(),
});

const relations = defineRelations({ person, note }, (r) => ({
  note: {
    person: r.one.person({
      from: r.note.personId,
      to: r.person.id,
      optional: false,
    }),
  },
  person: { notes: r.many.note({ from: r.person.id, to: r.note.personId }) },
}));

const DDL = `
  create table person ("id" text primary key, "name" text not null, "iban" text);
  create table note ("id" text primary key, "text" text not null, "personId" text not null);
  insert into person values ('p1', 'Ada', 'DE01'), ('p2', 'Bob', 'DE02');
  insert into note values ('n1', 'private', 'p1');
`;

async function makeInstance(hideNotes = false) {
  const db = await makeDBForTest(DDL, relations);
  const r = await rumble({
    db,
    mcp: { mutations: true, instructions: "People and their notes." },
    context: (req, { mcp }) => ({
      agent: req.headers.get("x-agent") === "1",
      viaMcp: mcp ?? false,
    }),
    // after `context`, so TypeScript knows the context type here
    isAI: (ctx) => ctx.agent,
  });

  r.abilities.person.allow("read");
  r.abilities.note.allow("read");
  r.abilities.person.hideFromAI(["iban"]);

  if (hideNotes) {
    r.abilities.note.hideFromAI();
  }

  r.implementObject({ table: "person" });
  r.implementObject({ table: "note" });
  r.implementQuery({ table: "person" });
  r.implementQuery({ table: "note" });

  r.queryField("viaMcp", {
    type: "Boolean",
    resolve: ({ context: ctx }) => ctx.viaMcp,
  });

  r.queryField("isAI", { type: "Boolean", resolve: ({ isAI }) => isAI });

  r.subscriptionField("watchIsAI", {
    type: "Boolean",
    subscribe: async function* ({ isAI }) {
      yield isAI;
    },
  });

  return Object.assign(r, { sqlDb: db });
}

/**
 * A 2026-07-28 request with its headers.
 */
const modern = (
  r: { handle: (request: Request) => Response | Promise<Response> },
  id: number,
  method: string,
  params: Record<string, unknown> = {},
  name?: string,
) =>
  r.handle(
    new Request("http://localhost/mcp", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        accept: "application/json, text/event-stream",
        "mcp-protocol-version": "2026-07-28",
        "mcp-method": method,
        ...(name ? { "mcp-name": name } : {}),
      },
      body: JSON.stringify({
        jsonrpc: "2.0",
        id,
        method,
        params: {
          ...params,
          _meta: { "io.modelcontextprotocol/protocolVersion": "2026-07-28" },
        },
      }),
    }),
  );

const rpc = async (
  r: { handle: (request: Request) => Response | Promise<Response> },
  body: unknown,
  headers: Record<string, string> = {},
) => {
  const res = await r.handle(
    new Request("http://localhost/mcp", {
      method: "POST",
      headers: { "content-type": "application/json", ...headers },
      body: JSON.stringify(body),
    }),
  );

  return {
    status: res.status,
    body: res.status === 202 ? null : await res.json(),
  };
};

describe("mcp", () => {
  test("keys are ID, foreign keys too", async () => {
    const sdl = (await makeInstance()).sdl();
    expect(sdl).toMatch(/type Note \{[^}]*id: ID!/);
    expect(sdl).toMatch(/type Note \{[^}]*personId: ID!/);
  });

  test("lists queries and mutations as tools", async () => {
    const r = await makeInstance();
    const init = await rpc(r, {
      jsonrpc: "2.0",
      id: 1,
      method: "initialize",
      params: {
        protocolVersion: "2025-11-25",
        capabilities: {},
        clientInfo: { name: "t", version: "1" },
      },
    });

    expect(init.body.result.protocolVersion).toBe("2025-11-25");
    expect(init.body.result.instructions).toBe("People and their notes.");

    const list = await rpc(r, { jsonrpc: "2.0", id: 2, method: "tools/list" });
    const names = list.body.result.tools.map((t: any) => t.name);
    expect(names).toEqual(
      expect.arrayContaining(["people", "person", "notes", "viaMcp"]),
    );
  });

  test("calls run through abilities and hide what is hidden from AI", async () => {
    const r = await makeInstance();
    const call = await rpc(r, {
      jsonrpc: "2.0",
      id: 3,
      method: "tools/call",
      params: { name: "person", arguments: { id: "p1" } },
    });

    const person = call.body.result.structuredContent.result;
    expect(person.name).toBe("Ada");
    expect(person.iban).toBeUndefined();

    expect(person.notes).toEqual([
      { id: "n1", text: "private", personId: "p1", person: { id: "p1" } },
    ]);

    const via = await rpc(r, {
      jsonrpc: "2.0",
      id: 4,
      method: "tools/call",
      params: { name: "viaMcp", arguments: {} },
    });

    expect(via.body.result.structuredContent.result).toBe(true);
  });

  test("resolvers see whether an AI agent is calling", async () => {
    const r = await makeInstance();
    const viaMcp = await rpc(r, {
      jsonrpc: "2.0",
      id: 20,
      method: "tools/call",
      params: { name: "isAI", arguments: {} },
    });

    expect(viaMcp.body.result.structuredContent.result).toBe(true);

    for (const agent of [true, false]) {
      const headers = { "x-agent": agent ? "1" : "0" };
      const request = (query: string, accept: string) =>
        r.handle(
          new Request("http://localhost/graphql", {
            method: "POST",
            headers: { ...headers, accept, "content-type": "application/json" },
            body: JSON.stringify({ query }),
          }),
        );

      const query = await request("{ isAI }", "application/json");
      expect(await query.json()).toEqual({ data: { isAI: agent } });

      const events = await request(
        "subscription { watchIsAI }",
        "text/event-stream",
      );

      expect(await events.text()).toContain(`{"watchIsAI":${agent}}`);
    }
  });

  test("rules, filters and count guards see whether an AI agent is calling", async () => {
    const r = await rumble({
      db: await makeDBForTest(DDL, relations),
      mcp: true,
      context: (req) => ({ agent: req.headers.get("x-agent") === "1" }),
      isAI: (ctx) => ctx.agent,
    });

    // agents read Ada only, and no notes
    r.abilities.person
      .allow("read")
      .when(({ fields, isAI }) =>
        isAI ? fields.id.eq("p1") : ("allow" as const),
      );
    r.abilities.note.allow("read");
    r.abilities.note
      .filter("read")
      .by(({ entities, isAI }) => (isAI ? [] : entities));

    r.implementObject({ table: "person" });
    r.implementObject({ table: "note" });
    r.implementQuery({ table: "person" });
    r.implementQuery({ table: "note" });
    r.implementCount({
      table: "person",
      isAllowed: ({ isAI }) => !isAI,
    });

    const post = async (agent: boolean, query: string) => {
      const response = await r.handle(
        new Request("http://localhost/graphql", {
          method: "POST",
          headers: {
            "content-type": "application/json",
            "x-agent": agent ? "1" : "0",
          },
          body: JSON.stringify({ query }),
        }),
      );

      return response.json();
    };

    const lists = "{ people(orderBy: { id: asc }) { id } notes { id } }";
    expect((await post(false, lists)).data).toEqual({
      people: [{ id: "p1" }, { id: "p2" }],
      notes: [{ id: "n1" }],
    });
    expect((await post(true, lists)).data).toEqual({
      people: [{ id: "p1" }],
      notes: [],
    });

    expect((await post(false, "{ peopleCount }")).data.peopleCount).toBe(2);
    expect((await post(true, "{ peopleCount }")).errors).toHaveLength(1);

    const viaMcp = await rpc(r, {
      jsonrpc: "2.0",
      id: 21,
      method: "tools/call",
      params: { name: "people", arguments: {} },
    });

    const people = viaMcp.body.result.structuredContent.result;
    expect(people.map((p: any) => p.id)).toEqual(["p1"]);
  });

  test("isAI hides columns on the GraphQL endpoint too", async () => {
    const r = await makeInstance();
    const query = async (agent: boolean) =>
      (
        await r.handle(
          new Request("http://localhost/graphql", {
            method: "POST",
            headers: {
              "content-type": "application/json",
              "x-agent": agent ? "1" : "0",
            },
            body: JSON.stringify({ query: `{ person(id: "p1") { iban } }` }),
          }),
        )
      ).json();

    expect((await query(false)).data.person.iban).toBe("DE01");
    expect((await query(true)).data.person.iban).toBeNull();
  });

  test("a caller counts as AI when isAI throws", async () => {
    const errors: string[] = [];
    const r = await rumble({
      db: await makeDBForTest(DDL, relations),
      onError: (message) => errors.push(message),
      isAI: () => {
        throw new Error("no agent header");
      },
    });

    r.abilities.person.allow("read");
    r.abilities.person.hideFromAI(["iban"]);
    r.implementObject({ table: "person" });
    r.implementQuery({ table: "person" });

    expect(
      await r.execute({ query: `{ person(id: "p1") { name iban } }` }, {}),
    ).toEqual({ data: { person: { name: "Ada", iban: null } } });
    expect(errors).toEqual(["no agent header"]);
  });

  test("a table hidden from AI has no tools and no fields", async () => {
    const r = await makeInstance(true);
    const list = await rpc(r, { jsonrpc: "2.0", id: 5, method: "tools/list" });
    const names: string[] = list.body.result.tools.map((t: any) => t.name);
    expect(names.some((n) => n.startsWith("note"))).toBe(false);

    const call = await rpc(r, {
      jsonrpc: "2.0",
      id: 6,
      method: "tools/call",
      params: { name: "person", arguments: { id: "p1" } },
    });

    expect(call.body.result.structuredContent.result.notes).toBeUndefined();
  });

  test("single rows are resources", async () => {
    const r = await makeInstance(true);
    const templates = await (
      await modern(r, 1, "resources/templates/list")
    ).json();

    expect(
      templates.result.resourceTemplates.map((t: any) => t.uriTemplate),
    ).toEqual(["rumble://person/{id}"]); // notes are hidden from AI

    const read = await (
      await modern(
        r,
        2,
        "resources/read",
        { uri: "rumble://person/p1" },
        "rumble://person/p1",
      )
    ).json();

    const row = JSON.parse(read.result.contents[0].text);
    expect(row.name).toBe("Ada");
    expect(row.iban).toBeUndefined(); // hidden from AI

    const missing = await (
      await modern(
        r,
        3,
        "resources/read",
        { uri: "rumble://person/nope" },
        "rumble://person/nope",
      )
    ).json();

    expect(missing.error.code).toBe(-32602);
  });

  test("subscriptions/listen streams updates of subscribed rows", async () => {
    const r = await makeInstance();
    const res = await modern(r, 9, "subscriptions/listen", {
      notifications: {
        resourceSubscriptions: ["rumble://person/p1", "rumble://nope/x"],
      },
    });

    expect(res.headers.get("content-type")).toContain("text/event-stream");

    const reader = res.body!.getReader();
    let buffer = "";
    const next = async (): Promise<any> => {
      while (!buffer.includes("\n\n")) {
        const { value, done } = await reader.read();
        if (done) {
          throw new Error("stream ended");
        }

        buffer += new TextDecoder().decode(value);
      }

      const [event, ...rest] = buffer.split("\n\n");
      buffer = rest.join("\n\n");
      if (event!.startsWith(":")) {
        return next();
      }

      return JSON.parse(event!.replace(/^data: /, ""));
    };

    const ack = await next();
    expect(ack.method).toBe("notifications/subscriptions/acknowledged");

    expect(ack.params.notifications).toEqual({
      resourceSubscriptions: ["rumble://person/p1"],
    });

    expect(ack.params._meta["io.modelcontextprotocol/subscriptionId"]).toBe(9);

    // a change of another row is no update; one of this row is
    await r.sqlDb
      .update(person)
      .set({ name: "Bobby" })
      .where(eq(person.id, "p2"));

    r.updated("person", ["p2"]);

    await r.sqlDb
      .update(person)
      .set({ name: "Ada L" })
      .where(eq(person.id, "p1"));

    r.updated("person", ["p1"]);

    const update = await next();
    expect(update).toEqual({
      jsonrpc: "2.0",
      method: "notifications/resources/updated",
      params: {
        uri: "rumble://person/p1",
        _meta: { "io.modelcontextprotocol/subscriptionId": 9 },
      },
    });

    await reader.cancel();

    for (let i = 0; i < 50 && r.activeSubscriptions() > 0; i++) {
      await new Promise((ok) => setTimeout(ok, 10));
    }

    expect(r.activeSubscriptions()).toBe(0);
  });

  test("the stateless protocol checks its headers", async () => {
    const r = await makeInstance();
    const body = {
      jsonrpc: "2.0",
      id: 7,
      method: "server/discover",
      params: {
        _meta: { "io.modelcontextprotocol/protocolVersion": "2026-07-28" },
      },
    };

    const ok = await rpc(r, body, {
      "mcp-protocol-version": "2026-07-28",
      "mcp-method": "server/discover",
    });

    expect(ok.status).toBe(200);
    expect(ok.body.result.supportedVersions).toContain("2026-07-28");

    const bad = await rpc(r, body, {
      "mcp-protocol-version": "2025-11-25",
      "mcp-method": "server/discover",
    });

    expect(bad.status).toBe(400);
    expect(bad.body.error.code).toBe(-32020);
  });
});

test("options set to undefined mean the default", async () => {
  const db = await makeDBForTest(DDL, relations);
  await rumble({
    db,
    mcp: { allowedOrigins: undefined, path: undefined },
    rest: { basePath: undefined, webhooks: { send: undefined } },
    limits: { maxDepth: undefined },
    cors: undefined,
  });
});

describe("mcp safety at the door", () => {
  const tools = (
    r: { handle(req: Request): Promise<Response> },
    origin?: string,
  ) =>
    r.handle(
      new Request("http://localhost/mcp", {
        method: "POST",
        headers: {
          "content-type": "application/json",
          ...(origin ? { origin } : {}),
        },
        body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/list" }),
      }),
    );

  const instance = async (options: {
    allowedOrigins?: string[];
    cors?: string[];
  }) => {
    const db = await makeDBForTest(DDL, relations);
    const r = await rumble({
      db,
      mcp: options.allowedOrigins
        ? { allowedOrigins: options.allowedOrigins }
        : true,
      cors: options.cors ? { origins: options.cors } : undefined,
    });

    r.abilities.person.allow("read");
    r.implementObject({ table: "person" });
    r.implementQuery({ table: "person" });
    return r;
  };

  test("browser origins only when listed, never by Host", async () => {
    const r = await instance({
      allowedOrigins: ["https://app.example"],
      cors: ["https://cors.example"],
    });

    // programs send no origin
    expect((await tools(r)).status).toBe(200);
    expect((await tools(r, "https://app.example")).status).toBe(200);
    // the CORS origins count too
    expect((await tools(r, "https://cors.example")).status).toBe(200);

    // DNS rebinding: the page's origin is the host it calls
    const rebound = await tools(r, "http://localhost");
    expect(rebound.status).toBe(403);
    expect((await rebound.json()).error.message).toBe("origin not allowed");
    expect((await tools(r, "https://evil.example")).status).toBe(403);
  });

  test("CORS `*` lets no site in", async () => {
    const r = await instance({ cors: ["*"] });
    expect((await tools(r, "https://evil.example")).status).toBe(403);
    expect((await tools(r)).status).toBe(200);
  });

  test("subscriptions/listen follows at most 100 resources", async () => {
    const r = await makeInstance();
    const listen = (n: number) =>
      modern(r, 1, "subscriptions/listen", {
        notifications: {
          resourceSubscriptions: Array.from(
            { length: n },
            (_, i) => `rumble://person/p${i}`,
          ),
        },
      });

    const tooMany = await listen(101);
    expect(tooMany.status).toBe(400);

    const body = await tooMany.json();
    expect(body.error.code).toBe(-32602);
    expect(body.error.message).toContain("at most 100");
    expect(r.activeSubscriptions()).toBe(0);

    // 100 are fine: acknowledged as a stream
    const ok = await listen(100);
    expect(ok.status).toBe(200);
    expect(ok.headers.get("content-type")).toContain("text/event-stream");
    await ok.body!.cancel();

    for (let i = 0; i < 50 && r.activeSubscriptions() > 0; i++) {
      await new Promise((done) => setTimeout(done, 20));
    }

    expect(r.activeSubscriptions()).toBe(0);
  });
});
