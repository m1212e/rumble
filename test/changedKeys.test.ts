// Primary keys Postgres or the app may write differently than the engine does:
// a subscriber has to hear of a deleted row all the same.
import { afterAll, describe, expect, test } from "bun:test";
import { defineRelations, sql } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";
import { until } from "./until";

type Kind = {
  column: () => any;
  ddl: string;
  /**
   * the key in SQL
   */
  key: string;
  /**
   * the key as the app announces it
   */
  announced: unknown;
};

const kinds: Record<string, Kind> = {
  "a date": {
    column: () => pg.date({ mode: "date" }),
    ddl: "date",
    key: "2024-02-04",
    announced: new Date("2024-02-04"),
  },
  "a timestamp": {
    column: () => pg.timestamp({ withTimezone: true }),
    ddl: "timestamptz",
    key: "2024-02-03 04:05:06+00",
    announced: new Date("2024-02-03T04:05:06Z"),
  },
  "a timestamp as text": {
    column: () => pg.timestamp({ mode: "string" }),
    ddl: "timestamp",
    key: "2024-02-03 04:05:06",
    announced: "2024-02-03 04:05:06",
  },
  "a numeric with a scale": {
    column: () => pg.numeric({ precision: 9, scale: 2 }),
    ddl: "numeric(9, 2)",
    key: "2.00",
    announced: "2",
  },
  "padded text": {
    column: () => pg.char({ length: 5 }),
    ddl: "char(5)",
    key: "ab",
    announced: "ab",
  },
  bytes: {
    column: () => pg.bytea(),
    ddl: "bytea",
    key: "\\x6364",
    announced: Buffer.from("cd"),
  },
};

const drops: (() => Promise<unknown>)[] = [];

afterAll(async () => {
  await Promise.all(drops.map((drop) => drop()));
});

/**
 * A subscriber to a table with one row, and how to delete the row past rumble.
 */
async function subscribed({ column, ddl, key }: Kind, slot?: string) {
  const things = pg.pgTable("things", {
    id: column().primaryKey(),
    note: pg.text(),
  });
  const db: any = await makeDBForTest(
    `create table things (id ${ddl} primary key, note text);
     insert into things values ('${key}', 'a');`,
    defineRelations({ things }, () => ({})),
  );

  const changeFeed = slot ? { slot, intervalMs: 20 } : undefined;
  const r: any = await rumble({ db, changeFeed, subscriptionDebounceMs: 5 });
  r.abilities.things.allow("read");
  r.implementObject({ table: "things" });
  r.implementQuery({ table: "things" });

  const query = "subscription { things { note } }";
  const events = r.subscribe({ query }, {});
  const read = async () => (await events.next()).value.data.things;
  expect(await read()).toEqual([{ note: "a" }]);

  // a new subscription reads once more after a moment, which would find the
  // row gone whatever its key is
  await new Promise((resolve) => setTimeout(resolve, 300));
  const next = read();

  return {
    r,
    db,
    next,
    remove: () => db.execute(sql`delete from things`),
    stop: async () => {
      await events.return();
      await r.close();
    },
  };
}

describe("a deleted row is noticed when its key is", () => {
  for (const [name, kind] of Object.entries(kinds)) {
    test(`${name}, announced by the app`, async () => {
      const { r, next, remove, stop } = await subscribed(kind);
      await remove();
      r.deleted("things", [kind.announced]);
      expect(await next).toEqual([]);
      await stop();
    });
  }

  for (const name of ["a timestamp", "a timestamp as text", "bytes"]) {
    test(`${name}, seen by the change feed`, async () => {
      const slot = `rumble_keys_${process.pid}_${drops.length}`;
      const { db, next, remove, stop } = await subscribed(kinds[name]!, slot);
      const slots = sql`from pg_replication_slots where slot_name = ${slot}`;
      // also when the test fails: a slot keeps all WAL from then on
      drops.push(() =>
        until(async () => {
          const drop = sql`select pg_drop_replication_slot(slot_name) ${slots}`;
          return db.execute(drop).then(
            () => true,
            () => false,
          );
        }),
      );

      await until(async () => {
        const ready = sql`select 1 ${slots} and confirmed_flush_lsn is not null`;
        return (await db.execute(ready)).rows.length > 0;
      });

      await remove();
      expect(await next).toEqual([]);
      await stop();
    }, 20_000);
  }
});
