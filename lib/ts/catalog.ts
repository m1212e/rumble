// Reads a drizzle schema and its relations into the catalog the engine builds
// its models from.

import {
  EmptyFilter,
  getColumns,
  getTableName,
  getTableSchema,
  is,
  View,
} from "drizzle-orm";
import { getTableConfig } from "drizzle-orm/pg-core";
import { findKey } from "es-toolkit";
import type { Catalog, CatalogField, CatalogRelation } from "#wasm";
import { RumbleError } from "./error";

/**
 * Turns a drizzle column into its SQL type as text, like `varchar` or `text[]`,
 * plus the allowed values if it is an enum.
 */
function columnType(column: any): Pick<CatalogField, "type" | "enum"> {
  const array = "[]".repeat(column.dimensions ?? 0);
  if (column.enum?.enumName) {
    const { schema, enumName } = column.enum;

    return {
      type: (schema ? `${schema}.${enumName}` : enumName) + array,
      enum: { values: [...column.enumValues] },
    };
  }

  const sql = String(column.getSQLType())
    .replace(/\s*\([^)]*\)/, "")
    .trim()
    .toLowerCase();

  return { type: sql + array };
}

/**
 * Lists the columns of a drizzle table with their types and keys.
 */
function fieldsOf(table: any): CatalogField[] {
  // column level `.primaryKey()` and table level `primaryKey({ columns })`
  const keys = getTableConfig(table).primaryKeys.flatMap((pk) =>
    pk.columns.map((c) => c.name),
  );

  return Object.entries<any>(getColumns(table)).map(([name, c]) => ({
    name,
    column: c.name !== name ? c.name : undefined,
    ...columnType(c),
    nullable: !c.notNull,
    primaryKey: c.primary || keys.includes(c.name),
    auto: c.columnType?.includes("Serial") || undefined,
  }));
}

function relation(from: string, name: string, rel: any): CatalogRelation {
  if (rel.through) {
    throw new RumbleError(
      `relation ${from}.${name}: \`through\` is not supported yet, relate both tables to the junction table instead`,
    );
  }

  if (rel.isFilterReversed && rel.where !== EmptyFilter) {
    throw new RumbleError(
      `relation ${from}.${name} takes over the \`where\` of its other side, which is not supported: give it its own \`from\` and \`to\``,
    );
  }

  /**
   * The keys of `columns` in their drizzle table.
   */
  const keysOf = (table: any, columns: any[]) =>
    columns.map((c) => findKey(getColumns(table), (o) => o === c._.column)!);

  return {
    name,
    target: rel.targetTableName,
    many: rel.relationType === "many",
    from: keysOf(rel.sourceTable, rel.sourceColumns),
    to: keysOf(rel.targetTable, rel.targetColumns),
  };
}

/**
 * Builds the catalog from a drizzle instance created with `relations`.
 */
export function catalogFromDrizzle(relations: Record<string, any>): Catalog {
  return {
    models: Object.entries(relations)
      // views have no primary key and are not exposed
      .filter(([, { table }]) => !is(table, View))
      .map(([key, { table, relations: own = {} }]) => ({
        name: key,
        table: getTableName(table),
        schema: getTableSchema(table),
        fields: fieldsOf(table),
        relations: Object.entries(own).map(([name, rel]) =>
          relation(key, name, rel),
        ),
      })),
  };
}
