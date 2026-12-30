// The database client rumble makes of `db`: how values are read, which
// connection writes run on, and what is accepted.
import { describe, expect, test } from "bun:test";
import { defineRelations } from "drizzle-orm";
import { drizzle } from "drizzle-orm/node-postgres";
import * as pg from "drizzle-orm/pg-core";
import { Client } from "pg";
import { type Driver, RumbleError, rumble } from "../lib/ts";
import { byLevels } from "./byLevels";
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

/**
 * Names that look like the end of a string or a parameter in SQL.
 */
const oddities = pg.pgTable("oddities", {
  id: pg.integer().primaryKey(),
  quoted: pg.integer("it's"),
  price: pg.integer("price$1"),
});

const FIELDS =
  "id at atz day clock span doc docb flag big double spot stamps days docs flags nums bytes";

const openDB = (rows = "") => makeDBForTest(DDL + rows, relations);
type DB = Awaited<ReturnType<typeof openDB>>;

/**
 * `db` with `driver` in place of its client.
 */
const withDriver = (db: object, driver: object) =>
  Object.assign(Object.create(db), driver) as DB;

async function instance(options: { db: DB }) {
  const r = await rumble(options);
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
 * the plain reads the engine falls back to.
 */
async function read(rows: string) {
  const db = await openDB(rows);
  const query = `{ things(orderBy: { id: asc }) { ${FIELDS} } }`;
  const planned = await (await instance({ db }))(query);
  const plain = await (await instance(byLevels(db)))(query);

  expect(plain).toEqual(planned);
  return plain.things;
}

describe("values", () => {
  test("are read by their Postgres type", async () => {
    const [full, empty] = await read(`
      insert into things values (1, '2024-03-01 12:30:00.5', '2024-03-01 12:30:00+02', '2024-03-01', '12:30:00',
        '1 day', '{"a": 1}', '{"a": [1, null]}', true, 9007199254740991, 1.25, '(1.5,-2)',
        '{"2024-03-01 12:30:00+02"}', '{2024-03-01}', array['{"a": "b,c"}']::jsonb[], '{t,f}', '{1,2}',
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
      stamps: ["2024-03-01T10:30:00.000Z"],
      days: ["2024-03-01"],
      docs: [{ a: "b,c" }],
      flags: [true, false],
      nums: [1, 2],
      bytes: "Af8=",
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
    const run = await instance({ db });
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

  test("column names may hold quotes and dollar signs", async () => {
    const relations = defineRelations({ oddities }, () => ({}));
    const db = await makeDBForTest(
      `create table oddities (id int primary key, "it's" int, "price$1" int);`,
      relations,
    );

    const r = await rumble({ db });
    r.abilities.oddities.allow(["read", "create", "update"]);
    r.implementObject({ table: "oddities" });
    r.queryField("write", {
      type: { table: "oddities", name: "Oddity" },
      resolve: async ({ guarded: { oddities } }) => {
        await oddities.insert({ id: 1, quoted: 2, price: 3 });
        return oddities
          .updateOrThrow({
            where: { quoted: 2, price: { gt: 1 } },
            set: { price: 4 },
          })
          .then(([row]) => row!);
      },
    });

    expect(
      await r.execute({ query: "{ write { quoted price } }" }, {}),
    ).toEqual({ data: { write: { quoted: 2, price: 4 } } });
  });

  test("a single client reads, but has no transactions for guarded writes", async () => {
    const pool = (await openDB()).$client;
    const client = new Client(pool.options as object);
    await client.connect();

    try {
      const run = await instance({ db: drizzle({ client, relations }) as any });
      expect(await run("{ add(id: 7) }")).toBe(
        "guarded writes need transactions, which this driver can't open",
      );

      expect(await run("{ things { id } }")).toEqual({ things: [] });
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

    return { run: await instance({ db: withDriver(db, driver) }), log };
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

  test("may ignore parameters, answer right away and have no limit", async () => {
    const db = await openDB();
    const run = await instance({
      db: withDriver(db, {
        query: (sql: string) => (sql.startsWith("SELECT") ? [["[[7]]"]] : 0),
        maxConnections: Number.POSITIVE_INFINITY,
      }),
    });

    expect(await run("{ things { id } }")).toEqual({ things: [{ id: "7" }] });
  });

  test("may give timestamps as dates, and bytes as arrays or text", async () => {
    const at = new Date("2024-03-01T12:30:00.500Z");
    const read = async (bytes: unknown) => {
      // a row is written with its id only, and read again as one text
      const query = async (sql: string) => {
        if (sql.startsWith("INSERT")) {
          return [[at, bytes]];
        }

        return sql.startsWith("SELECT json")
          ? [[JSON.stringify([1, at, "Af8="])]]
          : [];
      };

      const stamped = pg.pgTable("stamped", {
        id: pg.integer().primaryKey(),
        at: pg.timestamp(),
        bytes: pg.bytea(),
      });

      const db = drizzle({
        client: new Client(),
        relations: defineRelations({ stamped }, () => ({})),
      });

      const seen: unknown[] = [];
      const r = await rumble({
        db: Object.assign(Object.create(db), {
          query,
          begin: async () => ({ query, release: () => {} }),
        }) as typeof db,
        onError: (message) => seen.push(message),
      });

      r.abilities.stamped.allow(["read", "create"]);
      r.queryField("read", {
        type: "Boolean",
        resolve: async ({ guarded }) => {
          seen.push(await guarded.stamped.insert({ id: 1 }));
          return true;
        },
      });

      await r.execute({ query: "{ read }" }, {});
      return seen;
    };

    expect(await read(new Uint8Array([1, 255]))).toEqual([
      { id: 1, at, bytes: Buffer.from([1, 255]) },
    ]);

    expect(await read("\\x01ff")).toEqual([
      { id: 1, at, bytes: Buffer.from([1, 255]) },
    ]);
  });
});

describe("a crash of the engine", () => {
  // the engine is of no use afterwards: in a process of its own
  const crash = async (...args: string[]) => {
    const fixture = `${import.meta.dir}/fixtures/crash.ts`;
    const process = Bun.spawn(["bun", fixture, ...args], {
      stdout: "pipe",
      stderr: "pipe",
    });

    const [out, log] = await Promise.all([
      new Response(process.stdout).text(),
      new Response(process.stderr).text(),
    ]);
    return { lines: out.trim().split("\n"), log, code: await process.exited };
  };

  const report = expect.stringContaining("the engine crashed: panicked at");

  test("ends the process, once it is reported", async () => {
    const { lines, log, code } = await crash();
    expect(code).toBe(1);
    expect(lines).toEqual([report]);
    expect(log).toContain("the engine crashed");
  });

  test("fails all requests where the process can't be ended", async () => {
    const { lines, code } = await crash("stays");
    expect(code).toBe(0);
    expect(lines).toEqual([report, expect.any(String)]);
    expect(JSON.parse(lines[1]!)).toEqual(
      Array(3).fill(
        expect.stringContaining("the engine crashed, restart the process"),
      ),
    );
  });
});

test("a mock builds the API, and says why it can't answer", async () => {
  const errors: string[] = [];
  const r = await rumble({
    db: drizzle.mock({ relations }),
    search: true,
    onError: (message) => errors.push(message),
  });

  r.abilities.things.allow("read");
  r.implementObject({ table: "things" });
  r.implementQuery({ table: "things" });
  expect(r.sdl()).toContain("type Thing");

  const { errors: failed } = await r.execute(
    { query: "{ things { id } }" },
    {},
  );
  expect(failed?.[0]?.message).toBe("Unexpected error.");
  expect(errors).toEqual([expect.stringContaining("drizzle.mock()")]);
});

test("anything else is refused", async () => {
  const db = await openDB();
  const message =
    "rumble: pass a drizzle instance, a pg Pool/Client or a driver as `db`";

  // the client of postgres.js is a function, others hold their options
  for (const $client of [() => {}, { options: {} }, 1]) {
    const other = Object.create(db, { $client: { value: $client } });
    await expect(rumble({ db: other })).rejects.toThrow(
      new RumbleError(message),
    );
  }
});
