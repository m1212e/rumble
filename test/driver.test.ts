// The node-postgres driver: how it reads values, counts, transactions, and
// what toDriver accepts as `db`.
import { afterAll, describe, expect, test } from "bun:test";
import { drizzle } from "drizzle-orm/node-postgres";
import { Client, Pool } from "pg";
import { type Driver, pgDriver } from "../lib/ts";
import { toDriver } from "../lib/ts/driver";
import { relations } from "./db/relations";

const url =
  process.env.DATABASE_URL ??
  "postgresql://postgres:postgres@localhost:5432/postgres";

const pool = new Pool({ connectionString: url, max: 3 });
// BUG (types only): lib/ts/driver.ts:63-77 `PgLike` wants `connect()` of what
// it connects to again, which pg's PoolClient lacks, so `pgDriver(pool)` does
// not compile with pg's own types although it works.
const asPg = (client: unknown) => client as Parameters<typeof pgDriver>[0];
afterAll(() => pool.end());

describe("pgDriver reads", () => {
  const driver = pgDriver(asPg(pool));
  const one = async (sql: string, params: unknown[] = []) =>
    ((await driver.query(sql, params, true)) as unknown[][])[0];

  test("rows come as arrays, writes as their row count", async () => {
    expect(await driver.query("select 1, 'a'", [], true)).toEqual([[1, "a"]]);

    expect(
      await driver.query(
        "select * from (values (1), (2), (3)) v(x) where x > $1",
        [1],
        false,
      ),
    ).toBe(2);

    // a statement without a row count
    expect(await driver.query("set local work_mem = '4MB'", [], false)).toBe(0);
  });

  test("timestamps are read as UTC instants, whatever the time zone", async () => {
    // a local time zone that is not UTC: a timestamp read as local time would be off
    const tz = process.env.TZ;
    process.env.TZ = "America/New_York";

    try {
      expect(
        await one(
          "select '2024-03-01 12:30:00'::timestamp, '2024-03-01 12:30:00+02'::timestamptz",
        ),
      ).toEqual(["2024-03-01T12:30:00.000Z", "2024-03-01T10:30:00.000Z"]);
    } finally {
      process.env.TZ = tz;
    }
  });

  test("dates, times, intervals and JSON stay text", async () => {
    expect(
      await one(
        `select '2024-03-01'::date, '12:30:00'::time, '12:30:00+02'::timetz,
          '1 day'::interval, '{"a": 1}'::json, '{"a": 1}'::jsonb`,
      ),
    ).toEqual([
      "2024-03-01",
      "12:30:00",
      "12:30:00+02",
      "1 day",
      '{"a": 1}',
      '{"a": 1}',
    ]);
  });

  test("arrays of them are read item by item the same way", async () => {
    expect(
      await one(
        `select array['2024-03-01 12:30:00']::timestamp[],
          array['2024-03-01 12:30:00+02']::timestamptz[],
          array['2024-03-01', null]::date[],
          array['12:30:00']::time[],
          array['1 day']::interval[],
          array['{"a":1}']::json[],
          array['{"a":1}']::jsonb[],
          array[1, 2]::int[]`,
      ),
    ).toEqual([
      ["2024-03-01T12:30:00.000Z"],
      ["2024-03-01T10:30:00.000Z"],
      ["2024-03-01", null],
      ["12:30:00"],
      ["1 day"],
      ['{"a":1}'],
      ['{"a": 1}'],
      [1, 2],
    ]);
  });
});

describe("pgDriver connections", () => {
  test("a pool runs as many statements as it has connections, and transactions on one of them", async () => {
    const driver = pgDriver(asPg(pool));
    expect(driver.maxConnections).toBe(3);

    expect(
      pgDriver(asPg(new Pool({ connectionString: url }))).maxConnections,
    ).toBe(10);

    const tx = await driver.begin!();
    expect(tx.maxConnections).toBe(1);
    expect(tx.begin).toBeUndefined();
    await tx.query("begin", [], false);

    const [[pid]] = (await tx.query(
      "select pg_backend_pid()",
      [],
      true,
    )) as number[][];

    // the same connection for every statement of the transaction
    expect(
      (await tx.query("select pg_backend_pid()", [], true)) as number[][],
    ).toEqual([[pid]]);

    await tx.query("rollback", [], false);

    const total = pool.totalCount;
    tx.release(false);
    // kept in the pool
    expect(pool.totalCount).toBe(total);
    expect(pool.idleCount).toBe(total);
  });

  test("a failed transaction's connection is dropped from the pool", async () => {
    const tx = await pgDriver(asPg(pool)).begin!();
    const total = pool.totalCount;
    tx.release(true);
    expect(pool.totalCount).toBe(total - 1);
  });

  test("a single client runs one statement at a time and has no begin", async () => {
    const client = new Client({ connectionString: url });
    await client.connect();

    try {
      const driver = pgDriver(asPg(client));
      expect(driver.maxConnections).toBe(1);
      expect(driver.begin).toBeUndefined();
      expect(await driver.query("select $1::int", [7], true)).toEqual([[7]]);
    } finally {
      await client.end();
    }
  });
});

describe("toDriver", () => {
  test("a driver is used as it is", () => {
    const driver: Driver = {
      query: async (_sql, _params, _returning) => 0,
    };

    expect(toDriver(driver)).toBe(driver);
  });

  test("a drizzle instance runs on its pg client", async () => {
    const db = drizzle({ client: pool, relations });
    const driver = toDriver(db);
    expect(driver.maxConnections).toBe(3);

    expect(await driver.query("select 'via drizzle'", [], true)).toEqual([
      ["via drizzle"],
    ]);
  });

  // BUG: lib/ts/driver.ts:115 tells a driver by `query.length >= 3`, but
  // pg's Pool and Client `query(text, values, callback)` have three
  // parameters too: a bare pool is taken for a driver and the engine's
  // `returning` flag reaches pg as its callback. Unreachable through
  // `rumble()` today (it needs a drizzle instance), latent for `toDriver`.
  test.failing("a pg pool is wrapped", async () => {
    const driver = toDriver(pool);
    expect(driver).not.toBe(pool as any);
    expect(await driver.query("select 2", [], true)).toEqual([[2]]);
  });

  test("anything else is refused", () => {
    const message =
      "rumble: pass a drizzle instance, a pg Pool/Client or a driver as `db`";

    expect(() => toDriver(undefined)).toThrow(message);
    expect(() => toDriver({})).toThrow(message);
    expect(() => toDriver({ $client: {} })).toThrow(message);
  });
});
