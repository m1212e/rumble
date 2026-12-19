// rumble on the shared Rust engine. This file maps the TypeScript API onto
// the engine; queries, abilities and the GraphQL schema all live in Rust.

import {
  type Engine,
  EngineBuilder,
  GrantAnswer,
  type Listener,
  type Options,
  type RestConfig,
  readUiAsset,
  type Session,
  type Toggle,
  type Transaction,
} from "#wasm";
import { readBody, tooLarge } from "./body";
import { catalogFromDrizzle } from "./catalog";
import type { generateFromSchema } from "./client/generate/generate";
import { customTypes } from "./customTypes";
import { pgDriver, toDriver } from "./driver";
import { drizzleSql } from "./drizzleSql";
import { RumbleError } from "./error";
import { createFields, Filter } from "./filters";
import { batchedPublish, type PubSub } from "./pubsub";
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
  SubscriptionFieldConfig,
  TableKeys,
} from "./types";

export type {
  Cors,
  Limits,
  McpConfig,
  Options,
  RestConfig,
  Search,
  Toggle,
} from "#wasm";
export { type Driver, pgDriver } from "./driver";
export { RumbleError, type RumbleErrorCode } from "./error";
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
/** One MCP tool call, as `onMcpCall` sees it. */
export type McpCall = {
  tool: string;
  arguments: unknown;
  outcome: "done" | "preview" | "failed";
  error?: string;
};

/** What `onError` learns about an error besides its message. */
export type ErrorInfo = {
  /** The OpenTelemetry trace of the failed operation, with `otel` on. */
  traceId?: string;
};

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

/**
 * The options of `rumble()`. Those that are data (`rest`, `mcp`, `cors`,
 * `limits`, `search`, ...) are the engine's `Options`, typed from its Rust
 * source; the rest are functions and types only TypeScript knows.
 */
export type RumbleOptions<
  DB,
  Ctx,
  Action extends string,
  Event = unknown,
