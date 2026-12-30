import { describe, expect, spyOn, test } from "bun:test";
import { getIntrospectionQuery } from "graphql";
import { RumbleError, rumble } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";
import { openSocket } from "./openSocket";
import { until } from "./until";

// CORS, the limits of a request and the basics of GraphQL over HTTP.

const ORIGIN = "https://evil.example";

// depth-11 path: users(1) -> posts(2) -> comments(3) -> author(4) -> posts(5) -> comments(6) -> author(7) -> posts(8) -> comments(9) -> author(10) -> id(11)
const DEEP_QUERY = `{ users { posts { comments { author { posts { comments { author { posts { comments { author { id } } } } } } } } } } }`;

async function instance(options: Partial<Parameters<typeof rumble>[0]> = {}) {
  const { db, data } = await makeSeededDBInstanceForTest();
  const r = await rumble({
    db,
    defaultLimit: 9,
    context: () => ({ userId: data.users[0]!.id }),
    ...options,
  });

  r.abilities.users.allow("read");
  r.abilities.posts.allow("read");
  r.abilities.comments.allow("read");
  r.implementObject({ table: "users", refName: "User" });
  r.implementObject({ table: "posts", refName: "Post" });
  r.implementObject({ table: "comments", refName: "Comment" });
  r.implementQuery({ table: "users" });
  return { r, data };
}

const preflight = (r: Awaited<ReturnType<typeof instance>>["r"]) =>
  r.handle(
    new Request("http://api/graphql", {
      method: "OPTIONS",
      headers: {
        origin: ORIGIN,
        "access-control-request-method": "POST",
        "access-control-request-headers": "content-type",
      },
    }),
  );

const post = (query: string, headers: Record<string, string> = {}) =>
  new Request("http://api/graphql", {
    method: "POST",
    headers: { "content-type": "application/json", ...headers },
    body: JSON.stringify({ query }),
  });

describe("cors", () => {
  test("sends no CORS headers by default, so a cookie session is never usable cross-site", async () => {
    const { r } = await instance();
    const response = await preflight(r);
    expect(response.headers.get("access-control-allow-origin")).toBeNull();
    expect(response.headers.get("access-control-allow-credentials")).toBeNull();
  });

  test("honours an explicit cors option", async () => {
    const { r } = await instance({
      cors: { origins: [ORIGIN], credentials: true },
    });

    const response = await preflight(r);
    expect(response.headers.get("access-control-allow-origin")).toBe(ORIGIN);

    expect(response.headers.get("access-control-allow-credentials")).toBe(
      "true",
    );

    expect(response.headers.get("access-control-allow-headers")).toBe(
      "content-type",
    );
  });

  test("other origins get no CORS headers", async () => {
    const { r } = await instance({
      cors: { origins: ["https://app.example"] },
    });

    const response = await preflight(r);
    expect(response.headers.get("access-control-allow-origin")).toBeNull();
  });
});

