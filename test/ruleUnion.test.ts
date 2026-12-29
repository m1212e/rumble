// Several rules for one table add up: a row is visible when one of them grants
// it, and a column of that row when one of those grants the column. Random
// grants are compared, cell by cell, with a model that does just that.
import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { type Random, random, SEED } from "./random";

const team = pg.pgTable("team", { id: pg.text().primaryKey() });
const person = pg.pgTable("person", {
  id: pg.text().primaryKey(),
  name: pg.text(),
  email: pg.text(),
  salary: pg.integer(),
  teamId: pg.text(),
});

const relations = defineRelations({ team, person }, (r) => ({
  team: { members: r.many.person({ from: r.team.id, to: r.person.teamId }) },
  person: { team: r.one.team({ from: r.person.teamId, to: r.team.id }) },
}));

type Person = typeof person.$inferSelect;
type Column = keyof Person;

const people: Person[] = [
  { id: "a", name: "Ada", email: "ada@x", salary: 5, teamId: "red" },
  { id: "b", name: "Bob", email: null, salary: 3, teamId: "red" },
  { id: "c", name: "Cyd", email: "cyd@x", salary: null, teamId: "blue" },
  { id: "d", name: null, email: "dan@x", salary: 1, teamId: "blue" },
  { id: "e", name: "Eve", email: "eve@x", salary: 4, teamId: null },
];

/**
 * A grant, with the same condition as a function for the model.
 */
type Grant = {
  where?: object;
  columns?: Column[];
  matches: (row: Person) => boolean;
};

function grant(r: Random): Grant {
  const id = r.pick(people).id;
  const teamId = r.pick(["red", "blue"]);
  const salary = r.int(1, 5);
  const name = r.pick(["Ada", "Eve"]);
  const conditions: Grant[] = [
    { matches: () => true },
    { where: { id }, matches: (row) => row.id === id },
    { where: { teamId }, matches: (row) => row.teamId === teamId },
    {
      where: { team: { id: teamId } },
      matches: (row) => row.teamId === teamId,
    },
    { where: { teamId: { isNull: true } }, matches: (row) => !row.teamId },
    {
      where: { salary: { gte: salary } },
      matches: (row) => row.salary !== null && row.salary >= salary,
    },
    {
      where: { OR: [{ name }, { salary }] },
      matches: (row) => row.name === name || row.salary === salary,
    },
  ];

  const optional: Column[] = ["name", "email", "salary", "teamId"];
  const columns: Column[] = ["id", ...r.some(optional, 0.4)];
  return { ...r.pick(conditions), ...(r.chance(0.8) && { columns }) };
}

/**
 * What a caller with these grants may see of the row, or nothing.
 */
function visible(row: Person, grants: Grant[]): Person | undefined {
  const granting = grants.filter((grant) => grant.matches(row));
  if (granting.length === 0) {
    return undefined;
  }

  const shows = (column: Column) =>
    granting.some(({ columns }) => !columns || columns.includes(column));

  const cells = Object.entries(row).map(([column, value]) => [
    column,
    shows(column as Column) ? value : null,
  ]);

  return Object.fromEntries(cells);
}

async function setup() {
  const db = await makeDBForTest(
    `create table team (id text primary key);
     create table person (id text primary key, name text, email text, salary integer, "teamId" text);`,
    relations,
  );

  await db.insert(team).values([{ id: "red" }, { id: "blue" }]);
  await db.insert(person).values(people);
  await db.execute("analyze team, person");

  type Context = { grants: Grant[]; run?: (tools: any) => Promise<void> };
  const r = await rumble({
    db,
    rest: true,
    context: (): Context => ({ grants: [] }),
  });

  // three rules, each of them grants what the caller brought along
  for (const i of [0, 1, 2]) {
    r.abilities.person.allow("read").when(({ context: { grants } }) => {
      if (!grants[i]) {
        return;
      }

      const { matches, ...answer } = grants[i];
      // a rule must not be empty
      return Object.keys(answer).length > 0 ? (answer as any) : "allow";
    });
  }

  r.abilities.team.allow("read");
  for (const table of ["team", "person"] as const) {
    r.implementObject({ table });
    r.implementQuery({ table });
  }

  r.mutationField("run", {
    type: "Boolean",
    resolve: async (tools) => {
      await tools.context.run?.(tools);
      return true;
    },
  });

  const query = async (text: string, grants: Grant[]) => {
    const { data, errors } = await r.execute({ query: text }, { grants });
    expect(errors).toBeUndefined();
    return data as any;
  };

  return { r, query };
}

const cells = "{ id name email salary teamId }";
const byId = (one: Person, other: Person) => (one.id < other.id ? -1 : 1);

describe("rules add up", async () => {
  const { r, query } = await setup();
  const paths: [string, (grants: Grant[]) => Promise<Person[]>][] = [
    [
      "a list",
      async (grants) => (await query(`{ people ${cells} }`, grants)).people,
    ],
    [
      "single rows",
      async (grants) => {
        const rows: Person[] = [];
        for (const { id } of people) {
          const one = `{ person(id: "${id}") ${cells} }`;
          const { data } = await r.execute({ query: one }, { grants });
          rows.push(...((data as any)?.person ? [(data as any).person] : []));
        }

        return rows;
      },
    ],
    [
      "a subscription",
      async (grants) => {
        const text = `subscription { people ${cells} }`;
        const results = r.subscribe({ query: text }, { grants });
        const { value }: any = await results.next();
        await results.return?.();
        return value.data.people;
      },
    ],
    [
      "guarded.findMany",
      async (grants) => {
        let rows: Person[] = [];
        const run = async ({ guarded }: any) => {
          // rows in resolvers come without the columns that no row shows
          const found: Partial<Person>[] = await guarded.person.findMany();
          const none = { name: null, email: null, salary: null, teamId: null };
          rows = found.map((row) => ({ id: "", ...none, ...row }));
        };

        await r.execute({ query: "mutation { run }" }, { grants, run });
        return rows;
      },
    ],
  ];

  const next = random();
  const cases = Array.from({ length: 60 }, () =>
    Array.from({ length: next.int(1, 3) }, () => grant(next)),
  );

  const model = (grants: Grant[]) =>
    people.flatMap((row) => visible(row, grants) ?? []);

  test("the grants of this test show some cells, but not all", () => {
    const shown = cases.map((grants) => {
      const values = model(grants).flatMap((row) => Object.values(row));
      return values.filter((value) => value !== null).length;
    });

    const all = people.flatMap((row) => Object.values(row)).filter(Boolean);
    const some = shown.filter((n) => n > 0 && n < all.length);
    expect(some.length).toBeGreaterThan(cases.length / 2);
  });

  for (const [name, read] of paths) {
    test(name, async () => {
      for (const grants of cases) {
        const rows = (await read(grants)).toSorted(byId);
        const found = { seed: SEED, grants, rows };
        expect(found).toEqual({ seed: SEED, grants, rows: model(grants) });
      }
    });
  }

  test("related rows", async () => {
    for (const grants of cases) {
      const { teams } = await query(`{ teams { members ${cells} } }`, grants);
      const rows = teams.flatMap((t: any) => t.members).toSorted(byId);
      // a member with a hidden `teamId` is left out: the list would tell it
      const expected = model(grants).filter((row) => row.teamId !== null);
      const found = { seed: SEED, grants, rows };
      expect(found).toEqual({ seed: SEED, grants, rows: expected });
    }
  });
});
