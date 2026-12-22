// Filters are Toasty expressions held by the engine. These helpers give
// them a typed, chainable surface: `users.firstName.eq("Ada")`,
// `posts.author.email.ilike("%@x")`, `users.posts.some((p) => p.published.eq(true))`.

import { EmptyFilter } from "drizzle-orm";
import { type FieldPath, Filter } from "#wasm";
import type { Catalog } from "./catalog";
import { RumbleError } from "./error";

export { Filter };

/**
 * Compares a column in a filter.
 *
 * @example
 * ```ts
 * where: (p) => p.title.ilike("%rumble%"),
 * ```
 */
export type ColumnFilter<T> = {
  eq(value: T): Filter;
  ne(value: T): Filter;
  gt(value: T): Filter;
  gte(value: T): Filter;
  lt(value: T): Filter;
  lte(value: T): Filter;
  in(values: readonly T[]): Filter;
  notIn(values: readonly T[]): Filter;
  isNull(): Filter;
  isNotNull(): Filter;
  like(pattern: string): Filter;
  ilike(pattern: string): Filter;
};

/**
 * Filters by a to-many relation.
 *
 * @example
 * ```ts
 * where: (u) => u.posts.some((p) => p.published.eq(true)),
 * ```
 */
export type ManyFilter<F> = {
  /** Matches when some related row matches (or exists, without a filter). */
  some(filter?: (fields: F) => Filter): Filter;
  /** No related row matches. */
  none(filter: (fields: F) => Filter): Filter;
  /** Every related row matches. */
  every(filter: (fields: F) => Filter): Filter;
};

/**
 * Matches when all filters match. `undefined` entries are skipped.
 *
 * @example
 * ```ts
 * where: (p) => and(p.published.eq(true), p.authorId.eq(userId)),
 * ```
 */
export function and(...filters: (Filter | undefined)[]): Filter {
  return Filter.andAll(
    filters.filter((f): f is Filter => !!f).map((f) => f.clone()),
  );
}

/**
 * Matches when any filter matches. `undefined` entries are skipped.
 *
 * @example
 * ```ts
 * where: (p) => or(p.published.eq(true), p.authorId.eq(userId)),
 * ```
 */
export function or(...filters: (Filter | undefined)[]): Filter {
  return Filter.orAll(
    filters.filter((f): f is Filter => !!f).map((f) => f.clone()),
  );
}

/**
 * Matches when the filter doesn't.
 *
 * @example
 * ```ts
 * where: (p) => not(p.published.eq(true)),
 * ```
 */
export function not(filter: Filter): Filter {
  return filter.not();
}

const COLUMN_METHODS = [
  "eq",
  "ne",
  "gt",
  "gte",
  "lt",
  "lte",
  "in",
  "notIn",
  "isNull",
  "isNotNull",
  "like",
  "ilike",
] as const;

type Model = {
  columns: Set<string>;
  relations: Map<string, { target: string; many: boolean }>;
};

type PathFn = (model: string, segments: string[]) => FieldPath;

