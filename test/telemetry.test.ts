import { describe, expect, mock, test } from "bun:test";
import { AsyncLocalStorage } from "node:async_hooks";
import {
  type Context,
  context as otelContext,
  ROOT_CONTEXT,
  trace,
} from "@opentelemetry/api";
import {
  AlwaysOffSampler,
  BasicTracerProvider,
  InMemorySpanExporter,
  SimpleSpanProcessor,
} from "@opentelemetry/sdk-trace-base";
import { RumbleError, rumble } from "../lib/ts";
import { telemetryHooks } from "../lib/ts/telemetry";
import { makeSeededDBInstanceForTest } from "./db/db";
import { openSocket } from "./openSocket";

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
      nullable: true,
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

// ─── the hooks the engine calls, on their own ───────────────────────────────
// From the old attributeValue / resolveVariables / traceCorrelationFields /
// telemetryEnabled tests: the engine hands every span to these hooks.

function hookSetup() {
  const exporter = new InMemorySpanExporter();
  const provider = new BasicTracerProvider({
    spanProcessors: [new SimpleSpanProcessor(exporter)],
  });

  const tracer = provider.getTracer("test");
  const logger = { info: mock(() => {}), error: mock(() => {}) };
  const spans = () => exporter.getFinishedSpans();
  const logged = (level: "info" | "error" = "info") =>
    logger[level].mock.calls as unknown as [Record<string, any>, string][];

  return { tracer, logger, spans, logged };
}

