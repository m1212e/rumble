import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { until } from "./until";

// REST, MCP and webhooks answer with every field of a row, so nobody asked for
// the one the caller can't read: it is left out. GraphQL clients choose their
// fields and get an error.

const people = pg.pgTable("people", {
  id: pg.text().primaryKey(),
  name: pg.text().notNull(),
  email: pg.text().notNull(),
  phone: pg.text(),
});

const notes = pg.pgTable("notes", {
  id: pg.text().primaryKey(),
  title: pg.text().notNull(),
  ownerId: pg.text().notNull(),
});

const relations = defineRelations({ people, notes }, (r) => ({
  notes: {
    owner: r.one.people({
      from: r.notes.ownerId,
      to: r.people.id,
      optional: false,
    }),
  },
}));

const DDL = `
  create table people ("id" text primary key, "name" text not null, "email" text not null, "phone" text);
  create table notes ("id" text primary key, "title" text not null, "ownerId" text not null);
  insert into people values ('p1', 'Ada', 'ada@example.org', '1'), ('p2', 'Bob', 'bob@example.org', '2'),
                            ('gone', 'Eve', 'eve@example.org', '3');
  insert into notes values ('n1', 'one', 'p1'), ('n2', 'two', 'gone');
`;

const JSON_BODY = { "content-type": "application/json" };

type Delivery = { data?: unknown; errors?: unknown };

async function makeInstance() {
  const deliveries: Delivery[] = [];
  const db = await makeDBForTest(DDL, relations);
  const r = await rumble({
    db,
    context: () => ({ id: "p1" }),
    apiDocs: true,
    mcp: { mutations: true },
    rest: {
      webhooks: {
        allowAnyTarget: true,
        send: async (_url, body) => {
          deliveries.push(JSON.parse(body).payload);
        },
      },
    },
  });

  // everything of oneself, the name of others, and nothing of "gone"
  r.abilities.people
    .allow("read")
    .when({ where: { id: { ne: "gone" } }, columns: ["id", "name"] });
  r.abilities.people
    .allow("read")
    .when(({ context }) => ({ where: { id: context.id } }));
  r.abilities.notes.allow("read");

  const Person = r.implementObject({ table: "people" });
  r.implementObject({ table: "notes" });
  r.implementQuery({ table: "people" });
  r.implementQuery({ table: "notes" });

  r.queryField("nobody", {
    type: [Person],
    nullable: true,
    resolve: () => null,
  });
  r.queryField("eve", {
    type: Person,
    resolve: () => ({ id: "gone", name: "", email: "", phone: null }),
  });

  // one name for a query and a mutation
  r.queryField("title", { type: "String", resolve: () => "read" });
  r.mutationField("title", { type: "String", resolve: () => "written" });

  const rest = async (path: string, init?: RequestInit) => {
    const res = await r.handle(new Request(`http://localhost${path}`, init));
    return { status: res.status, body: await res.json() };
  };

  const graphql = async (query: string) =>
    (
      await rest("/graphql", {
        method: "POST",
        headers: JSON_BODY,
        body: JSON.stringify({ query }),
      })
    ).body;

  const mcp = async (method: string, params: object) =>
    (
      await rest("/mcp", {
        method: "POST",
        headers: {
          "content-type": "application/json",
          accept: "application/json, text/event-stream",
        },
        body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
      })
    ).body.result;

  return { rest, graphql, mcp, deliveries };
}

const PEOPLE = [
  { id: "p1", name: "Ada", email: "ada@example.org", phone: "1" },
  { id: "p2", name: "Bob", phone: null },
];

const ORDER = encodeURIComponent('{"id":"asc"}');

