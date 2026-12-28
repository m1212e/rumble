// The engine reads a query with one statement if it can, and level by level if
// it can't. Application filters add a third way, with rows that are left out
// after the statement. Rules, limits and arguments of nested lists have to give
// the same answer on each of them, and the one graphql-js gives.
import { describe, expect, test } from "bun:test";
import { SEED } from "./random";
import {
  makeBlog,
  makeReference,
  type Row,
  randomQuery,
  type Views,
} from "./reference";

const ME = { me: "u1" };

// What the rules below grant, in JavaScript.
const VIEWS: Views = {
  users: {
    shown: (row) => (row.id === ME.me ? row : { ...row, name: null }),
  },
  posts: {
    granted: (row) => row.published === true || row.ownerId === ME.me,
  },
  comments: {
    granted: (row) => !row.draft,
    limit: 4,
  },
};

const withoutBlob = (data: Row) =>
  JSON.parse(
    JSON.stringify(data, (key, value) => (key === "blob" ? undefined : value)),
  );

describe("each way to read gives the same answer", async () => {
  const { rows, rand, statements, makeInstance } = await makeBlog();
  const defaultLimit = 6;

  const withRules = async () => {
    const r = await makeInstance({ defaultLimit });
    const { users, posts, comments } = r.abilities;

    users.allow("read").when({
      columns: { id: true, age: true, active: true, rank: true, blob: true },
    });

    users.allow("read").when(({ context }) => ({ where: { id: context.me } }));

    posts.allow("read").when({ where: { published: true } });
    posts
      .allow("read")
      .when(({ context }) => ({ where: { ownerId: context.me } }));

    comments.allow("read").when({ where: { draft: false }, limit: 4 });
    return r;
  };

  const plain = await withRules();
  const filtered = await withRules();

  // drops about a tenth of the rows of each table
  const kept = (row: Row) => !row.id.endsWith("3");
  for (const table of ["users", "posts", "comments"] as const) {
    filtered.abilities[table]
      .filter("read")
      .by(({ entities }) => entities.filter(kept) as any);
  }

  const run = async (r: typeof plain, query: string, variables?: Row) => {
    const { data, errors } = await r.execute({ query, variables }, ME);
    expect(errors).toBeUndefined();
    return data;
  };

  test("only a query with a blob takes more than one statement", async () => {
    const count = async (query: string) => {
      const before = statements.length;
      await run(plain, query);
      return statements.length - before;
    };

    expect(await count("{ users { id posts { id } } }")).toBe(1);
    expect(
      await count("{ users { id blob posts { id } } }"),
    ).toBeGreaterThanOrEqual(2);
  });

  /**
   * Compares random queries on both ways an instance has.
   */
  const compare = async (
    r: typeof plain,
    views: Views,
    relationFilters: boolean,
  ) => {
    const reference = makeReference(r.sdl(), rows, views, defaultLimit);

    for (let i = 0; i < 60; i++) {
      const { query, withBlob, variables } = randomQuery(rand, {
        relationFilters,
      });

      const expected = await reference.run(query, variables);
      const answers = {
        "in one statement": await run(r, query, variables),
        "level by level": withoutBlob(await run(r, withBlob, variables)),
      };

      for (const [way, actual] of Object.entries(answers)) {
        if (!Bun.deepEquals(actual, expected)) {
          throw new Error(
            `seed ${SEED}, query ${i} ${way}: ${query}\nvariables: ${JSON.stringify(variables)}\n` +
              `expected: ${JSON.stringify(expected)}\nactual:   ${JSON.stringify(actual)}`,
          );
        }
      }
    }

    return reference.stats.partial;
  };

  test("random queries with rules, masks and limits", async () => {
    expect(await compare(plain, VIEWS, true)).toBeGreaterThan(100);
  }, 30_000);

  test("random queries with an application filter as well", async () => {
    const views = Object.fromEntries(
      Object.entries(VIEWS).map(([table, view]) => [table, { ...view, kept }]),
    );

    expect(await compare(filtered, views, false)).toBeGreaterThan(100);
  }, 30_000);
});
