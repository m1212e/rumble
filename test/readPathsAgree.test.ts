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

describe("each way to read gives the same answer", async () => {
  const { rows, rand, statements, makeInstance } = await makeBlog();
  const defaultLimit = 6;

  const withRules = async (isByLevels: boolean) => {
    const r = await makeInstance({ defaultLimit, isByLevels });
    const { users, posts, comments } = r.abilities;

    users.allow("read").when({
      columns: { id: true, age: true, active: true, rank: true },
    });

    users.allow("read").when(({ context }) => ({ where: { id: context.me } }));

    posts.allow("read").when({ where: { published: true } });
    posts
      .allow("read")
      .when(({ context }) => ({ where: { ownerId: context.me } }));

    comments.allow("read").when({ where: { draft: false }, limit: 4 });
    return r;
  };

  type Instance = Awaited<ReturnType<typeof withRules>>;

  const bothWays = async () => ({
    planned: await withRules(false),
    "level by level": await withRules(true),
  });

  const plain = await bothWays();
  const filtered = await bothWays();

  // drops about a tenth of the rows of each table
  const kept = (row: Row) => !row.id.endsWith("3");
  for (const table of ["users", "posts", "comments"] as const) {
    for (const r of Object.values(filtered)) {
      r.abilities[table]
        .filter("read")
        .by(({ entities }) => entities.filter(kept) as any);
    }
  }

  const run = async (r: Instance, query: string, variables?: Row) => {
    const { data, errors } = await r.execute({ query, variables }, ME);
    expect(errors).toBeUndefined();
    return data;
  };

  test("only the planned one takes a single statement", async () => {
    const count = async (r: Instance) => {
      const before = statements.length;
      await run(r, "{ users { id posts { id } } }");
      return statements.length - before;
    };

    // the unreadable one, and one for each level
    expect(await count(plain.planned)).toBe(1);
    expect(await count(plain["level by level"])).toBe(3);
  });

  test("the database cuts the pages of relations, on either way", async () => {
    for (const r of Object.values(plain)) {
      statements.length = 0;
      await run(r, "{ users { id posts(limit: 2, offset: 1) { id } } }");
      const last = JSON.stringify(statements.at(-1));
      expect(last).toMatch(r === plain.planned ? /LIMIT 2 OFFSET 1/ : /n <= 3/);
    }
  });

  /**
   * Compares random queries on both ways to read.
   */
  const compare = async (
    instances: typeof plain,
    views: Views,
    relationFilters: boolean,
  ) => {
    const reference = makeReference(
      instances.planned.sdl(),
      rows,
      views,
      defaultLimit,
    );

    for (let i = 0; i < 60; i++) {
      const { query, variables } = randomQuery(rand, {
        relationFilters,
      });

      const expected = await reference.run(query, variables);
      for (const [way, r] of Object.entries(instances)) {
        const actual = await run(r, query, variables);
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
