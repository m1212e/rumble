// rumble on the shared Rust engine. This file maps the TypeScript API onto
// the engine; queries, abilities and the GraphQL schema all live in Rust.

import {
  type Engine,
  EngineBuilder,
  GrantAnswer,
  type Listener,
  type Session,
} from "#wasm";
import { catalogFromDrizzle } from "./catalog";
import { customTypes } from "./customTypes";
import { toDriver } from "./driver";
import { RumbleError } from "./error";
import { createFields, Filter } from "./filters";
import type { PubSub } from "./pubsub";
import {
  type LoggerOptions,
  type OtelOptions,
  telemetryHooks,
} from "./telemetry";
import type {
  AbilityAnswer,
  AbilityCondition,
  AppFilterBuilder,
  ArgsOf,
  Columns,
  FieldConfig,
  FieldsOf,
  ObjectRef,
  RequestTools,
  RowOf,
  TableKeys,
} from "./types";

export { type Driver, pgDriver } from "./driver";
export { RumbleError } from "./error";
export { and, Filter, not, or } from "./filters";
export { type PubSub, postgresPubSub, redisPubSub } from "./pubsub";
export {
  type AddressShape,
  type NormalizedAddress,
  normalizeEmailAddress,
  normalizePersonName,
  normalizePhoneNumber,
  parseAddressInput,
} from "./scalars";
export type {
  IncludeVariables,
  LoggerOptions,
  OtelOptions,
  RumbleLogger,
} from "./telemetry";
export type * from "./types";

const DEFAULT_ACTIONS = ["read", "create", "update", "delete"] as const;

/** Webhook delivery for subscriptions (see the `rest` option). */
export type WebhookOptions = {
  /** Stops a subscription after this many seconds. */
  maxSubscriptionWebhookLifetimeSeconds?: number;
  /**
   * Sends `{ extensions: { webhook: { termination } } }` when a subscription
   * stops: `true` with `{ reason }`, a string as the reason, or a function
   * of the reason building `termination`.
   */
  terminationMessage?: boolean | string | ((reason: string) => unknown);
  /** Delivers one message; throw to stop the subscription. Default: `fetch` POST of JSON. */
  send?: (url: string, body: unknown) => Promise<void>;
};

async function postJson(url: string, body: unknown) {
  const res = await fetch(url, {
    method: "POST",
    body: JSON.stringify(body),
    headers: { "content-type": "application/json" },
  });
  await res.body?.cancel();
  if (!res.ok)
    throw new Error(
      `Failed to send data to ${url}: ${res.status} ${res.statusText}`,
    );
}

