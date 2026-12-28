// Names of the GraphQL schema come from tables, columns and the app. Two of one
// name, or one GraphQL can't write, are refused when the schema is built, with
// a message that says who has them. None is lost without a word.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { buildSchema, validateSchema } from "graphql";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

const id = () => pg.integer().primaryKey();

/**
 * The error of building an API over `tables`, which needs no database rows.
 * `more` adds to the API, `objects` to the object types of the tables.
 */
async function refusal(
  tables: Record<string, any>,
  more: (r: any) => void = () => {},
  objects: Record<string, any> = {},
) {
  const db = await makeDBForTest(
    "select 1",
    defineRelations(tables, () => ({})),
  );

  const r: any = await rumble({ db });
  for (const table of Object.keys(tables)) {
    r.implementObject({ table, ...objects[table] });
    r.implementQuery({ table });
  }

  more(r);

  try {
    r.build();
  } catch (error) {
    return (error as Error).message;
  }

  // what is not refused has to be right
  expect(validateSchema(buildSchema(r.sdl()))).toEqual([]);
  return undefined;
}

const users = pg.pgTable("users", { id: id(), name: pg.text() });

test("a table takes the name `Address`, which a type of rumble has otherwise", async () => {
  const addresses = pg.pgTable("addresses", { id: id(), street: pg.text() });
  expect(await refusal({ addresses, users })).toBeUndefined();
});

describe("two types of one name", () => {
  test.each([
    ["queries", "`Query`"],
    ["mutations", "`Mutation`"],
    ["subscriptions", "`Subscription`"],
    ["ints", "`Int`"],
    ["strings", "`String`"],
    ["dates", "`Date`"],
  ])("a table called %s", async (name, type) => {
    const message = await refusal({
      [name]: pg.pgTable(name, { id: id() }),
    });

    expect(message).toContain(`two types are called ${type} in GraphQL`);
    expect(message).toContain(`the type of \`${name}\``);
  });

  test("tables, enums of the database and types of the app", async () => {
    const mood = pg.pgEnum("mood", ["good", "bad"]);
    const tables = { users, days: pg.pgTable("days", { id: id(), m: mood() }) };

    expect(
      await refusal(tables, undefined, { days: { refName: "User" } }),
    ).toContain("the type of `users` and the type of `days`");

    for (const add of [
      (r: any) => r.objectType("User", { fields: { a: "Int" } }),
      (r: any) =>
        r.inputType("UserWhereInputArgument", { fields: { a: "Int" } }),
      (r: any) => r.enumType("MoodEnum", { values: ["other"] }),
      (r: any) => r.enumType("DateTime", { values: ["now"] }),
    ]) {
      expect(await refusal(tables, add)).toContain("two types are called");
    }

    // to say what an argument takes
    expect(
      await refusal(tables, (r) =>
        r.enumType("MoodEnum", { values: ["good", "bad"] }),
      ),
    ).toBeUndefined();
  });
});

describe("two fields of one name", () => {
  test("a query of the app and one of a table", async () => {
    const field = { type: "Int", resolve: () => 1 };
    for (const name of ["users", "user"]) {
      expect(await refusal({ users }, (r) => r.queryField(name, field))).toBe(
        `two queries are called \`${name}\` in GraphQL: the ${name === "users" ? "list" : "single"} query of \`users\` and a field of your own; give one of them another name`,
      );
    }

    expect(
      await refusal({ users }, (r) =>
        r.implementCount({ table: "users", name: "users" }),
      ),
    ).toContain("the count query of `users`");

    expect(
      await refusal({ users }, (r) =>
        r.subscriptionField("user", {
          type: "Int",
          subscribe: async function* () {},
        }),
      ),
    ).toContain("two subscriptions are called `user`");

    // a mutation is no query
    expect(
      await refusal({ users }, (r) => r.mutationField("user", field)),
    ).toBeUndefined();
  });

  test("a field of the app takes the place of a column", async () => {
    expect(
      await refusal({ users }, undefined, {
        users: {
          fields: ({ field }: any) => ({
            name: field({ type: "Int", resolve: () => 1 }),
          }),
        },
      }),
    ).toBeUndefined();
  });

  test.each(["AND", "OR", "NOT"])(
    "a column called %s and the operator of filters",
    async (operator) => {
      const gates = pg.pgTable("gates", { id: id(), [operator]: pg.text() });
      expect(await refusal({ gates })).toContain(
        `two filters of \`gates\` are called \`${operator}\``,
      );
    },
  );

  test("a column called THEN and the next level of orderBy", async () => {
    const gates = pg.pgTable("gates", { id: id(), THEN: pg.text() });
    expect(await refusal({ gates })).toContain(
      "a column of `gates` is called `THEN` like the field of `orderBy`",
    );
  });
});

