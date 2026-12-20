import { describe, expect, mock, test } from "bun:test";
import {
  BasicTracerProvider,
  InMemorySpanExporter,
  SimpleSpanProcessor,
} from "@opentelemetry/sdk-trace-base";
import { rumble } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";

// Ported in spirit from telemetry.test.ts, tracing.test.ts and
// telemetryUniformity.test.ts: the engine reports spans, the TS package maps
// them to OpenTelemetry and log lines.

async function setup(extra: Partial<Parameters<typeof rumble>[0]> = {}) {
  const exporter = new InMemorySpanExporter();
  const provider = new BasicTracerProvider({
    spanProcessors: [new SimpleSpanProcessor(exporter)],
  });
  const logger = { info: mock(() => {}), error: mock(() => {}) };
  const { db, data } = await makeSeededDBInstanceForTest();
  const tracer = provider.getTracer("test");
  const r = await rumble({
    db,
    rest: true,
    ...extra,
    otel:
      "otel" in extra ? extra.otel && { tracer, ...extra.otel } : { tracer },
    logger: "logger" in extra ? extra.logger : { logger },
  });
  r.abilityBuilder.users.allow("read");
  r.abilityBuilder.posts.allow("read").when(() => "allow");
  r.abilityBuilder.posts
    .filter("read")
    .by(({ entities }) => entities.slice(0, 1));
  r.implementObject({ table: "users", refName: "User" });
  r.implementObject({ table: "posts", refName: "Post" });
  r.implementQuery({ table: "users" });
  r.implementQuery({ table: "posts" });
  const spans = () => exporter.getFinishedSpans();
  return { r, data, spans, logger };
}

const gql = (query: string, variables?: Record<string, unknown>) =>
  new Request("http://localhost/graphql", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ query, variables }),
  });

