import type { Pool } from "pg";

/**
 * `db` for an instance that reads its relations level by level, the way the
 * engine falls back to when it can't use the one statement of its planner:
 * this one never gets a readable answer to it.
 */
export function byLevels<DB extends { $client: Pool }>(db: DB): DB {
  const pool = db.$client;
  const planned = /^(\/\*.*?\*\/ )?SELECT (\(SELECT )?coalesce\(json_agg/;

  const query = async (...args: Parameters<Pool["query"]>) => {
    const result: any = await pool.query(...args);
    const [statement] = args as unknown as [string | { text: string }];
    const text = typeof statement === "string" ? statement : statement.text;
    return planned.test(text)
      ? { ...result, rows: result.rows.map(() => ["unreadable"]) }
      : result;
  };

  return Object.create(db, {
    $client: { value: Object.create(pool, { query: { value: query } }) },
  });
}
