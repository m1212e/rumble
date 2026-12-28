import { describe, expect, test } from "bun:test";
import { RumbleError, rumble, scalar } from "../lib/ts";
import { makeSeededDBInstanceForTest } from "./db/db";

describe("own types", async () => {
  const { db } = await makeSeededDBInstanceForTest();
  const r = await rumble({ db });

  const Mood = r.enumType("Mood", {
    values: ["HAPPY", "SAD"],
    description: "How someone feels",
  });

  const Cents = scalar("Cents", {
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

  test("mistakes are refused where they are made", async () => {
    const { db } = await makeSeededDBInstanceForTest();
    const fresh = (await rumble({ db })) as any;
    const parse = (value: unknown) => value;
    const use = (type: unknown) =>
      fresh.queryField("use", { type, resolve: () => null });

    for (const [make, message] of [
      [
        () => fresh.enumType("Level", { values: [1, "HIGH"] }),
        'enum "Level" needs a list of strings as `values`, got [1,"HIGH"]',
      ],
      [
        () => use(scalar("Loose", {} as any)),
        'scalar "Loose" needs a `parse` function: it checks input values and gives the scalar its type',
      ],
      [
        () => use(scalar("Loose", { parse, serialize: "text" as any })),
        '`serialize` of scalar "Loose" has to be a function, got "text"',
      ],
      [
        () => use(scalar("BigInt", { parse })),
        '"BigInt" is a built-in scalar, name yours differently',
      ],
      [
        () => {
          use(scalar("Twice", { parse }));
          use([scalar("Twice", { parse })]);
        },
        'two scalars are called "Twice", rename one of them',
      ],
      [
        () => {
          fresh.objectType("Double", { fields: { a: "Int" } });
          fresh.objectType("Double", { fields: { b: "Int" } });
        },
        'two types are called "Double", rename one of them',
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

  test("descriptions of arguments and fields show up in the schema", async () => {
    const { db } = await makeSeededDBInstanceForTest();
    const fresh = await rumble({ db });
    fresh.queryField("wait", {
      type: "Int",
      args: {
        days: { type: "Int", description: "How long to wait" },
        of: "ID",
      },
      resolve: ({ args }) => args.days,
    });

    fresh.inputType("Trip", {
      fields: { to: { type: "String", description: "Where it goes" } },
    });

    fresh.objectType("Stay", {
      fields: { city: { type: "String", description: "Where it is" } },
    });

    expect(fresh.sdl()).toMatch(/"""\s+Where it goes\s+"""\s+to: String!/);
    expect(fresh.sdl()).toMatch(/"""\s+Where it is\s+"""\s+city: String!/);

    const described = /"""\s+How long to wait\s+"""\s+days: Int!/;
    expect(fresh.sdl()).toMatch(described);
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

  // its scalars are converted on every level, so this would never end
  test("a result that contains itself is an error", async () => {
    const errors: string[] = [];
    const { db } = await makeSeededDBInstanceForTest();
    const own = await rumble({ db, onError: (e) => errors.push(e) });
    const Euros = scalar("Euros", {
      parse: (value) => value as number,
      serialize: (cents: number) => cents / 100,
    });
    const Step = own.objectType("Step", {
      fields: { price: Euros, next: { type: "Step", nullable: true } } as any,
    });

    const ring: any = { price: 100 };
    ring.next = ring;
    for (const [name, value] of [
      ["ring", ring],
      ["line", { price: 100, next: { price: 200 } }],
    ]) {
      own.queryField(name, {
        type: Step,
        nullable: true,
        resolve: () => value,
      });
    }

    const { data } = (await own.execute(
      { query: "{ ring { price } line { price next { price } } }" },
      {},
    )) as any;

    expect(data).toEqual({
      ring: null,
      line: { price: 1, next: { price: 2 } },
    });
    expect(errors).toEqual([
      "rumble: a resolver returned data that contains itself",
    ]);
  });

  test("unknown enum values from resolvers are errors", async () => {
    const res = await run(`{ badMood }`);
    expect(res.errors[0].message).toContain("is not a value of `Mood`");
  });
});