describe("names GraphQL can't write", () => {
  test("of columns, fields, arguments, types and enum values", async () => {
    const odd = pg.pgTable("odd", { id: id(), "first-name": pg.text() });
    expect(await refusal({ odd })).toBe(
      "a column of `odd` is called `first-name`, which GraphQL can't write: names have letters, digits and `_` only",
    );

    const field = { type: "Int", resolve: () => 1 };
    for (const [name, add] of [
      ["2nd", (r: any) => r.queryField("2nd", field)],
      ["größe", (r: any) => r.mutationField("größe", field)],
      [
        "a b",
        (r: any) => r.queryField("a", { ...field, args: { "a b": "Int" } }),
      ],
      ["x.y", (r: any) => r.objectType("T", { fields: { "x.y": "Int" } })],
      ["", (r: any) => r.inputType("T", { fields: { "": "Int" } })],
      [
        "My Type",
        (r: any) => r.objectType("My Type", { fields: { a: "Int" } }),
      ],
      ["in-progress", (r: any) => r.enumType("S", { values: ["in-progress"] })],
      ["true", (r: any) => r.enumType("S", { values: ["true"] })],
    ] as const) {
      const message = await refusal({ users }, add);
      expect(message).toContain(`\`${name}\`, which GraphQL can't write`);
    }
  });

  test("of a table's own fields and their arguments", async () => {
    const field = { type: "Int", resolve: () => 1 };
    for (const [name, fields] of [
      ["first-name", { "first-name": field }],
      ["a b", { a: { ...field, args: { "a b": "Int" } } }],
    ] as const) {
      const message = await refusal({ users }, undefined, {
        users: {
          fields: ({ field: own }: any) =>
            Object.fromEntries(
              Object.entries(fields).map(([key, value]) => [key, own(value)]),
            ),
        },
      });
      expect(message).toContain(`\`${name}\`, which GraphQL can't write`);
    }
  });

  test("of a relation, unless its table is not in the schema", async () => {
    const posts = pg.pgTable("posts", { id: id(), author: pg.integer() });
    const db = await makeDBForTest(
      "select 1",
      defineRelations({ users, posts }, (r) => ({
        users: { "all-posts": r.many.posts() },
        posts: { user: r.one.users({ from: r.posts.author, to: r.users.id }) },
      })),
    );

    const build = async (...tables: string[]) => {
      const r: any = await rumble({ db });
      for (const table of tables) {
        r.implementObject({ table });
        r.implementQuery({ table });
      }
      r.build();
      return r.sdl();
    };

    await expect(build("users", "posts")).rejects.toThrow(
      "a relation of `users` is called `all-posts`, which GraphQL can't write",
    );
    expect(await build("users")).not.toContain("all-posts");
  });
});

