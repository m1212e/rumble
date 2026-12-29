// Drizzle's `$defaultFn` and `$onUpdate`, which run in the app.
import { describe, expect, test } from "bun:test";
import { defineRelations, sql } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

async function setup(broken = false) {
  let ids = 0;
  let edits = 0;
  const things = pg.pgTable("things", {
    id: pg
      .text()
      .primaryKey()
      .$defaultFn(() => (broken ? (sql`now()` as any) : `id-${++ids}`)),
    name: pg.text().notNull(),
    edits: pg.integer().$onUpdate(() => ++edits),
  });

  const db = await makeDBForTest(
    "create table things (id text primary key, name text not null, edits integer)",
    defineRelations({ things }, () => ({})),
  );

  const r = await rumble({ db });
  r.abilities.things.allow("read");

  // the caller may set the name only
  r.abilities.things.allow(["create", "update"]).when({ columns: ["name"] });

  r.implementObject({ table: "things" });
  r.implementQuery({ table: "things" });

  const run = async (use: (things: any) => Promise<unknown>) => {
    next = use;

    const { data, errors } = await r.execute({ query: "{ use }" }, {});
    if (errors) {
      throw new Error(errors[0]!.message);
    }

    return data.use;
  };

  let next: (things: any) => Promise<unknown>;
  r.queryField("use", {
    type: "JSON",
    nullable: true,
    resolve: ({ guarded }) => next(guarded.things) as any,
  });

  return { run };
}

describe("column defaults from the app", () => {
  test("fill inserts, though the caller may not set them", async () => {
    const { run } = await setup();
    expect(await run((t) => t.insert({ name: "a" }))).toEqual({
      id: "id-1",
      name: "a",
      edits: 1,
    });

    expect(
      await run((t) => t.insert([{ name: "b" }, { name: "c" }])),
    ).toMatchObject([{ id: "id-2" }, { id: "id-3" }]);

    await expect(
      run((t) => t.insert({ id: "mine", name: "d" })),
    ).rejects.toThrow("Not allowed to set `id`");
  });

  test("`$onUpdate` runs on updates", async () => {
    const { run } = await setup();
    await run((t) => t.insert({ name: "a" }));

    expect(
      await run((t) => t.update({ where: { id: "id-1" }, set: { name: "b" } })),
    ).toEqual([{ id: "id-1", name: "b", edits: 2 }]);

    await expect(
      run((t) => t.update({ where: { id: "id-1" }, set: { edits: 9 } })),
    ).rejects.toThrow("Not allowed to set `edits`");
  });

  test("a default of the database wins over `$onUpdate` for inserts", async () => {
    const things = pg.pgTable("things", {
      id: pg.integer().primaryKey(),
      state: pg
        .text()
        .default("new")
        .$onUpdate(() => "edited"),
    });

    const db = await makeDBForTest(
      "create table things (id integer primary key, state text default 'new')",
      defineRelations({ things }, () => ({})),
    );

    const r = await rumble({ db });
    r.abilities.things.allow(["read", "create"]);
    r.implementObject({ table: "things" });
    r.queryField("add", {
      type: "JSON",
      resolve: ({ guarded }) => guarded.things.insert({ id: 2 }) as any,
    });

    const [drizzle] = await db.insert(things).values({ id: 1 }).returning();
    const { data } = await r.execute({ query: "{ add }" }, {});
    expect(drizzle!.state).toBe("new");
    expect(data.add).toEqual({ id: 2, state: "new" });
  });

  test("SQL as a default is refused", async () => {
    const { run } = await setup(true);
    await expect(run((t) => t.insert({ name: "a" }))).rejects.toThrow();
  });
});
