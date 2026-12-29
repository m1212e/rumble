import { describe, expect, spyOn, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { RumbleError, rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { serve } from "./serve";
import { until } from "./until";

// REST routes derived from the schema (what createSofa did before).

const author = pg.pgTable("author", {
  id: pg.text().primaryKey(),
  name: pg.text().notNull(),
  secret: pg.text(),
});

const book = pg.pgTable("book", {
  id: pg.text().primaryKey(),
  title: pg.text().notNull(),
  pages: pg.integer(),
  authorId: pg.text().notNull(),
});

const relations = defineRelations({ author, book }, (r) => ({
  book: {
    author: r.one.author({
      from: r.book.authorId,
      to: r.author.id,
      optional: false,
    }),
  },
  author: { books: r.many.book({ from: r.author.id, to: r.book.authorId }) },
}));

const DDL = `
  create extension if not exists pg_trgm schema public;
  create table author ("id" text primary key, "name" text not null, "secret" text);
  create table book ("id" text primary key, "title" text not null, "pages" integer, "authorId" text not null);
  insert into author values ('a1', 'Ursula Le Guin', 's1'), ('a2', 'Terry Pratchett', 's2');
  insert into book values ('b1', 'The Dispossessed', 387, 'a1'),
                          ('b2', 'The Left Hand of Darkness', 304, 'a1'),
                          ('b3', 'Small Gods', 284, 'a2');
`;

class TooSlow extends RumbleError {
  override name = "TooSlow";

  constructor() {
    super("The archive did not answer.", { code: "TIMEOUT" });
  }
}

async function makeInstance(
  rest: Parameters<typeof rumble>[0]["rest"] = true,
  apiDocs = false,
) {
  const db = await makeDBForTest(DDL, relations);
  const r = await rumble({
    db,
    rest,
    search: true,
    apiDocs,
    context: (req) => {
      if (req.headers.get("x-token") === "bad") {
        throw new RumbleError("Unknown token.");
      }

      return { admin: req.headers.get("x-admin") === "1" };
    },
  });

  r.abilities.author.allow("read").when({ columns: ["id", "name"] });
  r.abilities.book.allow("read");

  r.abilities.book
    .allow("update")
    .when(({ context: ctx }) => (ctx.admin ? "allow" : undefined));

  r.implementObject({ table: "author" });
  r.implementObject({ table: "book" });
  r.implementQuery({ table: "author" });
  r.implementQuery({ table: "book" });
  r.implementCount({ table: "book" });

  r.mutationField("renameBook", {
    type: "Int",
    args: { id: "String", title: "String" },
    resolve: async ({ args, guarded: tools }) =>
      (
        await tools.book.update({
          where: (b) => b.id.eq(args.id),
          set: { title: args.title },
        })
      ).length,
  });

  r.mutationField("deleteBook", {
    type: "Int",
    args: { id: "ID" },
    resolve: async ({ args, guarded: tools }) =>
      (
        await tools.book.update({
          where: (b) => b.id.eq(args.id),
          set: { title: "deleted" },
        })
      ).length,
  });

  r.queryField("fail", {
    type: "String",
    nullable: true,
    resolve: () => {
      throw new RumbleError("Nope.");
    },
  });

  r.queryField("vault", {
    type: "String",
    nullable: true,
    resolve: () => {
      throw new RumbleError("Admins only.", { code: "FORBIDDEN" });
    },
  });

  r.queryField("slow", {
    type: "String",
    nullable: true,
    resolve: () => {
      throw new TooSlow();
    },
  });

  return r;
}

const get = (
  r: Awaited<ReturnType<typeof makeInstance>>,
  path: string,
  init?: RequestInit,
) => r.handle(new Request(`http://localhost${path}`, init));

describe("REST", () => {
  test("lists with where, orderBy and limit from the query string", async () => {
    const r = await makeInstance();
    const where = encodeURIComponent(
      JSON.stringify({ authorId: { eq: "a1" } }),
    );

    const orderBy = encodeURIComponent(JSON.stringify({ pages: "asc" }));
    const res = await get(
      r,
      `/api/books?where=${where}&orderBy=${orderBy}&limit=1`,
    );

    expect(res.status).toBe(200);

    expect(await res.json()).toEqual([
      {
        id: "b2",
        title: "The Left Hand of Darkness",
        pages: 304,
        authorId: "a1",
        author: { id: "a1" },
      },
    ]);
  });

  test("works with search, with the argument as JSON", async () => {
    const r = await makeInstance();
    const search = JSON.stringify({ term: "Small Gods", fields: ["title"] });
    const res = await get(r, `/api/books?search=${encodeURIComponent(search)}`);
    expect(res.status).toBe(200);

    expect(((await res.json()) as { id: string }[]).map((b) => b.id)).toEqual([
      "b3",
    ]);
  });

  test("gets one row by its id in the path, 404 if there is none", async () => {
    const r = await makeInstance();
    const res = await get(r, "/api/book/b3");
    expect(await res.json()).toEqual({
      id: "b3",
      title: "Small Gods",
      pages: 284,
      authorId: "a2",
      author: { id: "a2" },
    });

    expect((await get(r, "/api/book/nope")).status).toBe(404);
  });

  test("leaves out the columns the caller may not read", async () => {
    const r = await makeInstance();
    expect(await (await get(r, "/api/author/a1")).json()).toEqual({
      id: "a1",
      name: "Ursula Le Guin",
      secret: null,
      books: [{ id: "b1" }, { id: "b2" }],
    });
  });

  test("relationDepth returns that many levels of relations in full", async () => {
    const r = await makeInstance({ relationDepth: 1 });
    const book = (await (await get(r, "/api/book/b3")).json()) as any;
    expect(book.author).toEqual({
      id: "a2",
      name: "Terry Pratchett",
      secret: null,
      books: [{ id: "b3" }],
    });
  });

  test("queries answer QUERY with the arguments as a JSON body", async () => {
    const r = await makeInstance();
    const res = await get(r, "/api/books", {
      method: "QUERY",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        where: { authorId: { eq: "a1" } },
        orderBy: { pages: "asc" },
        limit: 1,
      }),
    });

    expect(res.status).toBe(200);
    expect(((await res.json()) as any[]).map((b) => b.id)).toEqual(["b2"]);

    expect((await get(r, "/api/book/b3", { method: "QUERY" })).status).toBe(
      200,
    );

    const wrong = await get(r, "/api/books", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: "{}",
    });

    expect(wrong.status).toBe(405);
    expect(wrong.headers.get("allow")).toBe("QUERY, GET");
  });

  test("mutations named after an HTTP verb use it, with ids in the path", async () => {
    const r = await makeInstance();
    const del = (admin: boolean) =>
      get(r, "/api/deleteBook/b2", {
        method: "DELETE",
        headers: admin ? { "x-admin": "1" } : {},
      });

    expect(
      (
        await get(r, "/api/deleteBook/b2", {
          method: "POST",
          headers: { "content-type": "application/json" },
        })
      ).status,
    ).toBe(405);

    // a form posted from another site never reaches a route
    expect(
      (
        await get(r, "/api/deleteBook/b2", {
          method: "POST",
          headers: { "content-type": "text/plain; a=json" },
        })
      ).status,
    ).toBe(415);

    expect(await (await del(false)).json()).toBe(0);
    expect(await (await del(true)).json()).toBe(1);
  });

  test("counts", async () => {
    const r = await makeInstance();
    expect(await (await get(r, "/api/booksCount")).json()).toBe(3);
  });

  test("mutations take a JSON body and need POST", async () => {
    const r = await makeInstance();
    const post = (admin: boolean) =>
      get(r, "/api/renameBook", {
        method: "POST",
        headers: {
          "content-type": "application/json",
          ...(admin ? { "x-admin": "1" } : {}),
        },
        body: JSON.stringify({ id: "b1", title: "Renamed" }),
      });

    expect((await get(r, "/api/renameBook")).status).toBe(405);
    expect(await (await post(false)).json()).toBe(0);
    expect(await (await post(true)).json()).toBe(1);

    expect(((await (await get(r, "/api/book/b1")).json()) as any).title).toBe(
      "Renamed",
    );
  });

  test("errors keep the GraphQL shape with a fitting status", async () => {
    const r = await makeInstance();
    const fail = await get(r, "/api/fail");
    expect(fail.status).toBe(400);
    expect(((await fail.json()) as any).errors[0].message).toBe("Nope.");
    expect((await get(r, "/api/books?limit=many")).status).toBe(400);
    expect((await get(r, "/api/books?nope=1")).status).toBe(400);
    expect((await get(r, "/api/nothing")).status).toBe(404);
    // codes pick the status: from abilities, resolvers and the context
    expect((await get(r, "/api/book/nope")).status).toBe(404);

    const vault = await get(r, "/api/vault");
    expect(vault.status).toBe(403);

    expect(((await vault.json()) as any).errors[0].extensions.code).toBe(
      "FORBIDDEN",
    );

    // an app's own class, known by what it extends
    const slow = await get(r, "/api/slow");
    expect(slow.status).toBe(504);
    expect(((await slow.json()) as any).errors[0]).toMatchObject({
      message: "The archive did not answer.",
      extensions: { code: "TIMEOUT" },
    });

    const refused = await get(r, "/api/books", {
      headers: { "x-token": "bad" },
    });

    expect(refused.status).toBe(401);

    expect(((await refused.json()) as any).errors[0]).toEqual({
      message: "Unknown token.",
      extensions: { code: "UNAUTHENTICATED" },
    });
  });

  test("GraphQL keeps working beside it, and a custom base path", async () => {
    const r = await makeInstance({ basePath: "/rest/v1" });
    expect((await get(r, "/rest/v1/book/b1")).status).toBe(200);
    expect((await get(r, "/api/book/b1")).status).not.toBe(200);

    const res = await get(r, "/graphql", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ query: "{ booksCount }" }),
    });

    expect(await res.json()).toEqual({ data: { booksCount: 3 } });
  });

  test("describes the routes as OpenAPI", async () => {
    // the API's structure is only public with the API docs
    const production = await makeInstance();
    expect((await get(production, "/api/openapi.json")).status).toBe(404);
    expect(production.openapi().openapi).toBe("3.2.0");

    const r = await makeInstance(true, true);
    const doc = (await (await get(r, "/api/openapi.json")).json()) as any;
    expect(doc.openapi).toBe("3.2.0");

    expect(Object.keys(doc.paths)).toEqual(
      expect.arrayContaining([
        "/api/books",
        "/api/book/{id}",
        "/api/booksCount",
        "/api/renameBook",
        "/api/fail",
      ]),
    );

    expect(
      doc.paths["/api/books"].query.requestBody.content["application/json"]
        .schema.properties.limit,
    ).toEqual({
      type: "integer",
    });

    expect(doc.paths["/api/deleteBook/{id}"].delete.operationId).toBe(
      "deleteBook",
    );

    expect(doc.paths["/api/book/{id}"].get.parameters[0]).toMatchObject({
      name: "id",
      in: "path",
      required: true,
    });

    expect(
      doc.paths["/api/renameBook"].post.requestBody.content["application/json"]
        .schema.required,
    ).toEqual(["id", "title"]);

    const item =
      doc.paths["/api/books"].get.responses["200"].content["application/json"]
        .schema.items;

    expect(item.properties.pages).toEqual({ type: ["integer", "null"] });

    expect(item.properties.author).toEqual({
      type: "object",
      properties: { id: { type: "string" } },
    });

    expect(doc.components.schemas.BookWhereInputArgument.type).toBe("object");
    expect(r.openapi()).toEqual(doc);
  });

  test("groups the docs by entity", async () => {
    const r = await makeInstance(true, true);
    const doc = (await (await get(r, "/api/openapi.json")).json()) as any;
    expect(doc.tags.map((t: any) => t.name)).toEqual([
      "Author",
      "Book",
      "Other",
    ]);

    expect(doc.paths["/api/books"].get.tags).toEqual(["Book"]);
    expect(doc.paths["/api/book/{id}"].query.tags).toEqual(["Book"]);
    // scalar results go with the query their name starts with
    expect(doc.paths["/api/booksCount"].get.tags).toEqual(["Book"]);
    expect(doc.paths["/api/fail"].get.tags).toEqual(["Other"]);
  });

  test("serves an explorer with the API docs", async () => {
    const html = { headers: { accept: "text/html" } };
    const dev = await makeInstance(true, true);
    const page = await get(dev, "/api", html);
    expect(page.status).toBe(200);

    const text = await page.text();
    expect(text).toContain("/api/_assets/scalar.js");
    expect(text).toContain('"/api/openapi.json"');
    expect(text).not.toMatch(/https?:\/\//);

    const script = await get(dev, "/api/_assets/scalar.js");
    expect(script.status).toBe(200);
    expect(script.headers.get("content-type")).toContain("javascript");
    expect((await get(dev, "/api/docs", html)).status).toBe(200);

    const prod = await makeInstance(true, false);
    expect((await get(prod, "/api", html)).status).toBe(404);
  });

  test("is off unless enabled", async () => {
    const r = await makeInstance(false);
    expect((await get(r, "/api/books")).status).not.toBe(200);
  });
});

