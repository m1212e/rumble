// The arguments of a list: pages, and the same arguments in another order or
// another shape, for lists read with one statement and level by level.
import { describe, expect, test } from "bun:test";
import { defineRelations, sql } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { byLevels } from "./byLevels";
import { makeDBForTest } from "./db/db";

const shelves = pg.pgTable("shelves", {
  id: pg.text().primaryKey(),
});

const books = pg.pgTable("books", {
  id: pg.integer().primaryKey(),
  title: pg.text().notNull(),
  pages: pg.integer(),
  copies: pg.integer().notNull(),
  shelfId: pg.text("shelf_id").notNull(),
});

const db = await makeDBForTest(
  `create table shelves (id text primary key);
   create table books (id integer primary key, title text not null, pages integer,
     copies integer not null, shelf_id text not null);
   insert into shelves values ('a'), ('b'), ('empty');

   -- few numbers of pages and copies, so that books share them
   insert into books select i, 'Book ' || i, nullif(i * 7 % 5, 0), i * 3 % 4,
     case when i % 3 = 0 then 'a' else 'b' end from generate_series(1, 40) i;
   insert into books values (41, 'garden', 1, 9, 'a'), (42, 'gardens', 2, 8, 'b'),
     (43, 'gardening', 3, 7, 'a');

   -- Postgres now returns every third book last, not in the order of the ids
   update books set title = title where id % 3 = 0;`,
  defineRelations({ shelves, books }, (r) => ({
    shelves: {
      books: r.many.books({ from: r.shelves.id, to: r.books.shelfId }),
    },
    books: {
      shelf: r.one.shelves({ from: r.books.shelfId, to: r.shelves.id }),
    },
  })),
);

type DB = typeof db;

async function makeInstance(on: { db: DB } = { db }) {
  const r = await rumble({ ...on, rest: true, search: true });
  for (const table of ["shelves", "books"] as const) {
    r.abilities[table].allow("read");
    r.implementObject({ table });
    r.implementQuery({ table });
  }

  return r;
}

const r = await makeInstance();
const leveled = await makeInstance(byLevels(db));

/**
 * The ways lists are read.
 */
const WAYS = [
  ["with one statement", r],
  ["level by level", leveled],
] as const;

// leaves nothing out, but makes the engine cut the pages itself
const filtered = await makeInstance();
filtered.abilities.books.filter("read").by(({ entities }) => entities);

const run = async (query: string, variables?: any, on: any = r) => {
  const { data, errors } = await on.execute({ query, variables }, {});
  expect(errors).toBeUndefined();
  return data;
};

const ids = (rows: { id: string }[]) => rows.map((row) => Number(row.id));

/**
 * The ids of the books in the order and part a statement gives them.
 */
const bySql = async (rest: string) => {
  const { rows } = await db.execute<{ id: number }>(
    sql.raw(`select id from books ${rest}`),
  );

  return rows.map((row) => row.id);
};

