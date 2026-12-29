// What the log says at the start when searches will be slow, or can't work.

import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { until } from "./until";

const books = pg.pgTable("books", {
  id: pg.integer().primaryKey(),
  title: pg.text("book_title").notNull(),
  blurb: pg.varchar({ length: 200 }),
});

const TABLE = `create extension if not exists pg_trgm schema public;
  create table books (id integer primary key, book_title text not null, blurb varchar(200));
  insert into books select i, 'Title ' || md5(i::text), md5((i + 1)::text) from generate_series(1, 20000) i;`;

type Options = {
  indexes?: string;
  columns?: string[];
  prepare?: (db: any) => void;
  [option: string]: unknown;
};

async function make({ indexes = "", columns, prepare, ...options }: Options) {
  const db = await makeDBForTest(
    `${TABLE} ${indexes}; analyze books;`,
    defineRelations({ books }, () => ({})),
  );

  prepare?.(db);
  const warned: string[] = [];
  const errors: string[] = [];
  const warn = (_: unknown, message: string) => warned.push(message);
  const r: any = await rumble({
    db,
    search: true,
    logger: { logger: { ...console, info() {}, warn } },
    onError: (message: string) => void errors.push(message),
    ...options,
  });

  r.abilities.books.allow("read");
  r.implementObject({ table: "books", search: columns && { columns } });
  r.implementQuery({ table: "books" });
  const search = () =>
    r.execute(
      { query: '{ books(search: { term: "Title c4ca4238a0b9" }) { id } }' },
      {},
    );

  await r.execute({ query: "{ books(limit: 1) { id } }" }, {});
  return { db, warned, errors, search };
}

const trigram = (columns: string) =>
  `create index on books using gin (${columns})`;

describe("a missing trigram index", () => {
  test("is told, with the columns that lack it", async () => {
    const { warned } = await make({
      indexes: trigram("book_title gin_trgm_ops"),
    });

    await until(() => warned.length > 0);
    expect(warned).toHaveLength(1);
    expect(warned[0]).toContain("of the table `books` covers `blurb`,");
  });

  test.each<[string, string, number]>([
    [
      "an index for each column",
      `${trigram("book_title gin_trgm_ops")};
       create index on books using gist (blurb gist_trgm_ops)`,
      0,
    ],
    ["one for both", trigram("book_title gin_trgm_ops, blurb gin_trgm_ops"), 0],
    ["not an ordinary one", "create index on books (book_title, blurb)", 1],
    [
      "not one on an expression",
      trigram("lower(book_title) gin_trgm_ops, blurb gin_trgm_ops"),
      1,
    ],
    [
      "not one over some rows",
      `${trigram("book_title gin_trgm_ops, blurb gin_trgm_ops")} where id > 1`,
      1,
    ],
  ])("is not missing with %s", async (_, indexes, missing) => {
    const { warned } = await make({ indexes });
    await Bun.sleep(300);
    expect(warned).toHaveLength(missing);
  });

  test("concerns only what is searched, and can be ignored", async () => {
    const indexes = trigram("book_title gin_trgm_ops");
    const calls = [
      make({ indexes, columns: ["title"] }),
      make({ search: false }),
      make({ missingIndexWarnings: false }),
    ];

    const made = await Promise.all(calls);
    await Bun.sleep(300);
    expect(made.map(({ warned }) => warned)).toEqual([[], [], []]);
  });

  test("is what makes a search read the whole table", async () => {
    const statements: { text: string; values: unknown[] }[] = [];
    const record = (db: any) => {
      const query = db.$client.query.bind(db.$client);
      db.$client.query = (config: any, ...rest: any[]) => {
        if (config.text?.includes("%)")) {
          statements.push({ text: config.text, values: config.values });
        }

        return query(config, ...rest);
      };
    };

    const planOf = async (indexes: string) => {
      const { db, search } = await make({ indexes, prepare: record });
      expect((await search()).data.books[0]).toEqual({ id: "1" });
      const { text, values } = statements.pop()!;
      const plan = await db.$client.query({ text: `explain ${text}`, values });
      return JSON.stringify(plan.rows);
    };

    const both = trigram("book_title gin_trgm_ops, blurb gin_trgm_ops");
    expect(await planOf(both)).not.toContain("Seq Scan");
    expect(await planOf(trigram("book_title gin_trgm_ops"))).toContain(
      "Seq Scan",
    );
  });
});

test("without pg_trgm the log says so, and searches work once it is there", async () => {
  let isInstalled = false;
  const { warned, errors, search } = await make({
    missingIndexWarnings: false,
    prepare: (db) => {
      const query = db.$client.query.bind(db.$client);
      db.$client.query = (config: any, ...rest: any[]) => {
        const text = config.text ?? "";
        if (!isInstalled && text.includes("CREATE EXTENSION")) {
          return Promise.reject(new Error("permission denied"));
        }

        const hides = !isInstalled && text.includes("pg_extension");
        return hides
          ? query({ ...config, text: `${text} AND false` }, ...rest)
          : query(config, ...rest);
      };
    },
  });

  const missing = "searches fail: the database lacks the extension pg_trgm";
  await until(() => warned.length > 0);
  expect(warned).toEqual([expect.stringContaining(missing)]);

  const { errors: refused } = await search();
  expect(refused[0].message).toBe("Unexpected error.");
  expect(errors).toEqual([expect.stringContaining(missing)]);

  isInstalled = true;
  expect((await search()).data.books[0]).toEqual({ id: "1" });
});
