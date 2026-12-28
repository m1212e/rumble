// Rules written with a mistake. Whatever a rule returns, it must not grant
// more than it says: a mistake is refused or grants nothing.
import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

const notes = pg.pgTable("notes", {
  id: pg.integer().primaryKey(),
  ownerId: pg.text("owner_id").notNull(),
  title: pg.text(),
});

const db = await makeDBForTest(
  `create table notes (id integer primary key, owner_id text not null, title text);
   insert into notes values (1, 'ada', 'mine'), (2, 'bob', 'secret'), (3, 'bob', 'secret');`,
  defineRelations({ notes }, () => ({})),
);

/**
 * The titles a caller reads under a rule that returns `answer`. None when rumble
 * refuses the rule or the request.
 */
async function titles(answer: () => unknown): Promise<unknown[]> {
  const r: any = await rumble({ db });
  r.abilities.notes.allow("read").when(answer);
  r.implementObject({ table: "notes" });
  r.implementQuery({ table: "notes" });

  const query = "{ notes(orderBy: { id: asc }) { title } }";
  const { data } = await r.execute({ query }, {});
  return data?.notes?.map((note: any) => note.title) ?? [];
}

describe("a rule grants", () => {
  test("the rows its `where` names", async () => {
    expect(await titles(() => ({ where: { ownerId: "ada" } }))).toEqual([
      "mine",
    ]);
  });

  test("every row when it asks for nothing", async () => {
    expect(await titles(() => ({}))).toHaveLength(3);
  });

  test("nothing when it returns nothing", async () => {
    expect(await titles(() => undefined)).toEqual([]);
  });

  test("nothing when a value of its `where` is undefined", async () => {
    expect(await titles(() => ({ where: { ownerId: undefined } }))).toEqual([]);
  });
});

describe("a rule grants no secret", () => {
  const mistakes: Record<string, () => unknown> = {
    "when the condition is next to `where`, not in it": () => ({
      ownerId: "ada",
      limit: 5,
    }),
    "when `where` is an async function": () => ({
      where: async () => ({ ownerId: "ada" }),
    }),
    "when the function of `where` returns nothing": () => ({
      where: () => undefined,
    }),
    "when `where` is there but undefined": () => ({ where: undefined }),
    "when it names a column that isn't there": () => ({
      columns: { titel: false },
    }),
    "when it lists a column that isn't there": () => ({
      columns: ["title", "titel"],
    }),
    "when `where` is null": () => ({ where: null }),
    "when `where` is false": () => ({ where: false }),
    "when `where` is a map": () => ({ where: new Map([["ownerId", "ada"]]) }),
    "when it is a promise in a list": () => ({
      where: { AND: [Promise.resolve({ ownerId: "ada" })] },
    }),
    "when `limit` is no whole number": () => ({ limit: Number.NaN }),
  };

  for (const [name, answer] of Object.entries(mistakes)) {
    test(name, async () => {
      expect(await titles(answer)).not.toContain("secret");
    });
  }
});

describe("a filter that could never run is refused", () => {
  const mistakes: Record<string, [(notes: any) => void, string]> = {
    "for an action nothing allows": [
      (notes) => notes.filter("raed").by(() => []),
      'a filter of `notes` for "raed" never runs',
    ],
    "without an action": [
      (notes) => notes.filter([]).by(() => []),
      "a filter of `notes` needs an action",
    ],
    "without `by`": [
      (notes) => notes.filter("read"),
      "abilities.notes.filter() filters nothing until `by`",
    ],
    "with only a prefetch": [
      (notes) => notes.filter("read").prefetch(() => 1),
      "abilities.notes.filter() filters nothing until `by`",
    ],
  };

  for (const [name, [write, message]] of Object.entries(mistakes)) {
    test(name, async () => {
      const r: any = await rumble({ db });
      r.abilities.notes.allow("read");
      write(r.abilities.notes);
      r.implementObject({ table: "notes" });
      r.implementQuery({ table: "notes" });
      expect(() => r.sdl()).toThrow(message);
    });
  }
});
