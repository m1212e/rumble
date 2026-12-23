// The engine runs every query through Toasty; the host only sends SQL to
// the database. A driver is any object with this one method.

import pgTypes from "pg-types";

/**
 * Sends rumble's SQL to the database. rumble builds one from your Drizzle
 * instance's client; implement it only to wrap or replace that.
 */
export type Driver = {
  /**
   * Runs one statement. Resolve to the rows as arrays when `returning` is
   * set, else to the number of affected rows.
   */
  query(
    sql: string,
    params: unknown[],
    returning: boolean,
  ): Promise<unknown[][] | number>;

  /**
   * Checks out one connection for a transaction. Implement it when `query`
   * runs on a pool. rumble calls `release` when done, with `failed` set if
   * the connection broke.
   */
  begin?(): Promise<Driver & { release(failed: boolean): void }>;

  /**
   * How many statements may run at once.
   *
   * @default 10
   */
  maxConnections?: number;
};

// Values the engine reads as text: dates and times keep their meaning (no
// local time zone applied), JSON stays a document string.
const text = (v: string) => v;
const isoInstant = (v: string) => new Date(v).toISOString();
// a timestamp without time zone is read as UTC, like drizzle does
const isoUtc = (v: string) => new Date(`${v.replace(" ", "T")}Z`).toISOString();
const textParsers: Record<number, (v: string) => unknown> = {
  114: text, // json
  3802: text, // jsonb
  1082: text, // date
  1083: text, // time
  1266: text, // timetz
  1186: text, // interval
  1114: isoUtc, // timestamp
  1184: isoInstant, // timestamptz
};

// pg-types 2 exports `arrayParser.create`; its bundled types describe a later version
const arrayParser = pgTypes.arrayParser as unknown as {
  create(source: string, parse: (v: string) => unknown): { parse(): unknown[] };
};

const arrayOf = (parse: (v: string) => unknown) => (v: string) =>
  arrayParser.create(v, parse).parse();

const arrayParsers: Record<number, (v: string) => unknown> = {
  199: arrayOf(text), // json[]
  3807: arrayOf(text), // jsonb[]
  1182: arrayOf(text), // date[]
  1183: arrayOf(text), // time[]
  1187: arrayOf(text), // interval[]
  1115: arrayOf(isoUtc), // timestamp[]
  1185: arrayOf(isoInstant), // timestamptz[]
};

const types = {
  getTypeParser(oid: number, format?: "text" | "binary") {
    return (
      textParsers[oid] ??
      arrayParsers[oid] ??
      pgTypes.getTypeParser(oid, format)
    );
  },
};

type PgLike = {
  // a pool's answers a connection, a single client's nothing of use
  connect?(): Promise<unknown>;
  totalCount?: number;
  options?: { max?: number };
  query(q: {
    text: string;
    values: unknown[];
    rowMode: "array";
    types?: unknown;
  }): Promise<{
    rows: unknown[][];
    rowCount: number | null;
  }>;
};

const logSql = typeof process !== "undefined" && !!process.env?.RUMBLE_LOG_SQL;

/**
 * Makes a driver of a node-postgres pool or client. rumble does this for
 * you with the client of your Drizzle instance.
 */
export function pgDriver(client: PgLike): Driver {
  // a pool spreads queries over its connections: a transaction takes one
  const pool = typeof client.totalCount === "number" && client.connect;

  return {
    // a single connection runs one statement at a time
    maxConnections: pool ? (client.options?.max ?? 10) : 1,
    begin: pool
      ? async () => {
          const connection = (await client.connect!()) as PgLike & {
            release(destroy?: boolean): void;
          };

          return {
            ...pgDriver(connection),
            release: (failed) => connection.release(failed || undefined),
          };
        }
      : undefined,
    async query(sql, params, returning) {
      if (logSql) {
        console.error(sql, params);
      }

      const result = await client.query({
        text: sql,
        values: params,
        rowMode: "array",
        types,
      });

      return returning ? result.rows : (result.rowCount ?? 0);
    },
  };
}

/** Picks a driver for a drizzle instance, a pg client or a driver. */
export function toDriver(db: any): Driver {
  // pg's `query` takes three parameters too, but its clients emit events
  if (
    db &&
    typeof db.query === "function" &&
    db.query.length >= 3 &&
    typeof db.on !== "function"
  ) {
    return db as Driver;
  }

  const client = db?.$client ?? db;
  if (client && typeof client.query === "function") {
    return pgDriver(client);
  }

  throw new Error(
    "rumble: pass a drizzle instance, a pg Pool/Client or a driver as `db`",
  );
}
