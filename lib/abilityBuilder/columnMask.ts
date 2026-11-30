import { or, sql } from "drizzle-orm";
import { once } from "es-toolkit";
import { mergeFilters, realWhere } from "../helpers/mergeFilters";
import { relationsFilterToSQL } from "../helpers/relationsFilterToSQL";
import { sanitizeFilterValue } from "../helpers/sanitizeFilterValue";
import type {
  DrizzleInstance,
  DrizzleQueryFunctionInput,
  TableRelationNames,
} from "../types/drizzleInstanceType";
import {
  ACTION_FLAG_KEY,
  columnFlagKey,
  columnMaskKey,
  resolvedFilterKey,
} from "./keys";
import { type RequestState, requestStateOf } from "./requestState";
import type { AbilitySettings, TableSchema } from "./types";

type HiddenColumns = {
  /** cleared on the row */
  cleared: string[];
  /** primary keys stay on the row, their fields hide them */
  primaryKey: boolean;
};

export type ColumnMask = {
  guaranteed: Set<string>;
  conditional: Set<string>[];
  /** the extra flagging each conditional group */
  flags: string[];
  /** keyed by the matched groups, e.g. "01" */
  hiddenPerMatch: Map<string, HiddenColumns>;
};

function selectedColumns(
  columns: Record<string, boolean | undefined> | undefined,
  allColumns: string[],
) {
  if (!columns) return new Set(allColumns);
  const entries = Object.entries(columns).filter(([, v]) => v !== undefined);
  if (entries.some(([, v]) => v)) {
    return new Set(entries.filter(([, v]) => v).map(([k]) => k));
  }
  if (entries.length === 0) return new Set<string>();
  return new Set(allColumns.filter((c) => columns[c] !== false));
}

function hiddenColumns(
  mask: ColumnMask,
  matched: string,
  allColumns: string[],
  primaryKey: string[],
) {
  let hidden = mask.hiddenPerMatch.get(matched);
  if (!hidden) {
    const columns = allColumns.filter(
      (column) =>
        !mask.guaranteed.has(column) &&
        !mask.conditional.some(
          (columns, group) => matched[group] === "1" && columns.has(column),
        ),
    );
    hidden = {
      cleared: columns.filter((c) => !primaryKey.includes(c)),
      primaryKey: columns.some((c) => primaryKey.includes(c)),
    };
    mask.hiddenPerMatch.set(matched, hidden);
  }
  return hidden;
}

const hasWhere = (where: unknown) =>
  !!where && Object.keys(where as object).length > 0;

type ColumnRule = { where: unknown; columns: Set<string> };

/**
 * Which rows expose a column to the caller: all of them (`true`), none of
 * them (`false`) or those matching the returned where.
 */
export type ColumnVisibility = (column: string) => true | false | object;

/** Columns every returned row is allowed to expose. */
function guaranteedColumns(rules: ColumnRule[], allColumnNames: string[]) {
  // every returned row matches at least one ability
  const guaranteed = new Set<string>();
  for (const rule of rules) {
    if (hasWhere(rule.where)) continue;
    for (const column of rule.columns) guaranteed.add(column);
  }
  for (const column of allColumnNames) {
    if (rules.every((r) => r.columns.has(column))) {
      guaranteed.add(column);
    }
  }
  return guaranteed;
}

/**
 * Groups the conditional rules by the columns they grant on top of the
 * guaranteed ones. Each group gets its own flag.
 */
function conditionalGroups(rules: ColumnRule[], guaranteed: Set<string>) {
  const groups = new Map<string, { columns: Set<string>; wheres: unknown[] }>();
  for (const rule of rules) {
    if (!hasWhere(rule.where)) continue;
    const additional = [...rule.columns]
      .filter((c) => !guaranteed.has(c))
      .sort();
    if (additional.length === 0) continue;
    const key = additional.join(",");
    const group = groups.get(key);
    if (group) {
      group.wheres.push(rule.where);
    } else {
      groups.set(key, {
        columns: new Set(additional),
        wheres: [rule.where],
      });
    }
  }
  return [...groups.values()];
}

/**
 * Creates the resolver which turns the abilities of a table into the columns
 * to select and, if columns depend on the matched ability, extras flagging
 * per row which abilities matched plus the mask to decode them.
 */