describe("telemetry hooks", () => {
  test("none without an enabled sink", async () => {
    const { tracer, logger } = hookSetup();
    expect(await telemetryHooks(undefined, undefined)).toBeUndefined();

    expect(
      await telemetryHooks(
        { enabled: false, tracer },
        { enabled: false, logger },
      ),
    ).toBeUndefined();

    expect(await telemetryHooks({ tracer }, undefined)).toBeDefined();
    expect(await telemetryHooks(undefined, { logger })).toBeDefined();
  });

  test("what the engine attaches follows the sinks", async () => {
    const { tracer, logger } = hookSetup();
    const flags = async (...args: Parameters<typeof telemetryHooks>) => {
      const h = (await telemetryHooks(...args))!;
      return [h.includeDocument, h.includeVariables];
    };

    expect(await flags({ tracer }, undefined)).toEqual([true, true]);

    expect(
      await flags(
        { tracer, includeDocument: false, includeVariables: false },
        undefined,
      ),
    ).toEqual([false, false]);

    // the document only goes to spans, never to logs
    expect(await flags(undefined, { logger })).toEqual([false, true]);

    expect(await flags(undefined, { logger, includeVariables: false })).toEqual(
      [false, false],
    );

    // one sink wanting the variables is enough
    expect(
      await flags(
        { tracer, includeVariables: false },
        { logger, includeVariables: () => ({}) },
      ),
    ).toEqual([true, true]);

    expect(await flags({ enabled: false, tracer }, { logger })).toEqual([
      false,
      true,
    ]);
  });

  test("spans get one flat attribute per variable, logs one object", async () => {
    const { tracer, logger, spans, logged } = hookSetup();
    const h = (await telemetryHooks({ tracer }, { logger }))!;
    const id = h.start(null, "graphql.execute", {
      "graphql.operation.name": "Op",
      "graphql.document": "query Op { x }",
      "graphql.variables.id": "42",
      "graphql.variables.limit": 10,
    });

    h.end(id, null);

    expect(spans()[0]!.attributes).toEqual({
      "graphql.operation.name": "Op",
      "graphql.document": "query Op { x }",
      "graphql.variables.id": "42",
      "graphql.variables.limit": 10,
    });

    const [fields, message] = logged()[0]!;
    expect(message).toBe("graphql execute completed");

    // the document stays out of the log line
    expect(Object.keys(fields).sort()).toEqual([
      "durationMs",
      "graphql.operation.name",
      "graphql.variables",
      "span_id",
      "trace_flags",
      "trace_id",
    ]);

    expect(fields["graphql.variables"]).toEqual({ id: "42", limit: 10 });
    expect(fields.durationMs).toBeGreaterThanOrEqual(0);
    expect(Number.isFinite(fields.durationMs)).toBe(true);
  });

  test("no variables field without variables", async () => {
    const { logger, logged } = hookSetup();
    const h = (await telemetryHooks(undefined, { logger }))!;
    h.end(h.start(null, "graphql.execute", { "rumble.transport": "x" }), null);
    expect(logged()[0]![0]).not.toHaveProperty("graphql.variables");

    // and none when a redactor empties them
    const r = (await telemetryHooks(undefined, {
      logger,
      includeVariables: () => ({}),
    }))!;

    r.end(r.start(null, "graphql.execute", { "graphql.variables.a": 1 }), null);
    expect(logged()[1]![0]).not.toHaveProperty("graphql.variables");
  });

  test("a redactor may drop single variables or all of them", async () => {
    const { tracer, logger, spans, logged } = hookSetup();
    const h = (await telemetryHooks(
      { tracer, includeVariables: () => undefined },
      { logger, includeVariables: ({ password: _, ...rest }) => rest },
    ))!;

    h.end(
      h.start(null, "graphql.execute", {
        "graphql.variables.id": "42",
        "graphql.variables.password": "hunter2",
      }),
      null,
    );

    expect(spans()[0]!.attributes).toEqual({});
    expect(logged()[0]![0]["graphql.variables"]).toEqual({ id: "42" });
  });

  test("false drops the variables of one sink only", async () => {
    const { tracer, logger, spans, logged } = hookSetup();
    const h = (await telemetryHooks(
      { tracer, includeVariables: false },
      { logger },
    ))!;

    h.end(
      h.start(null, "graphql.execute", { "graphql.variables.id": 1 }),
      null,
    );

    expect(spans()[0]!.attributes).toEqual({});
    expect(logged()[0]![0]["graphql.variables"]).toEqual({ id: 1 });
  });

  test("each redactor gets a copy, so the real variables stay untouched", async () => {
    const { tracer, logger, spans, logged } = hookSetup();
    const seen: unknown[] = [];
    const h = (await telemetryHooks(
      {
        tracer,
        includeVariables: (received) => {
          seen.push({ ...received });
          received.id = 999;
          delete received.limit;
          return received;
        },
      },
      {
        logger,
        includeVariables: (received) => {
          seen.push({ ...received });
          return received;
        },
      },
    ))!;

    const attributes = {
      "graphql.variables.id": 1,
      "graphql.variables.limit": 5,
    };

    h.end(h.start(null, "graphql.execute", attributes), null);
    expect(spans()[0]!.attributes).toEqual({ "graphql.variables.id": 999 });

    // the logger's redactor and the log line see the original values
    expect(seen).toEqual([
      { id: 1, limit: 5 },
      { id: 1, limit: 5 },
    ]);

    expect(logged()[0]![0]["graphql.variables"]).toEqual({ id: 1, limit: 5 });

    expect(attributes).toEqual({
      "graphql.variables.id": 1,
      "graphql.variables.limit": 5,
    });
  });

  test("objects a redactor returns are JSON encoded for spans", async () => {
    const { tracer, spans } = hookSetup();
    const h = (await telemetryHooks(
      {
        tracer,
        includeVariables: () => ({
          where: { id: { eq: 1 } },
          tags: ["a", "b"],
          none: null,
        }),
      },
      undefined,
    ))!;

    h.end(h.start(null, "graphql.execute", { "graphql.variables.x": 1 }), null);

    expect(spans()[0]!.attributes).toEqual({
      "graphql.variables.where": '{"id":{"eq":1}}',
      "graphql.variables.tags": '["a","b"]',
    });
  });

  // BUG: spanAttributes (lib/ts/telemetry.ts) passes bigints through and
  // JSON.stringify throws on them, so the span loses them (the old
  // attributeValue rendered 10n as "10" and { id: 1n } as '{"id":"1"}').
  test.failing("bigints a redactor returns survive as strings", async () => {
    const { tracer, spans } = hookSetup();
    const h = (await telemetryHooks(
      {
        tracer,
        includeVariables: () => ({ big: 10n, nested: { id: 1n } }) as any,
      },
      undefined,
    ))!;

    h.end(h.start(null, "graphql.execute", { "graphql.variables.x": 1 }), null);

    expect(spans()[0]!.attributes).toEqual({
      "graphql.variables.big": "10",
      "graphql.variables.nested": '{"id":"1"}',
    });
  });

  // BUG: spanAttributes (lib/ts/telemetry.ts) JSON.stringifies objects
  // without a guard: a circular value a redactor returns throws in the
  // engine's start hook, and the operation's span is lost.
  test.failing("a circular value a redactor returns does not lose the span", async () => {
    const { tracer, spans } = hookSetup();
    const circular: any = { a: 1 };
    circular.self = circular;

    const h = (await telemetryHooks(
      { tracer, includeVariables: () => ({ circular }) },
      undefined,
    ))!;

    h.end(h.start(null, "graphql.execute", { "graphql.variables.x": 1 }), null);
    expect(spans().length).toBe(1);

    expect(typeof spans()[0]!.attributes["graphql.variables.circular"]).toBe(
      "string",
    );
  });

  test("attributes set later reach the span and the log line", async () => {
    const { tracer, logger, spans, logged } = hookSetup();
    const h = (await telemetryHooks({ tracer }, { logger }))!;
    const id = h.start(null, "graphql.execute", { "rumble.transport": "rest" });
    h.set(id, { "graphql.operation.type": "query" });
    h.end(id, null);

    expect(spans()[0]!.attributes).toEqual({
      "rumble.transport": "rest",
      "graphql.operation.type": "query",
    });

    expect(logged()[0]![0]).toMatchObject({
      "rumble.transport": "rest",
      "graphql.operation.type": "query",
    });
  });

  test("children join their parent's trace, unknown parents start one", async () => {
    const { tracer, spans } = hookSetup();
    const h = (await telemetryHooks({ tracer }, undefined))!;
    const op = h.start(null, "graphql.execute", {});
    const child = h.start(op, "rumble.abilities.prepare", {});
    const orphan = h.start(12345, "orphan", {});
    for (const id of [child, orphan, op]) {
      h.end(id, null);
    }

    const [c, o, p] = spans();
    expect(c!.parentSpanContext?.spanId).toBe(p!.spanContext().spanId);
    expect(c!.spanContext().traceId).toBe(p!.spanContext().traceId);
    expect(o!.parentSpanContext).toBeUndefined();
    expect(o!.spanContext().traceId).not.toBe(p!.spanContext().traceId);
    // span ids handed to the engine are unique
    expect(new Set([op, child, orphan]).size).toBe(3);
  });

  test("a failure records the exception and the error status once", async () => {
    const { tracer, logger, spans, logged } = hookSetup();
    const h = (await telemetryHooks({ tracer }, { logger }))!;
    const id = h.start(null, "graphql.execute", {});
    h.end(id, "boom");
    // ending twice (or an unknown span) does nothing
    h.end(id, "again");
    h.end(999, "unknown");
    h.set(999, { a: 1 });

    const span = spans()[0]!;
    expect(spans().length).toBe(1);
    expect(span.status).toEqual({ code: 2, message: "boom" });

    expect(span.events.map((e) => [e.name, e.attributes])).toEqual([
      [
        "exception",
        { "exception.type": "GraphQLError", "exception.message": "boom" },
      ],
    ]);

    expect(logged("error").length).toBe(1);
    expect(logged("error")[0]![1]).toBe("graphql execute failed");
    expect(logged("error")[0]![0].error).toBe("boom");
    expect(logged().length).toBe(0);
  });

  test("a successful span keeps the unset status and no events", async () => {
    const { tracer, spans } = hookSetup();
    const h = (await telemetryHooks({ tracer }, undefined))!;
    h.end(h.start(null, "graphql.execute", {}), null);
    expect(spans()[0]!.status).toEqual({ code: 0 });
    expect(spans()[0]!.events).toEqual([]);
  });

  test("only whole operations are logged, subscriptions as such", async () => {
    const { logger, logged } = hookSetup();
    const h = (await telemetryHooks(undefined, { logger }))!;
    for (const name of [
      "rumble.abilities.prepare",
      "graphql.subscribe.event",
      "SELECT",
    ]) {
      h.end(h.start(null, name, {}), null);
    }

    expect(logged().length).toBe(0);
    h.end(h.start(null, "graphql.subscribe", {}), null);
    h.end(h.start(null, "graphql.subscribe", {}), "gone");
    expect(logged()[0]![1]).toBe("graphql subscription completed");
    expect(logged("error")[0]![1]).toBe("graphql subscription failed");
  });

  test("log lines name the trace in W3C format", async () => {
    const { tracer, logger, spans, logged } = hookSetup();
    const h = (await telemetryHooks({ tracer }, { logger }))!;
    const id = h.start(null, "graphql.execute", {});
    const traceId = h.traceId(id);
    h.end(id, null);

    const sc = spans()[0]!.spanContext();
    expect(traceId).toBe(sc.traceId);
    expect(traceId).toMatch(/^[0-9a-f]{32}$/);
    expect(traceId).not.toBe("0".repeat(32));

    const fields = logged()[0]![0];
    expect(fields.trace_id).toBe(sc.traceId);
    expect(fields.span_id).toBe(sc.spanId);
    expect(fields.span_id).toMatch(/^[0-9a-f]{16}$/);
    // the raw flags (the old code formatted them as "01")
    expect(fields.trace_flags).toBe(1);
    // an ended span has no trace any more
    expect(h.traceId(id)).toBeUndefined();
  });

  test("unsampled spans say so in the trace flags", async () => {
    const logger = { info: mock(() => {}), error: mock(() => {}) };
    const tracer = new BasicTracerProvider({
      sampler: new AlwaysOffSampler(),
    }).getTracer("test");

    const h = (await telemetryHooks({ tracer }, { logger }))!;
    h.end(h.start(null, "graphql.execute", {}), null);

    const fields = (logger.info.mock.calls[0] as any)[0];
    expect(fields.trace_flags).toBe(0);
    expect(fields.trace_id).toMatch(/^[0-9a-f]{32}$/);
  });

  test("injectTraceId: false, or no tracing, leaves the trace out", async () => {
    const { tracer, logger, logged } = hookSetup();
    const off = (await telemetryHooks(
      { tracer },
      { logger, injectTraceId: false },
    ))!;

    off.end(off.start(null, "graphql.execute", {}), null);

    const logOnly = (await telemetryHooks(undefined, { logger }))!;
    const id = logOnly.start(null, "graphql.execute", {});
    expect(logOnly.traceId(id)).toBeUndefined();
    logOnly.end(id, null);

    for (const [fields] of logged()) {
      expect(fields).not.toHaveProperty("trace_id");
      expect(fields).not.toHaveProperty("span_id");
      expect(fields).not.toHaveProperty("trace_flags");
    }

    expect(logged().length).toBe(2);
  });

  test("without a tracer the global provider's rumble tracer is used", async () => {
    const { tracer: _, spans } = hookSetup();
    const exporter = new InMemorySpanExporter();
    const provider = new BasicTracerProvider({
      spanProcessors: [new SimpleSpanProcessor(exporter)],
    });

    trace.setGlobalTracerProvider(provider);

    try {
      const h = (await telemetryHooks({}, undefined))!;
      h.end(h.start(null, "graphql.execute", {}), null);

      const [span] = exporter.getFinishedSpans();
      expect(span!.name).toBe("graphql.execute");
      expect(span!.instrumentationScope.name).toBe("rumble");
      expect(spans()).toEqual([]);
    } finally {
      trace.disable();
    }
  });

  // BUG: logOperation (lib/ts/telemetry.ts) injects the ids of a span
  // context that is not valid: with tracing on but no SDK registered, every
  // log line gets the all-zero trace id. The old traceCorrelationFields
  // left them out ("returns nothing for an invalid span context").
  test.failing("no trace ids from an invalid span context", async () => {
    const logger = { info: mock(() => {}), error: mock(() => {}) };
    // no tracer and no global provider: the API's no-op tracer
    const h = (await telemetryHooks({}, { logger }))!;
    h.end(h.start(null, "graphql.execute", {}), null);

    const fields = (logger.info.mock.calls[0] as any)[0];
    expect(fields).not.toHaveProperty("trace_id");
  });
});

