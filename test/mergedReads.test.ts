// Reads of resolvers that run side by side go to the database together, and
// `sharedReads` turns each kind of merging off.

import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

const posts = pg.pgTable("posts", {
  id: pg.integer().primaryKey(),
  title: pg.text(),
});

const comments = pg.pgTable("comments", {
  id: pg.integer().primaryKey(),
  postId: pg.integer(),
  owner: pg.text(),
});

/** Reading the row 2 divides by zero. */
const ratios = pg.pgTable("ratios", {
  id: pg.integer().primaryKey(),
  ratio: pg.integer(),
});

type SharedReads = Parameters<typeof rumble>[0]["sharedReads"];

type Context = { me: string };

async function setup(sharedReads?: SharedReads) {
  const db = await makeDBForTest(
    `create table posts (id integer primary key, title text);
     insert into posts select n, 'post ' || n from generate_series(1, 5) n;
     create table comments (id integer primary key, "postId" integer, owner text);
     insert into comments
       select n, 1 + n % 5, case when n <= 10 then 'ann' else 'bob' end
       from generate_series(1, 20) n;
     create view ratios as select n as id, 10 / (n - 2) as ratio from generate_series(1, 5) n;`,
    defineRelations({ posts, comments, ratios }, () => ({})),
  );

  const r = await rumble<typeof db, Context>({
    db,
    ...(sharedReads === undefined ? {} : { sharedReads }),
  });
  r.abilities.posts.allow(["read", "update"]);
  r.abilities.ratios.allow("read");
  r.abilities.comments
    .allow("read")
    .when(({ context: { me } }) => ({ where: { owner: me } }));

  const Comment = r.implementObject({ table: "comments" });
  r.implementObject({
    table: "posts",
    fields: (t) => ({
      newest: t.field({
        type: ["Int"],
        resolve: async ({ parent, guarded }) => {
          const found = await guarded.comments.findMany({
            where: { postId: parent.id },
            orderBy: { id: "desc" },
          });
          return found.map((comment) => comment.id);
        },
      }),
      first: t.field({
        type: Comment,
        nullable: true,
        resolve: ({ parent, guarded }) =>
          guarded.comments.findFirst({
            where: { postId: parent.id },
            orderBy: { id: "asc" },
          }),
      }),
      ratio: t.field({
        type: "Int",
        nullable: true,
        resolve: async ({ parent, guarded }) =>
          (await guarded.ratios.findFirst({ where: { id: parent.id } }))?.ratio,
      }),
    }),
  });
  r.implementQuery({ table: "posts" });
  r.queryField("owned", {
    type: ["Int"],
    resolve: async ({ guarded }) => {
      const found = await guarded.comments.findMany({ orderBy: { id: "asc" } });
      return found.map((comment) => comment.id);
    },
  });
  r.mutationField("inTransaction", {
    type: ["Int"],
    resolve: ({ transaction }) =>
      transaction(async ({ guarded }) => {
        const reads = [1, 2, 3].map((postId) =>
          guarded.comments.findMany({ where: { postId } }),
        );
        return (await Promise.all(reads)).map((found) => found.length);
      }),
  });

  /** The answer, and how many statements read `table` for it. */
  const ask = async (query: string, table = "comments", times = 1) => {
    db.statements.length = 0;
    const answers = await Promise.all(
      Array.from({ length: times }, () => r.execute({ query }, { me: "ann" })),
    );
    const reads = db.statements.filter((sql) => sql.includes(`"${table}"`));
    return { ...(answers[0] as any), reads: reads.length };
  };

  return { r, db, ask };
}

const NEWEST = "{ posts(orderBy: { id: asc }) { newest } }";
const NEWEST_IDS = [
  [10, 5],
  [6, 1],
  [7, 2],
  [8, 3],
  [9, 4],
];

const newest = ({ data }: any) => data.posts.map((post: any) => post.newest);

describe("reads of the resolvers of a list", () => {
  test("`findMany` sends one statement, and each row gets its own in order", async () => {
    const { ask } = await setup();
    const answer = await ask(NEWEST);

    expect(newest(answer)).toEqual(NEWEST_IDS);
    expect(answer.reads).toBe(1);
  });

  test("`findFirst` whose row is the answer sends one more at most", async () => {
    const { ask } = await setup();
    const { data, reads } = await ask(
      "{ posts(orderBy: { id: asc }) { first { id owner } } }",
    );

    expect(data.posts.map((post: any) => post.first.id)).toEqual([
      "5",
      "1",
      "2",
      "3",
      "4",
    ]);
    expect(reads).toBeLessThanOrEqual(2);
  });

  test("a read that fails doesn't fail the others", async () => {
    const { ask } = await setup();
    const { data, errors } = await ask(
      "{ posts(orderBy: { id: asc }) { ratio } }",
      "ratios",
    );

    expect(data.posts.map((post: any) => post.ratio)).toEqual([
      -10,
      null,
      10,
      5,
      3,
    ]);
    expect(errors.map((error: any) => error.path)).toEqual([
      ["posts", 1, "ratio"],
    ]);
  });

  test("in a transaction, each is sent on its connection as before", async () => {
    const { ask } = await setup();
    const { data, reads } = await ask("mutation { inTransaction }");

    expect(data.inTransaction).toEqual([2, 2, 2]);
    expect(reads).toBe(3);
  });

  test("callers with other rows share a statement, not the rows", async () => {
    const { r, db } = await setup();
    db.statements.length = 0;
    const query = "{ owned }";
    const answers = await Promise.all(
      ["ann", "bob"].map((me) => r.execute({ query }, { me })),
    );

    expect(answers.map(({ data }: any) => data.owned)).toEqual([
      [1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
      [11, 12, 13, 14, 15, 16, 17, 18, 19, 20],
    ]);
    expect(db.statements).toHaveLength(1);
  });
});

describe("`sharedReads`", () => {
  test.each([
    { options: true, one: 1, equal: 1 },
    { options: {}, one: 1, equal: 1 },
    { options: { mergeParameters: false }, one: 5, equal: 5 },
    { options: { hostReads: false }, one: 5, equal: 15 },
    { options: false, one: 5, equal: 15 },
  ])(
    "$options: $one statements, $equal for three requests",
    async ({ options, one, equal }) => {
      const { ask } = await setup(options);
      const single = await ask(NEWEST);
      expect(newest(single)).toEqual(NEWEST_IDS);
      expect(single.reads).toBe(one);

      const three = await ask(NEWEST, "comments", 3);
      expect(newest(three)).toEqual(NEWEST_IDS);
      expect(three.reads).toBe(equal);
    },
  );

  test.each([
    [undefined, 1],
    [{ hostReads: false }, 1],
    [{ mergeParameters: false }, 1],
    [false, 3],
  ] as const)(
    "%o: three equal queries of clients send %d",
    async (options, reads) => {
      const { ask } = await setup(options);
      expect((await ask("{ posts { id } }", "posts", 3)).reads).toBe(reads);
    },
  );
});
