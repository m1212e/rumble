import { describe, expect, test } from "bun:test";
import { drizzle } from "drizzle-orm/bun-sqlite";
import { rumble } from "../../../lib";
import { relations } from "../db/relations";
import * as schema from "../db/schema";

function instance(mcp?: { enabled?: boolean }) {
  const r = rumble({
    db: drizzle(":memory:", { relations }),
    schema,
    context: () => ({}),
    mcp,
  });
  r.object({ table: "users" });
  r.object({ table: "posts" });
  r.object({ table: "comments" });
  r.query({ table: "users" });
  return r;
}

function options(resource: string | undefined) {
  return {
    name: "test",
    version: "0.0.0",
    instructions: "A test app.",
    auth: {
      resource,
      resourceName: "Test",
      discoveryUrl:
        "https://auth.example.org/oidc/.well-known/openid-configuration",
      principalOf: ({ sub }: { sub: string }) => ({ userId: sub }),
    },
    graphqlContext: ({ request }: { request: Request }) => ({ request }),
    whoami: async (principal: { userId: string }) => principal,
    reportError: () => {},
  };
}

describe("createMcp feature flag", () => {
  test("throws while the flag is off", async () => {
    await expect(
      instance().createMcp(options("https://app.example.org/mcp")),
    ).rejects.toThrow("mcp: { enabled: true }");
    await expect(
      instance({ enabled: false }).createMcp(
        options("https://app.example.org/mcp"),
      ),
    ).rejects.toThrow("mcp: { enabled: true }");
  });

  test("creates the server once the flag is on", async () => {
    const mcp = await instance({ enabled: true }).createMcp(
      options("https://app.example.org/mcp"),
    );
    expect(mcp.enabled).toBe(true);
    expect(mcp.path).toBe("/mcp");
    expect(mcp.preflight().status).toBe(204);
    const unauthenticated = await mcp.handle(
      new Request("https://app.example.org/mcp", { method: "POST" }),
    );
    expect(unauthenticated.status).toBe(401);
  });

  test("stays off (404) without a resource URL", async () => {
    const mcp = await instance({ enabled: true }).createMcp(options(undefined));
    expect(mcp.enabled).toBe(false);
    const response = await mcp.handle(
      new Request("https://app.example.org/mcp", { method: "POST" }),
    );
    expect(response.status).toBe(404);
  });
});
