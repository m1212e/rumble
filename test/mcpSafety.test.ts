import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { type McpCall, RumbleError, rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

// What makes it safe to let an agent act for a person: hidden columns can't
// be probed, mutations are offered one by one and can ask for confirmation,
// sign-in with OAuth, and a log of every call.

const person = pg.pgTable("person", {
  id: pg.text().primaryKey(),
  name: pg.text().notNull(),
  iban: pg.text(),
});
const relations = defineRelations({ person }, () => ({}));
const DDL = `
  create table person ("id" text primary key, "name" text not null, "iban" text);
  insert into person values ('p1', 'Ada', 'DE01'), ('p2', 'Bob', 'DE02');
`;

async function makeInstance(oauth = false) {
  const db = await makeDBForTest(DDL, relations);
  const calls: [McpCall, unknown][] = [];
  const r = await rumble({
    db,
    mcp: oauth
      ? {
          oauth: {
            resource: "https://app.example.org/mcp",
            authorizationServers: ["https://auth.example.org"],
            scopesSupported: ["openid"],
            resourceName: "Example",
          },
        }
      : true,
    context: (req) => {
      const auth = req.headers.get("authorization");
      if (auth === "Bearer expired") {
        throw new RumbleError("token expired", { code: "UNAUTHENTICATED" });
      }
      return { user: auth?.slice(7) ?? "anonymous" };
    },
    onMcpCall: (call, ctx) => calls.push([call, ctx]),
  });
  r.abilityBuilder.person.allow("read");
  r.abilityBuilder.person.hideFromAI(["iban"]);
  r.implementObject({ table: "person" });
  r.implementQuery({ table: "person" });
  const renamed: string[] = [];
  r.mutationField("rename", {
    type: "Boolean",
    args: { id: "ID", name: "String" },
    mcp: "allow",
    resolve: ({ args }) => {
      renamed.push(args.name);
      return true;
    },
  });
  r.mutationField("sendLetter", {
    type: "Boolean",
    args: { id: "ID" },
    mcp: "confirm",
    resolve: ({ args }) => {
      renamed.push(`letter to ${args.id}`);
      return true;
    },
  });
  r.mutationField("wipe", { type: "Boolean", resolve: () => true });
  return { r, calls, renamed };
}

const call = async (
  r: Awaited<ReturnType<typeof makeInstance>>["r"],
  method: string,
  params: unknown,
  headers: Record<string, string> = {},
) => {
  const res = await r.handle(
    new Request("http://localhost/mcp", {
      method: "POST",
      headers: { "content-type": "application/json", ...headers },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
    }),
  );
  return { res, body: (await res.json()) as any };
};
const tool = (r: any, name: string, args: unknown, headers = {}) =>
  call(r, "tools/call", { name, arguments: args }, headers).then(
    ({ body }) => body.result,
  );

describe("mcp safety", () => {
  test("filtering or sorting by a hidden column is refused", async () => {
    const { r } = await makeInstance();
    const filtered = await tool(r, "people", {
      where: { iban: { eq: "DE01" } },
    });
    expect(filtered.isError).toBe(true);
    expect(filtered.content[0].text).toContain("hidden from AI");
    const sorted = await tool(r, "people", { orderBy: { iban: "asc" } });
    expect(sorted.isError).toBe(true);
    // the GraphQL endpoint, for people, still filters by it
    const res: any = await r.execute(
      { query: '{ people(where: { iban: { eq: "DE01" } }) { id } }' },
      { user: "x" },
    );
    expect(res.data.people).toEqual([{ id: "p1" }]);
  });

  test("mutations are tools only when opted in, confirmed ones need the preview's token", async () => {
    const { r, renamed, calls } = await makeInstance();
    const { body } = await call(r, "tools/list", {});
    const names = body.result.tools.map((t: any) => t.name);
    expect(names).toEqual(expect.arrayContaining(["rename", "sendLetter"]));
    expect(names).not.toContain("wipe");
    const letter = body.result.tools.find((t: any) => t.name === "sendLetter");
    expect(letter.inputSchema.properties.confirm.type).toBe("string");
    expect(letter.annotations.destructiveHint).toBe(true);

    expect(
      (await tool(r, "rename", { id: "p1", name: "Ada L." })).isError,
    ).toBe(false);
    const preview = await tool(r, "sendLetter", { id: "p1" });
    const token = preview.structuredContent.confirm;
    expect(preview.structuredContent).toEqual({
      preview: true,
      tool: "sendLetter",
      arguments: { id: "p1" },
      confirm: expect.any(String),
    });
    expect(renamed).toEqual(["Ada L."]);
    // a made-up confirmation, or the token for other arguments, does nothing
    expect(
      (await tool(r, "sendLetter", { id: "p1", confirm: true })).isError,
    ).toBe(true);
    expect(
      (await tool(r, "sendLetter", { id: "p2", confirm: token })).isError,
    ).toBe(true);
    expect(renamed).toEqual(["Ada L."]);
    const sent = await tool(r, "sendLetter", { id: "p1", confirm: token });
    expect(sent.structuredContent.result).toBe(true);
    expect(renamed).toEqual(["Ada L.", "letter to p1"]);
    // each token works once
    expect(
      (await tool(r, "sendLetter", { id: "p1", confirm: token })).isError,
    ).toBe(true);
    expect((await tool(r, "wipe", {})) ?? "unknown").toBe("unknown");

    // every call is in the log, with the caller's context
    expect(calls.map(([c]) => [c.tool, c.outcome])).toEqual([
      ["rename", "done"],
      ["sendLetter", "preview"],
      ["sendLetter", "failed"],
      ["sendLetter", "failed"],
      ["sendLetter", "done"],
      ["sendLetter", "failed"],
    ]);
    expect(calls[0]![1]).toEqual({ user: "anonymous" });
  });

  test('a mutation\'s mcp is "allow" or "confirm"', async () => {
    const r = await rumble({
      db: await makeDBForTest(DDL, relations),
      mcp: true,
    });
    expect(() =>
      r.mutationField("old", {
        type: "Boolean",
        mcp: true as never,
        resolve: () => true,
      }),
    ).toThrow('`mcp` of a field is "allow" or "confirm"');
  });

  test("failed calls are logged with their error", async () => {
    const { r, calls } = await makeInstance();
    await tool(r, "people", { where: { iban: { eq: "x" } } });
    expect(calls[0]![0].outcome).toBe("failed");
    expect(calls[0]![0].error).toContain("hidden from AI");
  });

  test("OAuth: metadata, and a challenge without a valid token", async () => {
    const { r } = await makeInstance(true);
    const meta = await r.handle(
      new Request("http://localhost/.well-known/oauth-protected-resource/mcp"),
    );
    expect(meta.status).toBe(200);
    expect(await meta.json()).toEqual({
      resource: "https://app.example.org/mcp",
      authorization_servers: ["https://auth.example.org"],
      bearer_methods_supported: ["header"],
      scopes_supported: ["openid"],
      resource_name: "Example",
    });
    const challenge =
      'Bearer resource_metadata="https://app.example.org/.well-known/oauth-protected-resource/mcp"';

    const anonymous = await call(r, "tools/list", {});
    expect(anonymous.res.status).toBe(401);
    expect(anonymous.res.headers.get("www-authenticate")).toBe(challenge);

    const expired = await call(
      r,
      "tools/call",
      { name: "people", arguments: {} },
      { authorization: "Bearer expired" },
    );
    expect(expired.res.status).toBe(401);
    expect(expired.res.headers.get("www-authenticate")).toBe(challenge);

    const signedIn = await call(
      r,
      "tools/call",
      { name: "people", arguments: {} },
      { authorization: "Bearer ada" },
    );
    expect(signedIn.res.status).toBe(200);
    expect(signedIn.body.result.structuredContent.result.length).toBe(2);
  });
});
