import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import { integer, pgTable, pgView, text } from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

// Ported from primaryKeyDbName.test.ts and viewsWithoutPrimaryKey.test.ts.

describe("primary keys with a differing database name", () => {
  const accounts = pgTable("accounts_pk_name_test", {
    accountId: text("account_id").primaryKey(),
    name: text(),
  });

  const relations = defineRelations({ accounts }, () => ({ accounts: {} }));

  test("a table without abilities returns no rows instead of failing", async () => {
    const db = await makeDBForTest(
      `create table accounts_pk_name_test (account_id text primary key, name text);
       insert into accounts_pk_name_test (account_id, name) values ('a', 'first');`,
      relations,
    );

    const r = await rumble({ db });
    r.implementObject({ table: "accounts" });
    r.implementQuery({ table: "accounts" });

    const result: any = await r.execute(
      { query: "{ accounts { accountId } }" },
      {},
    );

    expect(result.errors).toBeUndefined();
    expect(result.data.accounts).toEqual([]);
  });

  test("the primary key reads by its ts name", async () => {
    const db = await makeDBForTest(
      `create table accounts_pk_name_test (account_id text primary key, name text);
       insert into accounts_pk_name_test (account_id, name) values ('a', 'first');`,
      relations,
    );

    const r = await rumble({ db });
    r.abilityBuilder.accounts.allow("read");
    r.implementObject({ table: "accounts" });
    r.implementQuery({ table: "accounts" });

    const result: any = await r.execute(
      {
        query: `{ accounts { accountId name } account(accountId: "a") { name } }`,
      },
      {},
    );

    expect(result.errors).toBeUndefined();

    expect(result.data).toEqual({
      accounts: [{ accountId: "a", name: "first" }],
      account: { name: "first" },
    });
  });
});

describe("schemas containing views without a primary key", () => {
  const things = pgTable("things_table_for_view_pk_test", {
    id: text().primaryKey(),
    quantity: integer().notNull(),
  });

  const thingsView = pgView("things_view_for_view_pk_test", {
    id: text(),
    quantity: integer(),
  }).existing();

  const relations = defineRelations({ things, thingsView }, () => ({
    things: {},
  }));

  const ddl = `create table things_table_for_view_pk_test (id text primary key, quantity integer not null);
    create view things_view_for_view_pk_test as select id, quantity from things_table_for_view_pk_test;
    insert into things_table_for_view_pk_test (id, quantity) values ('a', 3);`;

  test("building abilities and executing a query does not throw", async () => {
    const db = await makeDBForTest(ddl, relations);
    const r = await rumble({ db });
    r.abilityBuilder.things.allow(["read"]);
    r.implementObject({ table: "things" });
    r.implementQuery({ table: "things" });

    const result: any = await r.execute(
      { query: "{ things { id quantity } }" },
      {},
    );

    expect(result.errors).toBeUndefined();
    expect(result.data.things).toEqual([{ id: "a", quantity: 3 }]);
  });

  test("the view is excluded from the ability builder", async () => {
    const db = await makeDBForTest(ddl, relations);
    const r = await rumble({ db });
    expect(Object.keys(r.abilityBuilder)).toContain("things");
    expect(Object.keys(r.abilityBuilder)).not.toContain("thingsView");
  });
});
