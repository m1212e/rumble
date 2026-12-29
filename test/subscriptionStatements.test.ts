import { describe, expect, test } from "bun:test";
import { eq, inArray } from "drizzle-orm";
import { and, rumble } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";
import * as schema from "./db/schema";

// Ported from liveQueryArgs.test.ts: a list query re-ran on every change
// with the very same `args` object, the resolver wrote the guarded `where`
// back into it, so each run added the read rules of the related tables and
// the column conditions once more and the statement grew with every change.
// Query subscriptions run their query again on every change, so every run
// must send the statement of the first one.

/**
 * Waits until no statement was sent for `quietMs` (at most `maxMs`).
 */
async function settled(statements: string[], quietMs = 150, maxMs = 5000) {
  const until = Date.now() + maxMs;
  let seen = -1;
  while (seen !== statements.length && Date.now() < until) {
    seen = statements.length;
    await new Promise((done) => setTimeout(done, quietMs));
  }
}

async function next<T>(it: AsyncIterator<T>, ms = 3000): Promise<T> {
  const r = await Promise.race([
    it.next(),
    new Promise<never>((_, reject) =>
      setTimeout(() => reject(new Error("no event")), ms),
    ),
  ]);

  if (r.done) {
    throw new Error("subscription ended");
  }

  return r.value;
}

/**
 * The one statement every run sent. The first subscriber of a query runs it
 * for itself and for the group sharing its runs (so up to twice); every
 * change runs it once.
 */
function sameStatement(runs: string[][]) {
  const statement = runs[0]![0]!;
  expect(statement).toContain('FROM "comments_table" r1');
  expect(runs[0]!.length).toBeLessThanOrEqual(2);

  for (const s of runs[0]!) {
    expect(s).toBe(statement);
  }

  for (const run of runs.slice(1)) {
    expect(run).toEqual([statement]);
  }

  expect(runs.length).toBeGreaterThan(3);
  return statement;
}

async function setup() {
  const { db, data, statements } = await makeSeededDBInstanceForTest();
  const post = data.posts[0]!;
  await db
    .update(schema.posts)
    .set({ title: "visible" })
    .where(eq(schema.posts.id, post.id));

  const mine = data.comments.slice(0, 3).map((c) => c.id);
  await db
    .update(schema.comments)
    .set({ postId: post.id, published: true, someNumber: 5 })
    .where(inArray(schema.comments.id, mine));

  const r = await rumble<typeof db, { minimum: number }>({
    db,
    // tests look at the statements sent
    missingIndexWarnings: false,
  });
  // a relation filter is guarded with the related table's read rules, a
  // column filter with the rules exposing the column: both add to the where
  r.abilities.posts.allow("read").when({
    where: (p) => p.title.eq("visible"),
  });

  r.abilities.comments.allow("read").when({
    where: (c) => c.published.eq(true),
    columns: ["id", "postId", "text"],
  });

  // someNumber only where this (dynamic, per run) rule exposes it
  r.abilities.comments
    .allow("read")
    .when(({ context: { minimum }, fields: c }) =>
      and(c.published.eq(true), c.someNumber.gte(minimum)),
    );

  r.implementObject({ table: "comments", refName: "Comment" });
  r.implementObject({ table: "posts", refName: "Post" });
  r.implementObject({ table: "users", refName: "User" });
  r.implementQuery({ table: "comments" });
  // only what the subscriptions send
  statements.length = 0;
  return { r, db, data, statements, mine };
}

/**
 * Subscribes, then changes the text of one of the matching comments
 * `changes` times. The statements of each run, and the events.
 */
