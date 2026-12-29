// What clients and the log get when a resolver throws, or returns something else
// than its type says.
import { describe, expect, spyOn, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

const notes = pg.pgTable("notes", { id: pg.integer().primaryKey() });
const db = await makeDBForTest("select 1", defineRelations({ notes }));

/**
 * What a field of `type` answers whose resolver returns `result`.
 */
async function answer(type: unknown, result: unknown) {
  const reported: string[] = [];
  const onError = (message: string) => void reported.push(message);
  const r = await rumble({ db, onError });
  r.queryField("it", { type: type as any, resolve: () => result as any });
  const { data, errors }: any = await r.execute({ query: "{ it }" }, {});
  return { it: data?.it, error: errors?.[0], reported };
}

describe("a result that doesn't fit", () => {
  test.each<[unknown, unknown, string]>([
    ["Int", "a", 'expected a value of `Int`, got `"a"`'],
    ["Int", 1.5, "expected a value of `Int`, got `1.5`"],
    ["Int", 2 ** 31, "expected a value of `Int`, got `2147483648`"],
    ["BigInt", "1.5", 'expected a value of `BigInt`, got `"1.5"`'],
    ["Float", "a lot", 'expected a value of `Float`, got `"a lot"`'],
    ["Boolean", "yes", 'expected a value of `Boolean`, got `"yes"`'],
    ["String", { a: 1 }, 'expected a value of `String`, got `{"a":1}`'],
    ["ID", true, "expected a value of `ID`, got `true`"],
    ["Int", undefined, "expected `Int!`, got nothing"],
    [["Int"], [1, null], "expected `Int!`, got nothing"],
    [["Int"], 1, "expected a list for `[Int!]!`"],
  ])("%s: %p is masked and reported", async (type, result, message) => {
    const { it, error, reported } = await answer(type, result);
    expect(it).toBeUndefined();
    expect(error.message).toBe("Unexpected error.");
    expect(error.extensions.code).toBe("INTERNAL_SERVER_ERROR");
    expect(reported).toEqual([expect.stringContaining(message)]);
  });
});

test.each<[string, unknown, unknown]>([
  ["Int", 3, 3],
  // as databases send counts and sums
  ["Int", "3", 3],
  ["Float", "1.5", 1.5],
  ["Float", 2, 2],
  ["BigInt", 3n, 3],
  ["BigInt", "9007199254740993", "9007199254740993"],
  ["String", 3, "3"],
  ["String", true, "true"],
  ["ID", 3, "3"],
  ["Date", new Date("2024-05-01T10:00:00Z"), "2024-05-01"],
])("%s takes %p", async (type, result, it) => {
  expect(await answer(type, result)).toEqual({
    it,
    error: undefined,
    reported: [],
  });
});

test("`onError` gets the field and what was thrown", async () => {
  const thrown = new Error("no luck");
  const reported: unknown[][] = [];
  const onError = (...args: unknown[]) => void reported.push(args);
  const r = await rumble({ db, onError });
  r.queryField("boom", {
    type: "String",
    resolve: () => {
      throw thrown;
    },
  });
  r.queryField("wrong", { type: "Int", resolve: () => "a" as any });

  await r.execute({ query: "{ boom }" }, {});
  await r.execute({ query: "{ wrong }" }, {});
  expect(reported).toEqual([
    ["no luck", { path: "boom", error: thrown }],
    ['expected a value of `Int`, got `"a"`', { path: "wrong" }],
  ]);
  expect((reported[0]![1] as any).error).toBe(thrown);
});

test("the log shows the field and the error that was thrown", async () => {
  const thrown = new Error("no luck");
  const r = await rumble({ db });
  const Box = r.objectType("Box", { fields: { size: "Int" } });
  r.queryField("boxes", {
    type: [Box],
    resolve: () => [{ size: 1 }, { size: "big" as any }],
  });

  r.queryField("boom", {
    type: "String",
    resolve: () => {
      throw thrown;
    },
  });

  const log = spyOn(console, "error").mockImplementation(() => {});
  try {
    await r.execute({ query: "{ boom }" }, {});
    await r.execute({ query: "{ boxes { size } }" }, {});
    expect(log.mock.calls).toEqual([
      ["rumble:", "`boom` failed:", thrown],
      [
        "rumble:",
        "`boxes.size` failed:",
        'expected a value of `Int`, got `"big"`',
      ],
    ]);
  } finally {
    log.mockRestore();
  }
});
