import { describe, expect, test } from "bun:test";
import { RumbleError, rumble } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";

describe("own types", async () => {
  const { db } = await makeSeededDBInstanceForTest();
  const r = await rumble({ db });

  const Mood = r.enumType("Mood", {
    values: ["HAPPY", "SAD"],
    description: "How someone feels",
  });

  const Cents = r.scalar("Cents", {
    parse: (v) => {
      if (typeof v !== "number" || !Number.isInteger(v)) {
        throw new RumbleError(`Cents must be an integer: ${v}`);
      }

      return v;
    },
  });

  const Point = r.objectType("Point", {
    fields: { x: "Float", y: "Float", mood: Mood },
  });

  const PointInput = r.inputType("PointInput", {
    fields: { x: "Float", y: "Float" },
    validate: (p) => {
      if (p.x < 0) {
        throw new RumbleError("x must not be negative");
      }

      return { ...p, length: Math.hypot(p.x, p.y) };
    },
  });

  r.queryField("feel", {
    type: [Mood],
    nullable: true,
    args: { mood: Mood, price: { type: Cents, nullable: true } },
    resolve: ({ args }) => {
      // the arg types follow from the refs
      const mood: "HAPPY" | "SAD" = args.mood;
      const price: number | null | undefined = args.price;
      return [mood, price ? "HAPPY" : "SAD"];
    },
  });

  r.queryField("point", {
    type: Point,
    args: { at: PointInput },
    resolve: ({ args: { at } }) => ({
      x: at.x,
      y: at.length,
      mood: "HAPPY",
    }),
  });

  r.queryField("badMood", {
    type: Mood,
    // not a value of the enum: rumble refuses it at runtime
    resolve: () => "ANGRY" as any,
  });

  const run = (query: string) => r.execute({ query }, {}) as Promise<any>;

  test("a scalar needs parse", async () => {
    const { db } = await makeSeededDBInstanceForTest();
    const fresh = await rumble({ db });
    // @ts-expect-error parse is required
    expect(() => fresh.scalar("Loose", {})).toThrow(
      'rumble: scalar "Loose" needs a `parse` function',
    );
  });

  test("mistakes are refused where they are made", async () => {
    const { db } = await makeSeededDBInstanceForTest();
    const fresh = (await rumble({ db })) as any;
    const parse = (value: unknown) => value;

    for (const [make, message] of [
      [
        () => fresh.enumType("Level", { values: [1, "HIGH"] }),
        'enum "Level" needs a list of strings as `values`, got [1,"HIGH"]',
      ],
      [
        () => fresh.scalar("Loose", { parse, serialize: "text" }),
        '`serialize` of scalar "Loose" has to be a function, got "text"',
      ],
      [
        () => fresh.inputType("In", { fields: { a: "Int" }, validate: true }),
        '`validate` of input type "In" has to be a function, got true',
      ],
      [
        () => fresh.queryField("empty", { type: "Int" }),
        'field "empty" needs a `resolve` function',
      ],
      [
        () => fresh.subscriptionField("silent", { type: "Int" }),
        'subscription field "silent" needs a `subscribe` function',
      ],
      [
        () =>
          fresh.implementObject({ table: "users", search: { columns: [1] } }),
        'the `search` of table "users" needs a list of strings as `columns`, got [1]',
      ],
    ] as const) {
      expect(make).toThrow(new RumbleError(`rumble: ${message}`));
    }
  });

  test("show up in the schema", () => {
    const sdl = r.sdl();
    expect(sdl).toContain('"""\nHow someone feels\n"""\nenum Mood');
    expect(sdl).toContain("enum Mood {");
    expect(sdl).toContain("scalar Cents");
    expect(sdl).toContain("type Point {");
    expect(sdl).toContain("input PointInput {");
    expect(sdl).toContain("feel(mood: Mood!, price: Cents): [Mood!]");
  });

  test("enums and scalars arrive and leave as values", async () => {
    const res = await run(`{ feel(mood: SAD, price: 5) }`);
    expect(res.errors).toBeUndefined();
    expect(res.data.feel).toEqual(["SAD", "HAPPY"]);
  });

  test("scalars reject with their message", async () => {
    const res = await run(`{ feel(mood: SAD, price: 1.5) }`);
    expect(res.errors[0].message).toContain("Cents must be an integer: 1.5");
  });

  test("input objects validate, object types read fields", async () => {
    const res = await run(`{ point(at: { x: 3, y: 4 }) { x y mood } }`);
    expect(res.errors).toBeUndefined();
    expect(res.data.point).toEqual({ x: 3, y: 5, mood: "HAPPY" });

    const bad = await run(`{ point(at: { x: -1, y: 0 }) { x } }`);
    expect(bad.errors[0].message).toContain("x must not be negative");
  });

  test("unknown enum values from resolvers are errors", async () => {
    const res = await run(`{ badMood }`);
    expect(res.errors[0].message).toContain("is not a value of `Mood`");
  });
});
