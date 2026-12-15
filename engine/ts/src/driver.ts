// The engine runs every query through Toasty; the host only sends SQL to
// the database. A driver is any object with this one method.

export type Driver = {
  /** Runs `sql`; resolves to the rows as arrays, or the affected row count. */
  query(sql: string, params: unknown[], returning: boolean): Promise<unknown[][] | number>;
};

type PgLike = {
  query(q: { text: string; values: unknown[]; rowMode: "array" }): Promise<{
    rows: unknown[][];
    rowCount: number | null;
  }>;
};

const logSql = typeof process !== "undefined" && !!process.env?.RUMBLE_LOG_SQL;

/** A driver for node-postgres (`pg`) pools and clients. */
export function pgDriver(client: PgLike): Driver {
  return {
    async query(sql, params, returning) {
      if (logSql) console.error(sql, params);
      const result = await client.query({ text: sql, values: params, rowMode: "array" });
      return returning ? result.rows : (result.rowCount ?? 0);
    },
  };
}

/** Picks a driver for a drizzle instance, a pg client or a driver. */
export function toDriver(db: any): Driver {
  if (db && typeof db.query === "function" && db.query.length >= 3) return db as Driver;
  const client = db?.$client ?? db;
  if (client && typeof client.query === "function") return pgDriver(client);
  throw new Error("rumble: pass a drizzle instance, a pg Pool/Client or a driver as `db`");
}
