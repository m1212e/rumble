import { afterEach, describe, expect, test } from "bun:test";
import { defineRelations, sql } from "drizzle-orm";
import * as pg from "drizzle-orm/pg-core";
import { rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

const jobs = pg.pgTable("jobs", {
  id: pg.integer().primaryKey(),
  note: pg.text().notNull(),
});

type Tools = { guarded: any; transaction: any };

async function setup(limits: object = {}) {
  const db = await makeDBForTest(
    "create table jobs (id int primary key, note text not null); insert into jobs values (1, 'a'), (2, 'a');",
    defineRelations({ jobs }, () => ({})),
  );

  const warnings: string[] = [];
  const warn = (_: unknown, message: string) => warnings.push(message);
  const r: any = await rumble({
    db,
    limits,
    logger: { logger: { ...console, info() {}, warn } as any },
  });

  r.abilities.jobs.allow(["read", "update", "delete"]);
  r.implementObject({ table: "jobs" });
  r.implementQuery({ table: "jobs" });

  let body: (tools: Tools) => Promise<unknown>;
  r.queryField("inside", {
    type: "String",
    resolve: async (tools: Tools) =>
      body(tools).then(
        () => "done",
        (e) => String(e.code),
      ),
  });

  /** Runs `write` in a resolver; "done", or the code of its error. */
  const inside = async (write: typeof body): Promise<string> => {
    body = write;
    return (await r.execute({ query: "{ inside }" }, {})).data.inside;
  };

  const notes = async () =>
    (await db.select().from(jobs).orderBy(jobs.id)).map((job) => job.note);

  return { db, inside, notes, warnings };
}

const locks: (() => Promise<void>)[] = [];
afterEach(async () => {
  await Promise.all(locks.splice(0).map((free) => free()));
});

/** Locks job 2 until the function returned is called. */
async function lock(db: any) {
  const client = await db.$client.connect();
  await client.query("begin; select * from jobs where id = 2 for update");
  let held = true;
  const free = async () => {
    if (held) {
      held = false;
      await client.query("rollback");
      client.release();
    }
  };

  locks.push(free);
  return free;
}

const change = (guarded: any, id: number) =>
  guarded.jobs.update({ where: { id }, set: { note: "b" } });

describe("a write that waits for a row", () => {
  test("fails after a while, and nothing of it is written", async () => {
    const { db, inside, notes } = await setup({ writeWaitMs: 100 });
    await lock(db);
    expect(await inside(({ guarded }) => change(guarded, 2))).toBe("TIMEOUT");
    expect(
      await inside(({ guarded }) =>
        guarded.jobs.delete({ where: { id: { gte: 1 } } }),
      ),
    ).toBe("TIMEOUT");
    expect(await notes()).toEqual(["a", "a"]);

    // the setting is gone with the write
    const { rows } = await (db.$client as any).query("show lock_timeout");
    expect(rows).toEqual([{ lock_timeout: "0" }]);
  });

  test("fails in a transaction, which is rolled back", async () => {
    const { db, inside, notes } = await setup({ writeWaitMs: 100 });
    await lock(db);
    const code = await inside(({ transaction }) =>
      transaction(async ({ guarded }: Tools) => {
        await change(guarded, 1);
        await change(guarded, 2);
      }),
    );

    expect(code).toBe("TIMEOUT");
    expect(await notes()).toEqual(["a", "a"]);
  });

  test("waits as long as it takes with `null`", async () => {
    const { db, inside, notes } = await setup({ writeWaitMs: null });
    const free = await lock(db);
    const written = inside(({ guarded }) => change(guarded, 2));
    setTimeout(free, 200);
    expect(await written).toBe("done");
    expect(await notes()).toEqual(["a", "b"]);
  });

  test("keeps a shorter `lock_timeout` of the database", async () => {
    const { db, inside } = await setup();
    await db.execute(sql`select set_config('lock_timeout', '50', false)`);
    const settings: unknown[] = [];
    await inside(({ transaction }) =>
      transaction(async ({ tx }: any) => {
        settings.push((await tx.execute(sql`show lock_timeout`)).rows[0]);
      }),
    );

    expect(settings).toEqual([{ lock_timeout: "50ms" }]);
  });
});

test("a write fails when no transaction comes free, and the log says who keeps them", async () => {
  const { inside, notes, warnings } = await setup({ writeWaitMs: 100 });
  let end = () => {};
  const ended = new Promise<void>((resolve) => {
    end = resolve;
  });

  // the pool has 4 connections, one of which stays free
  let codes: unknown[] = [];
  await inside(async ({ guarded, transaction }) => {
    const open = [1, 2, 3].map(() => transaction(() => ended));
    codes = await Promise.all(
      [
        change(guarded, 1),
        guarded.jobs.delete({ where: { id: 1 } }),
        transaction(() => ended),
      ].map((write) => write.catch((e: any) => e.code)),
    );

    await Bun.sleep(50);
    end();
    await Promise.all(open);
  });

  expect(codes).toEqual(["TIMEOUT", "TIMEOUT", "TIMEOUT"]);
  expect(await notes()).toEqual(["a", "a"]);

  const open = warnings.filter((w) => w.includes("a transaction is open for"));
  expect(open).toHaveLength(3);
});
