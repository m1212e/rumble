import { describe, expect, test } from "bun:test";
import { defineRelations, sql } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

// Ported from search.postgres.test.ts and searchColumns.test.ts.

const author = pg.pgTable("author", {
  id: pg.text().primaryKey(),
  name: pg.text().notNull(),
  bio: pg.text(),
  born: pg.integer(),
});

const book = pg.pgTable("book", {
  id: pg.text().primaryKey(),
  title: pg.text().notNull(),
  blurb: pg.text(),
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
  create table author ("id" text primary key, "name" text not null, "bio" text, "born" integer);
  create table book ("id" text primary key, "title" text not null, "blurb" text, "authorId" text not null);
  insert into author values ('a1', 'Ursula Le Guin', 'Wrote about anarchist moons', 1929),
                            ('a2', 'Terry Pratchett', 'Wrote about a flat world', 1948);
  insert into book values ('b1', 'The Dispossessed', 'An anarchist moon', 'a1'),
                          ('b2', 'The Left Hand of Darkness', 'Small gods of winter', 'a1'),
                          ('b3', 'Small Gods', 'A tortoise and a prophet', 'a2');
`;

type Columns = "id" | "name" | "bio" | "born";

type Options = {
  /**
   * the option of `rumble()`
   */
  search?: boolean;
  authorSearch?: false | { columns: Columns[] };
  bookSearch?: false | { columns: ("id" | "title" | "blurb" | "authorId")[] };

  /**
   * the author columns the caller may read; all without
   */
  authorColumns?: Columns[];
};

async function makeInstance({
  search = true,
  authorSearch,
  bookSearch,
  authorColumns,
}: Options = {}) {
  const db = await makeDBForTest(DDL, relations);
  const r = await rumble({ db, search });
  if (authorColumns) {
    r.abilities.author.allow("read").when({ columns: authorColumns });
  } else {
    r.abilities.author.allow("read");
  }

  r.abilities.book.allow("read");
  r.implementObject({ table: "author", search: authorSearch });
  r.implementObject({ table: "book", search: bookSearch });
  r.implementQuery({ table: "author" });
  r.implementQuery({ table: "book" });
  return r;
}

const runner = async (options: Options = {}) => {
  const r = await makeInstance(options);

  return (query: string, variables: Record<string, unknown> = {}) =>
    r.execute({ query, variables }, {}) as Promise<any>;
};

const BOOKS = `query ($search: BookSearchInputArgument) { books(search: $search) { id } }`;
const AUTHORS = `query ($search: AuthorSearchInputArgument) { authors(search: $search) { id } }`;
const ids = (rows: { id: string }[]) => rows.map((r) => r.id);

describe("search", () => {
  test("ranks the closest match first", async () => {
    const result = await (await runner())(BOOKS, {
      search: { term: "The Dispossessed" },
    });

    expect(result.errors).toBeUndefined();
    expect(result.data.books[0].id).toBe("b1");
  });

  test("works with a relation and a limit in the selection", async () => {
    const result = await (await runner())(
      `query ($search: BookSearchInputArgument) { books(search: $search, limit: 2) { id author { id } } }`,
      { search: { term: "Small Gods" } },
    );

    expect(result.errors).toBeUndefined();
    expect(result.data.books[0]).toEqual({ id: "b3", author: { id: "a2" } });
  });

  test("keeps the client's order first", async () => {
    const result = await (await runner())(
      `{ books(search: { term: "Small Gods" }, orderBy: { authorId: desc }) { id } }`,
    );

    expect(result.errors).toBeUndefined();
    expect(ids(result.data.books)).toEqual(["b3", "b2"]);
  });

  test("a single field outside of a list is the only one searched", async () => {
    // only the title has it
    const search = { term: "Dispossessed" };
    const run = await runner();
    const found = async (fields: unknown) => {
      const result = await run(BOOKS, { search: { ...search, fields } });
      expect(result.errors).toBeUndefined();
      return ids(result.data.books);
    };

    expect(await found("title")).toEqual(["b1"]);
    expect(await found("blurb")).toEqual([]);
  });

  test("a term of more than 1000 characters is refused", async () => {
    const run = await runner();
    const long = await run(BOOKS, { search: { term: "é".repeat(1000) } });
    expect(long.errors).toBeUndefined();

    const longer = await run(BOOKS, { search: { term: "é".repeat(1001) } });
    expect(longer.errors[0].message).toContain("at most 1000 characters");
    expect(longer.errors[0].extensions.code).toBe("BAD_REQUEST");
  });

  test("an empty term does not filter", async () => {
    const result = await (await runner())(BOOKS, { search: { term: "" } });
    expect(result.data.books).toHaveLength(3);
  });

  describe("the columns an object names", () => {
    test("a term only an unnamed column holds finds nothing", async () => {
      const result = await (
        await runner({ bookSearch: { columns: ["title"] } })
      )(BOOKS, {
        search: { term: "A tortoise and a prophet" },
      });

      expect(result.errors).toBeUndefined();
      expect(result.data.books).toEqual([]);
    });

    test("only the named columns count for the ranking", async () => {
      const result = await (
        await runner({ bookSearch: { columns: ["title"] } })
      )(BOOKS, {
        search: { term: "Small Gods" },
      });

      expect(ids(result.data.books)).toEqual(["b3"]);
    });

    test("apply to the relation fields leading to the table", async () => {
      const result = await (
        await runner({ bookSearch: { columns: ["title"] } })
      )(
        `query ($search: BookSearchInputArgument) { authors { books(search: $search) { id } } }`,
        { search: { term: "An anarchist moon" } },
      );

      expect(result.errors).toBeUndefined();
      expect(result.data.authors).toHaveLength(2);

      for (const a of result.data.authors) {
        expect(a.books).toEqual([]);
      }
    });

    test("leave out a column the caller may not read", async () => {
      const run = await runner({
        authorSearch: { columns: ["name", "bio"] },
        authorColumns: ["id", "name"],
      });

      const byBio = await run(AUTHORS, {
        search: { term: "Wrote about a flat world" },
      });

      expect(byBio.errors).toBeUndefined();
      expect(byBio.data.authors).toEqual([]);

      const byName = await run(AUTHORS, {
        search: { term: "Terry Pratchett" },
      });

      expect(ids(byName.data.authors)).toEqual(["a2"]);
    });

    test("none of which the caller may read find no rows, not every row", async () => {
      const result = await (
        await runner({
          authorSearch: { columns: ["bio"] },
          authorColumns: ["id", "name"],
        })
      )(AUTHORS, { search: { term: "Wrote about a flat world" } });

      expect(result.errors).toBeUndefined();
      expect(result.data.authors).toEqual([]);
    });
  });

  describe("the fields a client names", () => {
    test("narrow the search to them", async () => {
      const result = await (await runner())(BOOKS, {
        search: { term: "Small Gods", fields: ["title"] },
      });

      expect(result.errors).toBeUndefined();
      expect(ids(result.data.books)).toEqual(["b3"]);
    });

    test("work as an inline literal too", async () => {
      const result = await (await runner())(
        `{ books(search: { term: "Small Gods", fields: [blurb] }) { id } }`,
      );

      expect(result.errors).toBeUndefined();
      expect(ids(result.data.books)).toEqual(["b2"]);
    });

    test("cannot name a column the server does not search", async () => {
      const result = await (
        await runner({ bookSearch: { columns: ["title"] } })
      )(BOOKS, {
        search: {
          term: "A tortoise and a prophet",
          fields: ["title", "blurb"],
        },
      });

      expect(result.errors?.[0]?.message).toMatch(/blurb/);
    });

    test("cannot add a column the caller may not read", async () => {
      const result = await (await runner({ authorColumns: ["id", "name"] }))(
        AUTHORS,
        {
          search: { term: "Wrote about a flat world", fields: ["bio"] },
        },
      );

      expect(result.errors).toBeUndefined();
      expect(result.data.authors).toEqual([]);
    });

    test("an empty list finds no rows, not every row", async () => {
      const result = await (await runner())(BOOKS, {
        search: { term: "Small Gods", fields: [] },
      });

      expect(result.errors).toBeUndefined();
      expect(result.data.books).toEqual([]);
    });

    test("apply to the relation fields too", async () => {
      const result = await (await runner())(
        `query ($search: BookSearchInputArgument) { authors(where: { id: { eq: "a1" } }) { books(search: $search) { id } } }`,
        { search: { term: "Small Gods", fields: ["title"] } },
      );

      expect(result.errors).toBeUndefined();
      // b2 has it only in its blurb
      expect(result.data.authors[0].books).toEqual([]);
    });
  });

  describe("schema", () => {
    const argsOf = (sdl: string, type: string, field: string) =>
      sdl.match(
        new RegExp(`type ${type} \\{[^}]*\\n\\s*${field}(\\([^)]*\\))?`),
      )?.[1] ?? "";

    test("a column the table does not have throws", async () => {
      await expect(
        makeInstance({ bookSearch: { columns: ["nope" as any] } }).then((r) =>
          r.sdl(),
        ),
      ).rejects.toThrow(/nope/);
    });

    test("a column that is not text throws", async () => {
      await expect(
        makeInstance({ authorSearch: { columns: ["born"] } }).then((r) =>
          r.sdl(),
        ),
      ).rejects.toThrow(/born/);
    });

    test("an empty column list throws", async () => {
      await expect(
        makeInstance({ authorSearch: { columns: [] } }).then((r) => r.sdl()),
      ).rejects.toThrow(/no columns/);
    });

    test("`false` removes the argument from the list query and the relations", async () => {
      const sdl = (await makeInstance({ bookSearch: false })).sdl();
      expect(argsOf(sdl, "Query", "books")).not.toContain("search");
      expect(argsOf(sdl, "Author", "books")).not.toContain("search");
      expect(argsOf(sdl, "Query", "authors")).toContain("search:");
      expect(sdl).not.toContain("BookSearchInputArgument");
    });

    test("is off unless `rumble()` turns it on", async () => {
      const db = await makeDBForTest(DDL, relations);
      for (const [options, isOn] of [
        [{}, false],
        [{ search: undefined }, false],
        [{ search: false }, false],
        [{ search: true }, true],
        [{ search: {} }, true],
      ] as const) {
        const r = await rumble({ db, ...options });
        r.abilities.book.allow("read");
        r.implementObject({ table: "book" });
        r.implementObject({ table: "author" });
        r.implementQuery({ table: "book" });
        expect(r.sdl().includes("search")).toBe(isOn);
      }
    });

    test("columns named without turning it on throw", async () => {
      const r = await makeInstance({
        search: false,
        bookSearch: { columns: ["title"] },
      });

      expect(() => r.sdl()).toThrow("names columns, but search is off");
    });

    test("offers every text column by default, only the named ones otherwise", async () => {
      const all = (await makeInstance()).sdl();
      expect(all).toMatch(
        /enum AuthorSearchFieldEnum \{\s*id\s*name\s*bio\s*\}/,
      );

      const some = (
        await makeInstance({ authorSearch: { columns: ["name"] } })
      ).sdl();

      expect(some).toMatch(/enum AuthorSearchFieldEnum \{\s*name\s*\}/);
    });
  });
});

test("the threshold holds on every connection", async () => {
  const db = await makeDBForTest(DDL, relations);
  const r = await rumble({ db, search: { threshold: 0.9 } });
  r.abilities.book.allow("read");
  r.implementObject({ table: "author" });
  r.implementObject({ table: "book" });
  r.implementQuery({ table: "book" });

  // requests of their own at the same time take connections of their own
  const found = await Promise.all(
    Array.from({ length: 8 }, (_, i) =>
      r.execute(
        { query: `{ book${i}: books(search: { term: "Smal Gods" }) { id } }` },
        {},
      ),
    ),
  );

  expect(found.flatMap((f) => f.errors ?? [])).toEqual([]);
  const rows = found.flatMap(({ data }) => Object.values(data as object));
  expect(rows).toEqual(Array(8).fill([]));

  // and only for the engine's own statements
  const { rows: shown } = await db.execute<object>(
    sql`show pg_trgm.similarity_threshold`,
  );

  expect(shown).toEqual([{ "pg_trgm.similarity_threshold": "0.3" }]);
});