export function createColumnAccessResolver<
  DB extends DrizzleInstance,
  Action extends string,
  TableName extends TableRelationNames<DB>,
>({ db, actions }: AbilitySettings<DB, Action>, tableSchema: TableSchema) {
  const allColumnNames = Object.keys(tableSchema.columns);
  const primaryKeyNames = Object.keys(tableSchema.primaryKey);

  const toSQL = (table: any, wheres: unknown[]) =>
    or(
      ...wheres.map((where) =>
        relationsFilterToSQL(
          table,
          sanitizeFilterValue(where) as any,
          tableSchema.relations,
          db._.relations,
        ),
      ),
    );

  // An ability's columns only apply to the rows matched by its where. The
  // wheres are expected to restrict rows, see `restrictingWhere`.
  return function resolveColumnAccess(
    action: Action,
    filters: DrizzleQueryFunctionInput<DB, TableName>[],
  ) {
    const rules = filters.map((f) => ({
      where: realWhere(f?.where),
      columns: selectedColumns(f?.columns as any, allColumnNames),
    }));

    const guaranteed = guaranteedColumns(rules, allColumnNames);
    const groups = conditionalGroups(rules, guaranteed);

    // primary keys are always loaded, pothos reloads rows and subscriptions
    // by them. If not granted, the mask hides them from the client.
    const selected = new Set([
      ...primaryKeyNames,
      ...rules.flatMap((r) => [...r.columns]),
    ]);
    const columns =
      selected.size === allColumnNames.length
        ? undefined
        : Object.fromEntries([...selected].map((c) => [c, true]));

    const actionIndex = sql.raw(String(actions.indexOf(action)));
    // callbacks, so nested relation queries pass their aliased table.
    // The action flag records the action the row was loaded with, so that
    // action's mask applies. It also marks the row as loaded through an
    // ability: rows without it (custom resolvers) are checked against one.
    const extras: Record<string, (table: any) => any> = {
      [ACTION_FLAG_KEY]: () => sql<number>`${actionIndex}`.mapWith(Number),
    };

    if (guaranteed.size === allColumnNames.length) {
      return { columns, extras, mask: undefined, visibility: undefined };
    }

    // A column is exposed by the rows matching any rule that grants it. Rules
    // without a where grant their columns to every row, those are guaranteed.
    const visibility: ColumnVisibility = (column) => {
      if (guaranteed.has(column)) return true;
      const wheres = rules
        .filter((rule) => rule.columns.has(column))
        .map((rule) => rule.where as object);
      if (wheres.length === 0) return false;
      return wheres.length === 1 ? wheres[0]! : { OR: wheres };
    };

    const mask: ColumnMask = {
      guaranteed,
      conditional: groups.map((g) => g.columns),
      flags: groups.map((_, group) => columnFlagKey(group)),
      hiddenPerMatch: new Map(),
    };
    // Relational conditions render as `exists` subqueries correlated to the
    // row through its (aliased) table, so each flag costs the rules of its
    // group once. An uncorrelated `pk in (select pk ... where rule)` made
    // postgres evaluate every rule against the whole table, once per flag and
    // per nesting site, which turned queries nesting a masked relation twice
    // into multi-second ones.
    groups.forEach(({ wheres }, group) => {
      extras[mask.flags[group]!] = (table: any) =>
        sql<number>`case when ${toSQL(table, wheres)} then 1 else 0 end`.mapWith(
          Number,
        );
    });

    return { columns, extras, mask, visibility };
  };
}

type Row = Record<PropertyKey, unknown>;

const isRow = (row: unknown): row is Row => !!row && typeof row === "object";

function clearColumns(row: Row, columns: string[]) {
  for (let i = 0; i < columns.length; i++) {
    const column = columns[i]!;
    if (row[column] !== undefined) row[column] = undefined;
  }
}

// "1" per group the row matched, unflagged rows match none and only get the
// guaranteed columns
function matchedGroups(row: Row, flags: string[]) {
  let matched = "";
  for (let i = 0; i < flags.length; i++) {
    matched += Number(row[flags[i]!]) === 1 ? "1" : "0";
  }
  return matched;
}

