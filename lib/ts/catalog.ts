// Turns a drizzle schema and its relations into the catalog the engine
// builds its Toasty models from.

import {
  EmptyFilter,
  getColumns,
  getTableName,
  getTableSchema,
  is,
  View,
} from "drizzle-orm";
import { getTableConfig, type PgTable } from "drizzle-orm/pg-core";
import { RumbleError } from "./error";

type CatalogField = {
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

type CatalogModel = {
  name: string;
  table: string;
  /** Postgres schema (`pgSchema`); the connection's `search_path` without. */
  schema?: string;
  fields: CatalogField[];
};
export type Catalog = { models: CatalogModel[] };

/** Column names, by table key, as the host sees them. */
export type ColumnInfo = Record<
  string,
  { columns: string[]; primaryKey: string[] }
>;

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
function columnType(column: any): {
  type: string;
  enum?: { name: string; values: string[] };
} {
  const array = column.dimensions ? "[]".repeat(column.dimensions) : "";
  if (column.dimensions > 1) {
    throw new RumbleError(
      `column "${column.name}" has ${column.dimensions} dimensions; only one is supported`,
    );
  }
  if (column.enum?.enumName) {
    const e = column.enum;
    const type = e.schema ? `${e.schema}.${e.enumName}` : e.enumName;
    return {
      type: type + array,
      enum: {
        name: `${pascal(e.enumName)}Enum`,
        values: [...column.enumValues],
      },
    };
  }
  const sql = String(column.getSQLType())
    .replace(/\s*\([^)]*\)/, "")
    .trim()
    .toLowerCase();
  return { type: (SQL_TYPES[sql] ?? sql) + array };
}

const columnOf = (c: any) => c?._?.column ?? c;

type Tables = [string, any][];

/** A drizzle relation, resolved to catalog field names. */
type Edge = {
  from: string;
  name: string;
  target: string;
  src: string[];
  tgt: string[];
  kind: "belongsTo" | "hasOne" | "hasMany";
  /** A `belongsTo` whose target may be missing though its key is set. */
  optional: boolean;
};

type BelongsTo = {
  from: string;
  field: string;
  key: string[];
  target: string;
  references: string[];
  optional?: boolean;
};

/** The model of one table, and its column info. */
function tableModel(key: string, entry: any) {
  const cols = getColumns(entry.table) as Record<string, any>;
  // column level `.primaryKey()` and table level `primaryKey({ columns })`
  const composite = new Set(
    getTableConfig(entry.table as PgTable).primaryKeys.flatMap((pk) =>
      pk.columns.map((c) => c.name),
    ),
  );
  const isKey = (c: any) => Boolean(c.primary || composite.has(c.name));
  const fields: CatalogField[] = Object.entries(cols).map(([name, c]) => ({
    name,
    column: c.name !== name ? c.name : undefined,
    ...columnType(c),
    nullable: !c.notNull,
    primaryKey: isKey(c),
    auto: c.columnType?.includes("Serial") || undefined,
  }));
  const primaryKey = fields.filter((f) => f.primaryKey).map((f) => f.name);
  if (primaryKey.length === 0) {
    throw new RumbleError(`table "${key}" has no primary key`);
  }
  return {
    model: {
      name: key,
      table: getTableName(entry.table),
      schema: getTableSchema(entry.table),
      fields,
    },
    info: { columns: Object.keys(cols), primaryKey },
  };
}

/** Every relation of every table, classified. */
function edges(
  relations: Record<string, any>,
  tables: Tables,
  columns: ColumnInfo,
): Edge[] {
  // ts key of a column object, per table
  const columnKey = (tableKey: string, column: any) => {
    const cols = getColumns(relations[tableKey]!.table) as Record<string, any>;
    const found = Object.entries(cols).find(([, c]) => c === columnOf(column));
    if (!found) {
      throw new RumbleError(
        `column ${columnOf(column).name} not found on ${tableKey}`,
      );
    }
    return found[0];
  };
  const isPk = (table: string, cols: string[]) => {
    const { primaryKey } = columns[table]!;
    return (
      cols.length === primaryKey.length &&
      cols.every((c) => primaryKey.includes(c))
    );
  };
  const edge = (from: string, name: string, rel: any): Edge => {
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
    const target = rel.targetTableName as string;
    const src = rel.sourceColumns.map((c: any) => columnKey(from, c));
    const tgt = rel.targetColumns.map((c: any) => columnKey(target, c));
    if (src.length !== 1) {
      throw new RumbleError(
        `relation ${from}.${name}: composite keys are not supported yet`,
      );
    }
    const e = { from, name, target, src, tgt };
    const kind = kindOf(rel, e);
    // a key shared by both tables: the other row may not exist
    const optional = kind === "belongsTo" && isPk(from, src);
    return { ...e, kind, optional };
  };
  // a `one` from a primary key to a non key is a has-one
  const kindOf = (
    rel: any,
    e: Omit<Edge, "kind" | "optional">,
  ): Edge["kind"] => {
    if (rel.relationType === "many" || rel.constructor?.name === "Many") {
      return "hasMany";
    }
    const hasOne = isPk(e.from, e.src) && !isPk(e.target, e.tgt);
    return hasOne ? "hasOne" : "belongsTo";
  };
  const out: Edge[] = [];
  for (const [from, entry] of tables) {
    for (const [name, rel] of Object.entries(entry.relations ?? {})) {
      out.push(edge(from, name, rel));
    }
  }
  return out;
}