describe("pages", () => {
  test.each(WAYS)("one after another make up the list, %s", async (_, on) => {
    const all = await bySql("order by pages desc, id");

    for (const size of [1, 7, 20]) {
      const pages = [];
      for (let offset = 0; offset < all.length + size; offset += size) {
        const { books } = await run(
          `{ books(orderBy: { pages: desc, id: asc }, limit: ${size}, offset: ${offset}) { id } }`,
          {},
          on,
        );

        pages.push(...ids(books));
      }

      expect(pages).toEqual(all);
    }
  });

  test.each(WAYS)(
    "of related rows count for each parent, %s",
    async (_, on) => {
      const { shelves } = await run(
        `{
      shelves(orderBy: { id: asc }) {
        id books(orderBy: { copies: desc, id: asc }, limit: 5, offset: 3) { id }
      }
    }`,
        {},
        on,
      );

      const page = (shelf: string) =>
        bySql(
          `where shelf_id = '${shelf}' order by copies desc, id limit 5 offset 3`,
        );

      expect(shelves.map((s: any) => [s.id, ids(s.books)])).toEqual([
        ["a", await page("a")],
        ["b", await page("b")],
        ["empty", []],
      ]);
    },
  );

  test.each(WAYS)(
    "have every row once, even if the order leaves it open, %s",
    async (_, on) => {
      const pages = [];
      for (let offset = 0; offset < 43; offset += 4) {
        const { books } = await run(
          `{ books(orderBy: { copies: asc }, limit: 4, offset: ${offset}) { id } }`,
          {},
          on,
        );

        pages.push(...ids(books));
      }

      expect(pages).toEqual(await bySql("order by copies, id"));
    },
  );

  test.each(WAYS)("without an order go by the key, %s", async (_, on) => {
    const read = async (args: string) => {
      const { books, shelves } = await run(
        `{
          books(${args}) { id }
          shelves(where: { id: { eq: "a" } }) { books(${args}) { id } }
        }`,
        {},
        on,
      );

      return [ids(books), ids(shelves[0].books)];
    };

    // the first page often comes without an offset
    for (const [args, page] of [
      ["limit: 4", "limit 4"],
      ["limit: 4, offset: 4", "limit 4 offset 4"],
      ["offset: 8", "offset 8"],
      ["limit: 4, orderBy: {}", "limit 4"],
    ]) {
      expect(await read(args)).toEqual([
        await bySql(`order by id ${page}`),
        await bySql(`where shelf_id = 'a' order by id ${page}`),
      ]);
    }
  });

  test.each(WAYS)("are the only lists sorted by the key, %s", async (_, on) => {
    const { books } = await run("{ books { id } }", {}, on);
    expect(ids(books)).toEqual(await bySql(""));
    expect(ids(books)).not.toEqual(await bySql("order by id"));
  });

  test("have every row once with an application filter, even if the order leaves it open", async () => {
    const pages = [];
    for (let offset = 0; offset < 43; offset += 4) {
      const { books } = await run(
        `{ books(orderBy: { copies: asc }, limit: 4, offset: ${offset}) { id } }`,
        {},
        filtered,
      );

      pages.push(...ids(books));
    }

    expect(pages.sort((a, b) => a - b)).toEqual(await bySql("order by id"));
  });

  test.each(WAYS)("may be empty or larger than the list, %s", async (_, on) => {
    const page = async (args: string) => {
      const { books } = await run(
        `{ books(orderBy: { id: asc }, ${args}) { id } }`,
        {},
        on,
      );

      return ids(books);
    };

    expect(await page("limit: 0")).toEqual([]);
    expect(await page("limit: 2147483647, offset: 41")).toEqual([42, 43]);
    expect(await page("offset: 43")).toEqual([]);
    expect(await page("limit: 5, offset: 2147483647")).toEqual([]);
  });

  test("with a negative limit are the same on both ways to read", async () => {
    const { books } = await run("{ books(limit: -1) { id } }");
    expect(
      (await run("{ books(limit: -1) { id } }", {}, leveled)).books,
    ).toEqual(books);
  });
});

describe("the order of the arguments", () => {
  test("search after the others keeps the filter and the client's order", async () => {
    const { books } = await run(
      `{ books(where: { shelfId: { eq: "a" } }, orderBy: { copies: asc }, search: { term: "garden" }) { id } }`,
    );

    expect(ids(books)).toEqual([43, 41]);
  });

  test("search before a filter still searches", async () => {
    const { books } = await run(
      `{ books(search: { term: "garden" }, where: { shelfId: { eq: "a" } }) { id } }`,
    );

    expect(ids(books)).toEqual([41, 43]);
  });

  test("search before an order still keeps the client's order", async () => {
    const { books } = await run(
      `{ books(search: { term: "garden" }, orderBy: { copies: asc }) { id } }`,
    );

    expect(ids(books)).toEqual([43, 42, 41]);
  });
});