/**
 * The otel API only tracks the active span with a context manager; the
 * node SDK ships one, this is the same on AsyncLocalStorage.
 */
class AsyncLocalStorageContextManager {
  private storage = new AsyncLocalStorage<Context>();
  active(): Context {
    return this.storage.getStore() ?? ROOT_CONTEXT;
  }

  with<A extends unknown[], F extends (...args: A) => ReturnType<F>>(
    context: Context,
    fn: F,
    thisArg?: ThisParameterType<F>,
    ...args: A
  ): ReturnType<F> {
    return this.storage.run(context, () => fn.call(thisArg as any, ...args));
  }

  bind<T>(_context: Context, target: T): T {
    return target;
  }

  enable() {
    return this;
  }

  disable() {
    this.storage.disable();
    return this;
  }
}

// ─── through the engine ─────────────────────────────────────────────────────
// From the old telemetryUniformity and tracing tests: what an operation
// reports, whichever way it came in.

const usersQuery = "query U($limit: Int) { users(limit: $limit) { id } }";

async function engineSetup(extra: Partial<Parameters<typeof rumble>[0]> = {}) {
  const { tracer, logger, spans, logged } = hookSetup();
  const { db, data } = await makeSeededDBInstanceForTest();
  const r = await rumble({
    db,
    rest: true,
    mcp: true,
    otel: { tracer },
    logger: { logger },
    ...extra,
  });

  r.abilityBuilder.users.allow("read");
  r.implementObject({ table: "users", refName: "User" });
  r.implementQuery({ table: "users" });

  r.queryField("echo", {
    type: "String",
    nullable: true,
    args: {
      tags: { type: ["String"], nullable: true },
      obj: { type: "JSON", nullable: true },
      n: { type: "Int", nullable: true },
    },
    resolve: () => "ok",
  });

  const ops = () => spans().filter((s) => s.name === "graphql.execute");
  return { r, data, spans, ops, logger, logged };
}

