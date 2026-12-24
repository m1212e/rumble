// The database client rumble makes of `db`: how values are read, which
// connection writes run on, and what is accepted.
import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import { drizzle } from "drizzle-orm/node-postgres";
import * as pg from "drizzle-orm/pg-core";
import { Client } from "pg";
import { type Driver, RumbleError, rumble } from "../lib/ts";
import { makeDBForTest } from "./db/db";

const things = pg.pgTable("things", {
  id: pg.integer().primaryKey(),
  at: pg.timestamp(),
  atz: pg.timestamp({ withTimezone: true }),
  day: pg.date(),
  clock: pg.time(),
  span: pg.interval(),
  doc: pg.json(),
  docb: pg.jsonb(),
  flag: pg.boolean(),
  big: pg.bigint({ mode: "number" }),
  double: pg.doublePrecision(),
  spot: pg.point(),
  stamps: pg.timestamp({ withTimezone: true }).array(),
  days: pg.date().array(),
  docs: pg.jsonb().array(),
  flags: pg.boolean().array(),
  nums: pg.integer().array(),
  bytes: pg.bytea(),
});

const relations = defineRelations({ things }, () => ({}));

const DDL = `create table things (
  id int primary key, at timestamp, atz timestamptz, day date, clock time, span interval, doc json, docb jsonb,
  flag boolean, big bigint, "double" double precision, spot point, stamps timestamptz[], days date[], docs jsonb[],
  flags boolean[], nums integer[], bytes bytea
);`;

const FIELDS =
  "id at atz day clock span doc docb flag big double spot stamps days docs flags nums";

const openDB = (rows = "") => makeDBForTest(DDL + rows, relations);
type DB = Awaited<ReturnType<typeof openDB>>;

async function instance(db: DB) {
  const r = await rumble({ db });
  r.abilities.things.allow(["read", "create"]);
  r.implementObject({ table: "things" });
  r.implementQuery({ table: "things" });

  r.queryField("add", {
    type: "Int",
    args: { id: "Int" },
    resolve: async ({ args, guarded }) => {
      await guarded.things.insert({ id: args.id });
      return args.id;
    },
  });

  return async (query: string) => {
    const result: any = await r.execute({ query }, {});
    return result.errors ? result.errors[0].message : result.data;
  };
}

/**
 * The rows, which have to be the same from the one planned statement and from
 * the plain reads the engine falls back to (for a bytea column).
 */
async function read(rows: string) {
  const run = await instance(await openDB(rows));
  const planned = await run(`{ things(orderBy: { id: asc }) { ${FIELDS} } }`);
  const plain = await run(
    `{ things(orderBy: { id: asc }) { ${FIELDS} bytes } }`,
  );

  expect(
    plain.things.map(({ bytes: _, ...thing }: { bytes: unknown }) => thing),
  ).toEqual(planned.things);

  return plain.things;
}

describe("values", () => {
  test("are read by their Postgres type", async () => {
    const [full, empty] = await read(`
      insert into things values (1, '2024-03-01 12:30:00.5', '2024-03-01 12:30:00+02', '2024-03-01', '12:30:00',
        '1 day', '{"a": 1}', '{"a": [1, null]}', true, 9007199254740991, 1.25, '(1.5,-2)',
        '{"2024-03-01 12:30:00+02",null}', '{2024-03-01,null}', array['{"a": "b,c"}']::jsonb[], '{t,f}', '{1,2}',
        '\\x01ff');
      insert into things (id) values (2);`);

    expect(full).toEqual({
      id: "1",
      at: "2024-03-01T12:30:00.500Z",
      atz: "2024-03-01T10:30:00.000Z",
      day: "2024-03-01",
      clock: "12:30:00",
      span: "1 day",
      doc: { a: 1 },
      docb: { a: [1, null] },
      flag: true,
      big: 9007199254740991,
      double: 1.25,
      spot: { x: 1.5, y: -2 },
      stamps: ["2024-03-01T10:30:00.000Z", null],
      days: ["2024-03-01", null],
      docs: [{ a: "b,c" }],
      flags: [true, false],
      nums: [1, 2],
      bytes: '{"type":"Buffer","data":[1,255]}',
    });

    const { id, ...columns } = empty;
    expect(id).toBe("2");
    expect(new Set(Object.values(columns))).toEqual(new Set([null]));
  });

  test("timestamps outside the usual years, and infinity", async () => {
    const rows = await read(`insert into things (id, at, atz) values
      (1, '0044-03-15 12:00:00 BC', '0044-03-15 12:00:00+00 BC'),
      (2, '10000-01-01', '10000-01-01 00:00:00+00'),
      (3, 'infinity', '-infinity');`);

    const stamps = rows.map((t: any) => [t.at, t.atz]);
    const year44 = "-000043-03-15T12:00:00.000Z";
    const year10000 = "+010000-01-01T00:00:00.000Z";
    expect(stamps).toEqual([
      [year44, year44],
      [year10000, year10000],
      ["infinity", "-infinity"],
    ]);
  });
});

