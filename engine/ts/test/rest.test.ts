import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble, RumbleError } from "../src";
import { makeDBForTest } from "./db/db";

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
  book: { author: r.one.author({ from: r.book.authorId, to: r.author.id, optional: false }) },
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

async function makeInstance(rest: Parameters<typeof rumble>[0]["rest"] = true) {
  const db = await makeDBForTest(DDL, relations);
  const r = await rumble({ db, rest, search: true, context: (req) => ({ admin: req.headers.get("x-admin") === "1" }) });
  r.abilityBuilder.author.allow("read").when({ columns: ["id", "name"] });
  r.abilityBuilder.book.allow("read");
  r.abilityBuilder.book.allow("update").when((ctx) => (ctx.admin ? "allow" : undefined));
  r.object({ table: "author" });
  r.object({ table: "book" });
  r.query({ table: "author" });
  r.query({ table: "book" });
  r.countQuery({ table: "book" });
  r.mutationField("renameBook", {
    type: "Int!",
    args: { id: "String!", title: "String!" },
    resolve: async (_root, args, _ctx, { db: tools }) =>
      (await tools.book.update({ where: (b) => b.id.eq(args.id), set: { title: args.title } })).length,
  });
  r.queryField("fail", {
    type: "String",
    resolve: () => {
      throw new RumbleError("Nope.");
    },
  });
  return r;
}

const get = (r: Awaited<ReturnType<typeof makeInstance>>, path: string, init?: RequestInit) =>
  r.handle(new Request(`http://localhost${path}`, init));

describe("REST", () => {
  test("lists with where, orderBy and limit from the query string", async () => {
    const r = await makeInstance();
    const where = encodeURIComponent(JSON.stringify({ authorId: { eq: "a1" } }));
    const orderBy = encodeURIComponent(JSON.stringify({ pages: "asc" }));
    const res = await get(r, `/api/books?where=${where}&orderBy=${orderBy}&limit=1`);
    expect(res.status).toBe(200);
    expect(await res.json()).toEqual([{ id: "b2", title: "The Left Hand of Darkness", pages: 304, authorId: "a1" }]);
  });

  test("works with search, with the argument as JSON", async () => {
    const r = await makeInstance();
    const search = JSON.stringify({ term: "Small Gods", fields: ["title"] });
    const res = await get(r, `/api/books?search=${encodeURIComponent(search)}`);
    expect(res.status).toBe(200);
    expect(((await res.json()) as { id: string }[]).map((b) => b.id)).toEqual(["b3"]);
  });

  test("gets one row by its id in the path, 404 if there is none", async () => {
    const r = await makeInstance();
    const res = await get(r, "/api/book/b3");
    expect(await res.json()).toEqual({ id: "b3", title: "Small Gods", pages: 284, authorId: "a2" });
    expect((await get(r, "/api/book/nope")).status).toBe(404);
  });

  test("leaves out the columns the caller may not read", async () => {
    const r = await makeInstance();
    expect(await (await get(r, "/api/author/a1")).json()).toEqual({ id: "a1", name: "Ursula Le Guin", secret: null });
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
        headers: { "content-type": "application/json", ...(admin ? { "x-admin": "1" } : {}) },
        body: JSON.stringify({ id: "b1", title: "Renamed" }),
      });
    expect((await get(r, "/api/renameBook")).status).toBe(405);
    expect(await (await post(false)).json()).toBe(0);
    expect(await (await post(true)).json()).toBe(1);
    expect(((await (await get(r, "/api/book/b1")).json()) as any).title).toBe("Renamed");
  });

  test("errors keep the GraphQL shape with a fitting status", async () => {
    const r = await makeInstance();
    const fail = await get(r, "/api/fail");
    expect(fail.status).toBe(400);
    expect(((await fail.json()) as any).errors[0].message).toBe("Nope.");
    expect((await get(r, "/api/books?limit=many")).status).toBe(400);
    expect((await get(r, "/api/books?nope=1")).status).toBe(400);
    expect((await get(r, "/api/nothing")).status).toBe(404);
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
    const r = await makeInstance();
    const doc = (await (await get(r, "/api/openapi.json")).json()) as any;
    expect(doc.openapi).toBe("3.0.3");
    expect(Object.keys(doc.paths)).toEqual(
      expect.arrayContaining(["/api/books", "/api/book/{id}", "/api/booksCount", "/api/renameBook", "/api/fail"]),
    );
    expect(doc.paths["/api/book/{id}"].get.parameters[0]).toMatchObject({ name: "id", in: "path", required: true });
    expect(doc.paths["/api/renameBook"].post.requestBody.content["application/json"].schema.required).toEqual([
      "id",
      "title",
    ]);
    const item = doc.paths["/api/books"].get.responses["200"].content["application/json"].schema.items;
    expect(item.properties.pages).toEqual({ type: "integer" });
    expect(doc.components.schemas.BookWhereInputArgument.type).toBe("object");
    expect(r.openapi()).toEqual(doc);
  });

  test("is off unless enabled", async () => {
    const r = await makeInstance(false);
    expect((await get(r, "/api/books")).status).not.toBe(200);
  });
});
