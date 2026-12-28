import { describe, expect, test } from "bun:test";
import { defineRelations, eq } from "drizzle-orm";
import { drizzle } from "drizzle-orm/node-postgres";
import * as pg from "drizzle-orm/pg-core";
import { Pool } from "pg";
import { rumble } from "../lib/ts";
import { insideResolver } from "./insideResolver";

const connectionString =
  process.env.DATABASE_URL ??
  "postgresql://postgres:postgres@localhost:5432/postgres";

// Tables in their own Postgres schema (`pgSchema`), not on the search path.
describe("pgSchema tables", async () => {
  const name = `rumble_pgschema_${process.pid}`;
  const pool = new Pool({
    connectionString,
    max: 4,
    idleTimeoutMillis: 100,
    allowExitOnIdle: true,
  });

  await pool.query(`drop schema if exists ${name} cascade; create schema ${name};
    create table ${name}.authors (id text primary key, name text not null);
    create table ${name}.books (id text primary key, title text not null, "authorId" text not null references ${name}.authors(id));
    insert into ${name}.authors values ('a1', 'Ada'), ('a2', 'Bob');
    insert into ${name}.books values ('b1', 'One', 'a1'), ('b2', 'Two', 'a2');`);

  const s = pg.pgSchema(name);
  const authors = s.table("authors", {
    id: pg.text().primaryKey(),
    name: pg.text().notNull(),
  });

  const books = s.table("books", {
    id: pg.text().primaryKey(),
    title: pg.text().notNull(),
    authorId: pg.text().notNull(),
  });

  const relations = defineRelations({ authors, books }, (r) => ({
    authors: {
      books: r.many.books({ from: r.authors.id, to: r.books.authorId }),
    },
    books: {
      author: r.one.authors({ from: r.books.authorId, to: r.authors.id }),
    },
  }));

  const db = drizzle({ client: pool, relations });
  const r = await rumble({ db, context: () => ({ me: "a1" }) });
  r.abilities.authors.allow("read");

  r.abilities.books
    .allow(["read", "update"])
    .when(({ context: { me } }) => ({ where: (b) => b.authorId.eq(me) }));

  r.implementObject({ table: "authors" });
  r.implementObject({ table: "books" });
  r.implementQuery({ table: "authors" });
  r.implementQuery({ table: "books" });

  r.mutationField("retitle", {
    type: "Int",
    resolve: async ({ guarded }) => {
      const mine = await db
        .select()
        .from(books)
        .where((await guarded.books.sql("read"))());

      const updated = await guarded.books.update({
        where: (b) => b.id.eq("b1"),
        set: { title: "One!" },
      });

      return mine.length + updated.length;
    },
  });

  const run = (query: string) =>
    r.execute({ query }, { me: "a1" }) as Promise<any>;

  test("reads with relations and abilities", async () => {
    const res = await run(
      "{ authors(orderBy: { id: asc }) { name books { title } } }",
    );

    expect(res.errors).toBeUndefined();

    expect(res.data.authors).toEqual([
      { name: "Ada", books: [{ title: "One" }] },
      { name: "Bob", books: [] },
    ]);
  });

  test("writes and drizzle ability SQL", async () => {
    const res = await run("mutation { retitle }");
    expect(res.errors).toBeUndefined();
    expect(res.data.retitle).toBe(2);

    const [b1] = await db.select().from(books).where(eq(books.id, "b1"));
    expect(b1?.title).toBe("One!");
    await pool.query(`drop schema ${name} cascade`);
  });
});

test("a cascade reaches the table in the right schema, not one of the same name", async () => {
  const [shop, archive] = ["shop", "archive"].map(
    (name) => `rumble_${name}_${process.pid}`,
  ) as [string, string];

  const pool = new Pool({ connectionString });
  await pool.query(`
    drop schema if exists ${shop} cascade; create schema ${shop};
    drop schema if exists ${archive} cascade; create schema ${archive};
    create table ${shop}.authors (id text primary key);
    create table ${shop}.books (id text primary key, "authorId" text references ${shop}.authors on delete cascade);
    create table ${archive}.books (id text primary key, "authorId" text);
    insert into ${shop}.authors values ('a1');`);

  const books = {
    id: pg.text().primaryKey(),
    authorId: pg.text(),
  };

  const relations = defineRelations(
    {
      authors: pg.pgSchema(shop).table("authors", { id: books.id }),
      books: pg.pgSchema(shop).table("books", books),
      oldBooks: pg.pgSchema(archive).table("books", books),
    },
    () => ({}),
  );

  const announced: string[] = [];
  const r = await rumble({
    db: drizzle({ client: pool, relations }),
    pubsub: {
      publish: (message) => void announced.push(message),
      subscribe: () => {},
    },
  });

  try {
    r.abilities.authors.allow(["read", "delete"]);
    r.implementObject({ table: "authors" });
    await insideResolver(r)((guarded) =>
      guarded.authors.delete({ where: { id: "a1" } }),
    );

    await new Promise((done) => setTimeout(done, 50));
    const text = announced.join("\n");
    expect(text).toContain(`${shop}.authors`);
    expect(text).toContain(`${shop}.books`);
    expect(text).not.toContain(archive);
  } finally {
    await r.close();
    await pool.query(
      `drop schema ${shop} cascade; drop schema ${archive} cascade`,
    );
    await pool.end();
  }
});