describe("limits", () => {
  test("default limits reject deep queries when api docs are off", async () => {
    const { r } = await instance({ apiDocs: false, limits: { maxDepth: 10 } });
    const result = await r.execute({ query: DEEP_QUERY }, {});
    expect(result.errors?.length).toBeGreaterThan(0);
  });

  test("custom limits allow deeper queries", async () => {
    const { r } = await instance({
      apiDocs: false,
      limits: { maxDepth: 12, maxRows: null },
    });

    const result = await r.execute({ query: DEEP_QUERY }, {});
    expect(result.errors).toBeUndefined();
  });

  test("answers larger than `maxResponseBytes` are refused", async () => {
    const query = "{ users { posts { id } } }";
    const run = async (maxResponseBytes?: number | null) => {
      const { r } = await instance({ limits: { maxResponseBytes } });
      return r.execute({ query }, {});
    };

    expect((await run()).errors).toBeUndefined();
    expect((await run(null)).errors).toBeUndefined();
    expect(await run(200)).toEqual({
      data: null,
      errors: [
        {
          message: expect.stringContaining("limits.maxResponseBytes"),
          extensions: { code: "RESPONSE_TOO_LARGE" },
        },
      ],
    });
  });

  test("lists that multiply to more rows than `maxRows` are refused", async () => {
    const { r } = await instance({ limits: { maxRows: 500 } });
    const run = (most: number | null) =>
      r.execute(
        {
          query: `query ($most: Int) { users { ...Posts } }
            fragment Posts on User { posts { comments(limit: $most) { id } } }`,
          variables: { most },
        },
        {},
      );

    // 9 users, 81 posts, and 5 comments of each
    expect((await run(5)).errors).toBeUndefined();
    expect((await run(6)).errors).toMatchObject([
      {
        message:
          "the document can return 576 rows, more than 500: give its lists a smaller `limit` (limits.maxRows)",
      },
    ]);

    // the default limit of 9 where the document names none
    expect((await run(null)).errors?.[0]?.message).toStartWith(
      "the document can return 819 rows",
    );
  });

  test("api docs leave the limits, but the query of explorers passes", async () => {
    const { r } = await instance({ apiDocs: true, limits: { maxDepth: 2 } });
    const deep = await r.execute({ query: DEEP_QUERY }, {});
    expect(deep.errors?.[0]?.message).toContain("nested too deep");

    const query = getIntrospectionQuery({ inputValueDeprecation: false });
    const schema = await r.execute({ query }, {});
    expect(schema.errors).toBeUndefined();
    expect(schema.data).toHaveProperty("__schema.types");
  });

  test("introspection can't multiply the schema with itself", async () => {
    const { r } = await instance({ apiDocs: true, limits: { maxDepth: null } });
    const query =
      "{ __schema { types { fields { type { fields { type { fields { name } } } } } } } }";
    const { errors } = await r.execute({ query }, {});
    expect(errors?.[0]?.message).toContain("Introspection is nested too deep");
  });

  test("development opens what is not set", async () => {
    const before = process.env.NODE_ENV;
    process.env.NODE_ENV = "development";
    try {
      const { r } = await instance();
      const { errors } = await r.execute({ query: DEEP_QUERY }, {});
      expect(errors).toBeUndefined();

      const strict = await instance({ limits: { maxDepth: 6 } });
      const deep = await strict.r.execute({ query: DEEP_QUERY }, {});
      expect(deep.errors?.[0]?.message).toContain("nested too deep");
    } finally {
      process.env.NODE_ENV = before;
    }
  });

  test("development tells once what production would refuse", async () => {
    const before = process.env.NODE_ENV;
    process.env.NODE_ENV = "development";
    try {
      const warned: string[] = [];
      const warn = (_: unknown, message: string) => warned.push(message);
      const logger = { logger: { ...console, info() {}, warn } };
      const about = () => warned.filter((text) => text.includes("development"));
      const { r } = await instance({ logger, limits: { maxRows: null } });

      await r.execute({ query: "{ users { id } }" }, {});
      expect(about()).toEqual([]);

      await r.execute({ query: DEEP_QUERY }, {});
      await r.execute({ query: DEEP_QUERY }, {});
      expect(about()).toEqual([
        expect.stringMatching(/production refuses it.*nested too deep/),
      ]);

      // what the app lifted itself is lifted in production, too
      const lifted = await instance({
        logger,
        limits: { maxDepth: null, maxRows: null },
      });

      await lifted.r.execute({ query: DEEP_QUERY }, {});
      expect(about()).toHaveLength(1);
    } finally {
      process.env.NODE_ENV = before;
    }
  });

  test("introspection only with api docs", async () => {
    const off = await (await instance({ apiDocs: false })).r.execute(
      { query: "{ __schema { queryType { name } } }" },
      {},
    );

    expect(off.errors?.length).toBeGreaterThan(0);

    const on = await (await instance({ apiDocs: true })).r.execute(
      { query: "{ __schema { queryType { name } } }" },
      {},
    );

    expect(on.data).toEqual({ __schema: { queryType: { name: "Query" } } });
  });
});