/** Runs the users query once over each transport, each on its own instance. */
async function overEveryTransport() {
  const run = async (
    send: (r: Awaited<ReturnType<typeof engineSetup>>["r"]) => Promise<void>,
  ) => {
    const s = await engineSetup();
    await send(s.r);
    return s;
  };

  return {
    graphql: await run(async (r) => {
      const res = await r.handle(gql(usersQuery, { limit: 1 }));
      expect(res.status).toBe(200);
    }),
    rest: await run(async (r) => {
      const res = await r.handle(
        new Request("http://localhost/api/users?limit=1"),
      );

      expect(res.status).toBe(200);
    }),
    direct: await run(async (r) => {
      const res = await r.execute(
        { query: usersQuery, variables: { limit: 1 } },
        {},
      );

      expect(res.errors).toBeUndefined();
    }),
    mcp: await run(async (r) => {
      const res = await r.handle(
        new Request("http://localhost/mcp", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({
            jsonrpc: "2.0",
            id: 1,
            method: "tools/call",
            params: { name: "users", arguments: { limit: 1 } },
          }),
        }),
      );

      expect(res.status).toBe(200);
    }),
    websocket: await run(async (r) => {
      const sent: any[] = [];
      const conn = openSocket(r, {
        send: (d) => sent.push(JSON.parse(d)),
        close: () => {},
      });

      conn.message(JSON.stringify({ type: "connection_init" }));

      conn.message(
        JSON.stringify({
          type: "subscribe",
          id: "1",
          payload: { query: usersQuery, variables: { limit: 1 } },
        }),
      );

      const deadline = Date.now() + 3000;
      while (
        !sent.some((m) => m.type === "complete") &&
        Date.now() < deadline
      ) {
        await new Promise((r) => setTimeout(r, 10));
      }

      expect(sent.map((m) => m.type)).toEqual([
        "connection_ack",
        "next",
        "complete",
      ]);

      conn.close();
    }),
  };
}

