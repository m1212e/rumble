// Planned reads (7531058): a read selects the columns the query asks for,
// the keys, and the columns relations join on; all columns only where host
// code sees the row. The values still decode to the right types.
import { describe, expect, test } from "bun:test";
import { rumble } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";

const setup = async () => {
  const seeded = await makeSeededDBInstanceForTest();
  const r = await rumble({ db: seeded.db, context: () => ({}) });
  r.abilities.posts.allow("read");
  r.abilities.users.allow("read");
  r.abilities.comments.allow("read");
  r.implementObject({ table: "posts" });
  r.implementObject({ table: "users" });
  r.implementObject({ table: "comments" });
  r.implementQuery({ table: "posts" });
  r.implementQuery({ table: "comments" });

  /**
   * The statements one query sends, and its data.
   */
  const read = async (query: string) => {
    const before = seeded.statements.length;
    const res: any = await r.execute({ query }, {});
    expect(res.errors).toBeUndefined();

    const reads = seeded.statements
      .slice(before)
      .filter((s) => s.includes("json_agg"));

    return { data: res.data, reads };
  };

  return { r, read, ...seeded };
};

/**
 * The columns of `table` a statement selects, by its alias.
 */
const selected = (sql: string, alias: string) =>
  [...sql.matchAll(new RegExp(`${alias}\\."(\\w+)"`, "g"))].map((m) => m[1]);

describe("planned reads", () => {
  test("only the asked columns", async () => {
    const { read, data } = await setup();
    const { data: out, reads } = await read(
      "{ posts(limit: 1, orderBy: { id: asc }) { id } }",
    );

    expect(reads.length).toBe(1);

    const sql = reads[0]!;
    expect(sql).toMatch(/json_build_array\(r1\."id"\) AS r/);

    for (const col of ["title", "text", "ownerId"]) {
      expect(sql).not.toContain(`"${col}"`);
    }

    const first = [...data.posts].sort((a, b) => (a.id < b.id ? -1 : 1))[0]!;
    expect(out.posts).toEqual([{ id: first.id }]);
  });

  test("keys and join columns come along, the rest stays out", async () => {
    const { read, data } = await setup();
    const { data: out, reads } = await read(
      "{ posts(limit: 3, orderBy: { id: asc }) { title author { firstName } } }",
    );

    expect(reads.length).toBe(1);

    const sql = reads[0]!;
    // the post's key and the column the author joins on, not its text
    expect(new Set(selected(sql, "r1"))).toEqual(
      new Set(["id", "title", "ownerId"]),
    );

    // the author's key and the asked name: no email, no lastName
    expect(sql).not.toContain('"email"');
    expect(sql).not.toContain('"lastName"');

    // keys stay hidden in the result, and the values are right
    const users = new Map(data.users.map((u) => [u.id, u]));
    const posts = [...data.posts]
      .sort((a, b) => (a.id < b.id ? -1 : 1))
      .slice(0, 3);

    expect(out.posts).toEqual(
      posts.map((p) => ({
        title: p.title,
        author: { firstName: users.get(p.ownerId!)!.firstName },
      })),
    );
  });

  test("a many relation joins on the parent's key", async () => {
    const { read, data } = await setup();
    const post = data.posts.find((p) =>
      data.comments.some((c) => c.postId === p.id),
    )!;

    const { data: out, reads } = await read(
      `{ posts(where: { id: { eq: "${post.id}" } }) { comments(orderBy: { id: asc }) { text } } }`,
    );

    expect(reads.length).toBe(1);
    expect(reads[0]).not.toContain('"published"');
    expect(reads[0]).not.toContain('"someNumber"');

    const texts = data.comments
      .filter((c) => c.postId === post.id)
      .sort((a, b) => (a.id < b.id ? -1 : 1))
      .map((c) => ({ text: c.text }));

    expect(out.posts).toEqual([{ comments: texts }]);
  });

  test("an application filter sees whole rows", async () => {
    const { r, read, data } = await setup();
    let seen: any[] = [];
    r.abilities.posts.filter("read").by(({ entities }) => {
      seen = entities;
      return entities.filter((p: any) => p.text.length > 0);
    });

    const { data: out } = await read(
      "{ posts(limit: 2, orderBy: { id: asc }) { id } }",
    );

    expect(seen.length).toBe(2);

    const byId = new Map(data.posts.map((p) => [p.id, p]));
    for (const row of seen) {
      const post = byId.get(row.id)!;
      expect(row).toMatchObject({
        id: post.id,
        title: post.title,
        text: post.text,
        ownerId: post.ownerId,
      });
    }

    // and the result still holds only what was asked
    expect(Object.keys(out.posts[0])).toEqual(["id"]);
  });

  // Postgres used to build the JSON of every row, relations included, before
  // it cut the page: it sorted whole tables on the disk for 20 rows
  test("only the rows of the page become JSON", async () => {
    const { db, read } = await setup();
    await db.execute(
      `insert into users_table (id, email) values ('writer', 'w@example.com');
       insert into posts_table (id, title, text, "ownerId")
         select 'p' || n, md5(n::text), repeat('x', 500), 'writer' from generate_series(1, 5000) n;
       analyze`,
    );

    const { reads } = await read(
      "{ posts(limit: 5, offset: 10, orderBy: { title: asc }) { id text author { id } } }",
    );

    const { rows } = await db.$client.query(`explain analyze ${reads[0]}`);
    const plan = rows.map((row: any) => row["QUERY PLAN"]).join("\n");
    expect(plan).toContain("top-N heapsort");
    // the author of each row of the page, and of no other
    expect(plan).toMatch(/users_table r2 .*loops=5\)/);
  });
});
