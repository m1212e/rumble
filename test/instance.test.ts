// Setting an instance up: what it refuses, when, and what its fields get.
import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import { drizzle } from "drizzle-orm/node-postgres";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

const notes = pg.pgTable("notes", {
  id: pg.text().primaryKey(),
  owner: pg.text().notNull(),
});

const notesDB = () =>
  makeDBForTest(
    `create table notes (id text primary key, owner text not null);
     insert into notes values ('1', 'ada'), ('2', 'bob');`,
    defineRelations({ notes }),
  );

describe("rumble()", () => {
  test.each<[string, any]>([
    ["no Drizzle instance", undefined],
    ["the pool instead of a Drizzle instance", { query() {} }],
  ])("%s is refused, with how to add them", async (_, db) => {
    await expect(rumble({ db })).rejects.toThrow(
      "`db` has to be a drizzle instance with `relations`",
    );
  });

  test("a Drizzle instance without relations is named as the reason for unknown tables", async () => {
    const r: any = await rumble({ db: drizzle("postgres://localhost") });
    expect(() => r.abilities.notes.allow("read")).toThrow(
      'unknown table "notes": the Drizzle instance has no `relations`',
    );
  });

  test("build() finds a mistake before the first request does", async () => {
    const r = await rumble({ db: await notesDB() });
    r.queryField("broken", { type: "Nope" as any, resolve: () => 1 as any });
    expect(() => r.build()).toThrow("Nope");
  });
});

test("the source of a subscription field reads as its subscriber", async () => {
  const r = await rumble({
    db: await notesDB(),
    context: () => ({ user: "nobody" }),
  });

  r.abilities.notes.allow("read").when(({ context }) => ({
    where: { owner: context.user },
  }));

  r.implementObject({ table: "notes" });
  r.implementQuery({ table: "notes" });
  r.subscriptionField("mine", {
    type: ["ID"],
    subscribe: async function* ({ guarded, context }) {
      expect(context).toEqual({ user: "bob" });
      yield (await guarded.notes.findMany()).map((note) => note.id);
    },
  });

  const events = r.subscribe(
    { query: "subscription { mine }" },
    { user: "bob" },
  );

  expect((await events.next()).value).toEqual({ data: { mine: ["2"] } });
  await events.return!();
});
