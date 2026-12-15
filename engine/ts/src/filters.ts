// Filters are Toasty expressions held by the engine. These helpers give
// them a typed, chainable surface: `users.firstName.eq("Ada")`,
// `posts.author.email.ilike("%@x")`, `users.posts.some((p) => p.published.eq(true))`.

import { type FieldPath, Filter } from "#wasm";
import type { Catalog } from "./catalog";

export { Filter };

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

export type ManyFilter<F> = {
  /** Some related row matches (any related row when called without a filter). */
  some(filter?: (fields: F) => Filter): Filter;
  /** No related row matches. */
  none(filter: (fields: F) => Filter): Filter;
  /** Every related row matches. */
  every(filter: (fields: F) => Filter): Filter;
};

/** Every filter must match. */
export function and(...filters: (Filter | undefined)[]): Filter {
  return Filter.andAll(
    filters.filter((f): f is Filter => !!f).map((f) => f.clone()),
  );
}

/** Some filter must match. */
export function or(...filters: (Filter | undefined)[]): Filter {
  return Filter.orAll(
    filters.filter((f): f is Filter => !!f).map((f) => f.clone()),
  );
}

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
      if (f.name.startsWith("__")) continue;
      if (f.type) model.columns.add(f.name);
      else if (f.belongsTo)
        model.relations.set(f.name, {
          target: f.belongsTo.target,
          many: false,
        });
      else if (f.hasMany)
        model.relations.set(f.name, { target: f.hasMany.target, many: true });
      else if (f.hasOne)
        model.relations.set(f.name, { target: f.hasOne.target, many: false });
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
    if (!m) throw new Error(`rumble: unknown table "${model}"`);
    return new Proxy(
      {},
      {
        get(_, key) {
          if (typeof key !== "string") return undefined;
          if (m.columns.has(key)) return columnFilter(root, [...segments, key]);
          const rel = m.relations.get(key);
          if (!rel) {
            throw new Error(`rumble: "${model}" has no field "${key}"`);
          }
          const next = [...segments, key];
          if (!rel.many) return fieldsOf(root, rel.target, next);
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

  const cache = new Map<string, any>();
  return {
    models,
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
