// Rules written with a mistake. Whatever a rule returns, it must not grant
// more than it says: a mistake is refused or grants nothing.
import { describe, expect, spyOn, test } from "bun:test";
import { defineRelations, EmptyFilter } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { and, Filter, not, or, rumble } from "../lib/ts";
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

  test("every row when it answers so, or limits only columns or their number", async () => {
    for (const answer of ["allow", { columns: ["title"] }, { limit: 5 }]) {
      expect(await titles(() => answer)).toHaveLength(3);
    }
  });

  test("nothing when it returns nothing", async () => {
    expect(await titles(() => undefined)).toEqual([]);
  });

  test("nothing when a value of its `where` is undefined", async () => {
    expect(await titles(() => ({ where: { ownerId: undefined } }))).toEqual([]);
  });
});

/**
 * The table's fields, for rules given as functions of them.
 */
type Fields = any;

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
    "when it is empty": () => ({}),
    "when its `where` is empty": () => ({ where: {} }),
    "when its `where` is empty next to `limit`": () => ({
      where: {},
      limit: 5,
    }),
    "when the function of `where` returns an empty object": () => ({
      where: () => ({}),
    }),
    "when all it has is undefined": () => ({
      columns: undefined,
      limit: undefined,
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
    "when a flag of its columns is undefined": () => ({
      columns: { title: undefined, id: false },
    }),
    "when its columns are undefined next to `where`": () => ({
      where: { ownerId: "bob" },
      columns: undefined,
    }),
    "when `where` is only `EmptyFilter`": () => ({ where: EmptyFilter }),
    "when all of `where` is `EmptyFilter`": () => ({
      where: { ownerId: EmptyFilter },
    }),
    "when a column has no condition": () => ({ where: { ownerId: {} } }),
    "when `isNull` is false": () => ({ where: { ownerId: { isNull: false } } }),
    "when `isNotNull` is false": () => ({
      where: { title: { isNotNull: false } },
    }),
    "when `isNull` is null": () => ({ where: { ownerId: { isNull: null } } }),
    "when `NOT` is empty": () => ({ where: { NOT: {} } }),
    "when `AND` holds an empty object": () => ({ where: { AND: [{}] } }),
    "when `OR` holds an empty object": () => ({
      where: { OR: [{}, { ownerId: "ada" }] },
    }),
    "when `and` has nothing": () => and(),
    "when `and` has undefined": () => ({ where: () => and(undefined) }),
    "when `and` lost one of its filters": () => ({
      where: (n: Fields) => and(n.id.gt(0), undefined),
    }),
    "when `not` turns a lost filter around": () => not(or(undefined)),
    "when a lost filter is inside another": () => ({
      where: (n: Fields) => n.id.gt(0).and(and(undefined) as Filter),
    }),
    "when a field is compared with undefined": () => ({
      where: (n: Fields) => n.ownerId.ne(undefined),
    }),
    "when `limit` is no whole number": () => ({ limit: Number.NaN }),
  };

  for (const [name, answer] of Object.entries(mistakes)) {
    test(name, async () => {
      expect(await titles(answer)).not.toContain("secret");
    });
  }
});

test("a fixed rule with a mistake is refused when it is written", async () => {
  const r: any = await rumble({ db });
  for (const [rule, message] of [
    [{}, 'is empty: to grant every row, answer "allow" or leave out `when`'],
    [{ where: {} }, "`{}` is no condition"],
    [{ where: { ownerId: undefined } }, "unexpected `undefined`"],
    [{ where: { ownerId: { isNull: false } } }, "use the opposite operator"],
    [{ columns: undefined }, "`columns` in an ability"],
    [and(undefined), "`Filter.always()`"],
  ] as const) {
    expect(() => r.abilities.notes.allow("read").when(rule)).toThrow(message);
  }
});

test("a rule may skip parts on purpose", async () => {
  for (const where of [
    { ownerId: "ada", title: EmptyFilter },
    { OR: [EmptyFilter, { ownerId: "ada" }] },
    (n: Fields) => and(n.ownerId.eq("ada"), Filter.always()),
  ]) {
    expect(await titles(() => ({ where }))).toEqual(["mine"]);
  }

  expect(await titles(() => Filter.always())).toHaveLength(3);
});

test("clients don't read about the mistakes in rules", async () => {
  for (const answer of [
    () => ({ where: { ownerId: undefined } }),
    () => ({ where: (n: Fields) => n.ownerId.eq(undefined) }),
    ({ fields }: Fields) => fields.ownerId.eq(undefined),
    () => and(1 as any),
    () => ({ where: {} }),
  ]) {
    const errors: string[] = [];
    const r: any = await rumble({
      db,
      onError: (message) => errors.push(message),
    });

    r.abilities.notes.allow("read").when(answer);
    r.implementObject({ table: "notes" });
    r.implementQuery({ table: "notes" });
    const response = await r.execute({ query: "{ notes { id } }" }, {});
    expect(response.errors[0].message).toBe("Unexpected error.");
    expect(errors).toHaveLength(1);
  }
});

test("a table without rules gives a warning, in the logger or the console", async () => {
  const consoleWarn = spyOn(console, "warn").mockImplementation(() => {});
  try {
    const warned: unknown[] = [];
    const logger = {
      info() {},
      error() {},
      warn: (_: object, message: string) => warned.push(message),
    };

    const build = async (options: object, isAllowed = false) => {
      const r: any = await rumble({ db, ...options });
      if (isAllowed) {
        r.abilities.notes.allow("read").when(() => null);
      }

      r.implementObject({ table: "notes" });
      r.implementQuery({ table: "notes" });
      r.sdl();
    };

    const warning =
      'no ability allows "read" on `notes`, so nobody gets any of its rows. ' +
      "Allow it, or ignore this if you mean it.";

    await build({ logger: { logger } });
    expect(warned).toEqual([warning]);
    expect(consoleWarn).not.toHaveBeenCalled();

    await build({});
    expect(consoleWarn.mock.calls).toEqual([["rumble:", warning]]);

    await build({}, true);

    // a table the API doesn't show
    const hidden = await rumble({ db });
    hidden.queryField("one", { type: "Int", resolve: () => 1 });
    hidden.sdl();
    expect(consoleWarn).toHaveBeenCalledTimes(1);
  } finally {
    consoleWarn.mockRestore();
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