async function statementsPerChange(
  query: string,
  variables: Record<string, unknown> | undefined,
  changes = 4,
) {
  const { r, db, statements, mine } = await setup();
  const sub = r.subscribe({ query, variables }, { minimum: 1 });
  const events: any[] = [await next(sub)];
  await settled(statements);

  const runs: string[][] = [[...statements]];
  for (let change = 1; change <= changes; change++) {
    await db
      .update(schema.comments)
      .set({ text: `change ${change}` })
      .where(eq(schema.comments.id, mine[0]!));

    statements.length = 0;
    r.changed("comments");
    events.push(await next(sub));
    await settled(statements);
    runs.push([...statements]);
  }

  await sub.return!();
  return { runs, events, mine };
}

describe("query subscriptions send the same statement on every change", () => {
  test("a list with relation and column filters in variables", async () => {
    const { runs, events, mine } = await statementsPerChange(
      `subscription ($where: CommentWhereInputArgument) {
        comments(where: $where, orderBy: { id: asc }) { id text }
      }`,
      {
        where: {
          post: { title: { eq: "visible" } },
          someNumber: { gt: 1 },
        },
      },
    );

    // the first run's statement reads the related table and the column
    const statement = sameStatement(runs);
    // the related table's read rule and the rule exposing someNumber
    expect(statement).toContain('FROM "posts_table" r2');
    expect(statement).toContain('r1."someNumber" >= ');

    // and every run answers the change
    const ids = (e: any) => e.data.comments.map((c: any) => c.id);
    expect(ids(events[0])).toEqual(expect.arrayContaining(mine));

    for (let change = 1; change < events.length; change++) {
      expect(ids(events[change])).toEqual(ids(events[0]));

      const changed = events[change].data.comments.find(
        (c: any) => c.id === mine[0],
      );

      expect(changed.text).toBe(`change ${change}`);
    }
  });

  test("a list with the filters inline", async () => {
    const { runs, events } = await statementsPerChange(
      `subscription {
        comments(where: { post: { title: { eq: "visible" } }, someNumber: { gt: 1 } }) { id text }
      }`,
      undefined,
    );

    expect(sameStatement(runs)).toContain('FROM "posts_table" r2');
    expect(events.map((e) => e.errors)).toEqual(Array(5).fill(undefined));
  });

  test("a single row with a nested relation", async () => {
    const { r, db, statements, mine } = await setup();
    const sub = r.subscribe(
      {
        query: `subscription ($id: ID!) { comment(id: $id) { id text post { title } } }`,
        variables: { id: mine[0] },
      },
      { minimum: 1 },
    );

    expect(await next(sub)).toMatchObject({
      data: { comment: { id: mine[0], post: { title: "visible" } } },
    });

    await settled(statements);

    const runs = [[...statements]];
    for (let change = 1; change <= 3; change++) {
      await db
        .update(schema.comments)
        .set({ text: `change ${change}` })
        .where(eq(schema.comments.id, mine[0]!));

      statements.length = 0;
      r.changed("comments");

      expect(await next(sub)).toMatchObject({
        data: { comment: { text: `change ${change}` } },
      });

      await settled(statements);
      runs.push([...statements]);
    }

    await sub.return!();
    expect(sameStatement(runs)).toContain('"posts_table"');
  });
});

test("a new row costs subscribers of single rows no statement each", async () => {
  const { r, db, data, statements } = await setup();
  const post = data.posts[0]!;
  // with `eq` nobody would even have to ask the database
  const subscribers = data.comments.slice(0, 60).map(({ id }) =>
    r.subscribe(
      {
        query: `subscription { comments(where: { NOT: { id: { ne: "${id}" } } }) { id } }`,
      },
      { minimum: 1 },
    ),
  );

  await Promise.all(subscribers.map((sub) => next(sub)));
  await settled(statements);
  statements.length = 0;

  const [added] = await db
    .insert(schema.comments)
    .values({ ...data.comments[0]!, id: crypto.randomUUID(), postId: post.id })
    .returning();

  statements.length = 0;
  r.inserted("comments", [added!.id]);
  await settled(statements);
  expect(statements.length).toBeGreaterThan(0);
  expect(statements.length).toBeLessThan(10);
  await Promise.all(subscribers.map((sub) => sub.return!()));
});
