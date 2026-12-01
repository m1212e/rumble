import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import { drizzle } from "drizzle-orm/node-postgres";
import {
  bigint,
  bigserial,
  numeric,
  pgTable,
  text,
  timestamp,
  varchar,
} from "drizzle-orm/pg-core";
import { createBlockEverythingFilter } from "../../lib/abilityBuilder/tableAbilities";
import { createDistinctValuesFromSQLType } from "../../lib/helpers/sqlTypes/distinctValuesFromSQLType";
import { tableHelper } from "../../lib/helpers/tableHelpers";

describe("createDistinctValuesFromSQLType", () => {
  test.each([
    "bigint",
    "bigserial",
    "int8",
    "bigint unsigned",
    "varchar(256)",
    "numeric(10, 2)",
    "timestamp with time zone",
    "timestamp(3)",
    "enum('a','b')",
  ])("supports %s", (sqlType) => {
    const { value1, value2 } = createDistinctValuesFromSQLType(sqlType);
    expect(value1).not.toEqual(value2);
  });
});

// https://github.com/m1212e/rumble/issues/30
describe("block everything filter for non trivial primary key types", () => {
  const cities = pgTable("cities", {
    rs: bigint("rs", { mode: "number" }).primaryKey(),
    name: text("name"),
  });
  const bigCities = pgTable("big_cities", {
    rs: bigint("rs", { mode: "bigint" }).primaryKey(),
  });
  const serialCities = pgTable("serial_cities", {
    rs: bigserial("rs", { mode: "number" }).primaryKey(),
  });
  const codes = pgTable("codes", {
    code: varchar("code", { length: 12 }).primaryKey(),
  });
  const amounts = pgTable("amounts", {
    amount: numeric("amount", { precision: 10, scale: 2 }).primaryKey(),
  });
  const events = pgTable("events", {
    at: timestamp("at", { withTimezone: true }).primaryKey(),
  });

  const schema = { cities, bigCities, serialCities, codes, amounts, events };
  const relations = defineRelations(schema, () => ({}));
  const db = drizzle.mock({ relations });

  test.each(Object.keys(schema))("%s", (table) => {
    const { where } = createBlockEverythingFilter(
      table,
      tableHelper({ db: db as any, table: table as any }),
    );
    expect(where.AND).toHaveLength(2);
  });
});
