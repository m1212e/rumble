// rumble on the shared Rust engine. This file maps the TypeScript API onto
// the engine; queries, abilities and the GraphQL schema all live in Rust.

import { catalogFromDrizzle } from "./catalog";
import { toDriver } from "./driver";
import { RumbleError } from "./error";
import { createFields, Filter } from "./filters";
import { registerBuiltInTypes } from "./scalars";
import type {
  AppFilterBuilder,
  AbilityAnswer,
  AbilityCondition,
  ArgsOf,
  Columns,
  FieldConfig,
  FieldsOf,
  ObjectRef,
  RequestTools,
  RowOf,
  TableKeys,
} from "./types";
import { type Engine, EngineBuilder, GrantAnswer, type Session } from "./wasm";

export { pgDriver, type Driver } from "./driver";
export { RumbleError } from "./error";
export { and, Filter, not, or } from "./filters";
export {
  type AddressShape,
  normalizeEmailAddress,
  normalizePersonName,
  normalizePhoneNumber,
  parseAddressInput,
} from "./scalars";
export type * from "./types";

const DEFAULT_ACTIONS = ["read", "create", "update", "delete"] as const;

export type RumbleOptions<DB, Ctx, Action extends string> = {
  /** A drizzle instance created with `relations` (node-postgres). */
  db: DB;
  /** Builds the context of a request; ability rules and resolvers get it. */
  context?: (request: Request) => Ctx | Promise<Ctx>;
  /** Caps list reads that ask for no limit. */
  defaultLimit?: number | null;
  /** The actions abilities can grant. */
  actions?: readonly Action[];
  /**
   * Fuzzy search (Postgres pg_trgm): list queries and relations get a
   * `search: { term, fields }` argument, results come closest first.
   * `threshold` (0 to 1) is the similarity a row needs, Postgres uses 0.3.
   */
  search?: boolean | { enabled?: boolean; threshold?: number };
  /**
   * Discloses the API's structure: answers introspection, serves GraphiQL to
   * browsers and lifts `limits`. Defaults to `NODE_ENV === "development"`.
   */
  apiDocs?: boolean;
  /**
   * Request limits while `apiDocs` is off; `null` lifts one. Defaults:
   * depth 6 (counting every field), complexity 5000, 50 directives.
   */
  limits?: { maxDepth?: number | null; maxComplexity?: number | null; maxDirectives?: number | null };
  /**
   * Sees every unexpected error (anything but a `RumbleError`: database
   * failures, bugs in resolvers). Clients get "Unexpected error." for them
   * unless `apiDocs` is on. Defaults to logging with `console.error`.
   */
  onError?: (message: string) => void;
  /**
   * Which other origins may call `handle`. Without it no CORS headers are
   * sent, so a cookie session is never usable cross-site.
   */
  cors?: {
    origin: string | string[];
    credentials?: boolean;
    allowedHeaders?: string[];
    maxAge?: number;
  };
};

export type GraphQLRequest = {
  query: string;
  variables?: Record<string, unknown> | null;
  operationName?: string | null;
};

export type GraphQLResponse = {
  data?: any;
  errors?: { message: string; path?: (string | number)[]; locations?: unknown }[];
};

/** Normalizes `{ id: false, email: true }` style column maps to the granted columns. */
function grantedColumns(all: string[], columns: Columns<any> | undefined): string[] | undefined {
  if (!columns) return undefined;
  if (Array.isArray(columns)) return columns as string[];
  const entries = Object.entries(columns).filter(([, v]) => v !== undefined);
  if (entries.some(([, v]) => v)) return entries.filter(([, v]) => v).map(([k]) => k);
  if (entries.length === 0) return [];
  return all.filter((c) => (columns as Record<string, boolean>)[c] !== false);
}

export async function rumble<
  DB extends { _: { relations: any } },
  Ctx extends Record<string, any> = Record<string, never>,
  Action extends string = (typeof DEFAULT_ACTIONS)[number],
