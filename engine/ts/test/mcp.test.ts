import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../src";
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
  r.abilityBuilder.person.allow("read");
  r.abilityBuilder.note.allow("read");
  r.abilityBuilder.person.hideFromAI(["iban"]);
  if (hideNotes) r.abilityBuilder.note.hideFromAI();
  r.implementObject({ table: "person" });
  r.implementObject({ table: "note" });
  r.implementQuery({ table: "person" });
  r.implementQuery({ table: "note" });
  r.queryField("viaMcp", {
    type: "Boolean!",
    resolve: (_r, _a, ctx) => ctx.viaMcp,
  });
  return r;
}

const rpc = async (
  r: Awaited<ReturnType<typeof makeInstance>>,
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
