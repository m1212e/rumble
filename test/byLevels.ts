import type { Pool } from "pg";

/**
 * The options of an instance on `db` that reads its relations level by level, the way the
 * engine falls back to when it can't use the one statement of its planner:
 * this one never gets a readable answer to it. The reads of a level must not
 * merge, as one statement for many looks like the planner's.
 */
export function byLevels<DB extends { $client: Pool }>(db: DB) {
  const pool = db.$client;
  const planned =
    /^(\/\*.*?\*\/ )?SELECT (\(SELECT )?(CASE .*? FROM \(SELECT )?coalesce\(json_agg/;

  const query = async (...args: Parameters<Pool["query"]>) => {
    const result: any = await pool.query(...args);
    const [statement] = args as unknown as [string | { text: string }];
    const text = typeof statement === "string" ? statement : statement.text;
    return planned.test(text)
      ? { ...result, rows: result.rows.map(() => ["unreadable"]) }
      : result;
  };

  const $client = Object.create(pool, { query: { value: query } });
  return {
    db: Object.create(db, { $client: { value: $client } }) as DB,
    sharedReads: { hostReads: false },
  };
}
