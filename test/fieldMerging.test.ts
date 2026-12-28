// How the parts of a query come together: aliases, fragments, fields that are
// selected more than once, `@skip` and `@include`. graphql-js answers the same
// queries from the same rows and has to agree.
import { describe, expect, test } from "bun:test";
import { defineRelations, sql } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { SEED } from "./random";
import { makeBlog, makeReference, type Row, randomQuery } from "./reference";

describe("queries get what graphql-js answers", async () => {
  const { rows, rand, makeInstance } = await makeBlog();
  const r = await makeInstance();
  r.abilities.users.allow("read");
  r.abilities.posts.allow("read");
  r.abilities.comments.allow("read");

  const reference = makeReference(r.sdl(), rows);
  const run = (query: string, variables?: Row) =>
    r.execute({ query, variables }, { me: "" });

  const expectSame = async (query: string, variables?: Row) => {
    const { data, errors } = await run(query, variables);
    expect(errors).toBeUndefined();
    expect(data).toEqual(await reference.run(query, variables));
    return data;
  };

  test("random queries", async () => {
    for (let i = 0; i < 60; i++) {
      const { query, variables } = randomQuery(rand);
      const expected = await reference.run(query, variables);
      const { data, errors } = await run(query, variables);

      if (errors || !Bun.deepEquals(data, expected)) {
        throw new Error(
          `seed ${SEED}, query ${i}: ${query}\nvariables: ${JSON.stringify(variables)}\n` +
            `expected: ${JSON.stringify(expected)}\nactual:   ${JSON.stringify({ data, errors })}`,
        );
      }
    }

    // lists that show some of their rows and leave out others
    expect(reference.stats.partial).toBeGreaterThan(300);
  }, 30_000);

  test("a sorted list selected in two fragments is one list", async () => {
    const data = await expectSame(`
      { ...Names ...Posts }
      fragment Names on Query { users(orderBy: { rank: asc }) { id name } }
      fragment Posts on Query {
        users(orderBy: { rank: asc }) { posts(orderBy: { rank: asc }) { title } }
      }`);

    expect(data.users).toHaveLength(10);
  });

  // Each selection of the relation is read with its own columns only, and the
  // last one replaces those before it. The scores are null.
  test.failing("a relation selected in two fragments has the columns of both", async () => {
    await expectSame(`
      { users(orderBy: { rank: asc }) { ...Scores ...Published } }
      fragment Scores on User { posts(orderBy: { rank: asc }) { score } }
      fragment Published on User { posts(orderBy: { rank: asc }) { published } }`);
  });

  const NAMES = `query ($names: Boolean = true) {
    users(orderBy: { rank: asc }) { id name @include(if: $names) }
  }`;

  test("a directive takes the variable that was sent", async () => {
    await expectSame(NAMES, { names: true });
    await expectSame(NAMES, { names: false });
  });

  // Directives take a variable that was left out for false and skip the names.
  test.failing("a directive takes the default of a variable that was left out", async () => {
    await expectSame(NAMES);
  });

  // The rows are null today, although the type of the list has no null rows.
  test.failing("a row without a field left is an empty object", async () => {
    await expectSame(
      `query ($names: Boolean!) {
        users(orderBy: { rank: asc }) { name @include(if: $names) }
      }`,
      { names: false },
    );
  });
});

describe("a table with a custom field", async () => {
  const people = pg.pgTable("people", {
    id: pg.text().primaryKey(),
    name: pg.text().notNull(),
    born: pg.integer().notNull(),
    about: pg.text().notNull(),
  });

  const db = await makeDBForTest(
    `create table people (
       id text primary key, name text not null, born integer not null, about text not null
     );
     insert into people
     select md5(i::text), 'name of ' || md5(i::text), 1900 + i % 100, repeat('long ', 200)
     from generate_series(1, 2000) i;`,
    defineRelations({ people }, () => ({ people: {} })),
  );

  // from now on Postgres reads a list of ids from the index, in another order
  await db.execute(sql`vacuum analyze people`);

  const r = await rumble({ db });
  r.abilities.people.allow("read");
  r.implementObject({
    table: "people",
    fields: (t) => ({
      name: t.field({
        type: "String",
        resolve: ({ parent }) => `${parent.name}, born ${parent.born}`,
      }),
      label: t.field({
        type: "String",
        resolve: ({ parent }) => `${parent.name}, born ${parent.born}`,
      }),
    }),
  });

  r.implementQuery({ table: "people" });

  const run = async (query: string) => {
    const { data, errors } = await r.execute({ query }, {});
    expect(errors).toBeUndefined();
    return data;
  };

  const first = md5("1");
  const label = `name of ${first}, born 1901`;

  test("gets the whole row for its resolver", async () => {
    const { person } = await run(`{ person(id: "${first}") { label } }`);
    expect(person).toEqual({ label });
  });

  // Only the column of the same name is read, so `born` is null.
  test.failing("gets the whole row when it replaces a column", async () => {
    const { person } = await run(`{ person(id: "${first}") { name } }`);
    expect(person).toEqual({ name: label });
  });

  // Each selection has a statement of its own. The first rows of one are other
  // people than the first rows of the other, and the answer pairs them.
  test.failing("a list selected twice pairs the fields of one row", async () => {
    const { people } = await run(
      "{ people(limit: 100) { id } people(limit: 100) { label } }",
    );

    const wrong = people.filter((p: any) => !p.label.includes(p.id));
    expect(wrong).toHaveLength(0);
  });
});

function md5(text: string) {
  return new Bun.CryptoHasher("md5").update(text).digest("hex");
}