describe("webhooks", () => {
  type Hit = { path: string; body: any };

  async function receiver() {
    const hits: Hit[] = [];
    let wake = () => {};
    let failing = false;
    const server = await serve(async (req) => {
      hits.push({ path: new URL(req.url).pathname, body: await req.json() });
      wake();
      return new Response(null, { status: failing ? 500 : 200 });
    });

    const next = async (): Promise<Hit> => {
      const deadline = Date.now() + 3000;
      while (hits.length === 0) {
        if (Date.now() > deadline) {
          throw new Error("no webhook call");
        }

        await new Promise<void>((r) => {
          wake = r;
          setTimeout(r, 50);
        });
      }

      return hits.shift()!;
    };

    return {
      url: (path: string) => `${server.url}${path}`,
      next,
      hits,
      fail: () => {
        failing = true;
      },
      stop: () => server.stop(),
    };
  }

  const json = (
    r: Awaited<ReturnType<typeof makeInstance>>,
    method: string,
    path: string,
    body?: unknown,
  ) =>
    get(r, path, {
      method,
      headers: { "content-type": "application/json" },
      body: body === undefined ? undefined : JSON.stringify(body),
    });

  test("stopping doesn't wait for a target that hangs", async () => {
    let release = () => {};
    const hanging = new Promise<void>((resolve) => {
      release = resolve;
    });
    let calls = 0;
    const server = await serve(async () => {
      calls += 1;
      if (calls > 1) {
        await hanging;
      }

      return new Response();
    });

    const r = await makeInstance({ webhooks: { terminationMessage: true } });
    const start = await json(r, "POST", "/api/webhook", {
      subscription: "book",
      variables: { id: "b1" },
      url: `${server.url}/`,
    });
    const { id } = (await start.json()) as { id: string };
    await until(() => calls === 1);

    const stopped = json(r, "DELETE", `/api/webhook/${id}`);
    const late = new Promise((resolve) => setTimeout(resolve, 2000, "late"));
    const answer = await Promise.race([stopped, late]);
    // the last message is still on its way
    await until(() => calls === 2);
    release();
    await server.stop();
    expect(answer).toHaveProperty("status", 200);
  });

  test("a redirect is not followed and ends the subscription", async () => {
    const paths: string[] = [];
    const server = await serve(async (req) => {
      const { pathname } = new URL(req.url);
      paths.push(pathname);
      const headers = { location: "/internal" };
      return new Response(null, { status: 307, headers });
    });

    const r = await makeInstance({ webhooks: { terminationMessage: true } });
    await json(r, "POST", "/api/webhook", {
      subscription: "book",
      variables: { id: "b1" },
      url: `${server.url}/hook`,
    });

    // the event, and that the subscription ended
    await until(() => paths.length === 2);
    await server.stop();
    expect(paths).toEqual(["/hook", "/hook"]);
  });

  test("delivers events, restarts with new variables and stops", async () => {
    const hook = await receiver();
    const r = await makeInstance({ webhooks: { terminationMessage: true } });
    const start = await json(r, "POST", "/api/webhook", {
      subscription: "book",
      variables: { id: "b1" },
      url: hook.url("/a"),
    });

    expect(start.status).toBe(200);

    const { id } = (await start.json()) as { id: string };
    const first = await hook.next();
    expect(first.path).toBe("/a");

    expect(first.body.data.book).toMatchObject({
      id: "b1",
      title: "The Dispossessed",
      author: { id: "a1" },
    });

    await get(r, "/api/renameBook", {
      method: "POST",
      headers: { "content-type": "application/json", "x-admin": "1" },
      body: JSON.stringify({ id: "b1", title: "Changed" }),
    });

    expect((await hook.next()).body.data.book.title).toBe("Changed");

    const update = await json(r, "POST", `/api/webhook/${id}`, {
      variables: { id: "b3" },
    });

    expect(await update.json()).toEqual({ id });
    expect((await hook.next()).body.data.book.id).toBe("b3");

    expect((await json(r, "DELETE", `/api/webhook/${id}`)).status).toBe(200);

    expect((await hook.next()).body).toEqual({
      extensions: {
        webhook: { termination: { reason: "Subscription terminated" } },
      },
    });

    // stopping again is fine
    expect((await json(r, "DELETE", `/api/webhook/${id}`)).status).toBe(200);
    hook.stop();
    r.close();
  });

  test("stops on a delivery error and after the max lifetime", async () => {
    const hook = await receiver();
    const r = await makeInstance({
      webhooks: {
        terminationMessage: (reason) => ({ why: reason }),
        maxSubscriptionWebhookLifetimeSeconds: 0.3,
      },
    });

    await json(r, "POST", "/api/webhook", {
      subscription: "books",
      variables: { limit: 1 },
      url: hook.url("/life"),
    });

    expect((await hook.next()).body.data.books).toHaveLength(1);

    expect((await hook.next()).body.extensions.webhook.termination).toEqual({
      why: "Max subscription lifetime reached",
    });

    hook.fail();

    await json(r, "POST", "/api/webhook", {
      subscription: "books",
      url: hook.url("/fail"),
    });

    expect((await hook.next()).body.data.books).toHaveLength(3);

    expect((await hook.next()).body.extensions.webhook.termination).toEqual({
      why: "Subscription stopped due to delivery error",
    });

    hook.stop();
    r.close();
  });

  test("the end is announced even when terminationMessage throws", async () => {
    const hook = await receiver();
    const log = spyOn(console, "error").mockImplementation(() => {});
    const r = await makeInstance({
      webhooks: {
        terminationMessage: () => {
          throw new Error("no message");
        },
        maxSubscriptionWebhookLifetimeSeconds: 0.1,
      },
    });

    await json(r, "POST", "/api/webhook", {
      subscription: "books",
      url: hook.url("/end"),
    });

    await hook.next();
    expect((await hook.next()).body.extensions.webhook.termination).toEqual({
      reason: "Max subscription lifetime reached",
    });

    expect(log).toHaveBeenCalledWith(
      "rumble:",
      "`terminationMessage` failed: no message",
    );

    log.mockRestore();
    hook.stop();
    r.close();
  });

  test("limits how many webhooks run at once", async () => {
    const hook = await receiver();
    const r = await makeInstance({ webhooks: { maxActive: 1 } });
    const start = () =>
      json(r, "POST", "/api/webhook", {
        subscription: "books",
        url: hook.url("/limit"),
      });

    const first = await start();
    expect(first.status).toBe(200);
    expect((await start()).status).toBe(429);

    const { id } = (await first.json()) as { id: string };
    await json(r, "DELETE", `/api/webhook/${id}`);
    expect((await start()).status).toBe(200);
    await hook.stop();
  });

  test("documents the webhook routes and rejects unknown subscriptions", async () => {
    const r = await makeInstance({ webhooks: true });
    const doc = r.openapi() as any;
    expect(doc.paths["/api/webhook"].post.operationId).toBe("webhook_create");

    expect(
      doc.components.schemas.WebhookCreateBody.properties.subscription.enum,
    ).toContain("books");

    expect(
      (
        await json(r, "POST", "/api/webhook", {
          subscription: "nope",
          url: "http://x",
        })
      ).status,
    ).toBe(404);
  });
});

test("a table called `webhooks` is read next to webhook subscriptions", async () => {
  const webhooks = pg.pgTable("webhooks", {
    id: pg.text().primaryKey(),
    url: pg.text(),
  });
  const db = await makeDBForTest(
    `create table webhooks (id text primary key, url text);
     insert into webhooks values ('w1', 'x');`,
    defineRelations({ webhooks }, () => ({})),
  );

  const r: any = await rumble({ db, rest: { webhooks: true } });
  r.abilities.webhooks.allow("read");
  r.implementObject({ table: "webhooks" });
  r.implementQuery({ table: "webhooks" });

  const ask = (method: string, path: string) =>
    r.handle(new Request(`http://localhost/api/${path}`, { method }));
  const row = await ask("GET", "webhook/w1");
  expect(row.status).toBe(200);
  expect(await row.json()).toEqual({ id: "w1", url: "x" });
  expect((await ask("DELETE", "webhook/unknown")).status).toBe(200);

  const { paths } = r.openapi();
  expect(Object.keys(paths["/api/webhook/{id}"]).sort()).toEqual(
    expect.arrayContaining(["delete", "get", "post"]),
  );
});