> = Omit<Options, "rest"> & {
  /** A drizzle instance created with `relations` (node-postgres). */
  db: DB;
  /**
   * Builds the context of a request; ability rules and resolvers get it.
   * For a WebSocket, `request` is the upgrade request and `connectionParams`
   * what the client sent when connecting (e.g. a token). `event` is what
   * you passed to `handle` besides the request, e.g. SvelteKit's
   * `RequestEvent` with its `locals`.
   */
  context?: (
    request: Request,
    extra: {
      event?: Event;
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
   * Shares changes with other instances of the server, so live queries see
   * writes made anywhere: `postgresPubSub(pool)`, `redisPubSub(...)` or your
   * own. Not needed for a single instance.
   */
  pubsub?: PubSub;
  /** The actions abilities can grant. */
  actions?: readonly Action[];
  /**
   * Sees every unexpected error (anything but a `RumbleError`: database
   * failures, bugs in resolvers). Clients get "Unexpected error." for them
   * unless `apiDocs` is on. Defaults to logging with `console.error`.
   * `info.traceId` names the OpenTelemetry trace of the failed operation
   * (with `otel` on), so the log line and the trace find each other.
   */
  onError?: (message: string, info: ErrorInfo) => void;
  /**
   * Sees every MCP tool call with the caller's context, e.g. for an audit
   * log of what agents did. `outcome` is `done`, `preview` (a mutation with
   * `mcp: { confirm: true }` that was not confirmed yet) or `failed`.
   */
  onMcpCall?: (call: McpCall, ctx: Ctx) => void;
  /** As in `Options`, plus `webhooks`: subscriptions delivered to URLs, as SOFA did (`POST {basePath}/webhook`). */
  rest?: Toggle<RestConfig & { webhooks?: boolean | WebhookOptions }>;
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
    /** `code` names the kind of error, e.g. `FORBIDDEN` or `TIMEOUT`. */
    extensions?: Record<string, unknown>;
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

type ClientOptions = Parameters<typeof generateFromSchema>[0];

type AnyOptions = RumbleOptions<any, any, any, any>;

/**
 * The responses of a running subscription, waiting to be read. Built
 * apart from the listener: the engine holds `push` and `end`, and they
 * must not keep the listener alive, so an iterator nobody reads any more
 * is collected and its subscription stops.
 */
function responseInbox() {
  const queue: GraphQLResponse[] = [];
  let done = false;
  let wake: (() => void) | undefined;
  return {
    push: (json: string) => {
      queue.push(JSON.parse(json));
      wake?.();
    },
    end: () => {
      done = true;
      wake?.();
    },
    ended: () => done,
    next: async (): Promise<IteratorResult<GraphQLResponse>> => {
      while (queue.length === 0 && !done)
        await new Promise<void>((r) => (wake = r));
      wake = undefined;
      const value = queue.shift();
      return value ? { value, done: false } : { value: undefined, done: true };
    },
  };
}

/** Resolves after `ms` without keeping the process alive (any length). */
function sleep(ms: number): Promise<void> {
  const max = 2 ** 31 - 1; // setTimeout's limit
  return new Promise<void>((resolve) => {
    const timer: any = setTimeout(resolve, Math.min(ms, max));
    timer?.unref?.();
  }).then(() => (ms > max ? sleep(ms - max) : undefined));
}

/** The engine's part of the `rest` option, and the webhooks TS delivers. */
function splitRest(option: AnyOptions["rest"]) {
  if (typeof option !== "object") return [option, undefined] as const;
  const { webhooks, ...rest } = option;
  return [rest, webhooks] as const;
}

/** Applies the engine-wide options to the builder. */
/** MCP confirmation tokens are signed with a random secret by default. */
function withConfirmSecret(mcp: AnyOptions["mcp"]): AnyOptions["mcp"] {
  if (!mcp) return mcp;
  const config = mcp === true ? {} : mcp;
  return {
    ...config,
    confirmSecret: config.confirmSecret ?? crypto.randomUUID(),
  } as AnyOptions["mcp"];
}

async function configure(builder: EngineBuilder, options: AnyOptions) {
  const apiDocs =
    options.apiDocs ?? globalThis.process?.env?.NODE_ENV === "development";
  const [rest, webhooks] = splitRest(options.rest);
  builder.configure({
    defaultLimit: options.defaultLimit,
    search: options.search,
    apiDocs,
    limits: options.limits,
    cors: options.cors,
    compression: options.compression,
    rest,
    mcp: withConfirmSecret(options.mcp),
    maxSubscriptionLifetimeSeconds: options.maxSubscriptionLifetimeSeconds,
    liveQueryDebounceMs: options.liveQueryDebounceMs,
    multiplexLiveQueries: options.multiplexLiveQueries,
    changeFeed: options.changeFeed,
  });
  builder.timers(sleep);
  if (apiDocs && readUiAsset) builder.uiAssets(readUiAsset);
  if (webhooks) configureWebhooks(builder, webhooks);
  const report = options.onError ?? logError;
  builder.onError(report);
  if (options.onMcpCall) builder.onMcpCall(options.onMcpCall);
  const onError = (message: string) => report(message, {});
  await configureTelemetry(builder, options);
  const instance = crypto.randomUUID();
  const pubsub = options.pubsub;
  if (pubsub) {
    builder.onChange(batchedPublish(pubsub, instance, onError));
  }
  if (options.isAI) builder.isAI(options.isAI);
  return { apiDocs, onError, instance };
}

function logError(message: string, info: ErrorInfo) {
  console.error(
    "rumble:",
    message,
    ...(info.traceId ? [`(trace ${info.traceId})`] : []),
  );
}

async function configureTelemetry(builder: EngineBuilder, options: AnyOptions) {
  const hooks = await telemetryHooks(options.otel, options.logger);
  if (!hooks) return;
  builder.telemetry(
    hooks.start,
    hooks.set,
    hooks.end,
    hooks.includeDocument,
    hooks.includeVariables,
    hooks.traceId,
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
    sleep,
    () => crypto.randomUUID(),
    seconds !== undefined ? seconds * 1000 : undefined,
    hooks.terminationMessage,
  );
}

export async function rumble<
  DB extends { _: { relations: any } },
  Ctx extends Record<string, any> = Record<string, never>,
  Action extends string = (typeof DEFAULT_ACTIONS)[number],
  Event = unknown,
>(options: RumbleOptions<DB, Ctx, Action, Event>) {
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
      mcp: config.mcp,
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

  /** A subscription field with its own events, e.g. from an async generator. */
  function subscriptionField<const A extends Record<string, string>>(
    name: string,
    config: SubscriptionFieldConfig<A, Ctx, DB, Action>,
  ) {
    ensureNotBuilt("subscriptionField()");
    builder.subscriptionField({
      ...fieldDef(
        name,
        config as unknown as FieldConfig<any, any, any, Ctx, DB, Action>,
      ),
      subscribe: (
        args: ArgsOf<A>,
        ctx: Ctx,
        session: Session,
        signal: AbortSignal,
      ) => config.subscribe(args, ctx, requestTools(session), signal),
    });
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

  /**
   * The rows a write changes. `where` is required: without one, a write
   * would change every row the caller may change (`Filter.always()` says so).
   */
  const whereOf = (table: string, write: string, opts: any) => {
    // null, or a function answering nothing, counts as missing too
    const filter = toFilter(table, opts?.where);
    if (filter === undefined)
      throw new RumbleError(
        `${write} on \`${table}\` needs \`where\` (\`where: Filter.always()\` for every row the caller may ${write})`,
        { code: "BAD_REQUEST" },
      );
    return filter;
  };

  /** Reads and writes through the caller's abilities. */
  const requestTools = (
    session: Session,
    drizzleTx?: any,
  ): RequestTools<DB, Action> => {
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
                whereOf(table, "update", opts),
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
                whereOf(table, "delete", opts),
                opts.action ?? "delete",
              ),
            ),
        };
      },
    });
    const abilities = new Proxy({} as any, {
      get(_, table) {
        if (typeof table !== "string") return undefined;
        return {
          filter: (action: string) => session.filter(table, action),
          sql: async (action: string) => {
            const { sql, params } = await session.abilitySql(table, action);
            return (t?: unknown) =>
              drizzleSql(sql, params, t ?? relations[table].table);
          },
        };
      },
    });
    const transaction = async (fn: (tools: any) => Promise<unknown>) => {
      if (drizzleTx) {
        // nested: a savepoint, the engine stays on the same connection
        return drizzleTx.transaction((inner: unknown) =>
          fn({ ...tools, drizzle: inner }),
        );
      }
      let tx: Transaction | undefined;
      const result = await (options.db as any).transaction(async (d: any) => {
        const client = d.session?.client;
        if (!client?.query)
          throw new RumbleError(
            "rumble: transactions need drizzle's node-postgres driver",
          );
        const joined: Transaction = await session.join(pgDriver(client));
        tx = joined;
        return fn(requestTools(joined.session(), d));
      });
      await tx?.committed();
      return result;
    };
    const tools: any = { db, abilities, transaction };
    if (drizzleTx) tools.drizzle = drizzleTx;
    return tools;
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

  /**
   * Answers GraphQL over HTTP: GET, POST, CORS and, with `apiDocs`, GraphiQL.
   * `event` reaches `context`, e.g. `handle(event.request, event)` in SvelteKit.
   */
  async function handle(request: Request, event?: Event): Promise<Response> {
    const e = build();
    const headers = [...request.headers].flat();
    const body =
      request.method === "GET" || request.method === "HEAD"
        ? ""
        : await readBody(request, e.maxBodyBytes());
    if (body === undefined) return tooLarge(e.maxBodyBytes()!);
    const mcp = e.isMcpUrl(request.url);
    const context = () =>
      makeContext(request, mcp ? { mcp, event } : { event });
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
    extra: {
      event?: Event;
      connectionParams?: Record<string, unknown>;
      mcp?: boolean;
    },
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
    const inbox = responseInbox();
    listener.start(inbox.push, inbox.end);
    return {
      [Symbol.asyncIterator]() {
        return this;
      },
      next: inbox.next,
      async return() {
        if (!inbox.ended()) listener.close();
        inbox.end();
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
    event?: Event,
  ) {
    const e = build();
    const origin = request?.headers.get("origin") ?? undefined;
    const host =
      request?.headers.get("host") ??
      (request ? new URL(request.url).host : undefined);
    if (!e.websocketOriginAllowed(origin, host)) {
      // another site's page: it would act with this browser's cookies
      socket.close(4403, "Forbidden");
      return { message: () => {}, close: () => {} };
    }
    const conn = e.websocket(
      (connectionParams: Record<string, unknown> | null) =>
        makeContext(request ?? new Request("http://localhost/"), {
          connectionParams: connectionParams ?? undefined,
          event,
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
  function handleWebSocket(
    socket: WebSocketLike,
    request?: Request,
    event?: Event,
  ) {
    const conn = websocket(socket, request, event);
    socket.addEventListener("message", (event: { data: unknown }) =>
      conn.message(event.data as string | ArrayBuffer),
    );
    socket.addEventListener("close", () => conn.close());
  }

  /**
   * Writes a typed client (urql, graphcache, live queries) for this API to
   * `outputPath`: `client.ts` and `schema.ts`. Run it in development, e.g.
   * on server start; it only rewrites files whose content changed.
   */
  async function clientCreator(
    config: Omit<ClientOptions, "schema" | "rumbleImportPath"> & {
      /** Where the generated code imports the client runtime from. */
      rumbleImportPath?: string;
    },
  ) {
    if (globalThis.process?.env?.NODE_ENV !== "development") {
      console.warn(
        `Running rumble client generation in non development mode. Are you sure this is correct? Called with arguments: ${JSON.stringify(config)}`,
      );
    }
    const [{ buildSchema }, { generateFromSchema }] = await Promise.all([
      import("graphql"),
      import("./client/generate/generate"),
    ]);
    await generateFromSchema({
      rumbleImportPath: "@m1212e/rumble-next/client",
      ...config,
      schema: buildSchema(build().sdl()),
    });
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
    subscriptionField,
    ...customTypes(builder, ensureNotBuilt),
    build: () => {
      build();
    },
    execute,
    handle,
    clientCreator,
    subscribe,
    websocket,
    handleWebSocket,
    /**
     * Announces that rows of `table` changed outside rumble (raw SQL, another
     * service), so every live query reading it runs again. rumble's own
     * writes announce themselves, with their rows. When you know the rows,
     * `updated`, `inserted` and `deleted` re-run only what they concern.
     */
    changed: (table: Tables) => build().changed(table),
    /**
     * Announces updates of these rows (primary keys; arrays for composite
     * keys): live queries holding one of them run again, and list queries
     * they may now enter. Shared with other instances through `pubsub`.
     */
    updated: (table: Tables, ids: readonly unknown[]) =>
      build().changedRows(table, "update", ids),
    /**
     * Subscriptions running now (live queries and subscription fields, on
     * every transport): watch it to spot clients that never stop.
     */
    activeSubscriptions: () => build().activeSubscriptions(),
    /**
     * Groups of live queries sharing one run per change: equal queries and
     * variables whose callers resolved the same abilities.
     */
    sharedSubscriptionGroups: () => build().sharedSubscriptionGroups(),
    /** Announces new rows: live queries they may enter run again. */
    inserted: (table: Tables, ids: readonly unknown[]) =>
      build().changedRows(table, "insert", ids),
    /** Announces deleted rows: live queries holding one of them run again. */
    deleted: (table: Tables, ids: readonly unknown[]) =>
      build().changedRows(table, "delete", ids),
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