describe("graphql over http", () => {
  test("POST runs the query with the request's context", async () => {
    const { r, data } = await instance();
    const response = await r.handle(post(`{ users(limit: 1) { id } }`));
    expect(response.status).toBe(200);
    expect(response.headers.get("content-type")).toContain("application/json");

    expect(await response.json()).toEqual({
      data: { users: [{ id: data.users[0]!.id }] },
    });
  });

  test("GET runs queries but no mutations", async () => {
    const { r } = await instance();
    r.mutationField("touch", { type: "Boolean", resolve: () => true });

    const q = encodeURIComponent("{ users(limit: 2) { id } }");
    const ok = await r.handle(new Request(`http://api/graphql?query=${q}`));
    expect((await ok.json()).data.users).toHaveLength(2);

    const m = encodeURIComponent("mutation { touch }");
    const blocked = await r.handle(
      new Request(`http://api/graphql?query=${m}`),
    );

    expect(blocked.status).toBe(405);
  });

  test("graphql-response+json answers invalid queries with 400", async () => {
    const { r } = await instance();
    const response = await r.handle(
      post(`{ nope }`, { accept: "application/graphql-response+json" }),
    );

    expect(response.status).toBe(400);
    expect((await response.json()).errors.length).toBe(1);
  });

  test("GraphiQL for browsers with api docs", async () => {
    const page = new Request("http://api/graphql", {
      headers: { accept: "text/html" },
    });

    const { r } = await instance({ apiDocs: true });
    const on = await r.handle(page);
    expect(on.headers.get("content-type")).toContain("text/html");

    const html = await on.text();
    expect(html).toContain("/graphql/_assets/graphiql.js");
    // served by rumble itself, nothing from a CDN
    expect(html).not.toMatch(/https?:\/\//);

    for (const file of [
      "graphiql.js",
      "graphiql.css",
      "react.js",
      "react-dom.js",
    ]) {
      const asset = await r.handle(
        new Request(`http://api/graphql/_assets/${file}`),
      );

      expect(asset.status).toBe(200);
      expect(asset.headers.get("content-encoding")).toBe("gzip");

      // the bytes as they are, not read as text on the way out
      const { gunzipSync } = await import("node:zlib");
      expect(
        gunzipSync(new Uint8Array(await asset.arrayBuffer())).length,
      ).toBeGreaterThan(1000);
    }

    const off = await (await instance({ apiDocs: false })).r.handle(page);
    expect(off.status).toBe(400);

    expect(
      (await r.handle(new Request("http://api/graphql/_assets/secret.js")))
        .status,
    ).toBe(404);
  });

  test("the context is not built for preflights", async () => {
    let built = 0;
    const { r } = await instance({
      context: () => ({ userId: String(++built) }),
    });

    await preflight(r);
    expect(built).toBe(0);
  });
});

describe("error masking", () => {
  const make = async (exposeErrors: boolean) => {
    const seen: string[] = [];
    const { r } = await instance({
      exposeErrors,
      onError: (m) => seen.push(m),
    });
    r.queryField("boom", {
      type: "String",
      nullable: true,
      resolve: () => {
        throw new Error("db password is hunter2");
      },
    });

    r.queryField("denied", {
      type: "String",
      nullable: true,
      resolve: () => {
        throw new RumbleError("You may not");
      },
    });

    return { r, seen };
  };

  test("unexpected errors are masked in production and reported", async () => {
    const { r, seen } = await make(false);
    const result = await r.execute({ query: "{ boom denied }" }, {});
    expect(result.errors?.map((e) => e.message).sort()).toEqual([
      "Unexpected error.",
      "You may not",
    ]);

    expect(seen).toEqual(["db password is hunter2"]);
  });

  test("a watcher that fails is logged and costs no answer", async () => {
    const logged: unknown[][] = [];
    const log = spyOn(console, "error").mockImplementation((...args) => {
      logged.push(args);
    });

    try {
      for (const onError of [
        () => {
          throw new Error("tracker down");
        },
        async () => {
          throw new Error("tracker down");
        },
      ]) {
        const { r } = await instance({ apiDocs: false, onError });
        r.queryField("boom", {
          type: "String",
          nullable: true,
          resolve: () => {
            throw new Error("no luck");
          },
        });

        const { errors } = await r.execute({ query: "{ boom }" }, {});
        expect(errors?.[0]?.message).toBe("Unexpected error.");
        await new Promise((resolve) => setTimeout(resolve));
      }
    } finally {
      log.mockRestore();
    }

    const failure = [
      'rumble: `onError` for "no luck" failed:',
      new Error("tracker down"),
    ];

    expect(logged).toEqual([failure, failure]);
  });

  test("`exposeErrors` shows them", async () => {
    const { r } = await make(true);
    const result = await r.execute({ query: "{ boom }" }, {});
    expect(result.errors?.[0]?.message).toBe("db password is hunter2");
  });
});

describe("secure defaults", () => {
  const sizes = (r: Awaited<ReturnType<typeof instance>>["r"], query: string) =>
    r.execute({ query }, {});

  test("documents with too many aliases or bytes are refused, without hints", async () => {
    const { r } = await instance({ apiDocs: false });
    const aliases = Array.from(
      { length: 16 },
      (_, i) => `a${i}: users(limit: 1) { id }`,
    );

    const many = await sizes(r, `{ ${aliases.join(" ")} }`);
    expect(many.errors?.[0]?.message).toContain("more than 15 aliases");

    const long = await sizes(r, `{ users { ${"id ".repeat(6000)} } }`);
    expect(long.errors?.[0]?.message).toContain("longer than 16384 bytes");

    // no "did you mean" in production: the schema stays private
    const typo = await sizes(r, "{ usrs { id } }");
    expect(typo.errors?.[0]?.message).not.toContain("Did you mean");

    const lifted = { apiDocs: true, limits: { maxAliases: null } };
    const dev = await (await instance(lifted)).r.execute(
      { query: `{ ${aliases.join(" ")} }` },
      {},
    );

    expect(dev.errors).toBeUndefined();
  });

  test("fragments count their aliases wherever they are used", async () => {
    const { r } = await instance({ apiDocs: false });
    const uses = Array.from({ length: 8 }, (_, i) => `a${i}: users { ...F }`);
    const { errors } = await sizes(
      r,
      `{ ${uses.join(" ")} } fragment F on User { other: id }`,
    );

    expect(errors?.[0]?.message).toContain("more than 15 aliases");
  });

  test("no context is built for documents that are refused for their size or syntax", async () => {
    let contexts = 0;
    const { r } = await instance({
      apiDocs: false,
      context: () => ({ count: ++contexts }),
    });

    const aliases = Array.from({ length: 16 }, (_, i) => `a${i}: users { id }`);
    const nested = "{ users ".repeat(300) + "}".repeat(300);
    for (const [query, message] of [
      [DEEP_QUERY, "nested"],
      [`{ ${aliases.join(" ")} }`, "aliases"],
      [`{ users { ${"id ".repeat(6000)} } }`, "longer than 16384 bytes"],
      [nested, ""],
      ["{ users { id }", ""],
      [`subscription ${DEEP_QUERY}`, "nested"],
    ] as const) {
      const response = await r.handle(
        post(query, { accept: "application/json, text/event-stream" }),
      );

      const body = await response.text();
      expect(body).toContain('"errors"');
      expect(body).toContain(message);
      expect(contexts).toBe(0);
    }

    // what the schema has is for callers to know
    const { errors } = await (await r.handle(post("{ usrs { id } }"))).json();
    expect(errors).toHaveLength(1);
    expect(contexts).toBe(1);
  });

  test("requests at the same time each have their own context", async () => {
    const { r } = await instance({
      context: async (request: Request) => {
        await Bun.sleep(Math.random() * 20);
        return { userId: request.headers.get("x-user") } as any;
      },
    });

    r.queryField("me", {
      type: "String",
      resolve: async ({ context }) => {
        await Bun.sleep(Math.random() * 20);
        return (context as any).userId;
      },
    });

    const users = Array.from({ length: 50 }, (_, i) => `user-${i}`);
    const seen = await Promise.all(
      users.map(async (user) => {
        const response = await r.handle(post("{ me }", { "x-user": user }));
        return (await response.json()).data.me;
      }),
    );

    expect(seen).toEqual(users);
  });

  test("bodies over the limit get 413, also while they stream", async () => {
    const { r } = await instance({ limits: { maxBodyBytes: 100 } });
    const big = await r.handle(
      post(`{ users(limit: 1) { id ${" ".repeat(200)} } }`),
    );

    expect(big.status).toBe(413);

    const stream = new ReadableStream({
      start(c) {
        for (let i = 0; i < 10; i++) {
          c.enqueue(new TextEncoder().encode(" ".repeat(50)));
        }

        c.close();
      },
    });

    const chunked = await r.handle(
      new Request("http://api/graphql", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: stream,
      }),
    );

    expect(chunked.status).toBe(413);
  });

  const streamed = (chunks: AsyncGenerator<Uint8Array>) =>
    new Request("http://api/graphql", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: (ReadableStream as any).from(chunks),
    });

  test("an endless upload is cut off", async () => {
    const { r } = await instance({ limits: { maxBodyBytes: 100 } });
    let sent = 0;
    let stopped = false;
    const endless = await r.handle(
      streamed(
        (async function* () {
          try {
            while (true) {
              sent += 50;
              yield new Uint8Array(50);
            }
          } finally {
            stopped = true;
          }
        })(),
      ),
    );

    expect(endless.status).toBe(413);
    expect(stopped).toBe(true);
    expect(sent).toBeLessThan(500);
  });

  test("a slow upload doesn't hold up other requests", async () => {
    const { r } = await instance();
    const bytes = new TextEncoder().encode(
      JSON.stringify({ query: "{ __typename }" }),
    );

    let finish = () => {};
    const waiting = new Promise<void>((resolve) => {
      finish = resolve;
    });

    const slow = r.handle(
      streamed(
        (async function* () {
          yield bytes.slice(0, 5);
          await waiting;
          yield bytes.slice(5);
        })(),
      ),
    );

    const other = await r.handle(post("{ users(limit: 1) { id } }"));
    expect((await other.json()).errors).toBeUndefined();
    finish();

    expect(await (await slow).json()).toEqual({
      data: { __typename: "Query" },
    });
  });

  test("characters split between chunks and a byte order mark are fine", async () => {
    const { r } = await instance({ limits: { maxBodyBytes: null } });
    r.queryField("echo", {
      type: "String",
      args: { text: "String" },
      resolve: ({ args }) => args.text,
    });

    const bytes = new TextEncoder().encode(
      `\uFEFF${JSON.stringify({ query: '{ echo(text: "Grüße 👋") }' })}`,
    );

    const res = await r.handle(
      streamed(
        (async function* () {
          for (const byte of bytes) {
            yield Uint8Array.of(byte);
          }
        })(),
      ),
    );

    expect(await res.json()).toEqual({ data: { echo: "Grüße 👋" } });
  });

  test("POSTs must be JSON, so forms from other sites can't run mutations", async () => {
    const { r } = await instance();
    r.mutationField("touch", { type: "Boolean", resolve: () => true });

    const form = await r.handle(
      new Request("http://api/graphql", {
        method: "POST",
        headers: { "content-type": "text/plain; a=json" },
        body: JSON.stringify({ query: "mutation { touch }" }),
      }),
    );

    expect(form.status).toBe(415);
  });

  test("QUERY runs queries with a JSON body, but no mutations", async () => {
    const { r } = await instance();
    r.mutationField("touch", { type: "Boolean", resolve: () => true });

    const query = (q: string) =>
      r.handle(
        new Request("http://api/graphql", {
          method: "QUERY",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ query: q }),
        }),
      );

    const ok = await query("{ users(limit: 2) { id } }");
    expect(((await ok.json()) as any).data.users).toHaveLength(2);
    expect((await query("mutation { touch }")).status).toBe(405);
  });

  test("slow queries end with TIMEOUT", async () => {
    const { r } = await instance({ limits: { queryTimeoutMs: 50 } });
    r.queryField("slow", {
      type: "Boolean",
      resolve: () =>
        new Promise<boolean>((ok) => setTimeout(() => ok(true), 500)),
    });

    const result = await r.execute({ query: "{ slow }" }, {});
    expect(result.errors?.[0]?.extensions?.code).toBe("TIMEOUT");
  });

  test("large responses are gzipped for clients that accept it", async () => {
    const { r } = await instance();
    const query =
      "{ users { id firstName lastName email posts { id title } } }";

    const plain = await r.handle(post(query));
    expect(plain.headers.get("content-encoding")).toBeNull();

    const text = await plain.text();
    expect(text.length).toBeGreaterThan(1024);

    const zipped = await r.handle(
      post(query, { "accept-encoding": "gzip, br" }),
    );

    expect(zipped.headers.get("content-encoding")).toBe("gzip");
    expect(zipped.headers.get("vary")).toContain("Accept-Encoding");

    const { gunzipSync } = await import("node:zlib");
    const bytes = new Uint8Array(await zipped.arrayBuffer());
    expect(bytes.length).toBeLessThan(text.length / 2);
    expect(gunzipSync(bytes).toString()).toBe(text);

    // small answers and opted-out engines stay plain
    const small = await r.handle(
      post("{ users(limit: 1) { id } }", { "accept-encoding": "gzip" }),
    );

    expect(small.headers.get("content-encoding")).toBeNull();

    const off = (await instance({ compression: false })).r;
    const raw = await off.handle(post(query, { "accept-encoding": "gzip" }));
    expect(raw.headers.get("content-encoding")).toBeNull();
  });

  test("security headers, and pages that load only their own files", async () => {
    const { r } = await instance({ apiDocs: true });
    const api = await r.handle(post("{ users(limit: 1) { id } }"));
    expect(api.headers.get("x-content-type-options")).toBe("nosniff");

    const page = await r.handle(
      new Request("http://api/graphql", { headers: { accept: "text/html" } }),
    );

    expect(page.headers.get("content-security-policy")).toContain(
      "default-src 'self'",
    );

    expect(page.headers.get("x-frame-options")).toBe("DENY");
  });

  test("WebSockets: other sites' pages are refused, silent clients closed", async () => {
    const { r } = await instance({ limits: { connectionInitTimeoutMs: 50 } });
    const socket = () => {
      const closed: [number?, string?][] = [];

      return {
        closed,
        send: () => {},
        close: (c?: number, why?: string) => closed.push([c, why]),
      };
    };

    const evil = socket();
    openSocket(
      r,
      Object.assign(evil, {
        request: new Request("http://api/graphql", {
          headers: { origin: ORIGIN, host: "api" },
        }),
      }),
    );

    expect(evil.closed).toEqual([[4403, "Forbidden"]]);

    const silent = socket();
    openSocket(
      r,
      Object.assign(silent, {
        request: new Request("http://api/graphql", {
          headers: { origin: "http://api", host: "api" },
        }),
      }),
    );

    expect(silent.closed).toEqual([]);
    await new Promise((ok) => setTimeout(ok, 150));

    expect(silent.closed).toEqual([
      [4408, "Connection initialisation timeout"],
    ]);
  });

  test("WebSockets: one connection runs only so many operations", async () => {
    const { r } = await instance({ limits: { maxConnectionOperations: 2 } });
    const received: any[] = [];
    const { message } = openSocket(r, {
      send: (text: string) => received.push(JSON.parse(text)),
      close: () => {},
      request: new Request("http://api/graphql"),
    } as any);

    const send = (body: object) => message(JSON.stringify(body));
    const query = "subscription { users { id } }";
    const subscribe = (id: string) =>
      send({ type: "subscribe", id, payload: { query } });
    const answers = (id: string) => received.filter((m) => m.id === id);

    send({ type: "connection_init" });
    await until(() => received.length === 1);
    ["1", "2", "3"].forEach(subscribe);
    await until(() => received.length === 4);
    expect(answers("3")).toEqual([
      {
        type: "error",
        id: "3",
        payload: [
          { message: "a connection runs at most 2 operations at once" },
        ],
      },
    ]);

    // the others go on, and one that ends makes room
    expect([...answers("1"), ...answers("2")].map((m) => m.type)).toEqual([
      ...["next", "next"],
    ]);
    send({ type: "complete", id: "1" });
    subscribe("4");
    await until(() => answers("4").length === 1);
    expect(answers("4")[0].type).toBe("next");
    send({ type: "complete", id: "2" });
    send({ type: "complete", id: "4" });
  });
});

