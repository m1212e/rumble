// The `where` of drizzle relations, e.g. `publishedPosts`.

import { EmptyFilter } from "drizzle-orm";
import type { Setup } from "#wasm";

/**
 * Hands the `where` of every relation to the engine, which applies it
 * wherever the relation is read or filtered by.
 */
export function applyRelationFilters(
  setup: Setup,
  relations: Record<string, any>,
) {
  for (const [table, entry] of Object.entries(relations)) {
    for (const [name, relation] of Object.entries<any>(entry.relations ?? {})) {
      const { targetTableName, where } = relation;
      if (where === undefined || where === EmptyFilter) {
        continue;
      }

      const filter = setup.readFilter(targetTableName, where);
      if (filter) {
        setup.filterRelation(table, name, filter);
      }
    }
  }
}
