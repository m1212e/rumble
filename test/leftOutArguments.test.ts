// Nullable arguments and input fields a client leaves out: the resolver can
// tell them from null, so a partial update keeps what it doesn't name.
import { describe, expect, test } from "bun:test";
import { defineRelations, eq } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

const users = pg.pgTable("users", {
  id: pg.integer().primaryKey(),
  firstName: pg.text(),
  lastName: pg.text(),
});

describe("arguments a client leaves out", async () => {
  const db = await makeDBForTest(
    `create table users (id integer primary key, "firstName" text, "lastName" text);`,
    defineRelations({ users }, () => ({})),
  );

  const r = await rumble({ db });
  r.abilities.users.allow(["read", "update"]);
  const User = r.implementObject({ table: "users" });
  const name = { type: "String", nullable: true } as const;
  const Names = r.inputType("Names", {
    fields: { firstName: name, lastName: name },
  });

  r.mutationField("updateUser", {
    type: User,
    args: { id: "ID", firstName: name, lastName: name },
    resolve: ({ args: { id, firstName, lastName }, guarded }) =>
      guarded.users.updateOne({
        where: { id: Number(id) },
        set: { firstName, lastName },
      }),
  });

  r.queryField("names", {
    type: "String",
    args: { firstName: name, names: { type: Names, nullable: true } },
    resolve: ({ args }) => JSON.stringify(args),
  });

  const run = async (query: string, variables?: Record<string, unknown>) => {
    const { data, errors } = (await r.execute({ query, variables }, {})) as any;
    expect(errors).toBeUndefined();
    return data;
  };

  /**
   * The row after `query` ran on Ada Lovelace.
   */
  const updated = async (
    query: string,
    variables?: Record<string, unknown>,
  ) => {
    await db.delete(users);
    await db
      .insert(users)
      .values({ id: 1, firstName: "Ada", lastName: "Lovelace" });

    await run(query, variables);
    return (await db.select().from(users).where(eq(users.id, 1)))[0];
  };

  const mutation = `mutation ($id: ID!, $firstName: String, $lastName: String) {
    updateUser(id: $id, firstName: $firstName, lastName: $lastName) { id }
  }`;

  test("an update leaves the column alone, and null empties it", async () => {
    expect(
      await updated(`mutation { updateUser(id: 1, firstName: "Eve") { id } }`),
    ).toEqual({ id: 1, firstName: "Eve", lastName: "Lovelace" });

    expect(
      await updated(mutation, { id: 1, firstName: "Eve", lastName: null }),
    ).toEqual({ id: 1, firstName: "Eve", lastName: null });
  });

  // The resolver gets null for a variable without a value, so the name is
  // overwritten with NULL.
  test.failing("an update leaves the column of a variable without a value alone", async () => {
    expect(await updated(mutation, { id: 1, firstName: "Eve" })).toEqual({
      id: 1,
      firstName: "Eve",
      lastName: "Lovelace",
    });
  });

  test("literals: only what is there arrives", async () => {
    expect(
      await run(`{
        none: names
        nulls: names(firstName: null, names: { lastName: null })
        some: names(names: { firstName: "Ada" })
      }`),
    ).toEqual({
      none: "{}",
      nulls: `{"firstName":null,"names":{"lastName":null}}`,
      some: `{"names":{"firstName":"Ada"}}`,
    });
  });

  // GraphQL treats a variable without a value as if the argument or field
  // weren't there. Both arrive as null.
  test.failing("variables: only what has a value arrives", async () => {
    const query = `query ($a: String, $b: String) {
      names(firstName: $a, names: { firstName: $b, lastName: "Lovelace" })
    }`;

    expect(JSON.parse((await run(query, {})).names)).toEqual({
      names: { lastName: "Lovelace" },
    });
  });
});