describe("telemetry is uniform across transports", async () => {
  const runs = Object.entries(await overEveryTransport());

  test("every transport reports exactly one graphql.execute span, ended without error", () => {
    for (const [, run] of runs) {
      expect(run.ops().length).toBe(1);
      expect(run.ops()[0]!.ended).toBe(true);
      expect(run.ops()[0]!.status).toEqual({ code: 0 });
      expect(run.ops()[0]!.events).toEqual([]);
    }
  });

  test("each operation span names its transport, type and variables", () => {
    for (const [transport, run] of runs) {
      expect(run.ops()[0]!.attributes).toMatchObject({
        "rumble.transport": transport,
        "graphql.operation.type": "query",
        "graphql.variables.limit": 1,
      });

      expect(run.ops()[0]!.attributes["graphql.document"]).toContain(
        "users(limit: $limit)",
      );
    }
  });

  test("the operation spans carry the same attribute keys everywhere", () => {
    const keys = runs.map(([, run]) =>
      Object.keys(run.ops()[0]!.attributes)
        // REST and MCP send anonymous operations, see the next test
        .filter((k) => k !== "graphql.operation.name")
        .sort(),
    );

    for (const k of keys) {
      expect(k).toEqual([
        "graphql.document",
        "graphql.operation.type",
        "graphql.variables.limit",
        "rumble.transport",
      ]);
    }
  });

  // BUG: the REST and MCP transports run anonymous operations (the
  // documents rumble builds for them have no name), so their spans and log
  // lines lack graphql.operation.name, while lib/crates/rumble/src/telemetry.rs
  // promises the same attributes for every transport (the old suite asserted
  // identical keys for GraphQL, REST and WebSocket).
  test.failing("REST and MCP operations carry an operation name", () => {
    for (const [, run] of runs) {
      expect(run.ops()[0]!.attributes["graphql.operation.name"]).toBeString();
    }
  });

  test("the ability and statement spans are reported for every transport", () => {
    for (const [, run] of runs) {
      const op = run.ops()[0]!;
      const prepare = run
        .spans()
        .filter((s) => s.name === "rumble.abilities.prepare");

      expect(prepare.map((s) => s.attributes)).toEqual([
        {
          "rumble.table": "users",
          "rumble.action": "read",
          "rumble.abilities.total": 1,
          "rumble.abilities.dynamic": 0,
          "rumble.abilities.static": 1,
          "rumble.abilities.status": "granted",
        },
      ]);

      const select = run.spans().filter((s) => s.name === "SELECT");
      expect(select.length).toBe(1);

      for (const child of [...prepare, ...select]) {
        expect(child.parentSpanContext?.spanId).toBe(op.spanContext().spanId);
        expect(child.spanContext().traceId).toBe(op.spanContext().traceId);
      }
    }
  });

  test("the completion log carries the same fields everywhere, trace correlated", () => {
    for (const [transport, run] of runs) {
      const lines = run.logged();
      expect(lines.length).toBe(1);

      const [fields, message] = lines[0]!;
      expect(message).toBe("graphql execute completed");

      expect(
        Object.keys(fields)
          .filter((k) => k !== "graphql.operation.name")
          .sort(),
      ).toEqual([
        "durationMs",
        "graphql.operation.type",
        "graphql.variables",
        "rumble.transport",
        "span_id",
        "trace_flags",
        "trace_id",
      ]);

      expect(fields["rumble.transport"]).toBe(transport);
      expect(fields["graphql.variables"]).toEqual({ limit: 1 });

      const sc = run.ops()[0]!.spanContext();
      expect(fields.trace_id).toBe(sc.traceId);
      expect(fields.span_id).toBe(sc.spanId);
      expect(run.logger.error).not.toHaveBeenCalled();
    }
  });
});

