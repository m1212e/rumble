// `numeric` columns: clients get every digit as text, and compare by the number.

import { beforeAll, describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

const items = pg.pgTable("items", {
  id: pg.integer().primaryKey(),
  price: pg.numeric(),
  rate: pg.numeric({ mode: "number" }),
  units: pg.numeric({ mode: "bigint" }),
  prices: pg.numeric().array(),
});

const EXACT = "12345678901234567.89";
const UNITS = "12345678901234567890";

async function setup() {
  const db = await makeDBForTest(
    `create table items (id integer primary key, price numeric, rate numeric,
       units numeric, prices numeric[]);
     insert into items values
       (1, ${EXACT}, 1.50, ${UNITS}, '{1.50,${EXACT}}'),
       (2, 9.50, 0.1, 7, '{}'),
       (3, 10, null, 1.5, null),
       (4, 'NaN', null, null, '{Infinity}');`,
    defineRelations({ items }, () => ({})),
  );

  const r = await rumble({ db, rest: true });
  r.abilities.items.allow("read");
  r.implementObject({ table: "items" });
  r.implementQuery({ table: "items" });
  r.queryField("typeOf", {
    type: "String",
    args: { price: "Decimal" },
    resolve: ({ args }) => `${typeof args.price} ${args.price}`,
  });

  r.queryField("prices", {
    type: ["Decimal"],
    resolve: () => ["1.50", 2, 1e-7],
  });

  r.queryField("noPrice", {
    type: "Decimal",
    nullable: true,
    resolve: () => "a lot",
  });

  return r;
}

let r: Awaited<ReturnType<typeof setup>>;
beforeAll(async () => {
  r = await setup();
});

const run = (query: string, variables?: Record<string, unknown>) =>
  r.execute({ query, variables }, {}) as Promise<any>;

/**
 * The ids of the rows that `where` finds, or the message why it is refused.
 */
async function find(where: Record<string, unknown>) {
  const { data, errors } = await run(
    `query ($where: ItemWhereInputArgument) {
      items(where: $where, orderBy: { id: asc }) { id }
    }`,
    { where },
  );

  return errors?.[0].message ?? data.items.map((item: any) => Number(item.id));
}

const read = async (id: number, column: string) => {
  const { data, errors } = await run(
    `{ items(where: { id: { eq: ${id} } }) { ${column} } }`,
  );

  return errors?.[0].message ?? data.items[0][column];
};

describe("columns", () => {
  test("a numeric keeps its digits", async () => {
    expect(await read(1, "price")).toBe(EXACT);
    expect(await read(2, "price")).toBe("9.50");
    expect(await read(1, "prices")).toEqual(["1.50", EXACT]);
  });

  test("the mode of a column decides", async () => {
    expect(await read(1, "rate")).toBe(1.5);
    expect(await read(1, "units")).toBe(UNITS);
    expect(await read(2, "units")).toBe(7);
    expect(await read(3, "units")).toBe("1.5 is not a whole number");
  });

  test("what is no number is an error", async () => {
    const message = "GraphQL has no number for";
    expect(await read(4, "price")).toBe(`${message} NaN`);
    expect(await read(4, "prices")).toBe(`${message} Infinity`);
  });
});

describe("filters", () => {
  test("take text and numbers, and compare numbers", async () => {
    expect(await find({ price: { eq: EXACT } })).toEqual([1]);
    expect(await find({ price: { eq: "9.5" } })).toEqual([2]);
    expect(await find({ price: { in: [9.5, "1e1"] } })).toEqual([2, 3]);
    // as text, "9.50" is greater than "10"
    expect(await find({ price: { lt: "10" } })).toEqual([2]);
    expect(await find({ prices: { arrayContains: ["1.5"] } })).toEqual([1]);
    expect(await find({ units: { eq: UNITS } })).toEqual([1]);
    expect(await find({ rate: { eq: 1.5 } })).toEqual([1]);
  });

  test("sorting is by the number", async () => {
    const { data } = await run(
      `{ items(where: { price: { lt: "100" } }, orderBy: { price: desc }) { id } }`,
    );

    expect(data.items).toEqual([{ id: "3" }, { id: "2" }]);
  });

  test("anything else doesn't reach Postgres", async () => {
    const decimal = "is not a decimal number";
    expect(await find({ price: { eq: "a lot" } })).toBe(`"a lot" ${decimal}`);
    expect(await find({ price: { gt: "NaN" } })).toBe(`"NaN" ${decimal}`);
    expect(await find({ price: { eq: true } })).toBe(`true ${decimal}`);
    expect(await find({ price: { eq: "1e999999" } })).toBe(
      `"1e999999" ${decimal}`,
    );

    const whole = "is not a whole number";
    expect(await find({ units: { eq: "1.5" } })).toBe(`"1.5" ${whole}`);
    expect(await find({ units: { eq: "seven" } })).toBe(`"seven" ${whole}`);
  });
});

describe("fields of the app", () => {
  test("arguments arrive as text", async () => {
    const { data } = await run(
      `{ text: typeOf(price: "1.50") number: typeOf(price: 1.5) }`,
    );

    expect(data).toEqual({ text: "string 1.50", number: "string 1.5" });
  });

  test("results are text", async () => {
    const { data } = await run("{ prices }");
    expect(data.prices).toEqual(["1.50", "2", "0.0000001"]);
    expect((await run("{ noPrice }")).errors).toHaveLength(1);
  });
});

test("REST describes and answers text", async () => {
  const schemas = (r.openapi() as any).components.schemas;
  expect(schemas.Decimal).toMatchObject({ type: "string", format: "decimal" });

  const response = await r.handle(
    new Request("http://localhost/api/typeOf?price=1.50"),
  );

  expect(await response.json()).toBe("string 1.50");
});