export type RumbleOptions<DB, Ctx, Action extends string> = {
  /** A drizzle instance created with `relations` (node-postgres). */
  db: DB;
  /**
   * Builds the context of a request; ability rules and resolvers get it.
   * For a WebSocket, `request` is the upgrade request and `connectionParams`
   * what the client sent when connecting (e.g. a token).
   */
  context?: (
    request: Request,
    extra: {
      connectionParams?: Record<string, unknown>;
      /** The request came over MCP: an AI agent calls. */
      mcp?: boolean;
    },
  ) => Ctx | Promise<Ctx>;
  /**
   * Tells AI callers apart by their context, e.g. an agent's token on the
   * GraphQL endpoint. Requests over MCP always are AI callers. AI callers
   * never see what `abilityBuilder.<table>.hideFromAI()` hides.
   */
  isAI?: (context: Ctx) => boolean;
  /**
   * Serves the API as MCP tools for AI agents (Streamable HTTP, protocol
   * 2026-07-28 and the versions before it), at `/mcp` with `true`. Every
   * query is a tool, mutations with `mutations: true`. Calls run through
   * the caller's abilities, built by `context` like any other request.
   */
  mcp?:
    | boolean
    | {
        path?: string;
        mutations?: boolean;
        /** Levels of relations returned in full, then as keys (default 1). */
        relationDepth?: number;
        name?: string;
        version?: string;
        instructions?: string;
        /** Browser origins allowed besides the CORS origins and the server's own. */
        allowedOrigins?: string[];
      };
  /**
   * Shares changes with other instances of the server, so live queries see
   * writes made anywhere: `postgresPubSub(pool)`, `redisPubSub(...)` or your
   * own. Not needed for a single instance.
   */
  pubsub?: PubSub;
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
  limits?: {
    maxDepth?: number | null;
    maxComplexity?: number | null;
    maxDirectives?: number | null;
  };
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
  /**
   * Serves REST routes next to GraphQL, one per root field, described at
   * `/api/openapi.json`. `true` uses `/api`.
   *
   * - Queries answer `QUERY` with the arguments as a JSON body, and `GET`
   *   with them in the query string: `QUERY /api/users`, `GET /api/user/{id}`.
   * - Mutations answer `POST`, or the verb their name starts with:
   *   `deleteBook(id: ID!)` is `DELETE /api/deleteBook/{id}`, likewise for
   *   `put`, `patch` and `post`.
   * - Related rows come as their primary key (`"author": { "id": "a1" }`),
   *   as in SOFA, after `relationDepth` levels returned in full (default 0).
   * - `webhooks` delivers subscriptions to URLs, as SOFA did:
   *   `POST /api/webhook` with `{ subscription, variables, url }` answers
   *   `{ id }`; `POST /api/webhook/{id}` with `{ variables }` restarts it,
   *   `DELETE /api/webhook/{id}` stops it.
   */
  rest?:
    | boolean
    | {
        basePath?: string;
        relationDepth?: number;
        webhooks?: boolean | WebhookOptions;
      };
  /**
   * OpenTelemetry tracing: spans for operations (`graphql.execute`,
   * `graphql.subscribe`, `graphql.subscribe.event`), ability checks
   * (`rumble.abilities.prepare`) and application filters
   * (`rumble.filters.apply`), the same for every transport
   * (`rumble.transport`). Needs `@opentelemetry/api`.
   */
  otel?: OtelOptions;
  /** Structured logs of every operation, e.g. with pino. */
  logger?: LoggerOptions;
};

export type GraphQLRequest = {
  query: string;
  variables?: Record<string, unknown> | null;
  operationName?: string | null;
};

export type GraphQLResponse = {
  data?: any;
  errors?: {
    message: string;
    path?: (string | number)[];
    locations?: unknown;
  }[];
};

/** Normalizes `{ id: false, email: true }` style column maps to the granted columns. */
function grantedColumns(
  all: string[],
  columns: Columns<any> | undefined,
): string[] | undefined {
  if (!columns) return undefined;
  if (Array.isArray(columns)) return columns as string[];
  const entries = Object.entries(columns).filter(([, v]) => v !== undefined);
  if (entries.some(([, v]) => v))
    return entries.filter(([, v]) => v).map(([k]) => k);
  if (entries.length === 0) return [];
  return all.filter((c) => (columns as Record<string, boolean>)[c] !== false);
}

type AnyOptions = RumbleOptions<any, any, any>;

/** Applies the engine-wide options to the builder. */
async function configure(builder: EngineBuilder, options: AnyOptions) {
  builder.defaultLimit(options.defaultLimit ?? undefined);
  configureSearch(builder, options.search);
  const apiDocs =
    options.apiDocs ?? globalThis.process?.env?.NODE_ENV === "development";
  configureLimits(builder, options.limits, apiDocs);
  const onError =
    options.onError ?? ((message: string) => console.error("rumble:", message));
  builder.errors(!apiDocs, onError);
  const hooks = await telemetryHooks(options.otel, options.logger);
  if (hooks)
    builder.telemetry(
      hooks.start,
      hooks.set,
      hooks.end,
      hooks.includeDocument,
      hooks.includeVariables,
    );
  const instance = crypto.randomUUID();
  const pubsub = options.pubsub;
  if (pubsub) {
    builder.onChange((table: string) => {
      Promise.resolve(pubsub.publish(`${instance}:${table}`)).catch((e) =>
        onError(`pubsub publish failed: ${e}`),
      );
    });
  }
  configureHttp(builder, options, apiDocs);
  configureMcp(builder, options);
  if (options.isAI) builder.isAI(options.isAI);
  return { apiDocs, onError, instance };
}