/** Builds the fields objects of every model, resolving paths lazily. */
export function createFields(catalog: Catalog, path: PathFn) {
  const models = new Map<string, Model>();
  for (const m of catalog.models) {
    const model: Model = { columns: new Set(), relations: new Map() };
    for (const f of m.fields) {
      if (f.name.startsWith("__")) {
        continue;
      }
      if (f.type) {
        model.columns.add(f.name);
      } else if (f.belongsTo) {
        model.relations.set(f.name, {
          target: f.belongsTo.target,
          many: false,
        });
      } else if (f.hasMany) {
        model.relations.set(f.name, { target: f.hasMany.target, many: true });
      } else if (f.hasOne) {
        model.relations.set(f.name, { target: f.hasOne.target, many: false });
      }
    }
    models.set(m.name, model);
  }

  const columnFilter = (root: string, segments: string[]) => {
    let resolved: FieldPath | undefined;
    const get = () => {
      resolved ??= path(root, segments);
      return resolved;
    };
    const out: Record<string, (...args: any[]) => Filter> = {};
    for (const m of COLUMN_METHODS) {
      out[m] = (...args: any[]) => (get() as any)[m](...args);
    }
    return out;
  };

  const fieldsOf = (root: string, model: string, segments: string[]): any => {
    const m = models.get(model);
    if (!m) {
      throw new Error(`rumble: unknown table "${model}"`);
    }
    return new Proxy(
      {},
      {
        get(_, key) {
          if (typeof key !== "string") {
            return undefined;
          }
          if (m.columns.has(key)) {
            return columnFilter(root, [...segments, key]);
          }
          const rel = m.relations.get(key);
          if (!rel) {
            throw new Error(`rumble: "${model}" has no field "${key}"`);
          }
          const next = [...segments, key];
          if (!rel.many) {
            return fieldsOf(root, rel.target, next);
          }
          const many =
            (method: "some" | "none" | "every") => (fn?: (f: any) => Filter) =>
              (path(root, next) as any)[method](
                fn ? fn(fieldsOf(rel.target, rel.target, [])) : Filter.always(),
              );
          return {
            some: many("some"),
            none: many("none"),
            every: many("every"),
          };
        },
      },
    );
  };

  /**
   * Converts a Drizzle relational filter object into a filter, with Drizzle's
   * semantics (a relation filter means "some related row matches",
   * `EmptyFilter` is skipped, `RAW` is unsupported). `undefined` means no
   * condition.
   */
  const fromObject = (
    root: string,
    model: string,
    segments: string[],
    where: unknown,
  ): Filter | undefined => {
    const m = models.get(model);
    if (!m) {
      throw new Error(`rumble: unknown table "${model}"`);
    }
    const recurse = (sub: unknown) => fromObject(root, model, segments, sub);
    const parts = filterEntries(where, (key, value) => {
      const logic = logicFromObject(key, value, recurse);
      if (logic) {
        return logic.filter;
      }
      if (key === "RAW") {
        throw new RumbleError(
          `rumble: \`RAW\` filters are not supported on "${model}": use rumble's filter builder or a Drizzle query`,
          { code: "BAD_REQUEST" },
        );
      }
      if (m.columns.has(key)) {
        return columnFromObject(
          columnFilter(root, [...segments, key]),
          value,
          `${model}.${key}`,
        );
      }
      return relationFromObject(root, model, [...segments, key], value);
    });
    return combine("AND", parts);
  };

  /** A relation's filter: `true`/`false` for exists, or a filter object. */
  const relationFromObject = (
    root: string,
    model: string,
    segments: string[],
    value: unknown,
  ): Filter | undefined => {
    const key = segments[segments.length - 1]!;
    const rel = models.get(model)!.relations.get(key);
    if (!rel) {
      throw new RumbleError(
        `rumble: unknown filter field "${key}" on "${model}"`,
        { code: "BAD_REQUEST" },
      );
    }
    const related = path(root, segments) as any;
    if (typeof value === "boolean") {
      const exists = related.some(Filter.always());
      return value ? exists : exists.not();
    }
    const inner = fromObject(rel.target, rel.target, [], value);
    // Drizzle skips a relation filter that filters nothing
    return inner === undefined ? undefined : related.some(inner);
  };

  const cache = new Map<string, any>();
  return {
    models,
    fromObject: (model: string, where: unknown) =>
      fromObject(model, model, [], where),
    of(model: string) {
      let f = cache.get(model);
      if (!f) {
        f = fieldsOf(model, model, []);
        cache.set(model, f);
      }
      return f;
    },
  };
}

/** The conditions of a filter object's entries, skipping `EmptyFilter`. */
function filterEntries(
  where: unknown,
  each: (key: string, value: unknown) => Filter | undefined,
): (Filter | undefined)[] {
  if (where === EmptyFilter) {
    return [];
  }
  if (where === undefined) {
    throw new RumbleError(
      "rumble: unexpected `undefined` in a filter: use `EmptyFilter` to skip a field",
      { code: "BAD_REQUEST" },
    );
  }
  if (where === null || typeof where !== "object" || Array.isArray(where)) {
    throw new RumbleError(
      `rumble: expected a filter object, got ${JSON.stringify(where)}`,
      { code: "BAD_REQUEST" },
    );
  }
  const out: (Filter | undefined)[] = [];
  for (const [key, value] of Object.entries(where)) {
    if (value === EmptyFilter) {
      continue;
    }
    if (value === undefined) {
      throw new RumbleError(
        `rumble: unexpected \`undefined\` for "${key}" in a filter: use \`EmptyFilter\` to skip it`,
        { code: "BAD_REQUEST" },
      );
    }
    out.push(each(key, value));
  }
  return out;
}