function maskRow(row: Row, mask: ColumnMask, hidden: HiddenColumns) {
  // assign instead of delete to keep the row's hidden class
  if (row[ACTION_FLAG_KEY] !== undefined) row[ACTION_FLAG_KEY] = undefined;
  clearColumns(row, mask.flags);
  clearColumns(row, hidden.cleared);
}

type TableColumns = { columns: string[]; primaryKey: string[] };

const primaryKeyOf = (row: Row, primaryKey: string[]) =>
  primaryKey.map((column) => String(row[column])).join("\u0000");

function primaryKeyWhere(primaryKey: string[], rows: Row[]) {
  if (primaryKey.length === 1) {
    const column = primaryKey[0]!;
    return { [column]: { in: rows.map((row) => row[column]) } };
  }
  return {
    OR: rows.map((row) =>
      Object.fromEntries(primaryKey.map((c) => [c, row[c]])),
    ),
  };
}

// the flags the ability gave the row's copy loaded through it
function copyFlags(row: Row, loaded: Row, primaryKey: string[]) {
  for (const key of Object.keys(loaded)) {
    if (!primaryKey.includes(key)) row[key] = loaded[key];
  }
}

// the ability lets every row through and masks no column
const isUnrestricted = (resolved: any) =>
  !!resolved &&
  !realWhere(resolved.query.many.where) &&
  !resolved[columnMaskKey];

export type MaskColumnsInput<
  DB extends DrizzleInstance,
  Action extends string,
> = {
  table: TableRelationNames<DB>;
  action: Action;
  abilities: Record<string, any>;
  entities: unknown[];
};

/**
 * Creates the function hiding the columns of queried rows which the ability
 * that matched the row does not grant.
 */
export function createColumnMasker<
  DB extends DrizzleInstance,
  Action extends string,
