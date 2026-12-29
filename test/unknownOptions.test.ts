// Options rumble doesn't know, as those of 0.x, and calls that repeat one: what
// they restrict would go unnoticed.
import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

const notes = pg.pgTable("notes", {
  id: pg.integer().primaryKey(),
  title: pg.text(),
});

const db = await makeDBForTest(
  "select 1",
  defineRelations({ notes }, () => ({})),
);

const resolve = () => 1;

describe("options rumble doesn't know are refused", () => {
  test.each([
    ["pothosConfig", {}],
    ["search", { enable: false }],
    ["cors", { origin: "https://a.example" }],
    ["limits", { maxDeep: 3 }],
    ["sharedReads", { turn: 3 }],
    ["mcp", { readOnly: true }],
    ["rest", { basePath: "/api", auth: true }],
    ["rest", { webhooks: { maxactive: 1 } }],
    ["changeFeed", { slots: 1 }],
    ["otel", { include_document: false }],
    ["logger", { logger: console, includeArgs: false }],
  ])("of rumble(): %s %o", async (name, value) => {
    expect(rumble({ db, [name]: value } as any)).rejects.toThrow(
      "has no option",
    );
  });

  test("which says those there are, each once", async () => {
    const error = await rumble({ db, nope: 1 } as any).catch((e) => e.message);
    const known = error.split("only ")[1].split(", ");
    expect(known).toContain("`rest`");
    expect(new Set(known).size).toBe(known.length);
    expect(known).not.toContain("`otelApi`");
  });

  test("and one of the wrong type is named", async () => {
    const options: any = { db, defaultLimit: "many" };
    await expect(rumble(options)).rejects.toThrow(
      "the option `defaultLimit`: invalid type",
    );
  });

  test.each<[string, (r: any) => void]>([
    [
      "implementObject",
      (r) => r.implementObject({ table: "notes", adjust() {} }),
    ],
    [
      'the `search` of table "notes"',
      (r) => r.implementObject({ table: "notes", search: { fields: [] } }),
    ],
    [
      "implementQuery",
      (r) => r.implementQuery({ table: "notes", findMany() {} }),
    ],
    [
      "implementCount",
      (r) => r.implementCount({ table: "notes", allowed() {} }),
    ],
    [
      'field "a"',
      (r) => r.queryField("a", { type: "Int", resolve, authScopes: {} }),
    ],
    [
      'field "a"',
      (r) => r.queryField("a", { type: "Int", resolve, mcp: false }),
    ],
    [
      'field "a"',
      (r) => r.mutationField("a", { type: "Int", resolve, authorize() {} }),
    ],
    [
      'argument of field "a": "b"',
      (r) =>
        r.queryField("a", {
          type: "Int",
          resolve,
          args: { b: { type: "Int", max: 3 } },
        }),
    ],
    [
      'subscription field "a"',
      (r) =>
        r.subscriptionField("a", { type: "Int", subscribe() {}, filter() {} }),
    ],
    [
      'inputType("A")',
      (r) => r.inputType("A", { fields: { a: "Int" }, check() {} }),
    ],
  ])("of %s", async (place, call) => {
    const r = await rumble({ db });
    expect(() => call(r)).toThrow(`${place} has no option`);
  });

  // often a variable missing in the environment, and it would lift the limit
  test.each<[string, object]>([
    ["defaultLimit", { defaultLimit: Number.NaN }],
    ["maxDepth", { limits: { maxDepth: Number.NaN } }],
  ])("neither is `NaN` taken for `%s`", async (name, options) => {
    expect(rumble({ db, ...options })).rejects.toThrow(
      `has \`NaN\` for \`${name}\``,
    );
  });

  test.each([
    { limits: { maxFilterJoins: -1 } },
    { limits: { maxJitSubqueries: 1.5 } },
    { sharedReads: { turns: -1 } },
    { sharedReads: { subscriptionWindowMs: -1 } },
  ])("nor numbers without a meaning: %o", async (options) => {
    expect(rumble({ db, ...options })).rejects.toThrow();
  });

  test("`Infinity` is no limit", async () => {
    await rumble({ db, limits: { maxDepth: Number.POSITIVE_INFINITY } });
  });

  test("`undefined` leaves one out, whatever its name", async () => {
    const options = { db, pothosConfig: undefined, limits: undefined };
    const r: any = await rumble(options as any);
    r.implementObject({ table: "notes", adjust: undefined });
  });
});

describe("what is there already is not replaced", () => {
  test.each<[string, (r: any) => void]>([
    ["implementObject", (r) => r.implementObject({ table: "notes" })],
    ["implementQuery", (r) => r.implementQuery({ table: "notes" })],
    ["implementCount", (r) => r.implementCount({ table: "notes" })],
    ['queryField("a")', (r) => r.queryField("a", { type: "Int", resolve })],
    [
      'mutationField("a")',
      (r) => r.mutationField("a", { type: "Int", resolve }),
    ],
    [
      'subscriptionField("a")',
      (r) => r.subscriptionField("a", { type: "Int", subscribe() {} }),
    ],
  ])("%s", async (name, call) => {
    const r = await rumble({ db });
    call(r);
    expect(() => call(r)).toThrow(name);
    expect(() => call(r)).toThrow("was called twice");
  });

  test("two counts of a table with names of their own are fine", async () => {
    const r = await rumble({ db });
    r.implementObject({ table: "notes" });
    r.implementCount({ table: "notes" });
    r.implementCount({
      table: "notes",
      name: "allNotes",
      listAction: "update",
    });
    expect(r.sdl()).toContain("allNotes");
  });
});
