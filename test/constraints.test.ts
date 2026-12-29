// What a caller hears of a guarded write that breaks a constraint of the
// database: a code, and the columns it is about, but no values.

import { expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { RumbleError, rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

const people = pg.pgTable("people", {
  id: pg.integer().primaryKey(),
  mail: pg.text("mail_address").notNull(),
  secret: pg.text(),
  age: pg.integer(),
  bossId: pg.integer("boss_id"),
});

const posts = pg.pgTable("posts", {
  id: pg.integer().primaryKey(),
  authorId: pg.integer("author_id").notNull(),
});

async function make() {
  const db = await makeDBForTest(
    `create table people (id integer primary key, mail_address text not null, secret text,
       age integer check (age > 0), boss_id integer references people);
     create unique index one_mail on people (lower(mail_address), mail_address);
     create unique index one_secret on people (age, secret);
     create table posts (id integer primary key, author_id integer not null references people);
     insert into people values (1, 'ada@x.example', 'pw', 36, null), (2, 'bob@x.example', 'pw', 40, 1);
     insert into posts values (1, 1);`,
    defineRelations({ people, posts }, () => ({})),
  );

  const reported: string[] = [];
  const r = await rumble({
    db,
    onError: (message: string) => void reported.push(message),
  });

  const columns = ["id", "mail", "age", "bossId"] as const;
  r.abilities.people.allow(["read", "create", "update", "delete"]).when({
    columns: [...columns],
  });
  r.abilities.posts.allow(["read", "create", "update", "delete"]);
  r.implementObject({ table: "people", refName: "Person" });
  r.implementQuery({ table: "people" });

  /**
   * What a client gets of a write that fails.
   */
  const failure = async (
    write: (guarded: any) => Promise<unknown>,
    transport: "graphql" | "own" = "graphql",
  ) => {
    let own: unknown;
    r.mutationField("write", {
      type: "Boolean",
      resolve: async ({ guarded }: any) => {
        await write(guarded).catch((e: unknown) => {
          own = e;
          throw e;
        });
        return true;
      },
    });

    const { errors } = await r.execute({ query: "mutation { write }" }, {});
    const [error] = errors ?? [];
    return transport === "own"
      ? own
      : { message: error?.message, ...error?.extensions };
  };

  return { db, r, reported, failure };
}

const ada = { id: 3, mail: "ada@x.example" };

test("a value that is taken is a conflict", async () => {
  const { failure, reported } = await make();
  expect(await failure((g) => g.people.insert(ada))).toEqual({
    message: "Another `people` has the same values.",
    code: "CONFLICT",
    columns: ["mail"],
  });

  expect(reported).toEqual([]);
});

test.each([
  [
    "a taken key",
    (g: any) => g.people.insert({ id: 1, mail: "eve" }),
    { code: "CONFLICT", columns: ["id"] },
  ],
  [
    "a taken value, with only the number of rows asked for",
    (g: any) =>
      g.people.update({
        where: { id: 2 },
        set: { mail: ada.mail },
        returning: false,
      }),
    { code: "CONFLICT", columns: ["mail"] },
  ],
  [
    "a row that others refer to",
    (g: any) => g.people.delete({ where: { id: 1 } }),
    {
      message: "Other rows still refer to this `people`.",
      code: "CONFLICT",
    },
  ],
  [
    "a reference to nothing",
    (g: any) => g.people.insert({ ...ada, mail: "new", bossId: 99 }),
    {
      message: "This `people` refers to a row that does not exist.",
      code: "BAD_REQUEST",
      columns: ["bossId"],
    },
  ],
  [
    "a value that a check refuses",
    (g: any) => g.people.update({ where: { id: 1 }, set: { age: -1 } }),
    { code: "BAD_REQUEST", columns: ["age"] },
  ],
  [
    "a missing value",
    (g: any) => g.people.update({ where: { id: 1 }, set: { mail: null } }),
    { code: "BAD_REQUEST", columns: ["mail"] },
  ],
])("%s", async (_, write, expected) => {
  const { failure } = await make();
  expect(await failure(write)).toMatchObject(expected);
});

test("a column the caller may not see is not named", async () => {
  const { failure } = await make();
  const error = await failure((g) =>
    g.people.update({ where: { id: 2 }, set: { age: 36 } }),
  );

  expect(error).toMatchObject({ code: "CONFLICT", columns: ["age"] });
});

test("the app gets what the database said as the cause, clients don't", async () => {
  const { failure } = await make();
  const error: any = await failure((g) => g.people.insert(ada), "own");
  expect(error).toBeInstanceOf(RumbleError);
  expect(error.columns).toEqual(["mail"]);
  expect(error.cause.message).toContain("one_mail");
});

test("a write in a transaction can fail and the rest go on", async () => {
  const { db, r } = await make();
  r.mutationField("both", {
    type: "Boolean",
    resolve: ({ transaction }: any) =>
      transaction(async ({ guarded }: any) => {
        const error = await guarded.people.insert(ada).catch((e: any) => e);
        expect(error.code).toBe("CONFLICT");
        expect(error.columns).toEqual(["mail"]);
        await guarded.people.insert({ id: 4, mail: "eve" });
        return true;
      }),
  });

  const { errors } = await r.execute({ query: "mutation { both }" }, {});
  expect(errors).toBeUndefined();
  expect(await db.$count(people)).toBe(3);
});

test("the app's own statements stay masked", async () => {
  const { db, r, reported } = await make();
  r.mutationField("own", {
    type: "Boolean",
    resolve: async () => {
      await db.insert(people).values(ada);
      return true;
    },
  });

  const { errors } = await r.execute({ query: "mutation { own }" }, {});
  expect(errors?.[0]?.message).toBe("Unexpected error.");
  expect(reported).toHaveLength(1);
});
