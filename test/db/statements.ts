import type { Pool } from "pg";

/**
 * Every statement sent through the pool's connections, for counting and
 * EXPLAIN. Install it before the pool's first connection.
 */
export function recordStatements(pool: Pool) {
  const statements: string[] = [];
  const values: unknown[][] = [];
  pool.on("connect", (client) => {
    const query = client.query.bind(client) as (...a: unknown[]) => unknown;
    (client as any).query = (...a: unknown[]) => {
      const q = a[0] as string | { text?: string; values?: unknown[] };
      const text = typeof q === "string" ? q : q?.text;
      if (text) {
        statements.push(text);
        values.push((Array.isArray(a[1]) ? a[1] : (q as any)?.values) ?? []);
      }

      return query(...a);
    };
  });

  return { statements, values };
}