function configureSearch(builder: EngineBuilder, option: AnyOptions["search"]) {
  const search = typeof option === "object" ? option : { enabled: option };
  if (search.enabled ?? typeof option === "object")
    builder.search(search.threshold);
}

function configureLimits(
  builder: EngineBuilder,
  limits: AnyOptions["limits"],
  apiDocs: boolean,
) {
  const limit = (value: number | null | undefined, fallback: number) =>
    apiDocs || value === null ? undefined : (value ?? fallback);
  builder.limits(
    limit(limits?.maxDepth, 6),
    limit(limits?.maxComplexity, 5000),
    limit(limits?.maxDirectives, 50),
    apiDocs,
  );
}

function corsArgs(cors: AnyOptions["cors"]) {
  if (!cors) return [undefined, false, undefined, undefined] as const;
  return [
    [cors.origin].flat() as string[],
    cors.credentials ?? false,
    cors.allowedHeaders,
    cors.maxAge,
  ] as const;
}

function configureHttp(
  builder: EngineBuilder,
  options: AnyOptions,
  apiDocs: boolean,
) {
  const [origins, credentials, headers, maxAge] = corsArgs(options.cors);
  const rest = options.rest === true ? {} : options.rest || undefined;
  if (!rest) {
    builder.http(origins, credentials, headers, maxAge, apiDocs);
    return;
  }
  builder.http(
    origins,
    credentials,
    headers,
    maxAge,
    apiDocs,
    rest.basePath ?? "/api",
    rest.relationDepth,
  );
  if (rest.webhooks) configureWebhooks(builder, rest.webhooks);
}

function configureMcp(builder: EngineBuilder, options: AnyOptions) {
  if (!options.mcp) return;
  const mcp = options.mcp === true ? {} : options.mcp;
  builder.mcp(
    mcp.path ?? "/mcp",
    mcp.mutations ?? false,
    mcp.relationDepth,
    mcp.name,
    mcp.version,
    mcp.instructions,
    mcp.allowedOrigins,
  );
}

function configureWebhooks(
  builder: EngineBuilder,
  option: true | WebhookOptions,
) {
  const hooks = option === true ? {} : option;
  const seconds = hooks.maxSubscriptionWebhookLifetimeSeconds;
  builder.webhooks(
    hooks.send ?? postJson,
    (ms: number) =>
      new Promise<void>((resolve) => {
        const timer: any = setTimeout(resolve, ms);
        timer?.unref?.();
      }),
    () => crypto.randomUUID(),
    seconds !== undefined ? seconds * 1000 : undefined,
    hooks.terminationMessage,
  );
}

export async function rumble<
  DB extends { _: { relations: any } },
  Ctx extends Record<string, any> = Record<string, never>,
  Action extends string = (typeof DEFAULT_ACTIONS)[number],
