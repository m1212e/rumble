// rumble on the shared Rust engine. This file maps the TypeScript API onto
// the engine; queries, abilities and the GraphQL schema all live in Rust.

import { type Engine, EngineBuilder, type Session } from "#wasm";
import { createAbilityBuilder } from "./abilities";
import { catalogFromDrizzle } from "./catalog";
import type { generateFromSchema } from "./client/generate/generate";
import { customTypes, graphqlType, typePairs } from "./customTypes";
import { toDriver } from "./driver";
import { RumbleError } from "./error";
import { createFields } from "./filters";
import { configure, type RumbleOptions } from "./options";
import { createRequestTools } from "./tools";
import { createTransport } from "./transport";
import type {
  ArgsOf,
  FieldConfig,
  FieldsOf,
  FieldType,
  InputDefs,
  MutationFieldConfig,
  NoArgs,
  ObjectField,
  ObjectFieldBuilder,
  ObjectRef,
  ResolverResult,
  RowOf,
  SubscriptionFieldConfig,
  TableKeys,
  TypeSpec,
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
export type { AbilityBuilder } from "./abilities";
export { type Driver, pgDriver } from "./driver";
export { RumbleError, type RumbleErrorCode } from "./error";
export { and, Filter, not, or } from "./filters";
export type {
  ErrorInfo,
  McpCall,
  RumbleOptions,
  WebhookOptions,
} from "./options";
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
export {
  type GraphQLRequest,
  type GraphQLResponse,
  WEBSOCKET_PROTOCOL,
} from "./transport";
export type * from "./types";

const DEFAULT_ACTIONS = ["read", "create", "update", "delete"] as const;

type ClientOptions = Parameters<typeof generateFromSchema>[0];

/**
 * Creates a GraphQL API (plus optional REST and MCP) for your Drizzle schema.
 *
 * @example
 * ```ts
 * const r = await rumble({ db, context: (req) => ({ userId: auth(req) }) });
 * ```
 */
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
  const { onError, instance } = await configure(builder, options);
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

  const abilityBuilder = createAbilityBuilder<DB, Ctx, Action>(
    builder,
    columns,
    fields,
    ensureNotBuilt,
  );
  const requestTools = createRequestTools<DB, Action>(
    options.db,
    relations,
    fields,
  );

  // the engine calls (parent, args, ctx, session); resolvers get them by name
  const resolver =
    (config: FieldConfig<any, any, any, Ctx, DB, Action, boolean>) =>
    async (parent: unknown, args: any, context: Ctx, session: Session) =>
      config.resolve({ ...requestTools(session), parent, args, context });

  const fieldDef = (
    name: string,
    config: FieldConfig<any, any, any, Ctx, DB, Action, boolean>,
  ) => {
    const type = config.type as unknown;
    const base = {
      name,
      description: config.description,
      args: typePairs(config.args ?? {}, `argument of field "${name}":`),
      mcp: (config as { mcp?: unknown }).mcp,
      resolve: resolver(config),
    };
    const list = Array.isArray(type) && type.length === 1;
    const item = list ? (type as unknown[])[0] : type;
    const isRef = (t: unknown): t is ObjectRef<any> =>
      !!t && typeof t === "object" && !Array.isArray(t) && "table" in t;
    if (isRef(item)) {
      return { ...base, model: item.table, list, nullable: !!config.nullable };
    }
    return {
      ...base,
      type: graphqlType(
        { type: type as TypeSpec, nullable: config.nullable },
        `field "${name}"`,
      ),
    };
  };

  const objectFieldBuilder = { field: (config: unknown) => config } as any;

  function implementObject<T extends Tables>(config: {
    table: T;
    /**
     * Names the GraphQL type, e.g. `"Author"`.
     *
     * @default the singular table name
     */
    refName?: string;
    /**
     * Adds your own fields. `parent` in `resolve` is the row.
     *
     * @example
     * ```ts
     * fields: (t) => ({
     *   name: t.field({ type: "String", resolve: ({ parent: u }) => u.name }),
     * }),
     * ```
     */
    fields?: (
      t: ObjectFieldBuilder<RowOf<DB, T>, Ctx, DB, Action>,
    ) => Record<string, ObjectField<RowOf<DB, T>>>;
    /**
     * Picks the columns fuzzy `search` looks at, or turns it off with `false`.
     *
     * @default all text columns
     */
    search?: false | { columns: readonly (keyof RowOf<DB, T> & string)[] };
  }): ObjectRef<T> {
    ensureNotBuilt("object()");
    const name = config.refName ?? defaultTypeName(config.table);
    builder.object(
      config.table,
      name,
      Object.entries(config.fields?.(objectFieldBuilder) ?? {}).map(([n, f]) =>
        fieldDef(
          n,
          f as unknown as FieldConfig<any, any, any, Ctx, DB, Action, boolean>,
        ),
      ),
      config.search === false
        ? null
        : config.search
          ? [...config.search.columns]
          : undefined,
    );
    return { table: config.table, name };
  }

  function implementQuery<T extends Tables>(config: {
    table: T;
    /** Renames the list query. */
    listName?: string;
    /** Renames the by-id query. */
    singleName?: string;
    /**
     * The ability action the list query checks.
     *
     * @default "read"
     */
    listAction?: Action;
    /**
     * The ability action the by-id query checks.
     *
     * @default "read"
     */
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

  function implementCount<T extends Tables>(config: {
    table: T;
    /** Renames the query. */
    name?: string;
    /** Decides per request whether the caller may count at all. */
    isAllowed?: (ctx: Ctx) => boolean | Promise<boolean>;
    /**
     * The ability action whose rows are counted.
     *
     * @default "read"
     */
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

  function queryField<
    const A extends InputDefs = NoArgs,
    const S extends FieldType = FieldType,
    N extends boolean = false,
    const R extends ResolverResult<DB, NoInfer<S>, NoInfer<N>> = ResolverResult<
      DB,
      S,
      N
    >,
  >(name: string, config: FieldConfig<null, A, S, Ctx, DB, Action, N, R>) {
    ensureNotBuilt("queryField()");
    builder.queryField(fieldDef(name, config));
  }

  function subscriptionField<
    const A extends InputDefs = NoArgs,
    const S extends FieldType = FieldType,
    N extends boolean = false,
  >(name: string, config: SubscriptionFieldConfig<A, S, Ctx, DB, Action, N>) {
    ensureNotBuilt("subscriptionField()");
    builder.subscriptionField({
      ...fieldDef(
        name,
        config as unknown as FieldConfig<
          any,
          any,
          any,
          Ctx,
          DB,
          Action,
          boolean
        >,
      ),
      subscribe: (
        args: ArgsOf<A>,
        ctx: Ctx,
        session: Session,
        signal: AbortSignal,
      ) =>
        config.subscribe({
          ...requestTools(session),
          args,
          context: ctx,
          signal,
        }),
    });
  }

  function mutationField<
    const A extends InputDefs = NoArgs,
    const S extends FieldType = FieldType,
    N extends boolean = false,
    const R extends ResolverResult<DB, NoInfer<S>, NoInfer<N>> = ResolverResult<
      DB,
      S,
      N
    >,
  >(name: string, config: MutationFieldConfig<A, S, Ctx, DB, Action, N, R>) {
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

  const {
    execute,
    handle,
    subscribe,
    websocket,
    handleWebSocket,
    websocketHooks,
  } = createTransport<Ctx, Event>(build, options.context);

  async function clientCreator(
    config: Omit<ClientOptions, "schema" | "rumbleImportPath"> & {
      /**
       * Where the generated code imports the client runtime from.
       *
       * @default "@m1212e/rumble/client"
       */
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
      rumbleImportPath: "@m1212e/rumble/client",
      ...config,
      schema: buildSchema(build().sdl()),
    });
  }

  return {
    /**
     * Defines who may do what, per table. Nothing is allowed until you allow it.
     *
     * @example
     * ```ts
     * r.abilityBuilder.users.allow("read");
     * ```
     */
    abilityBuilder,
    /**
     * Builds filters outside a `where` callback.
     *
     * @example
     * ```ts
     * const isAda = r.fields.users.name.eq("Ada");
     * ```
     */
    fields: new Proxy({} as any, { get: (_, t: string) => fields.of(t) }) as {
      [T in Tables]: FieldsOf<DB, T>;
    },
    /**
     * Exposes a table as a GraphQL object type with its columns and relations.
     * Use the returned ref as a field `type`.
     *
     * @example
     * ```ts
     * const User = r.implementObject({ table: "users" });
     * ```
     */
    implementObject,
    /**
     * Adds a list query and a by-id query for a table, plus matching
     * subscriptions.
     *
     * @example
     * ```ts
     * r.implementQuery({ table: "posts" }); // posts(...) and post(id)
     * ```
     */
    implementQuery,
    /**
     * Adds a count query for a table, e.g. `postsCount(where)`.
     *
     * @example
     * ```ts
     * r.implementCount({ table: "posts" });
     * ```
     */
    implementCount,
    /**
     * Adds a query field with your own resolver.
     *
     * @example
     * ```ts
     * r.queryField("hello", { type: "String", resolve: () => "hi" });
     * ```
     */
    queryField,
    /**
     * Adds a mutation field with your own resolver.
     *
     * @example
     * ```ts
     * r.mutationField("deletePost", {
     *   type: "Boolean",
     *   args: { id: "ID" },
     *   resolve: async ({ args, guarded }) => {
     *     await guarded.posts.delete({ where: { id: args.id } });
     *     return true;
     *   },
     * });
     * ```
     */
    mutationField,
    /**
     * Adds a subscription field whose events you produce yourself.
     *
     * @example
     * ```ts
     * r.subscriptionField("tick", {
     *   type: "Int",
     *   subscribe: async function* () {
     *     yield 1;
     *   },
     * });
     * ```
     */
    subscriptionField,
    ...customTypes(builder, ensureNotBuilt),
    /** Builds the schema now instead of on the first request, to fail early. */
    build: () => {
      build();
    },
    /**
     * Runs a GraphQL operation in process, as the caller `context` describes.
     *
     * @example
     * ```ts
     * const { data } = await r.execute({ query: "{ users { id } }" }, ctx);
     * ```
     */
    execute,
    /**
     * Serves the API over HTTP. Pass it to your server as the fetch handler.
     *
     * Pass the framework's event as second argument to read it in `context`.
     *
     * @example
     * ```ts
     * serve({ fetch: r.handle });
     * ```
     */
    handle,
    /**
     * Generates a typed client for this API. Run it in development, e.g. on
     * server start.
     *
     * @example
     * ```ts
     * await r.clientCreator({ outputPath: "./src/generated", apiUrl });
     * ```
     */
    clientCreator,
    /**
     * Runs a subscription in process, as the caller `context` describes. Stop
     * it with `break`.
     *
     * @example
     * ```ts
     * const query = "subscription { users { id } }";
     * for await (const { data } of r.subscribe({ query }, ctx)) console.log(data);
     * ```
     */
    subscribe,
    /**
     * Serves the API over a WebSocket on servers with socket handlers.
     * Create it in `open` and pass it every message and the close.
     *
     * @example
     * ```ts
     * const conn = r.websocket(ws, upgradeRequest);
     * conn.message(data);
     * conn.close();
     * ```
     */
    websocket,
    /**
     * Serves the API over a standard `WebSocket`, as Deno, Cloudflare Workers
     * and `ws` provide.
     *
     * @example
     * ```ts
     * const { socket, response } = Deno.upgradeWebSocket(request, {
     *   protocol: WEBSOCKET_PROTOCOL,
     * });
     * r.handleWebSocket(socket, request);
     * ```
     */
    handleWebSocket,
    /**
     * Serves the API over WebSockets with [crossws](https://crossws.h3.dev),
     * on every runtime it supports.
     *
     * @example
     * ```ts
     * import { serve } from "crossws/server";
     *
     * serve({ fetch: r.handle, websocket: r.websocketHooks });
     * ```
     */
    websocketHooks,
    /**
     * Tells subscriptions that a table changed outside rumble, e.g. after raw
     * SQL. Prefer `updated`, `inserted` or `deleted` when you know the rows.
     *
     * @example
     * ```ts
     * r.changed("posts");
     * ```
     */
    changed: (table: Tables) => build().changed(table),
    /**
     * Tells subscriptions that rows were updated outside rumble. Pass their
     * primary keys.
     *
     * @example
     * ```ts
     * r.updated("posts", [postId]);
     * ```
     */
    updated: (table: Tables, ids: readonly unknown[]) =>
      build().changedRows(table, "update", ids),
    /** Counts the running subscriptions, e.g. for a metrics gauge. */
    activeSubscriptions: () => build().activeSubscriptions(),
    /** Counts groups of query subscriptions that share one run per change. */
    sharedSubscriptionGroups: () => build().sharedSubscriptionGroups(),
    /** Tells subscriptions that rows were inserted outside rumble. */
    inserted: (table: Tables, ids: readonly unknown[]) =>
      build().changedRows(table, "insert", ids),
    /** Tells subscriptions that rows were deleted outside rumble. */
    deleted: (table: Tables, ids: readonly unknown[]) =>
      build().changedRows(table, "delete", ids),
    /** Returns the GraphQL schema as SDL text. */
    sdl: () => build().sdl(),
    /** Returns the OpenAPI document of the REST routes (`rest` option). */
    openapi: () => JSON.parse(build().openapi()),
    /** Stops listening to `pubsub`. Call it before closing its connections. */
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