/**
 * Gives every database enum its own GraphQL name: those that share one, in
 * different Postgres schemas, get their schema's name in front.
 */
function nameEnums(models: CatalogModel[]) {
  const enums = models
    .flatMap((m) => m.fields)
    .flatMap((f) =>
      f.enum ? [{ type: f.type!.replace("[]", ""), enum: f.enum }] : [],
    );
  const clashing = () => {
    const types = Map.groupBy(enums, (e) => e.enum.name);
    return [...types.values()].filter(
      (same) => new Set(same.map((e) => e.type)).size > 1,
    );
  };
  for (const e of clashing().flat()) {
    const schema = e.type.includes(".") ? e.type.split(".")[0]! : "";
    e.enum.name = pascal(schema) + e.enum.name;
  }
  const left = clashing()[0];
  if (left) {
    throw new RumbleError(
      `the enums ${[...new Set(left.map((e) => `"${e.type}"`))].join(" and ")} would share the GraphQL name ${left[0]!.enum.name}`,
    );
  }
}

/** Builds the catalog from a drizzle instance created with `relations`. */
export function catalogFromDrizzle(relations: Record<string, any>): {
  catalog: Catalog;
  columns: ColumnInfo;
} {
  // views have no primary key and are not exposed
  const tables = (Object.entries(relations) as Tables).filter(
    ([, e]) => !is(e.table, View),
  );
  const models = new Map<string, CatalogModel>();
  const columns: ColumnInfo = {};
  for (const [key, entry] of tables) {
    const { model, info } = tableModel(key, entry);
    columns[key] = info;
    models.set(key, model);
  }
  nameEnums([...models.values()]);
  const all = edges(relations, tables, columns);

  // belongs-to first, so has-many and has-one can name their pair
  const belongsTo: BelongsTo[] = [];
  const addBelongsTo = (b: BelongsTo) => {
    belongsTo.push(b);
    models.get(b.from)!.fields.push({
      name: b.field,
      nullable: b.optional || undefined,
      belongsTo: {
        target: b.target,
        key: b.key[0],
        references: b.references[0],
      },
    });
  };
  for (const e of all.filter((e) => e.kind === "belongsTo")) {
    addBelongsTo({
      from: e.from,
      field: e.name,
      key: e.src,
      target: e.target,
      references: e.tgt,
      optional: e.optional,
    });
  }

  // the engine pairs a belongs-to with one relation only
  const paired = new Set<BelongsTo>();
  const pairFor = (e: Edge) => {
    const existing = belongsTo.find(
      (b) =>
        !paired.has(b) &&
        b.from === e.target &&
        b.target === e.from &&
        b.key.join() === e.tgt.join() &&
        b.references.join() === e.src.join(),
    );
    if (existing) {
      paired.add(existing);
      return existing.field;
    }
    // the other side has no `one` relation left for it: add a hidden one
    const field = `__${e.from}_${e.name}`;
    const hidden: BelongsTo = {
      from: e.target,
      field,
      key: e.tgt,
      target: e.from,
      references: e.src,
    };
    addBelongsTo(hidden);
    paired.add(hidden);
    return field;
  };

  for (const e of all.filter((e) => e.kind !== "belongsTo")) {
    const link = { target: e.target, pair: pairFor(e) };
    models
      .get(e.from)!
      .fields.push(
        e.kind === "hasMany"
          ? { name: e.name, hasMany: link }
          : { name: e.name, hasOne: link },
      );
  }

  return { catalog: { models: [...models.values()] }, columns };
}