>(options: RumbleOptions<DB, Ctx, Action>) {
  type Tables = TableKeys<DB>;
  const relations = options.db._.relations;
  if (!relations) {
    throw new RumbleError("rumble: create your drizzle instance with `relations` (drizzle(..., { relations }))");
  }
  const { catalog, columns } = catalogFromDrizzle(relations);
  const builder: EngineBuilder = await EngineBuilder.create(JSON.stringify(catalog), toDriver(options.db));
  builder.defaultLimit(options.defaultLimit ?? undefined);
  registerBuiltInTypes(builder);
  const search = typeof options.search === "object" ? options.search : { enabled: options.search };
  if (search.enabled ?? typeof options.search === "object") builder.search(search.threshold);
  const apiDocs = options.apiDocs ?? globalThis.process?.env?.NODE_ENV === "development";
  const limit = (value: number | null | undefined, fallback: number) =>
    apiDocs || value === null ? undefined : (value ?? fallback);
  builder.limits(
    limit(options.limits?.maxDepth, 6),
    limit(options.limits?.maxComplexity, 5000),
    limit(options.limits?.maxDirectives, 50),
    apiDocs,
  );
  builder.errors(!apiDocs, options.onError ?? ((message: string) => console.error("rumble:", message)));
  const cors = options.cors;
  builder.http(
    cors ? [cors.origin].flat() : undefined,
    cors?.credentials ?? false,
    cors?.allowedHeaders,
    cors?.maxAge,
    apiDocs,
  );

  let engine: Engine | undefined;
  const pathFn = (model: string, segments: string[]) =>
    engine ? engine.path(model, segments) : builder.path(model, segments);
  const fields = createFields(catalog, pathFn);

  const ensureNotBuilt = (what: string) => {
    if (engine) throw new RumbleError(`rumble: ${what} must be called before the first request`);
  };

  const toFilter = (table: string, where: unknown): Filter | undefined => {
    if (where === undefined || where === null) return undefined;
    if (where instanceof Filter) return where;
    if (typeof where === "function") return toFilter(table, where(fields.of(table)));
    throw new RumbleError(`rumble: expected a filter for "${table}", got ${JSON.stringify(where)}`);
  };

  const answer = (table: string, result: AbilityAnswer<any>): GrantAnswer => {
    if (result === "allow") return GrantAnswer.allow();
    if (result === undefined || result === null) return GrantAnswer.deny();
    if (result instanceof Filter) return GrantAnswer.grant(result.clone(), undefined, undefined);
    const r = result as Exclude<typeof result, Filter | "allow">;
    return GrantAnswer.grant(
      toFilter(table, r.where)?.clone(),
      grantedColumns(columns[table].columns, r.columns),
      r.limit ?? undefined,
    );
  };

  const tableBuilder = (table: string) => ({
    /**
     * Registers an application level filter: after a read, `by` gets the
     * returned rows and answers with the ones to keep. `prefetch` runs first
     * with the context only, e.g. to load permissions from another service.
     */
    filter(action: Action | readonly Action[]) {
      ensureNotBuilt("filter()");
      const actions = (Array.isArray(action) ? action : [action]) as string[];
      const register = (prefetch?: (p: { context: Ctx }) => unknown) => ({
        by(by: (p: { context: Ctx; entities: any[]; prefetched: any }) => any[] | Promise<any[]>) {
          builder.appFilter(table, actions, async (context: Ctx, entities: any[]) => {
            if (entities.length === 0) {
              // nothing to filter: a failing prefetch does not matter
              if (prefetch) await Promise.resolve(prefetch({ context })).catch(() => {});
              return [];
            }
            const prefetched = prefetch ? await prefetch({ context }) : undefined;
            const kept = await by({ context, entities, prefetched });
            const index = new Map(entities.map((e, i) => [e, i]));
            return kept.map((e) => index.get(e)).filter((i) => i !== undefined);
          });
        },
      });
      return {
        prefetch: (prefetch: (p: { context: Ctx }) => unknown) => register(prefetch),
        ...register(),
      };
    },
    allow(action: Action | readonly Action[]) {
      ensureNotBuilt("allow()");
      const actions = (Array.isArray(action) ? action : [action]) as string[];
      const rule = builder.allow(table, actions);
      return {
        /**
         * Restricts the rule. Pass the condition (`{ where, columns, limit }`)
         * or a function of the request context and the table's fields that
         * returns one, a filter, `"allow"` or nothing (grants nothing).
         */
        when(condition: AbilityCondition<any, Ctx>) {
          if (typeof condition === "function") {
            builder.ruleDynamic(rule, async (ctx: Ctx) =>
              answer(table, await (condition as any)(ctx, fields.of(table))),
            );
          } else if (condition instanceof Filter) {
            builder.ruleStatic(rule, condition.clone(), undefined, undefined);
          } else {
            builder.ruleStatic(
              rule,
              toFilter(table, condition.where)?.clone(),
              grantedColumns(columns[table].columns, condition.columns),
              condition.limit ?? undefined,
            );
          }
        },
      };
    },
  });

  const abilityBuilder = new Proxy(
    Object.fromEntries(Object.keys(columns).map((t) => [t, tableBuilder(t)])),
    {
      get(builders, table) {
        if (typeof table !== "string" || table in builders) return builders[table as string];
        throw new RumbleError(`rumble: unknown table "${table}"`);
      },
    },
  ) as {
    [T in Tables]: {
      allow(action: Action | readonly Action[]): {
        when(condition: AbilityCondition<FieldsOf<DB, T>, Ctx, RowOf<DB, T>>): void;
      };
      filter(action: Action | readonly Action[]): AppFilterBuilder<Ctx, RowOf<DB, T>>;
    };
  };

  // the engine resolvers call: (parent, args, ctx, session)
  const resolver =
    (config: FieldConfig<any, any, any, Ctx>) =>
    async (parent: unknown, args: any, ctx: Ctx, session: Session) =>
      config.resolve(parent, args, ctx, requestTools(session));

  const fieldDef = (name: string, config: FieldConfig<any, any, any, Ctx>) => {
    const type = config.type as unknown;
    const base = {
      name,
      description: config.description,
      args: Object.entries(config.args ?? {}),
      resolve: resolver(config),
    };
    if (typeof type === "string") return { ...base, type };
    const list = Array.isArray(type);
    const ref = (list ? (type as unknown[])[0] : type) as ObjectRef<any>;
    if (!ref || typeof ref !== "object" || !("table" in ref)) {
      throw new RumbleError(`rumble: field "${name}" has an invalid type`);
    }
    return { ...base, model: ref.table, list, nullable: !!config.nullable };
  };

  function object<T extends Tables>(config: {
    table: T;
    refName?: string;
    fields?: Record<string, FieldConfig<RowOf<DB, T>, any, any, Ctx>>;
    /** The columns `search` looks at: all text columns without, `false` for no search. */
    search?: false | { columns: readonly (keyof RowOf<DB, T> & string)[] };
  }): ObjectRef<T> {
    ensureNotBuilt("object()");
    const name = config.refName ?? defaultTypeName(config.table);
    builder.object(
      config.table,
      name,
      Object.entries(config.fields ?? {}).map(([n, f]) => fieldDef(n, f)),
      config.search === false ? null : config.search ? [...config.search.columns] : undefined,
    );
    return { table: config.table, name };
  }

  function query<T extends Tables>(config: {
    table: T;
    listName?: string;
    singleName?: string;
    /** The action the list query checks (default `read`). */
    listAction?: Action;
    /** The action the single query checks (default `read`). */
    readAction?: Action;
  }) {
    ensureNotBuilt("query()");
    builder.query(config.table, config.listName, config.singleName, config.listAction, config.readAction);
  }

  function countQuery<T extends Tables>(config: {
    table: T;
    name?: string;
    isAllowed?: (ctx: Ctx) => boolean | Promise<boolean>;
    listAction?: Action;
  }) {
    ensureNotBuilt("countQuery()");
    builder.count(config.table, config.name, config.isAllowed, config.listAction);
  }

  function queryField<const A extends Record<string, string>>(
    name: string,
    config: FieldConfig<null, A, any, Ctx>,
  ) {
    ensureNotBuilt("queryField()");
    builder.queryField(fieldDef(name, config));
  }

  function mutationField<const A extends Record<string, string>>(
    name: string,
    config: FieldConfig<null, A, any, Ctx>,
  ) {
    ensureNotBuilt("mutationField()");
    builder.mutationField(fieldDef(name, config));
  }

  const build = () => {
    engine ??= builder.build();
    return engine;
  };

  /** Reads and writes through the caller's abilities. */
  const requestTools = (session: Session): RequestTools<DB, Action> => {
    const db = new Proxy({} as any, {
      get(_, table) {
        if (typeof table !== "string") return undefined;
        const find = async (opts: any = {}) =>
          JSON.parse(
            await session.find(
              table,
              toFilter(table, opts.where)?.clone(),
              opts.limit ?? undefined,
              opts.offset ?? undefined,
              opts.action ?? "read",
            ),
          );
        return {
          findMany: find,
          findFirst: async (opts: any = {}) => (await find({ ...opts, limit: 1 }))[0],
          count: async (opts: any = {}) => session.count(table, toFilter(table, opts.where)?.clone()),
          update: async (opts: any) =>
            JSON.parse(
              await session.update(
                table,
                toFilter(table, opts.where) ?? Filter.always(),
                JSON.stringify(opts.set),
                opts.action ?? "update",
              ),
            ),
          insert: async (values: any, opts: any = {}) => {
            const many = Array.isArray(values);
            const rows = JSON.parse(
              await session.insert(table, JSON.stringify(many ? values : [values]), opts.action ?? "create"),
            );
            return many ? rows : rows[0];
          },
          delete: async (opts: any) =>
            JSON.parse(
              await session.delete(table, toFilter(table, opts.where) ?? Filter.always(), opts.action ?? "delete"),
            ),
        };
      },
    });
    const abilities = new Proxy({} as any, {
      get(_, table) {
        if (typeof table !== "string") return undefined;
        return { filter: (action: string) => session.filter(table, action) };
      },
    });
    return { db, abilities };
  };

  /** Runs a GraphQL request for the caller described by `context`. */
  async function execute(request: GraphQLRequest, context: Ctx): Promise<GraphQLResponse> {
    const e = build();
    const session = e.session(context);
    const result = await e.execute(
      session,
      request.query,
      request.variables ? JSON.stringify(request.variables) : undefined,
      request.operationName ?? undefined,
    );
    return JSON.parse(result);
  }

  /** Serves GraphQL over HTTP (GET and POST), fetch style. */
  /** Answers GraphQL over HTTP: GET, POST, CORS and, with `apiDocs`, GraphiQL. */
  async function handle(request: Request): Promise<Response> {
    const e = build();
    const headers = [...request.headers].flat();
    const body = request.method === "POST" ? await request.text() : "";
    const context = () => (options.context ? options.context(request) : ({} as Ctx));
    const res = await e.handle(request.method, request.url, headers, body, context);
    return new Response(res.status === 204 ? null : res.body, { status: res.status, headers: res.headers });
  }

  return {
    abilityBuilder,
    /** Filter builders per table, e.g. `fields.users.email.eq(x)`. */
    fields: new Proxy({} as any, { get: (_, t: string) => fields.of(t) }) as {
      [T in Tables]: FieldsOf<DB, T>;
    },
    object,
    query,
    countQuery,
    queryField,
    mutationField,
    build: () => {
      build();
    },
    execute,
    handle,
    /** The schema in SDL. */
    sdl: () => build().sdl(),
  };
}

function defaultTypeName(table: string) {
  const singular = table.endsWith("ies")
    ? `${table.slice(0, -3)}y`
    : table.endsWith("s")
      ? table.slice(0, -1)
      : table;
  return singular.charAt(0).toUpperCase() + singular.slice(1);
}

export type Rumble = Awaited<ReturnType<typeof rumble>>;
// silence unused type helper import in some TS setups
export type { ArgsOf };
