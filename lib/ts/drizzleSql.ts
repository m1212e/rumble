// The engine writes an ability as SQL with the table left open
// (`__rumble_table__`) and `$n` parameters; this makes a Drizzle `SQL` of
// it for one table.

import { type SQL, sql } from "drizzle-orm";

export function drizzleSql(
  text: string,
  params: unknown[],
  table: unknown,
): SQL {
  const chunks = text.split(/(__rumble_table__|\$\d+)/).map((part) => {
    if (part === "__rumble_table__") {
      return sql`${table}`;
    }

    if (/^\$\d+$/.test(part)) {
      return sql`${params[Number(part.slice(1)) - 1]}`;
    }

    return sql.raw(part);
  });

  return sql`(${sql.join(chunks)})`;
}