describe("the keys of an order", async () => {
  // sorted by `copies` first the list starts with other books
  const expected = await bySql("order by pages, copies desc, id limit 5");
  const orderBy = { pages: "asc", copies: "desc", id: "asc" };

  test("apply in the order of the query", async () => {
    const { books } = await run(
      "{ books(orderBy: { pages: asc, copies: desc, id: asc }, limit: 5) { id } }",
    );

    expect(ids(books)).toEqual(expected);
  });

  test("apply in the order of a variable", async () => {
    const { books } = await run(
      "query ($orderBy: BookOrderInputArgument) { books(orderBy: $orderBy, limit: 5) { id } }",
      { orderBy },
    );

    expect(ids(books)).toEqual(expected);
  });

  test.each(WAYS)(
    "apply as far as THEN says, whatever the order of the text, %s",
    async (_, on) => {
      for (const order of [
        "{ pages: asc, THEN: { copies: desc, THEN: { id: asc } } }",
        "{ THEN: { THEN: { id: asc }, copies: desc }, pages: asc }",
        "{ pages: asc, copies: desc, THEN: { id: asc } }",
        "{ THEN: { pages: asc, copies: desc, id: asc } }",
        "{ pages: asc, copies: desc, id: asc, THEN: {} }",
        "{ pages: asc, copies: desc, id: asc, THEN: null }",
      ]) {
        const { books } = await run(
          `{ books(orderBy: ${order}, limit: 5) { id } }`,
          {},
          on,
        );

        expect({ order, ids: ids(books) }).toEqual({ order, ids: expected });
      }
    },
  );

  test("apply in the order of a REST request", async () => {
    const response = await r.handle(
      new Request("http://localhost/api/books", {
        method: "QUERY",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ orderBy, limit: 5 }),
      }),
    );

    expect(ids(await response.json())).toEqual(expected);
  });
});

describe("filters of another shape", () => {
  test("are refused", async () => {
    const shapes = ['"a"', "[1]", "{ shelf: 2 }", "{ OR: [5] }"];
    const answers = await Promise.all(
      shapes.map((where) =>
        r.execute({ query: `{ books(where: ${where}) { id } }` }, {}),
      ),
    );

    expect(shapes.filter((_, i) => !answers[i]!.errors)).toEqual([]);
  });

  // GraphQL reads one value where a list is expected as a list of one.
  test("one condition in OR is a list of one", async () => {
    const list = await run(
      '{ books(where: { OR: [{ shelf: { id: { eq: "a" } } }] }) { id } }',
    );

    const single = await run(
      '{ books(where: { OR: { shelf: { id: { eq: "a" } } } }) { id } }',
    );

    expect(single).toEqual(list);
  });
});

describe("values", () => {
  test("a list of more values than a statement has parameters", async () => {
    const many = Array.from({ length: 70_000 }, (_, i) => String(i + 40));
    const query =
      "query ($ids: [ID!]!) { books(where: { id: { in: $ids } }, orderBy: { id: asc }) { id } }";

    const { books } = await run(query, { ids: many });
    expect(ids(books)).toEqual([40, 41, 42, 43]);
  });

  test("a time in another zone is the same moment in a column without one", async () => {
    const visits = pg.pgTable("visits", {
      id: pg.integer().primaryKey(),
      at: pg.timestamp().notNull(),
    });

    const db = await makeDBForTest(
      `create table visits (id integer primary key, at timestamp not null);
       insert into visits values (1, '2024-03-01 12:00'), (2, '2024-03-01 14:00');`,
      defineRelations({ visits }, () => ({})),
    );

    const r = await rumble({ db });
    r.abilities.visits.allow("read");
    r.implementObject({ table: "visits" });
    r.implementQuery({ table: "visits" });
    const at = async (text: string) =>
      (await run(`{ visits(where: { at: { eq: "${text}" } }) { id } }`, {}, r))
        .visits;

    expect(await at("2024-03-01T14:00:00+02:00")).toEqual([{ id: "1" }]);
    expect(await at("2024-03-01T14:00:00Z")).toEqual([{ id: "2" }]);
    expect(await at("2024-03-01T14:00:00")).toEqual([{ id: "2" }]);
  });
});

test("rows a resolver returns are not cut to the limit of lists", async () => {
  const r = await rumble({ db, defaultLimit: 2 });
  r.abilities.books.allow("read");
  const Book = r.implementObject({ table: "books" });
  r.implementQuery({ table: "books" });
  r.queryField("chosen", {
    type: [Book],
    resolve: ({ guarded }) => guarded.books.findMany({ limit: 5 }),
  });

  const { books, chosen } = await run("{ books { id } chosen { id } }", {}, r);
  expect([books.length, chosen.length]).toEqual([2, 5]);
});