describe("what a caller can't read of a row", () => {
  test("is left out of REST answers", async () => {
    const { rest } = await makeInstance();
    expect(await rest(`/api/people?orderBy=${ORDER}`)).toEqual({
      status: 200,
      body: PEOPLE,
    });

    // the owner of the second note is hidden, and can't be null
    expect(await rest(`/api/notes?orderBy=${ORDER}`)).toEqual({
      status: 200,
      body: [
        { id: "n1", title: "one", ownerId: "p1", owner: { id: "p1" } },
        { id: "n2", title: "two", ownerId: "gone" },
      ],
    });
  });

  test("is left out of the answers of MCP tools", async () => {
    const { mcp } = await makeInstance();
    const result = await mcp("tools/call", {
      name: "people",
      arguments: { orderBy: { id: "asc" } },
    });

    expect(result.structuredContent.result).toEqual(PEOPLE);
    expect(result.isError).toBeFalsy();
  });

  test("is left out of webhook deliveries", async () => {
    const { rest, deliveries } = await makeInstance();
    const created = await rest("/api/webhook", {
      method: "POST",
      headers: JSON_BODY,
      body: JSON.stringify({
        subscription: "notes",
        url: "https://example.org/hook",
        variables: { orderBy: { id: "asc" } },
      }),
    });

    expect(created.status).toBe(200);
    await until(() => deliveries.length > 0);
    expect(deliveries[0]).toEqual({
      data: {
        notes: [
          { id: "n1", title: "one", ownerId: "p1", owner: { id: "p1" } },
          { id: "n2", title: "two", ownerId: "gone" },
        ],
      },
    });

    await rest(`/api/webhook/${created.body.id}`, { method: "DELETE" });
  });

  test("is an error where the client chose the field", async () => {
    const { graphql } = await makeInstance();
    const hidden = await graphql(`{ person(id: "p2") { name email } }`);
    expect(hidden.errors[0]).toMatchObject({
      path: ["person", "email"],
      extensions: { code: "FORBIDDEN" },
    });

    const owner = await graphql(`{ note(id: "n2") { title owner { id } } }`);
    expect(owner.errors).toHaveLength(1);
    expect(owner.errors[0]).toMatchObject({
      message: "Not allowed to read `owner` of this Note",
      path: ["note", "owner"],
      extensions: { code: "FORBIDDEN" },
    });
    expect(Object.keys(owner.errors[0].extensions)).toEqual(["code"]);
  });
});

describe("a field with rows of its own", () => {
  test("tells no list from an empty one", async () => {
    const { graphql } = await makeInstance();
    expect(await graphql("{ nobody { id } }")).toEqual({
      data: { nobody: null },
    });
  });

  test("says why there is no row", async () => {
    const { graphql, rest } = await makeInstance();
    const { errors } = await graphql("{ eve { id } }");
    expect(errors[0]).toMatchObject({
      message: "Not allowed to read this `people`",
      extensions: { code: "FORBIDDEN" },
    });

    expect((await rest("/api/eve")).status).toBe(403);
  });
});

describe("a query and a mutation of one name", () => {
  test("are one path with several methods", async () => {
    const { rest } = await makeInstance();
    const post = { method: "POST", headers: JSON_BODY };
    expect(await rest("/api/title")).toEqual({ status: 200, body: "read" });
    expect(await rest("/api/title", post)).toEqual({
      status: 200,
      body: "written",
    });
    expect((await rest("/api/title", { method: "PUT" })).status).toBe(405);

    const { body } = await rest("/api/openapi.json");
    const path = body.paths["/api/title"];
    expect(Object.keys(path).sort()).toEqual(["get", "post", "query"]);
    expect(path.post.operationId).toBe("titleMutation");
  });

  test("are two tools", async () => {
    const { mcp } = await makeInstance();
    const { tools } = await mcp("tools/list", {});
    const names = tools.map((tool: { name: string }) => tool.name);
    expect(names).toContain("title");
    expect(names).toContain("titleMutation");
    expect(new Set(names).size).toBe(names.length);

    const call = async (name: string) =>
      (await mcp("tools/call", { name, arguments: {} })).structuredContent
        .result;
    expect(await call("title")).toBe("read");
    expect(await call("titleMutation")).toBe("written");
  });
});