>(
  { actions, db }: AbilitySettings<DB, Action>,
  tables: Map<TableRelationNames<DB>, TableColumns>,
) {
  const stateOf = (abilities: object) =>
    requestStateOf<Action>(abilities) as RequestState<Action>;

  const maskedActions = (
    abilities: object,
    table: TableRelationNames<DB>,
  ): Set<Action> => {
    const { actions } = stateOf(abilities);
    let used = actions.get(table);
    if (!used) {
      used = new Set();
      actions.set(table, used);
    }
    return used;
  };

  const isMasked = (abilities: object, row: object) =>
    stateOf(abilities).masked.has(row);

  const primaryKeyHidden = (abilities: object, row: object) =>
    stateOf(abilities).masked.get(row) === true;

  // the row may not be read: every column is hidden, as if not found
  const hideRow = (
    state: RequestState<Action>,
    row: Row,
    { columns, primaryKey }: TableColumns,
  ) => {
    const hidden: HiddenColumns = {
      cleared: columns.filter((c) => !primaryKey.includes(c)),
      primaryKey: true,
    };
    clearColumns(row, hidden.cleared);
    state.masked.set(row, true);
    state.hidden.set(row, hidden);
  };

  // the flags the ability gives each of the rows it finds, by primary key
  const loadFlags = async (
    table: TableRelationNames<DB>,
    filter: { where?: unknown; extras?: unknown },
    primaryKey: string[],
    rows: Row[],
  ) => {
    const { where, extras } = mergeFilters(
      { where: primaryKeyWhere(primaryKey, rows) },
      { where: filter.where, extras: filter.extras },
    );
    const loaded = (await (db.query as any)[table].findMany({
      where,
      extras,
      columns: Object.fromEntries(primaryKey.map((c) => [c, true])),
    })) as Row[];
    return new Map(loaded.map((row) => [primaryKeyOf(row, primaryKey), row]));
  };

  // Rows not loaded through an ability (no action flag), e.g. returned by a
  // custom resolver from `db.update(...).returning()`, are looked up by their
  // primary key with the ability applied. Found rows get the flags of the
  // ability and are masked by it, the others are hidden entirely.
  const verifyRows = async (
    { table, action, abilities }: MaskColumnsInput<DB, Action>,
    rows: Row[],
  ) => {
    const tableColumns = tables.get(table)!;
    const { primaryKey } = tableColumns;
    const state = stateOf(abilities);
    const ability = await abilities[table].filter(action);

    if (isUnrestricted(ability)) {
      maskedActions(abilities, table).add(action);
      for (const row of rows) state.masked.set(row, false);
      return;
    }

    const keyed = rows.filter((row) => primaryKey.every((c) => row[c] != null));
    const found =
      primaryKey.length > 0 && keyed.length > 0
        ? await loadFlags(table, ability.query.many, primaryKey, keyed)
        : new Map<string, Row>();

    for (const row of rows) {
      const match = keyed.includes(row)
        ? found.get(primaryKeyOf(row, primaryKey))
        : undefined;
      if (match) copyFlags(row, match, primaryKey);
      else hideRow(state, row, tableColumns);
    }
  };

  // looks up the unflagged rows, awaiting rows already being looked up (e.g.
  // by a sibling field), then masks them by the flags found
  const verifyAndMask = (
    input: MaskColumnsInput<DB, Action>,
    unverified: Row[],
  ) => {
    const state = stateOf(input.abilities);
    const pending = new Set<Promise<void>>();
    const lookup = unverified.filter((row) => {
      const running = state.verifying.get(row);
      if (running) pending.add(running);
      return !running;
    });
    if (lookup.length > 0) {
      const verified = verifyRows(input, lookup).then(() =>
        maskColumns({ ...input, entities: lookup }),
      );
      for (const row of lookup) state.verifying.set(row, verified);
      pending.add(verified);
    }
    return Promise.all(pending).then(() => {});
  };

  const maskFlaggedRow = (
    state: RequestState<Action>,
    row: Row,
    mask: ColumnMask | undefined,
    { columns, primaryKey }: TableColumns,
  ) => {
    if (!mask) {
      row[ACTION_FLAG_KEY] = undefined;
      state.masked.set(row, false);
      return;
    }
    const matched = matchedGroups(row, mask.flags);
    const hidden = hiddenColumns(mask, matched, columns, primaryKey);
    maskRow(row, mask, hidden);
    state.masked.set(row, hidden.primaryKey);
    state.hidden.set(row, hidden);
  };

  const maskColumns = (
    input: MaskColumnsInput<DB, Action>,
    start = 0,
    unverified: Row[] = [],
  ): void | Promise<void> => {
    const { table, action, abilities, entities } = input;
    const tableAbilities = abilities[table];
    const tableColumns = tables.get(table)!;
    const state = stateOf(abilities);
    const used = maskedActions(abilities, table);
    // an unrestricted ability adds no flags, its rows need no lookup
    const unrestricted = once(() =>
      isUnrestricted(tableAbilities[resolvedFilterKey](action)),
    );

    for (let i = start; i < entities.length; i++) {
      const row = entities[i];
      if (!isRow(row) || state.masked.has(row)) continue;

      if (row[ACTION_FLAG_KEY] == null) {
        if (!unrestricted()) {
          unverified.push(row);
          continue;
        }
        used.add(action);
        state.masked.set(row, false);
        continue;
      }

      const rowAction = actions[Number(row[ACTION_FLAG_KEY])]!;
      used.add(rowAction);

      const resolved = tableAbilities[resolvedFilterKey](rowAction);
      if (!resolved) {
        return tableAbilities
          .filter(rowAction)
          .then(() => maskColumns(input, i, unverified));
      }
      maskFlaggedRow(state, row, resolved[columnMaskKey], tableColumns);
    }

    if (unverified.length > 0) return verifyAndMask(input, unverified);
  };

  /**
   * Whether masking hid any of the columns on the row. A hidden primary key
   * counts for the columns it consists of.
   */
  const columnsHidden = (
    abilities: object,
    row: object,
    columns: string[],
    primaryKey: string[],
  ) => {
    const hidden = stateOf(abilities).hidden.get(row);
    return (
      !!hidden &&
      columns.some(
        (column) =>
          hidden.cleared.includes(column) ||
          (hidden.primaryKey && primaryKey.includes(column)),
      )
    );
  };

  return {
    maskColumns,
    isMasked,
    maskedActions,
    primaryKeyHidden,
    columnsHidden,
  };
}
