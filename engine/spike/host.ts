// The TypeScript side of the spike: a thin layer over the wasm engine.
// Everything that touches the database or builds a filter happens in Rust;
// this file only maps rumble-style calls onto the bound Toasty builder.

import { Engine, type FieldPath, type Filter } from "./pkg-node/rumble_wasm.js";

type Catalog = {
  models: {
    name: string;
    table: string;
    fields: {
      name: string;
      belongsTo?: { target: string };
      hasMany?: { target: string };
    }[];
  }[];
};

export type Driver = {
  query(sql: string, params: unknown[], returning: boolean): Promise<unknown[][] | number>;
};

/** A driver for `pg` (node-postgres). Any client that can return rows as arrays works. */
export function pgDriver(pool: {
  query(q: { text: string; values: unknown[]; rowMode: "array" }): Promise<{ rows: unknown[][]; rowCount: number | null }>;
}): Driver {
  return {
    async query(sql, params, returning) {
      if (process.env.RUMBLE_LOG_SQL) console.error(sql, params);
      const result = await pool.query({ text: sql, values: params, rowMode: "array" });
      return returning ? result.rows : (result.rowCount ?? 0);
    },
  };
}

type Condition<Ctx> = Filter | ((ctx: Ctx) => Filter | Promise<Filter>);

export async function rumble<Ctx>({ catalog, driver }: { catalog: Catalog; driver: Driver }) {
  const engine: Engine = await Engine.create(JSON.stringify(catalog), driver);

  // f.post.author.name -> a FieldPath handle; .eq(), .any() etc. build Filters in Rust
  const pathProxy = (model: string, segments: string[]): any =>
    new Proxy(() => {}, {
      get(_, key: string) {
        if (segments.length > 0 && key in FIELD_METHODS) {
          const path: FieldPath = engine.path(model, segments);
          return (...args: unknown[]) => (path as any)[key](...args);
        }
        return pathProxy(model, [...segments, key]);
      },
    });
  const f: Record<string, any> = new Proxy({}, { get: (_, model: string) => pathProxy(model, []) });

  const dynamicRules = new Map<string, ((ctx: Ctx) => Filter | Promise<Filter>)[]>();
  const abilityBuilder: Record<string, { allow(action: string): { when(c: Condition<Ctx>): void } }> = new Proxy(
    {},
    {
      get: (_, model: string) => ({
        allow(action: string) {
          let touched = false;
          // `allow("read")` without `.when()` allows every row
          queueMicrotask(() => {
            if (!touched) engine.allow(model, action, undefined);
          });
          return {
            when(condition: Condition<Ctx>) {
              touched = true;
              if (typeof condition === "function") {
                const key = `${model}:${action}`;
                dynamicRules.set(key, [...(dynamicRules.get(key) ?? []), condition]);
              } else {
                engine.allow(model, action, condition);
              }
            },
          };
        },
      }),
    },
  );

  const relation = (model: string, field: string) => {
    const m = catalog.models.find((m) => m.name === model);
    const fd = m?.fields.find((x) => x.name === field);
    const target = fd?.belongsTo?.target ?? fd?.hasMany?.target;
    if (!target) throw new Error(`${model}.${field} is not a relation`);
    return { target, many: !!fd?.hasMany };
  };

  async function abilityFilter(model: string, action: string, ctx: Ctx): Promise<Filter> {
    const dynamic = await Promise.all((dynamicRules.get(`${model}:${action}`) ?? []).map((fn) => fn(ctx)));
    return engine.abilityFilter(model, action, dynamic);
  }

  async function findMany(
    model: string,
    opts: { ctx: Ctx; where?: (fields: typeof f) => Filter; include?: string[]; limit?: number },
  ) {
    let filter = await abilityFilter(model, "read", opts.ctx);
    if (opts.where) filter = filter.and(opts.where(f));
    const include = opts.include ?? [];
    // Toasty only filters the include of a has-many; a required belongs-to
    // include cannot carry a filter (see the spike notes).
    const relations = include.map((field) => relation(model, field));
    const includeFilters = await Promise.all(
      relations.filter((r) => r.many).map((r) => abilityFilter(r.target, "read", opts.ctx)),
    );
    const json: string = await engine.findMany(
      model,
      filter,
      include,
      includeFilters,
      new Uint8Array(relations.map((r) => (r.many ? 1 : 0))),
      opts.limit,
    );
    return JSON.parse(json);
  }

  return { f, abilityBuilder, findMany, engine };
}

const FIELD_METHODS = { eq: 1, ne: 1, gt: 1, ge: 1, lt: 1, le: 1, inList: 1, isNull: 1, ilike: 1, any: 1 };
