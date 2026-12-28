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
import { nodePgCodecs } from "drizzle-orm/node-postgres/codecs";
import { getTableConfig } from "drizzle-orm/pg-core";
import type {
  Catalog,
  CatalogField,
  CatalogRelation,
  DrizzleColumn,
} from "#wasm";
import { RumbleError } from "./error";
import { scalarOf } from "./scalar";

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

  return Object.entries<any>(getColumns(table)).map(([name, c]) => {
    const primaryKey = c.primary || keys.includes(c.name);
    const scalar = scalarOf(c);

    return {
      name,
      column: c.name !== name ? c.name : undefined,
      ...columnType(c),
      scalar: typeof scalar === "object" ? scalar.name : scalar,
      // Postgres makes the columns of a key required, Drizzle does not say so
      nullable: !c.notNull && !primaryKey,
      primaryKey,
      // the database fills other serial columns like any default
      auto: (primaryKey && c.columnType?.includes("Serial")) || undefined,
    };
  });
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
    columns.map(
      (c) =>
        Object.entries(getColumns(table)).find(
          ([, column]) => column === c._.column,
        )![0],
    );

  return {
    name,
    target: rel.targetTableName,
    many: rel.relationType === "many",
    optional: rel.optional ?? true,
    from: keysOf(rel.sourceTable, rel.sourceColumns),
    to: keysOf(rel.targetTable, rel.targetColumns),
  };
}

/**
 * The tables among what Drizzle reads. Views have no primary key and are not
 * exposed, nor are the relations to them.
 */
const tablesOf = (relations: Record<string, any>) =>
  Object.entries(relations).filter(([, { table }]) => !is(table, View));

/**
 * Builds the catalog from a drizzle instance created with `relations`.
 */
export function catalogFromDrizzle(relations: Record<string, any>): Catalog {
  return {
    models: tablesOf(relations).map(
      ([key, { table, relations: own = {} }]) => ({
        name: key,
        table: getTableName(table),
        schema: getTableSchema(table),
        fields: fieldsOf(table),
        relations: Object.entries<any>(own)
          .filter(([, rel]) => !is(rel.targetTable, View))
          .map(([name, rel]) => relation(key, name, rel)),
      }),
    ),
  };
}

/**
 * Lists how Drizzle reads, writes and fills the columns of each table. The
 * engine gives resolvers the same values as Drizzle.
 */
export function columnsFromDrizzle(
  relations: Record<string, any>,
): Record<string, DrizzleColumn[]> {
  const columnsOf = (table: any): DrizzleColumn[] =>
    Object.entries<any>(getColumns(table)).map(([name, c]) => ({
      name,
      codec: c.codec,
      normalize: (nodePgCodecs as Record<string, any>)[c.codec]?.normalize,
      fromDriver: mapper(c, "mapFromDriverValue"),
      toDriver: mapper(c, "mapToDriverValue"),
      scalar: ownScalar(c),
      // like drizzle: `$onUpdate` also fills inserts that have no other default
      onInsert: c.defaultFn ?? (c.default ? undefined : c.onUpdateFn),
      onUpdate: c.onUpdateFn,
    }));

  return Object.fromEntries(
    tablesOf(relations).map(([name, { table }]) => [name, columnsOf(table)]),
  );
}

/**
 * A column's own conversion; nothing when it keeps values as they are.
 */
function mapper(column: any, name: "mapFromDriverValue" | "mapToDriverValue") {
  return column[name].isNoop
    ? undefined
    : (value: unknown) => column[name](value);
}

/**
 * The scalar of a column, unless it is one rumble has anyway.
 */
function ownScalar(column: any): object | undefined {
  const scalar = scalarOf(column);
  return typeof scalar === "object" ? scalar : undefined;
}