describe("framework context", () => {
  test("handle passes the framework's event to context", async () => {
    const { db, data } = await makeSeededDBInstanceForTest();
    type Event = { locals: { userId: string } };
    const r = await rumble({
      db,
      context: (_request, { event }: { event?: Event }) => ({
        userId: event?.locals.userId ?? "nobody",
      }),
    });

    r.abilities.users
      .allow("read")
      .when(({ context: { userId } }) => ({ where: (u) => u.id.eq(userId) }));

    r.implementObject({ table: "users" });
    r.implementQuery({ table: "users" });

    const me = data.users[3]!;
    const res = await r.handle(
      new Request("http://api/graphql", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ query: "{ users { id } }" }),
      }),
      { locals: { userId: me.id } },
    );

    expect(await res.json()).toEqual({ data: { users: [{ id: me.id }] } });
  });
});

describe("request bodies", () => {
  const post = (body: BodyInit) =>
    new Request("http://api/graphql", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body,
    });

  test("one that was read before is refused", async () => {
    const { r } = await instance();
    const request = post('{"query":"{ __typename }"}');
    await request.json();
    await expect(r.handle(request)).rejects.toThrow(
      "the body of the request was already read",
    );
  });

  test("waiting for one leaves the event loop free", async () => {
    const { r } = await instance();
    const body = '{"query":"{ __typename }"}';
    await (await r.handle(post(body))).text();

    let send!: () => void;
    const slow = r.handle(
      post(
        new ReadableStream({
          start(controller) {
            send = () => {
              controller.enqueue(new TextEncoder().encode(body));
              controller.close();
            };
          },
        }),
      ),
    );

    // busy waiting took some 80 ms a request
    const start = performance.now();
    for (let i = 0; i < 20; i++) {
      expect((await r.handle(post(body))).status).toBe(200);
    }

    expect(performance.now() - start).toBeLessThan(500);

    send();
    expect(await (await slow).json()).toEqual({
      data: { __typename: "Query" },
    });
  });
});