describe("an enum of the database with values GraphQL can't write", () => {
  const state = pg.pgEnum("state", ["in-progress", "done", "true"]);
  const tasks = pg.pgTable("tasks", {
    id: id(),
    state: state(),
    past: state().array(),
  });

  let r: any;
  beforeAll(async () => {
    const db = await makeDBForTest(
      `create type state as enum ('in-progress', 'done', 'true');
       create table tasks (id integer primary key, state state, past state[]);
       insert into tasks values (1, 'in-progress', '{done,true}'), (2, 'done', '{}'), (3, null, null);`,
      defineRelations({ tasks }, () => ({})),
    );

    r = await rumble({ db, rest: true });
    r.abilities.tasks.allow(["read", "update"]);
    const Task = r.implementObject({ table: "tasks" });
    r.implementQuery({ table: "tasks" });
    r.mutationField("move", {
      type: Task,
      args: { id: "ID", to: "StateEnum" },
      resolve: ({ args, guarded }: any) =>
        guarded.tasks.updateOne({
          where: { id: args.id },
          set: { state: args.to },
        }),
    });
  });

  afterAll(() => r.close());

  test("is read, filtered by and written as it is stored", async () => {
    const query = `query ($in: [StateEnum!], $has: [StateEnum!]) {
      all: tasks(orderBy: { id: asc }) { state past }
      some: tasks(where: { state: { in: $in } }) { id }
      literal: tasks(where: { state: { eq: "in-progress" } }) { id }
      listed: tasks(where: { past: { arrayContains: $has } }) { id }
    }`;

    const variables = { in: ["in-progress"], has: ["true"] };
    expect(await r.execute({ query, variables }, {})).toEqual({
      data: {
        all: [
          { state: "in-progress", past: ["done", "true"] },
          { state: "done", past: [] },
          { state: null, past: null },
        ],
        some: [{ id: "1" }],
        literal: [{ id: "1" }],
        listed: [{ id: "1" }],
      },
    });

    const move = `mutation ($to: StateEnum!) { move(id: "2", to: $to) { state } }`;
    expect(
      await r.execute({ query: move, variables: { to: "in-progress" } }, {}),
    ).toEqual({ data: { move: { state: "in-progress" } } });
  });

  test("takes no other value", async () => {
    for (const [query, value] of [
      [`{ tasks(where: { state: { eq: "lost" } }) { id } }`, '"lost"'],
      [`{ tasks(where: { state: { in: ["done", "x"] } }) { id } }`, '"x"'],
      [`{ tasks(where: { past: { arrayOverlaps: ["y"] } }) { id } }`, '"y"'],
      [`mutation { move(id: 1, to: "in_progress") { id } }`, '"in_progress"'],
    ] as const) {
      const { data, errors } = await r.execute({ query }, {});
      expect(data).toBeNull();
      expect(errors[0].message).toBe(
        `${value} is not a value of \`StateEnum\``,
      );
    }
  });

  test("says its values to generated clients and in the OpenAPI document", async () => {
    const outputPath = await mkdtemp(join(tmpdir(), "rumble-names-"));
    try {
      await r.clientCreator({ outputPath });
      expect(await readFile(join(outputPath, "client.ts"), "utf8")).toContain(
        `export type StateEnum = "in-progress" | "done" | "true";`,
      );
    } finally {
      await rm(outputPath, { recursive: true });
    }

    const document = JSON.stringify(r.openapi());
    expect(document).toContain(`"enum":["in-progress","done","true"]`);
    expect(r.sdl()).toContain('One of "in-progress", "done", "true"');
  });
});

test("`optional: false` of a relation promises a row", async () => {
  const notes = pg.pgTable("notes", {
    id: id(),
    authorId: pg.integer().notNull(),
  });

  const db = await makeDBForTest(
    "select 1",
    defineRelations({ users, notes }, (r) => ({
      notes: {
        author: r.one.users({ from: r.notes.authorId, to: r.users.id }),
        owner: r.one.users({
          from: r.notes.authorId,
          to: r.users.id,
          optional: false,
        }),
      },
    })),
  );

  const r: any = await rumble({ db });
  r.implementObject({ table: "users" });
  r.implementObject({ table: "notes" });
  r.implementQuery({ table: "notes" });

  const { author, owner } = (
    buildSchema(r.sdl()).getType("Note") as any
  ).getFields();

  expect([`${author.type}`, `${owner.type}`]).toEqual(["User", "User!"]);
});

test("a key of booleans finds its row", async () => {
  const flags = pg.pgTable(
    "flags",
    { on: pg.boolean(), rate: pg.doublePrecision() },
    (t) => [pg.primaryKey({ columns: [t.on, t.rate] })],
  );

  const db = await makeDBForTest(
    `create table flags ("on" boolean, rate double precision, primary key ("on", rate));
     insert into flags values (true, 0.5), (false, 0.5);`,
    defineRelations({ flags }, () => ({})),
  );

  const r: any = await rumble({ db });
  r.abilities.flags.allow("read");
  r.implementObject({ table: "flags" });
  r.implementQuery({ table: "flags" });

  const query = `query ($on: Boolean!, $rate: ID!) { flag(on: $on, rate: $rate) { on rate } }`;
  const variables = { on: true, rate: "0.5" };
  expect(await r.execute({ query, variables }, {})).toEqual({
    data: { flag: variables },
  });

  const { errors } = await r.execute(
    { query, variables: { on: true, rate: "half" } },
    {},
  );

  expect(errors[0].message).toBe("`half` is not a valid id");
});