describe("telemetry through the engine", () => {
  test("named, picked and anonymous operations", async () => {
    const { r, ops } = await engineSetup();
    await r.execute(
      {
        query:
          "query A { users(limit: 1) { id } } query B { users(limit: 1) { id } }",
        operationName: "B",
      },
      {},
    );

    await r.execute({ query: "{ users(limit: 1) { id } }" }, {});
    await r.execute({ query: "mutation M { nope }" }, {});

    const [picked, anonymous, mutation] = ops();
    expect(picked!.attributes["graphql.operation.name"]).toBe("B");
    // no "anonymous" placeholder any more: the attribute is left out
    expect(anonymous!.attributes).not.toHaveProperty("graphql.operation.name");
    expect(anonymous!.attributes["graphql.operation.type"]).toBe("query");
    expect(mutation!.attributes["graphql.operation.type"]).toBe("mutation");
    expect(mutation!.attributes["graphql.operation.name"]).toBe("M");
  });

  test("complex variables are JSON encoded, one attribute each", async () => {
    const { r, ops, logged } = await engineSetup();
    await r.execute(
      {
        query:
          "query E($tags: [String!], $obj: JSON, $n: Int) { echo(tags: $tags, obj: $obj, n: $n) }",
        variables: { tags: ["a", "b"], obj: { where: { id: 1 } }, n: 2 },
      },
      {},
    );

    expect(ops()[0]!.attributes).toMatchObject({
      "graphql.variables.n": 2,
      "graphql.variables.obj": '{"where":{"id":1}}',
      // the old code kept homogeneous arrays as arrays
      "graphql.variables.tags": '["a","b"]',
    });

    expect(logged()[0]![0]["graphql.variables"]).toMatchObject({ n: 2 });
  });

  // BUG: the wasm bridge (lib/crates/rumble-wasm/src/tracing_js.rs, Attrs::put)
  // flattens nested variables to JSON text before lib/ts/telemetry.ts hands
  // them to `includeVariables` and the logger: a redactor can't drop
  // `input.password`, and log lines hold strings instead of the objects
  // (the old variableLogField logged the variables as they came).
  test.failing("redactors and logs see nested variables as objects", async () => {
    const seen: unknown[] = [];
    const log = hookSetup();
    const { r } = await engineSetup({
      logger: {
        logger: log.logger,
        includeVariables: (v) => {
          seen.push(v);
          return v;
        },
      },
    });

    await r.execute(
      {
        query: "query E($obj: JSON) { echo(obj: $obj) }",
        variables: { obj: { password: "x" } },
      },
      {},
    );

    expect(seen).toEqual([{ obj: { password: "x" } }]);

    expect(log.logged()[0]![0]["graphql.variables"]).toEqual({
      obj: { password: "x" },
    });
  });

  test("includeDocument and includeVariables off keep the identifying attributes", async () => {
    const { tracer, spans } = hookSetup();
    const { r, logged } = await engineSetup({
      otel: { tracer, includeDocument: false, includeVariables: false },
    });

    await r.execute({ query: usersQuery, variables: { limit: 1 } }, {});

    const op = spans().find((s) => s.name === "graphql.execute")!;
    expect(op.attributes).toEqual({
      "graphql.operation.name": "U",
      "graphql.operation.type": "query",
      "rumble.transport": "direct",
    });

    // the logger keeps its own setting
    expect(logged()[0]![0]["graphql.variables"]).toEqual({ limit: 1 });
  });

  test("with the logger alone: no trace ids, no document, variables kept", async () => {
    const { r, logged } = await engineSetup({ otel: undefined });
    await r.execute({ query: usersQuery, variables: { limit: 1 } }, {});

    const [fields, message] = logged()[0]!;
    expect(message).toBe("graphql execute completed");

    expect(Object.keys(fields).sort()).toEqual([
      "durationMs",
      "graphql.operation.name",
      "graphql.operation.type",
      "graphql.variables",
      "rumble.transport",
    ]);
  });

  test("both sinks off for variables: the engine leaves them out", async () => {
    const { tracer, logger, spans, logged } = hookSetup();
    const { r } = await engineSetup({
      otel: { tracer, includeVariables: false },
      logger: { logger, includeVariables: false },
    });

    await r.execute({ query: usersQuery, variables: { limit: 1 } }, {});

    const op = spans().find((s) => s.name === "graphql.execute")!;
    expect(
      Object.keys(op.attributes).filter((k) => k.startsWith("graphql.var")),
    ).toEqual([]);

    expect(logged().length).toBe(1);
    expect(logged()[0]![0]).not.toHaveProperty("graphql.variables");
  });

  test("a REST failure is reported once, with the real status", async () => {
    const { r, ops, logger, logged } = await engineSetup();
    const missing = "00000000-0000-0000-0000-000000000000";
    const res = await r.handle(
      new Request(`http://localhost/api/user/${missing}`),
    );

    expect(res.status).toBe(404);
    expect(res.headers.get("content-type")).toContain("application/json");

    expect(((await res.json()) as any).errors[0].message).toBe(
      "user not found",
    );

    expect(ops().length).toBe(1);
    expect(ops()[0]!.status).toEqual({ code: 2, message: "user not found" });
    expect(logger.error).toHaveBeenCalledTimes(1);

    expect(logged("error")[0]![0]).toMatchObject({
      "rumble.transport": "rest",
      "graphql.variables": { id: missing },
      error: "user not found",
    });

    expect(logged()).toEqual([]);
  });

  test("a REST request refused before execution keeps its 4xx and reports nothing", async () => {
    const { r, spans, logger } = await engineSetup();
    const res = await r.handle(
      new Request("http://localhost/api/users?limit=many"),
    );

    expect(res.status).toBe(400);

    expect(await res.json()).toEqual({
      errors: [{ message: "argument `limit`: not an integer" }],
    });

    expect(spans()).toEqual([]);
    expect(logger.error).not.toHaveBeenCalled();
    expect(logger.info).not.toHaveBeenCalled();
  });

  test("invalid documents fail the operation span with the validation message", async () => {
    const { r, ops, logged } = await engineSetup();
    await r.execute({ query: "{ nope }" }, {});

    expect(ops()[0]!.status).toEqual({
      code: 2,
      message: 'Unknown field "nope" on type "Query".',
    });

    expect(logged("error")[0]![1]).toBe("graphql execute failed");
  });

  test("operations become children of the span active when they arrive", async () => {
    const { r, spans, ops } = await engineSetup();
    const outer = new BasicTracerProvider().getTracer("app");
    otelContext.setGlobalContextManager(new AsyncLocalStorageContextManager());

    try {
      for (const send of [
        () => r.execute({ query: "{ users(limit: 1) { id } }" }, {}),
        () => r.handle(new Request("http://localhost/api/users?limit=1")),
      ]) {
        const parent = await outer.startActiveSpan("request", async (span) => {
          await send();
          span.end();
          return span.spanContext();
        });

        const op = ops().at(-1)!;
        expect(op.parentSpanContext?.spanId).toBe(parent.spanId);
        expect(op.spanContext().traceId).toBe(parent.traceId);
      }

      // and without an active span they start a trace of their own
      await r.execute({ query: "{ users(limit: 1) { id } }" }, {});
      expect(ops().at(-1)!.parentSpanContext).toBeUndefined();
      expect(spans().length).toBe(9);
    } finally {
      otelContext.disable();
    }
  });

  test("concurrent operations keep their spans apart", async () => {
    const { r, spans, ops } = await engineSetup();
    await Promise.all(
      Array.from({ length: 5 }, (_, n) =>
        r.execute({ query: `query Q${n} { users(limit: 1) { id } }` }, {}),
      ),
    );

    expect(ops().length).toBe(5);
    expect(new Set(ops().map((s) => s.spanContext().traceId)).size).toBe(5);

    for (const op of ops()) {
      const children = spans().filter(
        (s) => s.parentSpanContext?.spanId === op.spanContext().spanId,
      );

      expect(children.map((s) => s.name).sort()).toEqual([
        "SELECT",
        "rumble.abilities.prepare",
      ]);

      for (const c of children) {
        expect(c.spanContext().traceId).toBe(op.spanContext().traceId);
      }
    }
  });

  test("each instance reports to its own sinks", async () => {
    const a = await engineSetup();
    const b = await engineSetup();
    await a.r.execute({ query: "{ users(limit: 1) { id } }" }, {});
    expect(a.ops().length).toBe(1);
    expect(b.spans()).toEqual([]);
    expect(b.logger.info).not.toHaveBeenCalled();
    await b.r.execute({ query: "{ users(limit: 1) { id } }" }, {});
    expect(a.ops().length).toBe(1);
    expect(b.ops().length).toBe(1);
  });

  test("a failing subscription field fails its subscribe span and logs once", async () => {
    const { r, spans, logged } = await engineSetup({
      onError: () => {},
    });

    r.subscriptionField("ticks", {
      type: "Int",
      nullable: true,
      subscribe: async function* () {
        yield 1;
        throw new Error("tick broke");
      },
    });

    const events: unknown[] = [];
    for await (const ev of r.subscribe(
      { query: "subscription T { ticks }" },
      {},
    )) {
      events.push(ev);
    }

    expect(events[0]).toEqual({ data: { ticks: 1 } });
    expect((events[1] as any).errors[0].message).toBe("Unexpected error.");

    const sub = spans().find((s) => s.name === "graphql.subscribe")!;
    expect(sub.attributes).toMatchObject({
      "graphql.operation.name": "T",
      "graphql.operation.type": "subscription",
      "rumble.transport": "direct",
    });

    expect(sub.status).toEqual({ code: 2, message: "tick broke" });

    expect(logged("error").map(([f, m]) => [m, f.error])).toEqual([
      ["graphql subscription failed", "tick broke"],
    ]);

    expect(logged()).toEqual([]);
  });

  test("a failed run of a query subscription fails its event span", async () => {
    const { tracer, logger, spans, logged } = hookSetup();
    const { db, data } = await makeSeededDBInstanceForTest();
    const r = await rumble({ db, otel: { tracer }, logger: { logger } });
    let allowed = true;
    r.abilityBuilder.users.allow("read").when(() => {
      if (!allowed) {
        throw new RumbleError("rules changed");
      }

      return "allow";
    });

    r.implementObject({ table: "users", refName: "User" });
    r.implementQuery({ table: "users" });

    const id = data.users[0]!.id;
    const sub = r.subscribe(
      { query: `subscription S { user(id: "${id}") { id } }` },
      {},
    );

    expect((await sub.next()).value).toEqual({ data: { user: { id } } });
    allowed = false;
    r.changed("users");

    expect(((await sub.next()).value as any).errors[0].message).toBe(
      "rules changed",
    );

    await sub.return!();

    const op = spans().find(
      (x) =>
        x.name === "graphql.subscribe" &&
        x.attributes["rumble.transport"] === "direct",
    )!;

    const own = spans().filter(
      (x) =>
        x.name === "graphql.subscribe.event" &&
        x.parentSpanContext?.spanId === op.spanContext().spanId,
    );

    expect(own.map((e) => e.status)).toEqual([
      { code: 0 },
      { code: 2, message: "rules changed" },
    ]);

    // the subscription as a whole ends with that failure, logged once
    expect(op.status).toEqual({ code: 2, message: "rules changed" });

    expect(logged("error").map(([f, m]) => [m, f.error])).toEqual([
      ["graphql subscription failed", "rules changed"],
    ]);
  });

  // BUG: with shared runs (lib/crates/rumble/src/graphql/subscription.rs:229)
  // a subscriber's own run after a failed shared run reports
  // rumble.subscription.event_index 0 although it is its second event; the
  // old suite counted the events of one subscription (0, 1, 2, ...).
  test.failing("event indexes count the events of one subscription", async () => {
    const { tracer, spans } = hookSetup();
    const { db, data } = await makeSeededDBInstanceForTest();
    const r = await rumble({ db, otel: { tracer } });
    let allowed = true;
    r.abilityBuilder.users.allow("read").when(() => {
      if (!allowed) {
        throw new RumbleError("rules changed");
      }

      return "allow";
    });

    r.implementObject({ table: "users", refName: "User" });
    r.implementQuery({ table: "users" });

    const sub = r.subscribe(
      { query: `subscription { user(id: "${data.users[0]!.id}") { id } }` },
      {},
    );

    await sub.next();
    allowed = false;
    r.changed("users");
    await sub.next();
    await sub.return!();

    const op = spans().find(
      (x) =>
        x.name === "graphql.subscribe" &&
        x.attributes["rumble.transport"] === "direct",
    )!;

    expect(
      spans()
        .filter(
          (x) =>
            x.name === "graphql.subscribe.event" &&
            x.parentSpanContext?.spanId === op.spanContext().spanId,
        )
        .map((e) => e.attributes["rumble.subscription.event_index"]),
    ).toEqual([0, 1]);
  });
});
