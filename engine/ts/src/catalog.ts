// Turns a drizzle schema and its relations into the catalog the engine
// builds its Toasty models from.

import { getColumns, getTableName, is, View } from "drizzle-orm";
import { getTableConfig, type PgTable } from "drizzle-orm/pg-core";
import { RumbleError } from "./error";

export type CatalogField = {
  name: string;
  column?: string;
  type?: string;
  enum?: { name: string; values: string[] };
  nullable?: boolean;
  primaryKey?: boolean;
  auto?: boolean;
  belongsTo?: { target: string; key: string; references: string };
  hasMany?: { target: string; pair: string };
  hasOne?: { target: string; pair: string };
};

export type CatalogModel = { name: string; table: string; fields: CatalogField[] };
export type Catalog = { models: CatalogModel[] };

/** Column names, by table key, as the host sees them. */
export type ColumnInfo = Record<string, { columns: string[]; primaryKey: string[] }>;

const pascal = (s: string) =>
  s
    .split(/[^a-zA-Z0-9]+/)
    .filter(Boolean)
    .map((p) => p[0]!.toUpperCase() + p.slice(1))
    .join("");

const SQL_TYPES: Record<string, string> = {
  boolean: "bool",
  smallint: "i16",
  smallserial: "i16",
  integer: "i32",
  serial: "i32",
  bigint: "i64",
  bigserial: "i64",
  real: "f32",
  "double precision": "f64",
  text: "string",
  varchar: "string",
  char: "string",
  "character varying": "string",
  character: "string",
  "timestamp with time zone": "timestamptz",
  "timestamp without time zone": "timestamp",
};

/** The catalog type of a column: see `CatalogField.type` in the engine. */
function columnType(column: any): { type: string; enum?: { name: string; values: string[] } } {
  const array = column.dimensions ? "[]".repeat(column.dimensions) : "";
  if (column.dimensions > 1) {
    throw new RumbleError(`column "${column.name}" has ${column.dimensions} dimensions; only one is supported`);
  }
  if (column.enum?.enumName) {
    const e = column.enum;
    const type = e.schema ? `${e.schema}.${e.enumName}` : e.enumName;
    return { type: type + array, enum: { name: `${pascal(e.enumName)}Enum`, values: [...column.enumValues] } };
  }
  const sql = String(column.getSQLType())
    .replace(/\s*\([^)]*\)/, "")
    .trim()
    .toLowerCase();
  return { type: (SQL_TYPES[sql] ?? sql) + array };
}

const columnOf = (c: any) => c?._?.column ?? c;

/** Builds the catalog from a drizzle instance created with `relations`. */
export function catalogFromDrizzle(relations: Record<string, any>): {
  catalog: Catalog;
  columns: ColumnInfo;
} {
  // views have no primary key and are not exposed
  const tables = (Object.entries(relations) as [string, any][]).filter(([, e]) => !is(e.table, View));
  const keyOfTable = new Map<any, string>();
  for (const [key, entry] of tables) keyOfTable.set(entry.table, key);

  // ts key of a column object, per table
  const columnKey = (tableKey: string, column: any) => {
    const cols = getColumns(relations[tableKey]!.table) as Record<string, any>;
    const found = Object.entries(cols).find(([, c]) => c === columnOf(column));
    if (!found) throw new RumbleError(`column ${columnOf(column).name} not found on ${tableKey}`);
    return found[0];
  };

  const models = new Map<string, CatalogModel>();
  const columns: ColumnInfo = {};

  for (const [key, entry] of tables) {
    const cols = getColumns(entry.table) as Record<string, any>;
    const fields: CatalogField[] = [];
    // column level `.primaryKey()` and table level `primaryKey({ columns })`
    const composite = new Set(
      getTableConfig(entry.table as PgTable).primaryKeys.flatMap((pk) => pk.columns.map((c) => c.name)),
    );
    const isKey = (c: any) => c.primary || composite.has(c.name);
    const primaryKey: string[] = [];
    for (const [name, c] of Object.entries(cols)) {
      if (isKey(c)) primaryKey.push(name);
      fields.push({
        name,
        column: c.name !== name ? c.name : undefined,
        ...columnType(c),
        nullable: !c.notNull,
        primaryKey: isKey(c),
        auto: c.columnType?.includes("Serial") || undefined,
      });
    }
    if (primaryKey.length === 0) {
      throw new RumbleError(`table "${key}" has no primary key`);
    }
    columns[key] = { columns: Object.keys(cols), primaryKey };
    models.set(key, { name: key, table: getTableName(entry.table), fields });
  }

  // belongs-to first, so has-many can name its pair
  const belongsTo: { from: string; field: string; key: string[]; target: string; references: string[] }[] = [];
  for (const [key, entry] of tables) {
    for (const [name, rel] of Object.entries(entry.relations ?? {}) as [string, any][]) {
      if (rel.relationType === "many" || rel.constructor?.name === "Many") continue;
      const target = rel.targetTableName as string;
      const src = rel.sourceColumns.map((c: any) => columnKey(key, c));
      const tgt = rel.targetColumns.map((c: any) => columnKey(target, c));
      const srcIsPk = src.every((c: string) => columns[key].primaryKey.includes(c));
      const tgtIsPk = tgt.every((c: string) => columns[target].primaryKey.includes(c));
      if (srcIsPk && !tgtIsPk) continue; // a has-one, handled below
      if (src.length !== 1) throw new RumbleError(`relation ${key}.${name}: composite keys are not supported yet`);
      belongsTo.push({ from: key, field: name, key: src, target, references: tgt });
      models.get(key)!.fields.push({
        name,
        belongsTo: { target, key: src[0], references: tgt[0] },
      });
    }
  }

  const pairFor = (owner: string, target: string, ownerCols: string[], targetCols: string[], relName: string) => {
    const existing = belongsTo.find(
      (b) =>
        b.from === target &&
        b.target === owner &&
        b.key.join() === targetCols.join() &&
        b.references.join() === ownerCols.join(),
    );
    if (existing) return existing.field;
    // the other side has no `one` relation back: add a hidden one
    const field = `__${owner}_${relName}`;
    belongsTo.push({ from: target, field, key: targetCols, target: owner, references: ownerCols });
    models.get(target)!.fields.push({
      name: field,
      belongsTo: { target: owner, key: targetCols[0], references: ownerCols[0] },
    });
    return field;
  };

  for (const [key, entry] of tables) {
    for (const [name, rel] of Object.entries(entry.relations ?? {}) as [string, any][]) {
      const target = rel.targetTableName as string;
      const src = rel.sourceColumns.map((c: any) => columnKey(key, c));
      const tgt = rel.targetColumns.map((c: any) => columnKey(target, c));
      const many = rel.relationType === "many" || rel.constructor?.name === "Many";
      if (!many) {
        const srcIsPk = src.every((c: string) => columns[key].primaryKey.includes(c));
        const tgtIsPk = tgt.every((c: string) => columns[target].primaryKey.includes(c));
        if (!(srcIsPk && !tgtIsPk)) continue;
      }
      if (src.length !== 1) throw new RumbleError(`relation ${key}.${name}: composite keys are not supported yet`);
      const pair = pairFor(key, target, src, tgt, name);
      models.get(key)!.fields.push(
        many ? { name, hasMany: { target, pair } } : { name, hasOne: { target, pair } },
      );
    }
  }

  return { catalog: { models: [...models.values()] }, columns };
}