function nonEmptyList(key: string, value: unknown): unknown[] {
  if (!Array.isArray(value) || value.length === 0) {
    throw new RumbleError(
      `rumble: \`${key}\` in a filter needs a non-empty list (leave it out or use \`EmptyFilter\` to skip it)`,
      { code: "BAD_REQUEST" },
    );
  }
  return value;
}

/** All (or any) of the conditions; `undefined` when there are none. */
function combine(
  how: "AND" | "OR",
  parts: (Filter | undefined)[],
): Filter | undefined {
  const present = parts.filter((f): f is Filter => f !== undefined);
  if (present.length === 0) {
    return undefined;
  }
  if (present.length === 1) {
    return present[0];
  }
  return how === "AND" ? and(...present) : or(...present);
}

/** `OR`, `AND` or `NOT` of filter objects; `undefined` for other keys. */
function logicFromObject(
  key: string,
  value: unknown,
  recurse: (sub: unknown) => Filter | undefined,
): { filter: Filter | undefined } | undefined {
  if (key === "OR" || key === "AND") {
    return { filter: combine(key, nonEmptyList(key, value).map(recurse)) };
  }
  if (key === "NOT") {
    return { filter: recurse(value)?.not() };
  }
  return undefined;
}

type ColumnFilters = Record<string, (...args: any[]) => Filter>;

/** Operators that map onto the column filter of the same name. */
const plainOperators = new Set([
  "eq",
  "ne",
  "gt",
  "gte",
  "lt",
  "lte",
  "in",
  "notIn",
  "like",
  "ilike",
]);

/** Operators that need more than calling the column filter. */
const otherOperators: Record<
  string,
  (column: ColumnFilters, arg: unknown) => Filter | undefined
> = {
  isNull: (column, arg) => (arg ? column.isNull!() : undefined),
  isNotNull: (column, arg) => (arg ? column.isNotNull!() : undefined),
  notLike: (column, arg) => column.like!(arg).not(),
  notIlike: (column, arg) => column.ilike!(arg).not(),
};

const arrayOperators = new Set([
  "arrayContains",
  "arrayContained",
  "arrayOverlaps",
]);

/** One operator of a column's filter object, e.g. `gt: 1`. */
function operatorFromObject(
  column: ColumnFilters,
  op: string,
  arg: unknown,
  name: string,
): Filter | undefined {
  if (plainOperators.has(op)) {
    return column[op]!(arg);
  }
  const other = otherOperators[op];
  if (other) {
    return other(column, arg);
  }
  if (arrayOperators.has(op)) {
    throw new RumbleError(
      `rumble: \`${op}\` is not supported in filters yet ("${name}")`,
      { code: "BAD_REQUEST" },
    );
  }
  throw new RumbleError(
    `rumble: unknown filter operator "${op}" on "${name}"`,
    { code: "BAD_REQUEST" },
  );
}

/** A column's filter object (`{ gt: 1, lt: 9 }`) or value (`1`). */
function columnFromObject(
  column: ColumnFilters,
  value: unknown,
  name: string,
): Filter | undefined {
  if (value === null) {
    throw new RumbleError(
      `rumble: \`null\` is no value to filter "${name}" by: use \`{ isNull: true }\``,
      { code: "BAD_REQUEST" },
    );
  }
  if (typeof value !== "object" || value instanceof Date) {
    return column.eq!(value);
  }
  const recurse = (sub: unknown) => columnFromObject(column, sub, name);
  const parts = filterEntries(value, (op, arg) => {
    const logic = logicFromObject(op, arg, recurse);
    return logic ? logic.filter : operatorFromObject(column, op, arg, name);
  });
  return combine("AND", parts);
}
