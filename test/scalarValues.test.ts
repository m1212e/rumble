// What `parse` and `serialize` of the app's scalars get and give: in lists,
// nullable places, input objects and filters, with values JSON doesn't have,
// and when they fail.
import { beforeEach, describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { RumbleError, rumble, scalar } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { insideResolver } from "./insideResolver";

describe("scalars in arguments and results", async () => {
  /**
   * What `parse` was called with.
   */
  const parsed: unknown[] = [];

  const Loud = scalar("Loud", {
    parse: (value) => {
      parsed.push(value);
      if (value === "refused") {
        throw new RumbleError("too quiet");
      }

      if (value === "broken") {
        throw new Error("password in the message");
      }

      return `${value}!`;
    },
    serialize: (value) => `<${value}>`,
  });

  const db = await makeDBForTest(
    "",
    defineRelations({}, () => ({})),
  );
  const r = await rumble({ db });

  const Words = r.inputType("Words", {
    fields: {
      one: Loud,
      many: [Loud],
      maybe: { type: Loud, nullable: true },
    },
  });

  const Answer = r.objectType("Answer", {
    fields: {
      one: Loud,
      many: [Loud],
      maybe: { type: Loud, nullable: true },
      gaps: { type: [{ type: Loud, nullable: true }], nullable: true },
      nested: [[Loud]],
    },
  });

  r.queryField("one", {
    type: "JSON",
    nullable: true,
    args: { word: Loud },
    resolve: ({ args }) => args,
  });

  r.queryField("lists", {
    type: "JSON",
    nullable: true,
    args: {
      many: { type: [Loud], nullable: true },
      gaps: { type: [{ type: Loud, nullable: true }], nullable: true },
      nested: { type: [[Loud]], nullable: true },
      words: { type: Words, nullable: true },
    },
    resolve: ({ args }) => args,
  });

  r.queryField("answer", {
    type: Answer,
    resolve: () => ({
      one: "a",
      many: ["b", "c"],
      maybe: null,
      gaps: ["d", null],
      nested: [["e"], []],
    }),
  });

  const run = (query: string, variables?: Record<string, unknown>) =>
    r.execute({ query, variables }, {}) as Promise<any>;

  beforeEach(() => {
    parsed.length = 0;
  });

  test("parse sees every value once, and no nulls", async () => {
    expect(
      await run(
        `{ lists(many: ["a", "b"], gaps: ["c", null], nested: [["d"], []],
            words: { one: "e", many: ["f"], maybe: null }) }`,
      ),
    ).toEqual({
      data: {
        lists: {
          many: ["a!", "b!"],
          gaps: ["c!", null],
          nested: [["d!"], []],
          words: { one: "e!", many: ["f!"], maybe: null },
        },
      },
    });

    expect(parsed).toEqual(["a", "b", "c", "d", "e", "f"]);
  });

  test("variables take the same way", async () => {
    const query = `query ($many: [Loud!], $gaps: [Loud], $words: Words) {
      lists(many: $many, gaps: $gaps, words: $words)
    }`;

    expect(
      await run(query, {
        many: ["a"],
        gaps: [null],
        words: { one: "b", many: [] },
      }),
    ).toEqual({
      data: {
        lists: {
          many: ["a!"],
          gaps: [null],
          words: { one: "b!", many: [] },
        },
      },
    });

    expect(parsed).toEqual(["a", "b"]);
  });

  test("a single value stands for a list of one", async () => {
    expect(
      await run(`{ lists(many: "a", words: { one: "b", many: "c" }) }`),
    ).toEqual({
      data: { lists: { many: ["a!"], words: { one: "b!", many: ["c!"] } } },
    });
  });

  test("parse gets the JSON the client sent, of any type", async () => {
    const values = [1.5, true, [1, null], { a: { b: "c" } }, ""];
    for (const word of values) {
      await run("query ($word: Loud!) { one(word: $word) }", { word });
    }

    expect(parsed).toEqual(values);
  });

  test("a value parse refuses fails its field with the message", async () => {
    for (const args of [
      `one(word: "refused")`,
      `lists(many: ["a", "refused"])`,
      `lists(nested: [["refused"]])`,
      `lists(words: { one: "a", many: [], maybe: "refused" })`,
    ]) {
      const { data, errors } = await run(
        `{ bad: ${args} good: one(word: "a") }`,
      );
      expect(data).toEqual({ bad: null, good: { word: "a!" } });
      expect(errors).toHaveLength(1);
      expect(errors[0]).toMatchObject({ message: "too quiet", path: ["bad"] });
    }
  });

  test("other errors of parse stay on the server", async () => {
    const { errors } = await run(`{ one(word: "broken") }`);
    expect(errors[0].message).toBe("Unexpected error.");
    expect(JSON.stringify(errors)).not.toContain("password");
  });

  test("null where the type forbids it never reaches parse", async () => {
    for (const args of [
      "one(word: null)",
      "one",
      `lists(many: ["a", null])`,
      "lists(words: { many: [] })",
    ]) {
      const { data, errors } = await run(`{ ${args} }`);
      expect(data).toBeNull();
      expect(errors).toHaveLength(1);
    }

    expect(parsed).toEqual([]);
  });

  test("serialize sees every value of a result, and no nulls", async () => {
    expect(await run("{ answer { one many maybe gaps nested } }")).toEqual({
      data: {
        answer: {
          one: "<a>",
          many: ["<b>", "<c>"],
          maybe: null,
          gaps: ["<d>", null],
          nested: [["<e>"], []],
        },
      },
    });
  });
});

describe("values JSON doesn't have", async () => {
  const Money = scalar("Money", {
    parse: (value) => BigInt(value as string),
    serialize: (value) => value.toString(),
  });

  const When = scalar("When", {
    parse: (value) => new Date(value as string),
    serialize: (value) => value.toISOString(),
  });

  const db = await makeDBForTest(
    "",
    defineRelations({}, () => ({})),
  );
  const r = await rumble({ db });

  r.queryField("double", {
    type: Money,
    args: { of: Money },
    resolve: ({ args }) => args.of * 2n,
  });

  r.queryField("nextDay", {
    type: When,
    args: { after: When },
    resolve: ({ args }) => new Date(args.after.getTime() + 86_400_000),
  });

  test("a scalar whose values are bigints", async () => {
    expect(
      await r.execute({ query: `{ double(of: "9007199254740993") }` }, {}),
    ).toEqual({ data: { double: "18014398509481986" } });
  });

  test("a scalar whose values are Dates", async () => {
    expect(
      await r.execute(
        { query: `{ nextDay(after: "2024-02-28T10:00:00Z") }` },
        {},
      ),
    ).toEqual({ data: { nextDay: "2024-02-29T10:00:00.000Z" } });
  });
});

describe("values of any class", async () => {
  class Distance {
    constructor(readonly meters: number) {}
  }

  const Length = scalar("Length", {
    parse: (value) => new Distance(Number.parseFloat(value as string)),
    serialize: (value) => {
      if (value.meters < 0) {
        throw new RumbleError("no length");
      }

      return `${value.meters}m`;
    },
  });

  const db = await makeDBForTest(
    "",
    defineRelations({}, () => ({})),
  );
  const r = await rumble({ db });

  const Box = r.inputType("Box", {
    fields: { sides: [Length] },
    validate: ({ sides }) => {
      if (!sides.every((side) => side instanceof Distance)) {
        throw new RumbleError("no distances");
      }

      return { sides: [...sides].reverse() };
    },
  });

  const Sides = r.objectType("Sides", {
    fields: { all: [Length], wrong: { type: Length, nullable: true } },
  });

  r.queryField("sides", {
    type: Sides,
    args: { box: Box },
    resolve: ({ args }) => ({
      all: args.box.sides.map((side) => new Distance(side.meters * 2)),
      wrong: new Distance(-1),
    }),
  });

  const run = (fields: string) =>
    r.execute(
      { query: `{ sides(box: { sides: ["1m", "2m"] }) { ${fields} } }` },
      {},
    ) as Promise<any>;

  test("reach input types, resolvers and serialize as they are", async () => {
    expect(await run("all")).toEqual({
      data: { sides: { all: ["4m", "2m"] } },
    });
  });

  test("a value that can't be serialized fails only where it is asked for", async () => {
    const { data, errors } = await run("all wrong");
    expect(data).toEqual({ sides: { all: ["4m", "2m"], wrong: null } });
    expect(errors).toMatchObject([
      { message: "no length", path: ["sides", "wrong"] },
    ]);
  });
});

describe("columns of scalars that store something else than clients see", async () => {
  /**
   * Euros for clients, cents in the database.
   */
  const Euros = scalar("Euros", {
    parse: (value) => {
      const cents = Math.round(Number(value) * 100);
      if (Number.isNaN(cents)) {
        throw new RumbleError("not an amount");
      }

      return cents;
    },
    serialize: (cents) => cents / 100,
  });

  const shops = pg.pgTable("shops", {
    id: pg.integer().primaryKey(),
    fee: Euros.column({ sqlType: "integer" }),
  });

  const offers = pg.pgTable("offers", {
    id: pg.integer().primaryKey(),
    shopId: pg.integer(),
    price: Euros.column({ sqlType: "integer" }),
    steps: Euros.column({ sqlType: "integer" }).array(),
  });

  const db = await makeDBForTest(
    `create table shops (id integer primary key, fee integer);
     create table offers (id integer primary key, "shopId" integer, price integer, steps integer[]);
     insert into shops values (1, 250), (2, null);
     insert into offers values
       (1, 1, 100, '{100,250}'), (2, 1, 250, '{250}'), (3, 2, 1999, '{}'), (4, null, null, null);`,
    defineRelations({ shops, offers }, (r) => ({
      offers: { shop: r.one.shops({ from: r.offers.shopId, to: r.shops.id }) },
    })),
  );

  const r = await rumble({ db });
  r.abilities.shops.allow("read");
  // rules and `guarded` take what the database holds
  r.abilities.offers
    .allow("read")
    .when(({ context }: any) =>
      context.cheap ? { where: { price: { lt: 250 } } } : "allow",
    );

  r.implementObject({ table: "shops" });
  r.implementObject({ table: "offers" });
  r.implementQuery({ table: "offers" });
  const inResolver = insideResolver(r);

  const find = async (where: string) => {
    const { data, errors }: any = await r.execute(
      { query: `{ offers(where: ${where}, orderBy: { id: asc }) { id } }` },
      {},
    );

    return errors?.[0].message ?? data.offers.map((row: any) => Number(row.id));
  };

  test("filters take what clients see, with every operator", async () => {
    const found = Object.fromEntries(
      await Promise.all(
        [
          "{ price: { eq: 2.5 } }",
          "{ price: { ne: 2.5 } }",
          "{ price: { in: [1, 19.99] } }",
          "{ price: { notIn: [1, 19.99] } }",
          "{ price: { gt: 1, lte: 19.99 } }",
          "{ price: { OR: [{ lt: 2.5 }, { isNull: true }] } }",
          "{ NOT: { price: { gte: 2.5 } } }",
          "{ steps: { eq: [2.5] } }",
          "{ steps: { arrayContains: [2.5] } }",
          "{ steps: { arrayContained: [2.5, 7] } }",
          "{ steps: { arrayOverlaps: [1, 7] } }",
          "{ shop: { fee: { eq: 2.5 } } }",
          "{ OR: [{ shop: { fee: { isNull: true } } }, { price: { eq: 1 } }] }",
        ].map(async (where) => [where, await find(where)]),
      ),
    );

    expect(found).toEqual({
      "{ price: { eq: 2.5 } }": [2],
      "{ price: { ne: 2.5 } }": [1, 3],
      "{ price: { in: [1, 19.99] } }": [1, 3],
      "{ price: { notIn: [1, 19.99] } }": [2],
      "{ price: { gt: 1, lte: 19.99 } }": [2, 3],
      "{ price: { OR: [{ lt: 2.5 }, { isNull: true }] } }": [1, 4],
      "{ NOT: { price: { gte: 2.5 } } }": [1],
      "{ steps: { eq: [2.5] } }": [2],
      "{ steps: { arrayContains: [2.5] } }": [1, 2],
      "{ steps: { arrayContained: [2.5, 7] } }": [2, 3],
      "{ steps: { arrayOverlaps: [1, 7] } }": [1],
      "{ shop: { fee: { eq: 2.5 } } }": [1, 2],
      "{ OR: [{ shop: { fee: { isNull: true } } }, { price: { eq: 1 } }] }": [
        1, 3,
      ],
    });
  });

  test("a value parse refuses fails the filter, wherever it is", async () => {
    for (const where of [
      `{ price: { eq: "x" } }`,
      `{ price: { in: [1, "x"] } }`,
      `{ steps: { arrayContains: ["x"] } }`,
      `{ OR: [{ price: { eq: 1 } }, { NOT: { shop: { fee: { gt: "x" } } } }] }`,
    ]) {
      expect({ where, answer: await find(where) }).toEqual({
        where,
        answer: "not an amount",
      });
    }
  });

  test("rules and guarded use the stored values", async () => {
    const cheap: any = await r.execute(
      { query: "{ offers(orderBy: { id: asc }) { id price steps } }" },
      { cheap: true } as any,
    );

    expect(cheap.data.offers).toEqual([{ id: "1", price: 1, steps: [1, 2.5] }]);

    const rows: any = await inResolver((guarded) =>
      guarded.offers.findMany({
        where: { price: { gte: 250 } },
      }),
    );

    rows.sort((a: any, b: any) => a.id - b.id);
    expect(rows.map((row: any) => [row.id, row.price, row.steps])).toEqual([
      [2, 250, [250]],
      [3, 1999, []],
    ]);
  });
});

describe("JSON", async () => {
  const forms = pg.pgTable("forms", {
    id: pg.integer().primaryKey(),
    fields: pg.json(),
  });

  const db = await makeDBForTest(
    `create table forms (id integer primary key, fields json);
     insert into forms values (1, '{"zip":1,"city":{"y":1,"x":2},"address":[{"b":1,"a":2}]}');`,
    defineRelations({ forms }, () => ({})),
  );

  const r = await rumble({ db });
  r.abilities.forms.allow("read");
  r.implementObject({ table: "forms" });
  r.implementQuery({ table: "forms" });
  r.queryField("echo", {
    type: "String",
    args: { json: "JSON" },
    resolve: ({ args }) => JSON.stringify(args.json),
  });

  const text = `{"zip":1,"city":{"y":1,"x":2},"address":[{"b":1,"a":2}]}`;

  // `json` keeps the order in Postgres, but the API sorts the keys by name.
  test("a json column keeps the order of its keys", async () => {
    const { data }: any = await r.execute(
      { query: "{ forms { fields } }" },
      {},
    );

    expect(data.forms[0].fields).toEqual(JSON.parse(text));
    expect(JSON.stringify(data.forms[0].fields)).toBe(text);
  });

  // The same for arguments.
  test("a JSON argument keeps the order of its keys", async () => {
    const { data }: any = await r.execute(
      {
        query: "query ($json: JSON!) { echo(json: $json) }",
        variables: { json: JSON.parse(text) },
      },
      {},
    );

    expect(JSON.parse(data.echo)).toEqual(JSON.parse(text));
    expect(data.echo).toBe(text);
  });
});