>(options: RumbleOptions<DB, Ctx, Action>) {
  type Tables = TableKeys<DB>;
  const relations = options.db._.relations;
  if (!relations) {
    throw new RumbleError(
      "rumble: create your drizzle instance with `relations` (drizzle(..., { relations }))",
    );
  }
  const { catalog, columns } = catalogFromDrizzle(relations);
  const builder: EngineBuilder = await EngineBuilder.create(
    JSON.stringify(catalog),
    toDriver(options.db),
  );
  const { apiDocs, onError, instance } = await configure(builder, options);
  const pubsub = options.pubsub;

  let engine: Engine | undefined;
  const pathFn = (model: string, segments: string[]) =>
    engine ? engine.path(model, segments) : builder.path(model, segments);
  const fields = createFields(catalog, pathFn);

  const ensureNotBuilt = (what: string) => {
    if (engine)
      throw new RumbleError(
        `rumble: ${what} must be called before the first request`,
      );
  };

  const toFilter = (table: string, where: unknown): Filter | undefined => {
    if (where === undefined || where === null) return undefined;
    if (where instanceof Filter) return where;
    if (typeof where === "function")
      return toFilter(table, where(fields.of(table)));
    throw new RumbleError(
      `rumble: expected a filter for "${table}", got ${JSON.stringify(where)}`,
    );
  };

  const answer = (table: string, result: AbilityAnswer<any>): GrantAnswer => {
    if (result === "allow") return GrantAnswer.allow();
    if (result === undefined || result === null) return GrantAnswer.deny();
    if (result instanceof Filter)
      return GrantAnswer.grant(result.clone(), undefined, undefined);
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
        by(
          by: (p: {
            context: Ctx;
            entities: any[];
            prefetched: any;
          }) => any[] | Promise<any[]>,
        ) {
          builder.appFilter(
            table,
            actions,
            async (context: Ctx, entities: any[]) => {
              if (entities.length === 0) {
                // nothing to filter: a failing prefetch does not matter
                if (prefetch)
                  await Promise.resolve(prefetch({ context })).catch(() => {});
                return [];
              }
              const prefetched = prefetch
                ? await prefetch({ context })
                : undefined;
              const kept = await by({ context, entities, prefetched });
              const index = new Map(entities.map((e, i) => [e, i]));
              return kept
                .map((e) => index.get(e))
                .filter((i) => i !== undefined);
            },
          );
        },
      });
      return {
        prefetch: (prefetch: (p: { context: Ctx }) => unknown) =>
          register(prefetch),
        ...register(),
      };
    },
    /**
     * Hides columns from AI callers on every row, whatever their rules
     * grant; without columns the whole table. MCP offers no tools or fields
     * for what is hidden.
     */
    hideFromAI(hidden?: readonly string[]) {
      ensureNotBuilt("hideFromAI()");
      builder.hideFromAI(table, hidden ? [...hidden] : undefined);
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
        if (typeof table !== "string" || table in builders)
          return builders[table as string];
        throw new RumbleError(`rumble: unknown table "${table}"`);
      },
    },
  ) as {
    [T in Tables]: {
      allow(action: Action | readonly Action[]): {
        when(
          condition: AbilityCondition<FieldsOf<DB, T>, Ctx, RowOf<DB, T>>,
        ): void;
      };
      filter(
        action: Action | readonly Action[],
      ): AppFilterBuilder<Ctx, RowOf<DB, T>>;
      /** Hides these columns (or, without any, the whole table) from AI callers. */
      hideFromAI(columns?: readonly (keyof RowOf<DB, T> & string)[]): void;
    };
  };

  // the engine resolvers call: (parent, args, ctx, session)
  const resolver =
    (config: FieldConfig<any, any, any, Ctx, DB, Action>) =>
    async (parent: unknown, args: any, ctx: Ctx, session: Session) =>
      config.resolve(parent, args, ctx, requestTools(session));

  const fieldDef = (
    name: string,
    config: FieldConfig<any, any, any, Ctx, DB, Action>,
  ) => {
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

  /** Implements the GraphQL object type of `table`, named like the table (`posts` is `Post`) unless `refName` says otherwise. */
  function implementObject<T extends Tables>(config: {
    table: T;
    refName?: string;
    fields?: Record<
      string,
      FieldConfig<RowOf<DB, T>, any, any, Ctx, DB, Action>
    >;
    /** The columns `search` looks at: all text columns without, `false` for no search. */
    search?: false | { columns: readonly (keyof RowOf<DB, T> & string)[] };
  }): ObjectRef<T> {
    ensureNotBuilt("object()");
    const name = config.refName ?? defaultTypeName(config.table);
    builder.object(
      config.table,
      name,
      Object.entries(config.fields ?? {}).map(([n, f]) => fieldDef(n, f)),
      config.search === false
        ? null
        : config.search
          ? [...config.search.columns]
          : undefined,
    );
    return { table: config.table, name };
  }

  /** Implements the list and single queries (and live queries) of `table`: `posts(where, orderBy, limit, offset, search)` and `post(id)`. */
  function implementQuery<T extends Tables>(config: {
    table: T;
    listName?: string;
    singleName?: string;
    /** The action the list query checks (default `read`). */
    listAction?: Action;
    /** The action the single query checks (default `read`). */
    readAction?: Action;
  }) {
    ensureNotBuilt("query()");
    builder.query(
      config.table,
      config.listName,
      config.singleName,
      config.listAction,
      config.readAction,
    );
  }

  /** Implements the count query of `table`: `postsCount(where)`. */
  function implementCount<T extends Tables>(config: {
    table: T;
    name?: string;
    isAllowed?: (ctx: Ctx) => boolean | Promise<boolean>;
    listAction?: Action;
  }) {
    ensureNotBuilt("countQuery()");
    builder.count(
      config.table,
      config.name,
      config.isAllowed,
      config.listAction,
    );
  }

  function queryField<const A extends Record<string, string>>(
    name: string,
    config: FieldConfig<null, A, any, Ctx, DB, Action>,
  ) {
    ensureNotBuilt("queryField()");
    builder.queryField(fieldDef(name, config));
  }

  function mutationField<const A extends Record<string, string>>(
    name: string,
    config: FieldConfig<null, A, any, Ctx, DB, Action>,
  ) {
    ensureNotBuilt("mutationField()");
    builder.mutationField(fieldDef(name, config));
  }

  let unsubscribe: Promise<unknown> | undefined;
  const build = () => {
    if (engine) return engine;
    const e = builder.build();
    engine = e;
    if (pubsub) {
      unsubscribe = Promise.resolve(
        pubsub.subscribe((message) => {
          const i = message.indexOf(":");
          // this instance's own changes were delivered already
          if (i > 0 && message.slice(0, i) !== instance)
            e.notify(message.slice(i + 1));
        }),
      ).catch((err) => {
        onError(`pubsub subscribe failed: ${err}`);
        return undefined;
      });
    }
    return e;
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
          findFirst: async (opts: any = {}) =>
            (await find({ ...opts, limit: 1 }))[0],
          count: async (opts: any = {}) =>
            session.count(table, toFilter(table, opts.where)?.clone()),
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
              await session.insert(
                table,
                JSON.stringify(many ? values : [values]),
                opts.action ?? "create",
              ),
            );
            return many ? rows : rows[0];
          },
          delete: async (opts: any) =>
            JSON.parse(
              await session.delete(
                table,
                toFilter(table, opts.where) ?? Filter.always(),
                opts.action ?? "delete",
              ),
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
  async function execute(
    request: GraphQLRequest,
    context: Ctx,
  ): Promise<GraphQLResponse> {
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

  /** Answers GraphQL over HTTP: GET, POST, CORS and, with `apiDocs`, GraphiQL. */
  async function handle(request: Request): Promise<Response> {
    const e = build();
    const headers = [...request.headers].flat();
    const body =
      request.method === "GET" || request.method === "HEAD"
        ? ""
        : await request.text();
    const mcp = e.isMcpUrl(request.url);
    const context = () => makeContext(request, mcp ? { mcp } : {});
    const res = await e.handle(
      request.method,
      request.url,
      headers,
      body,
      context,
    );
    if (res.events) {
      // a subscription: server-sent events until the client goes away
      const events: Listener = res.events;
      const encoder = new TextEncoder();
      const stream = new ReadableStream<Uint8Array>({
        start(controller) {
          events.start(
            (chunk: string) => controller.enqueue(encoder.encode(chunk)),
            () => controller.close(),
          );
        },
        cancel() {
          events.close();
        },
      });
      request.signal?.addEventListener("abort", () => events.close());
      return new Response(stream, { status: res.status, headers: res.headers });
    }
    return new Response(res.status === 204 ? null : res.body, {
      status: res.status,
      headers: res.headers,
    });
  }

  const makeContext = (
    request: Request,
    extra: { connectionParams?: Record<string, unknown>; mcp?: boolean },
  ) => (options.context ? options.context(request, extra) : ({} as Ctx));

  /**
   * Runs a subscription (or any operation) for the caller described by
   * `context`: a live query yields its result now and again whenever it
   * changes. Stop it with `break` or `return()`.
   */
  function subscribe(
    request: GraphQLRequest,
    context: Ctx,
  ): AsyncIterableIterator<GraphQLResponse> {
    const e = build();
    const listener = e.subscribe(
      e.session(context),
      request.query,
      request.variables ? JSON.stringify(request.variables) : undefined,
      request.operationName ?? undefined,
    );
    const queue: GraphQLResponse[] = [];
    let done = false;
    let wake: (() => void) | undefined;
    listener.start(
      (json: string) => {
        queue.push(JSON.parse(json));
        wake?.();
      },
      () => {
        done = true;
        wake?.();
      },
    );
    const stop = () => {
      if (!done) listener.close();
      done = true;
      wake?.();
    };
    return {
      [Symbol.asyncIterator]() {
        return this;
      },
      async next() {
        while (queue.length === 0 && !done)
          await new Promise<void>((r) => (wake = r));
        wake = undefined;
        const value = queue.shift();
        return value
          ? { value, done: false }
          : { value: undefined, done: true };
      },
      async return() {
        stop();
        return { value: undefined, done: true };
      },
    };
  }

  /**
   * Serves GraphQL over a WebSocket (protocol `graphql-transport-ws`, as
   * spoken by the `graphql-ws` client) for runtimes with handler style
   * sockets, like Bun: create the connection in `open`, pass it each
   * `message` and call `close` when the socket closes. `request` is the
   * upgrade request, for the context.
   */
  function websocket(
    socket: {
      send(data: string): void;
      close(code?: number, reason?: string): void;
    },
    request?: Request,
  ) {
    const e = build();
    const conn = e.websocket(
      (connectionParams: Record<string, unknown> | null) =>
        makeContext(request ?? new Request("http://localhost/"), {
          connectionParams: connectionParams ?? undefined,
        }),
      (data: string) => socket.send(data),
      (code: number, reason: string) => socket.close(code, reason),
    );
    return {
      message: (data: string | ArrayBuffer | Uint8Array) =>
        conn.receive(
          typeof data === "string" ? data : new TextDecoder().decode(data),
        ),
      close: () => conn.close(),
    };
  }

  /**
   * Serves GraphQL over a standard `WebSocket` (Deno, Cloudflare Workers,
   * Node's `ws`), wiring its events. Accept the upgrade with the
   * `graphql-transport-ws` protocol.
   */
  function handleWebSocket(socket: WebSocketLike, request?: Request) {
    const conn = websocket(socket, request);
    socket.addEventListener("message", (event: { data: unknown }) =>
      conn.message(event.data as string | ArrayBuffer),
    );
    socket.addEventListener("close", () => conn.close());
  }

  return {
    abilityBuilder,
    /** Filter builders per table, e.g. `fields.users.email.eq(x)`. */
    fields: new Proxy({} as any, { get: (_, t: string) => fields.of(t) }) as {
      [T in Tables]: FieldsOf<DB, T>;
    },
    implementObject,
    implementQuery,
    implementCount,
    queryField,
    mutationField,
    ...customTypes(builder, ensureNotBuilt),
    build: () => {
      build();
    },
    execute,
    handle,
    subscribe,
    websocket,
    handleWebSocket,
    /**
     * Announces that rows of `table` changed outside rumble (raw SQL, another
     * service), so live queries reading it run again. rumble's own writes
     * announce themselves.
     */
    changed: (table: Tables) => build().changed(table),
    /** The schema in SDL. */
    sdl: () => build().sdl(),
    /** An OpenAPI 3 description of the REST routes (see the `rest` option). */
    openapi: () => JSON.parse(build().openapi()),
    /** Stops listening to the `pubsub`, e.g. before closing its connections. */
    close: async () => {
      const stop = await unsubscribe;
      if (typeof stop === "function") stop();
    },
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

/** The WebSocket subprotocol rumble speaks. */
export const WEBSOCKET_PROTOCOL = "graphql-transport-ws";

type WebSocketLike = {
  send(data: string): void;
  close(code?: number, reason?: string): void;
  addEventListener(
    type: "message",
    listener: (event: { data: unknown }) => void,
  ): void;
  addEventListener(type: "close", listener: () => void): void;
};

// silence unused type helper import in some TS setups
export type { ArgsOf };