describe("telemetry", () => {
  test("operation, ability and filter spans with the GraphQL attributes", async () => {
    const { r, data, spans } = await setup();
    const id = data.users[0]!.id;
    await r.handle(
      gql("query Me($id: ID!) { user(id: $id) { posts { id } } }", { id }),
    );
    const byName = Object.fromEntries(spans().map((s) => [s.name, s]));
    expect(Object.keys(byName).sort()).toEqual([
      "SELECT",
      "graphql.execute",
      "rumble.abilities.prepare",
      "rumble.filters.apply",
    ]);
    // one statement for the whole selection, with the database conventions
    expect(byName.SELECT!.attributes).toMatchObject({
      "db.system.name": "postgresql",
      "db.operation.name": "SELECT",
    });
    expect(byName.SELECT!.attributes["db.query.text"]).toContain("posts");
    const op = byName["graphql.execute"]!;
    expect(op.attributes).toMatchObject({
      "graphql.operation.name": "Me",
      "graphql.operation.type": "query",
      "rumble.transport": "graphql",
      "graphql.variables.id": id,
    });
    expect(op.attributes["graphql.document"]).toContain("query Me");
    for (const child of spans().filter((s) => s !== op)) {
      expect(child.parentSpanContext?.spanId).toBe(op.spanContext().spanId);
      expect(child.spanContext().traceId).toBe(op.spanContext().traceId);
    }
    expect(
      spans()
        .filter((s) => s.name === "rumble.abilities.prepare")
        .map((s) => s.attributes["rumble.table"])
        .sort(),
    ).toEqual(["posts", "users"]);
    expect(
      byName["rumble.filters.apply"]!.attributes["rumble.filters.allowed"],
    ).toBe(1);
  });

  test("the same shape for every transport", async () => {
    const { r, data, spans } = await setup();
    const id = data.users[0]!.id;
    await r.execute({ query: `{ user(id: "${id}") { id } }` }, {});
    await r.handle(new Request(`http://localhost/api/user/${id}`));
    const ops = spans().filter((s) => s.name === "graphql.execute");
    expect(ops.map((s) => s.attributes["rumble.transport"])).toEqual([
      "direct",
      "rest",
    ]);
  });

  test("failures set the error status and log", async () => {
    const { r, spans, logger } = await setup();
    await r.execute({ query: `{ user(id: "nope") { id } }` }, {});
    const op = spans().find((s) => s.name === "graphql.execute")!;
    expect(op.status.code).toBe(2);
    expect(op.status.message).toBe("user not found");
    expect(logger.error).toHaveBeenCalledTimes(1);
    const [fields, message] = logger.error.mock.calls[0] as unknown as [
      Record<string, unknown>,
      string,
    ];
    expect(message).toBe("graphql execute failed");
    expect(fields).toMatchObject({
      error: "user not found",
      trace_id: op.spanContext().traceId,
    });
  });

  test("logs completed operations with variables, redacted on request", async () => {
    const redacting = await setup({
      otel: {
        includeVariables: ({ id: _id, ...rest }) => rest,
        includeDocument: false,
      },
    });
    const id = redacting.data.users[0]!.id;
    await redacting.r.execute(
      {
        query:
          "query ($id: ID!, $n: Int) { user(id: $id) { posts(limit: $n) { id } } }",
        variables: { id, n: 1 },
      },
      {},
    );
    const op = redacting.spans().find((s) => s.name === "graphql.execute")!;
    expect(op.attributes["graphql.variables.id"]).toBeUndefined();
    expect(op.attributes["graphql.variables.n"]).toBe(1);
    expect(op.attributes["graphql.document"]).toBeUndefined();
    // the logger keeps its own setting
    const [fields, message] = redacting.logger.info.mock.calls.at(
      -1,
    ) as unknown as [Record<string, any>, string];
    expect(message).toBe("graphql execute completed");
    expect(fields["graphql.variables"]).toEqual({ id, n: 1 });
    expect(typeof fields.durationMs).toBe("number");
  });

  test("subscriptions report one span per event", async () => {
    const { r, data, spans } = await setup();
    const sub = r.subscribe(
      {
        query: `subscription { user(id: "${data.users[0]!.id}") { id firstName } }`,
      },
      {},
    );
    await sub.next();
    await r.execute({ query: "{ users(limit: 1) { id } }" }, {});
    await sub.return!();
    // shared runs of equal query subscriptions report under a span of their own
    const op = spans().find(
      (s) =>
        s.name === "graphql.subscribe" &&
        s.attributes["rumble.transport"] !== "shared",
    )!;
    expect(op.attributes["graphql.operation.type"]).toBe("subscription");
    const events = spans().filter(
      (s) =>
        s.name === "graphql.subscribe.event" &&
        s.parentSpanContext?.spanId === op.spanContext().spanId,
    );
    expect(events.length).toBe(1);
    expect(events[0]!.attributes["rumble.subscription.event_index"]).toBe(0);
  });

  test("reported errors name their trace, and spans keep the real message", async () => {
    const seen: [string, { traceId?: string }][] = [];
    const { r, spans } = await setup({
      onError: (message, info) => seen.push([message, info]),
    });
    r.queryField("boom", {
      type: "String",
      resolve: () => {
        throw new Error("disk on fire");
      },
    });
    const res = await r.handle(gql("{ boom }"));
    // the client sees the masked message
    expect(((await res.json()) as any).errors[0].message).toBe(
      "Unexpected error.",
    );
    const op = spans().find((s) => s.name === "graphql.execute")!;
    expect(seen).toEqual([
      ["disk on fire", { traceId: op.spanContext().traceId }],
    ]);
    expect(op.status.message).toBe("disk on fire");
  });

  test("MCP requests report under a span of their own", async () => {
    const { r, data, spans } = await setup({ mcp: true });
    const res = await r.handle(
      new Request("http://localhost/mcp", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          jsonrpc: "2.0",
          id: 7,
          method: "tools/call",
          params: { name: "user", arguments: { id: data.users[0]!.id } },
        }),
      }),
    );
    expect(res.status).toBe(200);
    const call = spans().find((s) => s.name === "tools/call user")!;
    expect(call.attributes).toMatchObject({
      "mcp.method.name": "tools/call",
      "gen_ai.tool.name": "user",
      "jsonrpc.request.id": "7",
    });
    const op = spans().find((s) => s.name === "graphql.execute")!;
    expect(op.attributes["rumble.transport"]).toBe("mcp");
    expect(op.parentSpanContext?.spanId).toBe(call.spanContext().spanId);
  });

  test("nothing is reported without otel and logger", async () => {
    const { r } = await setup({ otel: undefined, logger: undefined });
    expect(
      (await r.execute({ query: "{ users(limit: 1) { id } }" }, {})).errors,
    ).toBeUndefined();
  });
});