describe("node-postgres", () => {
  test("a write takes one connection of the pool and hands it back", async () => {
    const db = await openDB();
    const run = await instance(db);
    let taken = 0;
    const count = () => {
      taken++;
    };

    db.$client.on("acquire", count);
    expect(await run("{ add(id: 1) }")).toEqual({ add: 1 });
    db.$client.off("acquire", count);

    expect(taken).toBe(1);
    expect(db.$client.idleCount).toBe(db.$client.totalCount);
  });

  test("a single client is enough", async () => {
    const pool = (await openDB()).$client;
    const client = new Client(pool.options as object);
    await client.connect();

    try {
      const run = await instance(drizzle({ client, relations }) as any);
      expect(await run("{ add(id: 7) }")).toEqual({ add: 7 });
      expect(await run("{ things { id } }")).toEqual({ things: [{ id: "7" }] });
    } finally {
      await client.end();
    }
  });
});

describe("a driver of the host", () => {
  /**
   * `db` with a driver over its pool, which logs what it is asked to do.
   */
  async function driven() {
    const db = await openDB("insert into things (id) values (1);");
    const log: string[] = [];
    const over = (
      client: { query: (...args: any[]) => Promise<any> },
      name: string,
    ): Driver => ({
      query: async (sql, params, returning) => {
        log.push(`${name}: ${sql.split(" ")[0]!.toUpperCase()}`);
        const result = await client.query({
          text: sql,
          values: params,
          rowMode: "array",
        });

        return returning ? result.rows : (result.rowCount ?? 0);
      },
    });

    const driver: Driver = {
      ...over(db.$client, "pool"),
      begin: async () => {
        const connection = await db.$client.connect();
        return {
          ...over(connection, "tx"),
          release: (failed) => {
            log.push(`release ${failed}`);
            connection.release(failed);
          },
        };
      },
    };

    const run = await instance(
      Object.assign(Object.create(db), driver) as typeof db,
    );

    return { run, log };
  }

  test("runs the statements, those of a write on what `begin` gives", async () => {
    const { run, log } = await driven();
    expect(await run("{ things { id nums bytes } }")).toEqual({
      things: [{ id: "1", nums: null, bytes: null }],
    });

    expect(new Set(log)).toEqual(new Set(["pool: SELECT"]));

    log.length = 0;
    expect(await run("{ add(id: 2) }")).toEqual({ add: 2 });
    expect(log[0]).toBe("tx: BEGIN;");
    expect(log.slice(-2)).toEqual(["tx: COMMIT;", "release false"]);
  });
});

test("anything else is refused", async () => {
  const db = await openDB();
  const message =
    "rumble: pass a drizzle instance, a pg Pool/Client or a driver as `db`";

  for (const $client of [{}, 1]) {
    const other = Object.create(db, { $client: { value: $client } });
    await expect(rumble({ db: other })).rejects.toThrow(
      new RumbleError(message),
    );
  }
});
