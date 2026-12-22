// The `where` of drizzle relations, e.g. `publishedPosts`.

import { EmptyFilter } from "drizzle-orm";
import type { EngineBuilder } from "#wasm";
import type { createFields } from "./filters";

/**
 * Hands the `where` of every relation to the engine, which applies it
 * wherever the relation is read or filtered by.
 */
export function applyRelationFilters(
  builder: EngineBuilder,
  relations: Record<string, any>,
  fields: ReturnType<typeof createFields>,
) {
  for (const [table, entry] of Object.entries(relations)) {
    for (const [name, relation] of Object.entries<any>(entry.relations ?? {})) {
      const { targetTableName, where } = relation;
      if (where === undefined || where === EmptyFilter) {
        continue;
      }

      const filter = fields.fromObject(targetTableName, where);
      if (filter) {
        builder.filterRelation(table, name, filter);
      }
    }
  }
}
